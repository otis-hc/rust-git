use std::collections::{BTreeMap, HashMap};

use super::text::text_within;
use super::{Conflict, Labels, Merge};
use crate::diff::{self, FileChange};
use crate::object::{ObjectKind, TreeEntry, TreeMode, encode_tree, parse_tree};
use crate::store::{Store, Transaction, write_object};
use crate::{Error, Oid, Result, walk};

type Side = Option<(Oid, TreeMode)>;

/// Merges the changes `theirs` made to `base` into `ours`; `None` stands for an empty base.
///
/// A file both sides changed gets its lines merged unless it is binary, a symlink, a
/// submodule or longer than 2,097,152 lines; then it conflicts and ours stays. A file one side changed and the other deleted keeps the change.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` tree entries on either side, and backend failures and
/// corrupt trees.
pub async fn trees<T: Transaction + Send + Sync>(
    txn: &mut T,
    base: Option<Oid>,
    ours: Oid,
    theirs: Oid,
    labels: Labels<'_>,
    limit: usize,
) -> Result<Merge> {
    let mut budget = diff::MIN_COST;
    trees_within(txn, base, ours, theirs, labels, limit, &mut budget).await
}

/// [`trees`], diffing files within `budget` as [`diff::edits_within`] does.
pub(crate) async fn trees_within<T: Transaction + Send + Sync>(
    txn: &mut T,
    base: Option<Oid>,
    ours: Oid,
    theirs: Oid,
    labels: Labels<'_>,
    limit: usize,
    budget: &mut usize,
) -> Result<Merge> {
    let ours_changes = diff::changes(&*txn, base, Some(ours), limit, true).await?;
    let theirs_changes = diff::changes(&*txn, base, Some(theirs), limit, true).await?;
    let mut merge = TreeMerge {
        txn,
        labels,
        from: HashMap::new(),
        to: HashMap::new(),
        edits: BTreeMap::new(),
        conflicts: Vec::new(),
        budget: *budget,
    };
    for change in &ours_changes {
        if change.old.is_some() {
            let path = change.old_path.as_ref().unwrap_or(&change.path);
            merge.from.insert(path.as_slice(), change);
        }
        if change.new.is_some() {
            merge.to.insert(change.path.as_slice(), change);
        }
    }
    for change in &theirs_changes {
        merge.take(change).await?;
    }
    let edits = std::mem::take(&mut merge.edits);
    let edits = edits
        .iter()
        .map(|(path, side)| (path.as_slice(), *side))
        .collect();
    let tree = match merge.apply(ours, edits).await? {
        Some(tree) => tree,
        None => write_object(merge.txn, ObjectKind::Tree, b"").await?,
    };
    *budget = merge.budget;
    let mut conflicts = merge.conflicts;
    conflicts.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Merge { tree, conflicts })
}

struct TreeMerge<'t, 'c, 'l, T> {
    txn: &'t mut T,
    labels: Labels<'l>,
    /// Our changes by the base path they change.
    from: HashMap<&'c [u8], &'c FileChange>,
    /// Our changes by the path they leave a file at.
    to: HashMap<&'c [u8], &'c FileChange>,
    /// What to set each path to in our tree.
    edits: BTreeMap<Vec<u8>, Side>,
    conflicts: Vec<Conflict>,
    budget: usize,
}

