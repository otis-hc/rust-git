//! Revisions, trees and history over any [`Store`].

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};

use crate::object::{Entries, ObjectKind, RawTag, TreeMode, parse_tree};
use crate::pack::Shallow;
use crate::store::{CommitNode, Store};
use crate::{Error, Oid, Result};

/// Most annotated tags [`peel`] follows to reach a non-tag.
pub(crate) const MAX_TAGS: usize = 15;
/// Largest annotated tag [`peel_refs`] reads. Every advertisement peels every tag, and a small
/// push can store huge ones.
pub(crate) const MAX_PEELED_TAG: u64 = 1 << 20;
/// Most bytes of paths one tree walk builds, as shared subtrees can repeat long names.
pub(crate) const MAX_PATH_BYTES: usize = 1 << 30;

/// `parts` joined, charged to `budget`.
pub(crate) fn join_path(parts: &[&[u8]], budget: &mut usize) -> Result<Vec<u8>> {
    let len = parts
        .iter()
        .map(|part| part.len())
        .fold(0, usize::saturating_add);
    *budget = budget
        .checked_sub(len)
        .ok_or(Error::TooLarge("tree paths"))?;
    Ok(parts.concat())
}

/// A file or symlink in a tree, with its path from the tree's root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct File {
    /// Its path, components joined by `/`. Git names are bytes, not necessarily UTF-8.
    pub path: Vec<u8>,
    /// Its blob.
    pub oid: Oid,
    /// Regular, executable or symlink.
    pub mode: TreeMode,
    /// Its size in bytes.
    pub size: u64,
}

pub(crate) async fn read_kind<S: Store + Sync>(
    store: &S,
    oid: Oid,
    kind: ObjectKind,
) -> Result<Vec<u8>> {
    let object = store.read(oid).await?.ok_or(Error::Missing(oid))?;
    if object.kind != kind {
        return Err(Error::Corrupt("object of the wrong kind"));
    }
    Ok(object.body)
}

async fn commit_node<S: Store + Sync>(store: &S, oid: Oid) -> Result<CommitNode> {
    store.commit(oid).await?.ok_or(Error::Missing(oid))
}

