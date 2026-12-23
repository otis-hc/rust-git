//! Which commit last changed each line of a file, as `git blame --first-parent` tells.

use crate::diff::{self, LineKind, edits_within, has_too_many_lines, is_binary, lines};
use crate::object::{ObjectKind, TreeMode};
use crate::store::Store;
use crate::{Error, Oid, Result, walk};

/// Where one line of the blamed file came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Origin {
    /// The commit that added the line.
    pub commit: Oid,
    /// The line's index in that commit's version of the file, from 0.
    pub line: usize,
}

/// The [`Origin`] of each line of `path` at `commit`, or `None` if it is not a file there.
///
/// The walk follows first parents through at most `limit` commits; lines older than that are
/// charged to the last commit reached. A file that was renamed, or in a parent is binary or
/// over 2,097,152 lines, is blamed on the commit where the walk stopped.
///
/// ```
/// use rust_git::blame::blame;
/// use rust_git::object::{Commit, Identity, ObjectKind, TreeEntry, TreeMode, encode_tree};
/// use rust_git::store::{MemoryStore, Transaction, block_on, write_object};
///
/// let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
/// let origins = block_on(async {
///     let mut txn = store.begin();
///     let mut parents = Vec::new();
///     for text in [&b"a\nb\n"[..], b"a\nB\nb\n"] {
///         let blob = write_object(&mut txn, ObjectKind::Blob, text).await?;
///         let entry = TreeEntry { mode: TreeMode::Regular, name: b"f", oid: blob };
///         let tree = write_object(&mut txn, ObjectKind::Tree, &encode_tree(&[entry])).await?;
///         let who = Identity { name: "A".into(), email: "a@example.com".into(), time: 0, offset: 0 };
///         let commit = Commit { tree, parents, author: who.clone(), committer: who, message: String::new() };
///         parents = vec![write_object(&mut txn, ObjectKind::Commit, &commit.to_bytes()).await?];
///     }
///     txn.finish().await?;
///     Ok::<_, rust_git::Error>(blame(&store, parents[0], "f", 100).await?.unwrap())
/// })?;
/// assert_eq!(origins[0].commit, origins[2].commit);
/// assert_ne!(origins[0].commit, origins[1].commit);
/// # Ok::<_, rust_git::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::TooLarge`] past 2,097,152 lines, [`Error::Missing`] for a hole in history, and backend failures and corrupt objects.
pub async fn blame<S: Store + Sync>(
    store: &S,
    commit: Oid,
    path: &str,
    limit: usize,
) -> Result<Option<Vec<Origin>>> {
    let mut node = store.commit(commit).await?.ok_or(Error::Missing(commit))?;
    let Some(mut blob) = file(store, node.tree, path).await? else {
        return Ok(None);
    };
    let body = walk::read_kind(store, blob, ObjectKind::Blob).await?;
    if has_too_many_lines(&body) {
        return Err(Error::TooLarge("lines to blame"));
    }
    let count = lines(&body).len();
    let mut origins: Vec<Origin> = (0..count).map(|line| Origin { commit, line }).collect();
    // Where each still-traced line sits in `current`, the version of the file at `at`.
    let mut traced: Vec<Option<usize>> = (0..count).map(Some).collect();
    let (mut current, mut at) = (body, commit);
    let mut budget = diff::MIN_COST;
    for _ in 0..limit {
        let Some(parent) = node.parents.first().copied() else {
            break;
        };
        let parent_node = store.commit(parent).await?.ok_or(Error::Missing(parent))?;
        let Some(parent_blob) = file(store, parent_node.tree, path).await? else {
            break;
        };
        node = parent_node;
        if parent_blob == blob {
            at = parent;
            continue;
        }
        let parent_body = walk::read_kind(store, parent_blob, ObjectKind::Blob).await?;
        if is_binary(&parent_body) || has_too_many_lines(&parent_body) {
            break;
        }
        let in_parent = parent_lines(&parent_body, &current, &mut budget);
        let mut any_traced = false;
        for (origin, traced) in origins.iter_mut().zip(traced.iter_mut()) {
            let Some(line) = *traced else { continue };
            *traced = in_parent.get(line).copied().flatten();
            if traced.is_none() {
                *origin = Origin { commit: at, line };
            }
            any_traced |= traced.is_some();
        }
        if !any_traced {
            return Ok(Some(origins));
        }
        (current, blob, at) = (parent_body, parent_blob, parent);
    }
    for (origin, traced) in origins.iter_mut().zip(traced) {
        if let Some(line) = traced {
            *origin = Origin { commit: at, line };
        }
    }
    Ok(Some(origins))
}

/// For each line of `child`, its index in `parent` if it was kept from there.
fn parent_lines(parent: &[u8], child: &[u8], budget: &mut usize) -> Vec<Option<usize>> {
    let (parent, child) = (lines(parent), lines(child));
    let mut mapped = Vec::with_capacity(child.len());
    let mut at_parent = 0usize;
    for op in edits_within(&parent, &child, budget) {
        match op {
            LineKind::Context => {
                mapped.push(Some(at_parent));
                at_parent = at_parent.saturating_add(1);
            }
            LineKind::Delete => at_parent = at_parent.saturating_add(1),
            LineKind::Insert => mapped.push(None),
        }
    }
    mapped
}

async fn file<S: Store + Sync>(store: &S, tree: Oid, path: &str) -> Result<Option<Oid>> {
    Ok(walk::tree_path(store, tree, path)
        .await?
        .filter(|(_, mode)| {
            matches!(
                mode,
                TreeMode::Regular | TreeMode::Executable | TreeMode::Symlink
            )
        })
        .map(|(oid, _)| oid))
}