impl<T: Transaction + Send + Sync> TreeMerge<'_, '_, '_, T> {
    /// Brings in one of their changes.
    async fn take(&mut self, theirs: &FileChange) -> Result<()> {
        let source = theirs
            .old
            .map(|_| theirs.old_path.as_ref().unwrap_or(&theirs.path));
        let ours = source.and_then(|source| self.from.get(source.as_slice()).copied());
        let Some(ours) = ours else {
            if let Some(source) = source.filter(|source| **source != theirs.path) {
                self.edits.insert(source.clone(), None);
            }
            return self.place(theirs).await;
        };
        match (ours.new, theirs.new) {
            (None, None) => {}
            (None, Some(_)) => {
                self.edits.insert(theirs.path.clone(), theirs.new);
                self.conflict(&theirs.path, theirs.old, None, theirs.new);
            }
            (Some(_), None) => self.conflict(&ours.path, theirs.old, ours.new, None),
            (Some(new_ours), Some(new_theirs)) => {
                let moved = |change: &FileChange| change.old_path.is_some();
                if moved(ours) && moved(theirs) && ours.path != theirs.path {
                    self.conflict(&ours.path, theirs.old, ours.new, theirs.new);
                    return Ok(());
                }
                let path = if moved(theirs) {
                    &theirs.path
                } else {
                    &ours.path
                };
                if *path != ours.path {
                    self.edits.insert(ours.path.clone(), None);
                }
                self.merge(path, theirs.old, new_ours, new_theirs).await?;
            }
        }
        Ok(())
    }

    /// Puts their file where ours has nothing changed, unless we added one there too.
    async fn place(&mut self, theirs: &FileChange) -> Result<()> {
        let Some(new_theirs) = theirs.new else {
            self.edits.insert(theirs.path.clone(), None);
            return Ok(());
        };
        if let Some(new_ours) = self
            .to
            .get(theirs.path.as_slice())
            .and_then(|ours| ours.new)
        {
            return self.merge(&theirs.path, None, new_ours, new_theirs).await;
        }
        self.edits.insert(theirs.path.clone(), theirs.new);
        Ok(())
    }

    async fn merge(
        &mut self,
        path: &[u8],
        base: Side,
        ours: (Oid, TreeMode),
        theirs: (Oid, TreeMode),
    ) -> Result<()> {
        let mode = pick(ours.1, theirs.1, base.map(|(_, mode)| mode));
        let (content, clean) = match pick(ours.0, theirs.0, base.map(|(oid, _)| oid)) {
            Some(oid) => (oid, true),
            None => self
                .merge_lines(base, ours, theirs)
                .await?
                .unwrap_or((ours.0, false)),
        };
        self.edits
            .insert(path.to_vec(), Some((content, mode.unwrap_or(ours.1))));
        if mode.is_none() || !clean {
            self.conflict(path, base, Some(ours), Some(theirs));
        }
        Ok(())
    }

    /// The blob of the merged lines and whether it is free of conflicts; `None` for files
    /// whose lines aren't merged.
    async fn merge_lines(
        &mut self,
        base: Side,
        ours: (Oid, TreeMode),
        theirs: (Oid, TreeMode),
    ) -> Result<Option<(Oid, bool)>> {
        let text_mode = |mode| matches!(mode, TreeMode::Regular | TreeMode::Executable);
        if !(text_mode(ours.1) && text_mode(theirs.1) && base.is_none_or(|(_, m)| text_mode(m))) {
            return Ok(None);
        }
        let base_body = match base {
            Some((oid, _)) => blob(&*self.txn, oid).await?,
            None => Vec::new(),
        };
        let ours_body = blob(&*self.txn, ours.0).await?;
        let theirs_body = blob(&*self.txn, theirs.0).await?;
        if [&base_body, &ours_body, &theirs_body]
            .iter()
            .any(|body| diff::is_binary(body) || diff::has_too_many_lines(body))
        {
            return Ok(None);
        }
        let merged = text_within(
            &base_body,
            &ours_body,
            &theirs_body,
            self.labels,
            &mut self.budget,
        );
        let oid = write_object(self.txn, ObjectKind::Blob, &merged.body).await?;
        Ok(Some((oid, merged.conflicts == 0)))
    }

    fn conflict(&mut self, path: &[u8], base: Side, ours: Side, theirs: Side) {
        self.conflicts.push(Conflict {
            path: path.to_vec(),
            base,
            ours,
            theirs,
        });
    }

    /// Sets the edited paths below `tree`, whose path is `prefix`, and returns the new tree,
    /// `None` if empty. Deletions go first, so a file can replace a directory and back.
    ///
    /// Directories are kept on a stack of their own, as trees nest as deep as a peer makes them.
    async fn apply(&mut self, tree: Oid, edits: Vec<(&[u8], Side)>) -> Result<Option<Oid>> {
        let mut stack = vec![self.open(Some(tree), edits, Vec::new(), b"").await?];
        while let Some(top) = stack.last_mut() {
            if let Some((name, edits)) = top.directories.next() {
                let path = [top.prefix.as_slice(), name, b"/".as_slice()].concat();
                let subtree = match top.entries.get(name) {
                    Some((oid, TreeMode::Tree)) => Some(*oid),
                    None => None,
                    Some(file) => {
                        let file = *file;
                        for (rest, side) in edits.into_iter().filter(|(_, side)| side.is_some()) {
                            self.conflict(
                                &[path.as_slice(), rest].concat(),
                                None,
                                Some(file),
                                side,
                            );
                        }
                        continue;
                    }
                };
                let next = self.open(subtree, edits, path, name).await?;
                stack.push(next);
                continue;
            }
            let Some(done) = stack.pop() else { break };
            let name = done.name;
            let written = self.close(done).await?;
            let Some(parent) = stack.last_mut() else {
                return Ok(written);
            };
            match written {
                Some(oid) => parent.entries.insert(name.to_vec(), (oid, TreeMode::Tree)),
                None => parent.entries.remove(name),
            };
        }
        Ok(None)
    }

    /// Reads `tree`, splits `edits` between its files and directories, and deletes files.
    async fn open<'e>(
        &self,
        tree: Option<Oid>,
        edits: Vec<(&'e [u8], Side)>,
        prefix: Vec<u8>,
        name: &'e [u8],
    ) -> Result<Directory<'e>> {
        let mut entries: BTreeMap<Vec<u8>, (Oid, TreeMode)> = BTreeMap::new();
        if let Some(tree) = tree {
            let body = walk::read_kind(&*self.txn, tree, ObjectKind::Tree).await?;
            let parsed = parse_tree(self.txn.format(), &body).ok_or(Error::Corrupt("tree"))?;
            for entry in parsed {
                entries.insert(entry.name.to_vec(), (entry.oid, entry.mode));
            }
        }
        let mut files = Vec::new();
        let mut directories: BTreeMap<&[u8], Vec<(&[u8], Side)>> = BTreeMap::new();
        for (path, side) in edits {
            match path.iter().position(|byte| *byte == b'/') {
                Some(slash) => {
                    let (name, rest) = (path.get(..slash), path.get(slash.saturating_add(1)..));
                    if let (Some(name), Some(rest)) = (name, rest) {
                        directories.entry(name).or_default().push((rest, side));
                    }
                }
                None if side.is_some() => files.push((path, side)),
                None => {
                    if entries
                        .get(path)
                        .is_some_and(|(_, mode)| *mode != TreeMode::Tree)
                    {
                        entries.remove(path);
                    }
                }
            }
        }
        Ok(Directory {
            name,
            prefix,
            entries,
            directories: directories.into_iter(),
            files,
        })
    }

    /// Adds `directory`'s files once its subdirectories are done, and writes it.
    async fn close(&mut self, directory: Directory<'_>) -> Result<Option<Oid>> {
        let Directory {
            prefix,
            mut entries,
            files,
            ..
        } = directory;
        for (name, side) in files {
            match entries.get(name) {
                Some(tree @ (_, TreeMode::Tree)) => {
                    let tree = *tree;
                    self.conflict(&[prefix.as_slice(), name].concat(), None, Some(tree), side);
                }
                _ => {
                    if let Some(file) = side {
                        entries.insert(name.to_vec(), file);
                    }
                }
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let entries: Vec<TreeEntry<'_>> = entries
            .iter()
            .map(|(name, (oid, mode))| TreeEntry {
                mode: *mode,
                name,
                oid: *oid,
            })
            .collect();
        let oid = write_object(self.txn, ObjectKind::Tree, &encode_tree(&entries)).await?;
        Ok(Some(oid))
    }
}

/// A directory [`TreeMerge::apply`] is in, with the edits below it.
struct Directory<'e> {
    name: &'e [u8],
    prefix: Vec<u8>,
    entries: BTreeMap<Vec<u8>, (Oid, TreeMode)>,
    directories: std::collections::btree_map::IntoIter<&'e [u8], Vec<(&'e [u8], Side)>>,
    files: Vec<(&'e [u8], Side)>,
}

async fn blob<S: Store + Sync>(store: &S, oid: Oid) -> Result<Vec<u8>> {
    walk::read_kind(store, oid, ObjectKind::Blob).await
}

/// The side that changed `base`, or `None` if both did, differently.
fn pick<V: Copy + PartialEq>(ours: V, theirs: V, base: Option<V>) -> Option<V> {
    if ours == theirs || Some(theirs) == base {
        Some(ours)
    } else if Some(ours) == base {
        Some(theirs)
    } else {
        None
    }
}