/// Follows annotated tags from `oid` to the object they finally name, and returns it with its
/// kind, or `None` if it is missing.
///
/// # Errors
///
/// [`Error::Corrupt`] for a broken tag, or [`Error::TooLarge`] for 16 or more nested tags.
pub async fn peel<S: Store + Sync>(store: &S, oid: Oid) -> Result<Option<(Oid, ObjectKind)>> {
    match peel_all(store, &[oid], MAX_TAGS).await {
        Ok((_, ends)) => Ok(ends.first().copied()),
        Err(Error::Missing(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Follows annotated tags from each of `oids` to the objects they end at, reading each object
/// once however many chains share it. Returns the tags passed and the objects reached, with
/// their kinds. Packs and shallow cuts both peel through it, so they agree on every want.
///
/// # Errors
///
/// [`Error::Missing`] for a missing object on the way, [`Error::TooLarge`] past `max_tags`
/// tags, and [`Error::Corrupt`] for a broken tag.
pub(crate) async fn peel_all<S: Store + Sync>(
    store: &S,
    oids: &[Oid],
    max_tags: usize,
) -> Result<(Vec<Oid>, Vec<(Oid, ObjectKind)>)> {
    let mut seen = HashSet::new();
    let (mut tags, mut ends) = (Vec::new(), Vec::new());
    for start in oids {
        let mut oid = *start;
        while seen.insert(oid) {
            match store.info(oid).await?.map(|info| info.kind) {
                Some(ObjectKind::Tag) => {
                    if tags.len() >= max_tags {
                        return Err(Error::TooLarge("tag chain"));
                    }
                    tags.push(oid);
                    let body = read_kind(store, oid, ObjectKind::Tag).await?;
                    oid = RawTag::parse(&body).ok_or(Error::Corrupt("tag"))?.object;
                }
                Some(kind) => {
                    ends.push((oid, kind));
                    break;
                }
                None => return Err(Error::Missing(oid)),
            }
        }
    }
    Ok((tags, ends))
}

/// What each of `refs` peels to, in order, reading each tag once however many refs share it.
/// A chain too deep to follow, or with a tag past [`MAX_PEELED_TAG`], names nothing: peers can
/// push or send one, and it must not break serving or fetching every other ref.
pub(crate) async fn peel_refs<S: Store + Sync>(
    store: &S,
    refs: &BTreeMap<String, Oid>,
) -> Result<Vec<Option<(Oid, ObjectKind)>>> {
    // What each tag read names.
    let mut named: HashMap<Oid, Oid> = HashMap::new();
    let mut ends = Vec::with_capacity(refs.len());
    for start in refs.values() {
        let mut oid = *start;
        let mut end = None;
        for _ in 0..=MAX_TAGS {
            if let Some(next) = named.get(&oid) {
                oid = *next;
                continue;
            }
            match store.info(oid).await? {
                Some(info) if info.kind != ObjectKind::Tag => end = Some((oid, info.kind)),
                Some(info) if info.size <= MAX_PEELED_TAG => {
                    let body = read_kind(store, oid, ObjectKind::Tag).await?;
                    let next = RawTag::parse(&body).ok_or(Error::Corrupt("tag"))?.object;
                    named.insert(oid, next);
                    oid = next;
                    continue;
                }
                _ => {}
            }
            break;
        }
        ends.push(end);
    }
    Ok(ends)
}

/// The object a revision names: `HEAD`, a full ref name, a branch or tag name, or a full
/// object id, optionally followed by `:path` for the object at `path` in its tree.
///
/// Returns `None` if nothing matches. Short ids are not resolved.
///
/// # Errors
///
/// Backend failures and corrupt objects on the way.
pub async fn resolve<S: Store + Sync>(store: &S, spec: &str) -> Result<Option<Oid>> {
    let (revision, path) = match spec.split_once(':') {
        Some((revision, path)) => (revision, Some(path)),
        None => (spec, None),
    };
    let Some(oid) = resolve_revision(store, revision).await? else {
        return Ok(None);
    };
    let Some(path) = path else {
        return Ok(Some(oid));
    };
    let tree = match peel(store, oid).await? {
        Some((commit, ObjectKind::Commit)) => commit_node(store, commit).await?.tree,
        Some((tree, ObjectKind::Tree)) => tree,
        _ => return Ok(None),
    };
    Ok(tree_path(store, tree, path).await?.map(|(oid, _)| oid))
}

async fn resolve_revision<S: Store + Sync>(store: &S, revision: &str) -> Result<Option<Oid>> {
    if let Some(oid) = Oid::from_hex(revision.as_bytes()) {
        return Ok((oid.format() == store.format()).then_some(oid));
    }
    let refs = store.refs().await?;
    let name = if revision == "HEAD" {
        store.head().await?
    } else {
        Some(revision.to_owned())
    };
    let Some(name) = name else {
        return Ok(None);
    };
    Ok(["", "refs/", "refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|prefix| refs.get(&format!("{prefix}{name}")).copied()))
}

/// The commit a revision names, peeling tags; `None` if it names no commit.
///
/// # Errors
///
/// As [`resolve`].
pub async fn resolve_commit<S: Store + Sync>(store: &S, spec: &str) -> Result<Option<Oid>> {
    let Some(oid) = resolve(store, spec).await? else {
        return Ok(None);
    };
    Ok(match peel(store, oid).await? {
        Some((commit, ObjectKind::Commit)) => Some(commit),
        _ => None,
    })
}

/// The entry at `path` below `tree`, or `None` if there is none. An empty path is the tree.
///
/// # Errors
///
/// Backend failures and corrupt trees.
pub async fn tree_path<S: Store + Sync>(
    store: &S,
    tree: Oid,
    path: &str,
) -> Result<Option<(Oid, TreeMode)>> {
    let mut current = (tree, TreeMode::Tree);
    for component in path.split('/').filter(|component| !component.is_empty()) {
        if current.1 != TreeMode::Tree {
            return Ok(None);
        }
        let body = read_kind(store, current.0, ObjectKind::Tree).await?;
        let found = Entries::new(store.format(), &body)
            .find(|entry| entry.is_none_or(|entry| entry.name == component.as_bytes()));
        let Some(entry) = found else {
            return Ok(None);
        };
        let entry = entry.ok_or(Error::Corrupt("tree"))?;
        current = (entry.oid, entry.mode);
    }
    Ok(Some(current))
}

/// Every file below `tree`, sorted by path. Submodules are left out.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` entries or a GiB of paths, and backend failures and corrupt
/// trees.
pub async fn files<S: Store + Sync>(store: &S, tree: Oid, limit: usize) -> Result<Vec<File>> {
    files_within(store, tree, limit, MAX_PATH_BYTES).await
}

/// [`files`], with at most `path_bytes` of paths.
pub(crate) async fn files_within<S: Store + Sync>(
    store: &S,
    tree: Oid,
    limit: usize,
    path_bytes: usize,
) -> Result<Vec<File>> {
    let mut files = Vec::new();
    let mut stack = vec![(Vec::new(), tree)];
    let mut visited = 0usize;
    let mut budget = path_bytes;
    while let Some((prefix, oid)) = stack.pop() {
        let body = read_kind(store, oid, ObjectKind::Tree).await?;
        let entries = parse_tree(store.format(), &body).ok_or(Error::Corrupt("tree"))?;
        visited = visited.saturating_add(entries.len());
        if visited > limit {
            return Err(Error::TooLarge("tree"));
        }
        for entry in entries {
            match entry.mode {
                TreeMode::Tree => stack.push((
                    join_path(&[&prefix, entry.name, b"/"], &mut budget)?,
                    entry.oid,
                )),
                TreeMode::Gitlink => {}
                TreeMode::Regular | TreeMode::Executable | TreeMode::Symlink => {
                    let info = store
                        .info(entry.oid)
                        .await?
                        .ok_or(Error::Missing(entry.oid))?;
                    files.push(File {
                        path: join_path(&[&prefix, entry.name], &mut budget)?,
                        oid: entry.oid,
                        mode: entry.mode,
                        size: info.size,
                    });
                }
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Every commit reachable from `roots`, breadth first, roots first. Missing commits are
/// skipped, as shallow and partial repositories have them.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` commits.
pub async fn reachable<S: Store + Sync>(
    store: &S,
    roots: &[Oid],
    limit: usize,
) -> Result<Vec<Oid>> {
    let mut seen = HashSet::new();
    let mut commits = Vec::new();
    let mut queue = roots.iter().copied().collect::<VecDeque<_>>();
    while let Some(oid) = queue.pop_front() {
        if !seen.insert(oid) {
            continue;
        }
        let Some(node) = store.commit(oid).await? else {
            continue;
        };
        if commits.len() >= limit {
            return Err(Error::TooLarge("history"));
        }
        commits.push(oid);
        queue.extend(node.parents);
    }
    Ok(commits)
}

/// Whether `ancestor` is `tip` or in its history.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` commits.
pub async fn is_ancestor<S: Store + Sync>(
    store: &S,
    ancestor: Oid,
    tip: Oid,
    limit: usize,
) -> Result<bool> {
    let floor = store
        .commit(ancestor)
        .await?
        .and_then(|node| node.generation);
    let mut seen = HashSet::new();
    let mut stack = vec![tip];
    while let Some(oid) = stack.pop() {
        if oid == ancestor {
            return Ok(true);
        }
        if !seen.insert(oid) {
            continue;
        }
        if seen.len() > limit {
            return Err(Error::TooLarge("history"));
        }
        let Some(node) = store.commit(oid).await? else {
            continue;
        };
        // Nothing at or below the ancestor's generation can lead to it.
        if floor
            .zip(node.generation)
            .is_some_and(|(floor, generation)| generation <= floor)
        {
            continue;
        }
        stack.extend(node.parents);
    }
    Ok(false)
}

/// How two commits relate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Compare {
    /// The commits `head` has that `base` lacks, parents before children.
    pub ahead: Vec<Oid>,
    /// The newest commit both have.
    pub merge_base: Option<Oid>,
}

impl Compare {
    /// Whether `base` is an ancestor of `head`, so moving `base` to `head` is a fast-forward.
    #[must_use]
    pub fn is_fast_forward(&self, base: Oid) -> bool {
        self.merge_base == Some(base)
    }
}

/// The commits `head` has that `base` lacks, and their merge base.
///
/// Stores that index generation numbers stop the walk where the two histories meet; others
/// walk all of both.
///
/// # Errors
///
/// [`Error::Missing`] for a missing `head` or a hole in history below it, and
/// [`Error::TooLarge`] past `limit` commits.
pub async fn compare<S: Store + Sync>(
    store: &S,
    base: Oid,
    head: Oid,
    limit: usize,
) -> Result<Compare> {
    let history = History::walk(store, &[head], &[base], &Shallow::default(), limit, true).await?;
    let merge_base = if history.marks.get(&head).is_some_and(|mark| mark.has) {
        Some(head)
    } else {
        history
            .boundary()
            .max_by_key(|(oid, node)| order(node, *oid))
            .map(|(oid, _)| oid)
    };
    let mut ahead: HashMap<Oid, Vec<Oid>> = history
        .marks
        .into_iter()
        .filter(|(_, mark)| !mark.has)
        .map(|(oid, mark)| (oid, mark.node.parents))
        .collect();
    // Marks keep no order; a post-order puts parents before children.
    let mut order = Vec::with_capacity(ahead.len());
    let mut stack = vec![(head, false)];
    while let Some((oid, parents_done)) = stack.pop() {
        if parents_done {
            order.push(oid);
        } else if let Some(parents) = ahead.remove(&oid) {
            stack.push((oid, true));
            stack.extend(parents.into_iter().rev().map(|parent| (parent, false)));
        }
    }
    Ok(Compare {
        ahead: order,
        merge_base,
    })
}

/// History newest first, as `git log` shows it: the newest commit on the walk's frontier comes
/// next, so a page of history costs about the commits it shows.
///
/// ```
/// # use rust_git::store::{MemoryStore, block_on};
/// # use rust_git::walk::Log;
/// # let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
/// # let tip = Vec::new();
/// block_on(async {
///     let mut log = Log::new(&store, &tip).await?;
///     while let Some((oid, commit)) = log.next(&store).await? {
///         println!("{oid} {}", commit.time);
///     }
///     Ok::<_, rust_git::Error>(())
/// })?;
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Debug)]
pub struct Log {
    frontier: BinaryHeap<(i64, u64, Oid)>,
    nodes: HashMap<Oid, CommitNode>,
    seen: HashSet<Oid>,
    limit: usize,
    path: Option<PathFilter>,
}

#[derive(Debug)]
struct PathFilter {
    path: String,
    /// What the path held in the parents of commits walked, until the walk reaches them too, so
    /// each commit is looked up once.
    held: HashMap<Oid, Option<(Oid, TreeMode)>>,
}

impl Log {
    /// Starts a walk at `roots`; missing roots are skipped.
    ///
    /// # Errors
    ///
    /// Backend failures.
    pub async fn new<S: Store + Sync>(store: &S, roots: &[Oid]) -> Result<Self> {
        let mut log = Self {
            frontier: BinaryHeap::new(),
            nodes: HashMap::new(),
            seen: HashSet::new(),
            limit: usize::MAX,
            path: None,
        };
        for root in roots {
            log.push(store, *root).await?;
        }
        Ok(log)
    }

    /// Keeps only commits that change what `path` holds, against any parent.
    #[must_use]
    pub fn path(mut self, path: &str) -> Self {
        self.path = Some(PathFilter {
            path: path.trim_matches('/').to_owned(),
            held: HashMap::new(),
        });
        self
    }

    /// Lets the walk read at most `commits` commits, shown or not; past that,
    /// [`next`](Self::next) fails with [`Error::TooLarge`]. Without it, one call can walk all
    /// of history to find a commit that changes [`path`](Self::path).
    #[must_use]
    pub const fn limit(mut self, commits: usize) -> Self {
        self.limit = commits;
        self
    }

    async fn push<S: Store + Sync>(&mut self, store: &S, oid: Oid) -> Result<()> {
        if !self.seen.insert(oid) {
            return Ok(());
        }
        if self.seen.len() > self.limit {
            return Err(Error::TooLarge("history"));
        }
        if let Some(node) = store.commit(oid).await? {
            self.frontier
                .push((node.time, node.generation.unwrap_or_default(), oid));
            self.nodes.insert(oid, node);
        }
        Ok(())
    }

    /// The next commit, or `None` when history runs out.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] past [`limit`](Self::limit), backend failures and corrupt objects.
    pub async fn next<S: Store + Sync>(&mut self, store: &S) -> Result<Option<(Oid, CommitNode)>> {
        while let Some((_, _, oid)) = self.frontier.pop() {
            let node = self.nodes.remove(&oid).ok_or(Error::Missing(oid))?;
            for parent in &node.parents {
                self.push(store, *parent).await?;
            }
            if self.touches(store, oid, &node).await? {
                return Ok(Some((oid, node)));
            }
        }
        Ok(None)
    }

    async fn touches<S: Store + Sync>(
        &mut self,
        store: &S,
        oid: Oid,
        node: &CommitNode,
    ) -> Result<bool> {
        let Some(filter) = &mut self.path else {
            return Ok(true);
        };
        let current = filter.held(store, oid, node.tree).await?;
        filter.held.remove(&oid);
        if node.parents.is_empty() {
            return Ok(current.is_some());
        }
        for parent in &node.parents {
            let tree = match self.nodes.get(parent) {
                Some(parent) => Some(parent.tree),
                None => store.commit(*parent).await?.map(|parent| parent.tree),
            };
            let held = match tree {
                Some(tree) => filter.held(store, *parent, tree).await?,
                None => None,
            };
            if held != current {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl PathFilter {
    async fn held<S: Store + Sync>(
        &mut self,
        store: &S,
        commit: Oid,
        tree: Oid,
    ) -> Result<Option<(Oid, TreeMode)>> {
        if let Some(held) = self.held.get(&commit) {
            return Ok(*held);
        }
        let held = tree_path(store, tree, &self.path).await?;
        self.held.insert(commit, held);
        Ok(held)
    }
}

/// A commit [`History`] reached, and whether the haves reach it.
#[derive(Debug)]
pub(crate) struct Mark {
    pub(crate) node: CommitNode,
    pub(crate) has: bool,
    queued: bool,
}

/// The commits between some wants and haves, walked newest first until what the haves reach is
/// told apart from what they don't. With generation numbers the split is exact; by commit time
/// alone, clock skew can mark as lacking a commit the haves reach.
#[derive(Debug, Default)]
pub(crate) struct History {
    pub(crate) marks: HashMap<Oid, Mark>,
    queue: BinaryHeap<(u64, i64, Oid)>,
    /// Queued commits not known to be had; the walk ends when none are left.
    lacking: usize,
}

impl History {
    /// `exact` walks on past unindexed commits, as only a full walk tells their history apart.
    /// The parents of `shallow.receiver` commits aren't had, and those of `shallow.boundary`
    /// commits aren't wanted.
    pub(crate) async fn walk<S: Store + Sync>(
        store: &S,
        wants: &[Oid],
        haves: &[Oid],
        shallow: &Shallow,
        limit: usize,
        exact: bool,
    ) -> Result<Self> {
        let receiver: HashSet<Oid> = shallow.receiver.iter().copied().collect();
        let boundary: HashSet<Oid> = shallow.boundary.iter().copied().collect();
        let mut history = Self::default();
        for (oids, has) in [(haves, true), (wants, false)] {
            for oid in oids {
                history.push(store, *oid, has, limit).await?;
            }
        }
        while (history.lacking > 0 || (exact && history.unindexed_queued()))
            && let Some((_, _, oid)) = history.queue.pop()
        {
            let mark = history.marks.get_mut(&oid).ok_or(Error::Missing(oid))?;
            mark.queued = false;
            let has = mark.has;
            if !has {
                history.lacking = history.lacking.saturating_sub(1);
            }
            if (if has { &receiver } else { &boundary }).contains(&oid) {
                continue;
            }
            for parent in mark.node.parents.clone() {
                history.push(store, parent, has, limit).await?;
            }
        }
        Ok(history)
    }

    /// Queues `oid` unless it was seen; a commit found to be had once walked as lacking is
    /// queued again so its history learns that too. Each commit is queued at most twice, so
    /// bounding those read bounds the queue too.
    async fn push<S: Store + Sync>(
        &mut self,
        store: &S,
        oid: Oid,
        has: bool,
        limit: usize,
    ) -> Result<()> {
        if let Some(mark) = self.marks.get_mut(&oid) {
            if has && !mark.has {
                mark.has = true;
                if mark.queued {
                    self.lacking = self.lacking.saturating_sub(1);
                } else {
                    mark.queued = true;
                    self.queue.push(order(&mark.node, oid));
                }
            }
            return Ok(());
        }
        // The receiver may lack history below what it has, as shallow clones do.
        let Some(node) = store.commit(oid).await? else {
            return if has {
                Ok(())
            } else {
                Err(Error::Missing(oid))
            };
        };
        if self.marks.len() >= limit {
            return Err(Error::TooLarge("history"));
        }
        if !has {
            self.lacking = self.lacking.saturating_add(1);
        }
        self.queue.push(order(&node, oid));
        self.marks.insert(
            oid,
            Mark {
                node,
                has,
                queued: true,
            },
        );
        Ok(())
    }

    /// Unindexed commits sort first, and only their descendants lack an index too.
    fn unindexed_queued(&self) -> bool {
        self.queue
            .peek()
            .is_some_and(|(generation, _, _)| *generation == u64::MAX)
    }

    /// Had commits that are parents of lacking ones, possibly repeated.
    pub(crate) fn boundary(&self) -> impl Iterator<Item = (Oid, &CommitNode)> {
        self.marks
            .values()
            .filter(|mark| !mark.has)
            .flat_map(|mark| &mark.node.parents)
            .filter_map(|parent| Some((*parent, self.marks.get(parent)?)))
            .filter(|(_, mark)| mark.has)
            .map(|(oid, mark)| (oid, &mark.node))
    }
}

/// Newest first: by generation where known, else ahead of every indexed commit, as only
/// descendants of unindexed commits lack one; then by commit time.
fn order(node: &CommitNode, oid: Oid) -> (u64, i64, Oid) {
    (node.generation.unwrap_or(u64::MAX), node.time, oid)
}
