use std::collections::{BTreeMap, HashSet, VecDeque};

use crate::object::ObjectKind;
use crate::store::Store;
use crate::walk::{self, History};
use crate::{Error, Oid, Result};

/// The depth `git fetch --unshallow` asks for.
const INFINITE_DEPTH: u32 = 0x7fff_ffff;

/// Where history is cut short around a pack, for shallow clones.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Shallow {
    /// Commits the receiver has without their parents.
    pub receiver: Vec<Oid>,
    /// Commits the pack sends without their parents.
    pub boundary: Vec<Oid>,
}

/// How far down history a shallow fetch reaches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Deepen {
    /// This many commits down from each want, counting the want; `0x7fff_ffff` fetches all
    /// history, as `git fetch --unshallow` does.
    Depth(u32),
    /// This many commits more below the receiver's shallow commits.
    Relative(u32),
    /// The commits made at `since` or later, in Unix seconds, that the refs `not` don't reach.
    Exclude {
        /// The oldest commit time to fetch.
        since: Option<i64>,
        /// Ref names whose history to leave out.
        not: Vec<String>,
    },
}

/// What a shallow request changes, as the server answers it.
#[derive(Debug, Default)]
pub(crate) struct ShallowUpdate {
    /// Commits to announce as shallow.
    pub(crate) shallow: Vec<Oid>,
    /// The receiver's shallow commits whose parents are sent.
    pub(crate) unshallow: Vec<Oid>,
    /// Where the pack's history stops.
    pub(crate) cut: Shallow,
    /// The parents of `unshallow`, to send along with the wants.
    pub(crate) wants: Vec<Oid>,
}

impl ShallowUpdate {
    /// Works out the cut for a pack of `wants` to a receiver whose shallow commits are
    /// `receiver`, deepened by `deepen` if given. Shallow commits the store lacks are dropped,
    /// as git does; `deepen-not` names resolve against `refs`.
    pub(crate) async fn new<S: Store + Sync>(
        store: &S,
        wants: &[Oid],
        receiver: &[Oid],
        deepen: Option<&Deepen>,
        refs: &BTreeMap<String, Oid>,
        limit: usize,
    ) -> Result<Self> {
        let mut known = Vec::new();
        for oid in receiver {
            if store
                .info(*oid)
                .await?
                .is_some_and(|info| info.kind == ObjectKind::Commit)
            {
                known.push(*oid);
            }
        }
        let mut update = Self::default();
        let Some(deepen) = deepen else {
            update.cut.receiver = known;
            return Ok(update);
        };
        let tips = commits(store, wants).await?;
        let (reached, boundary) = match deepen {
            Deepen::Depth(0) | Deepen::Relative(0) => return Err(Error::Invalid("deepen 0")),
            // Only shallow commits the wants reach are deepened, or a client could name any
            // commit, such as one no ref reaches any more, and be sent its history.
            Deepen::Depth(INFINITE_DEPTH..) => {
                let reached = reached_among(store, &tips, &known, limit).await?;
                (reached.into_iter().collect(), Vec::new())
            }
            Deepen::Depth(depth) => by_depth(store, &tips, *depth, limit).await?,
            Deepen::Relative(depth) => {
                let starts = reached_among(store, &tips, &known, limit).await?;
                by_depth(store, &starts, depth.saturating_add(1), limit).await?
            }
            Deepen::Exclude { since, not } => {
                let mut excluded = Vec::new();
                for name in not {
                    let oid = resolve_ref(refs, name).ok_or(Error::Invalid("deepen-not ref"))?;
                    excluded.extend(commits(store, &[oid]).await?);
                }
                by_exclusion(store, &tips, *since, &excluded, limit).await?
            }
        };
        let cut: HashSet<Oid> = boundary.iter().copied().collect();
        for oid in &known {
            if reached.contains(oid) && !cut.contains(oid) {
                update.unshallow.push(*oid);
                let node = store.commit(*oid).await?.ok_or(Error::Missing(*oid))?;
                update.wants.extend(node.parents);
            }
        }
        let known_set: HashSet<Oid> = known.iter().copied().collect();
        update.shallow = boundary
            .iter()
            .copied()
            .filter(|oid| !known_set.contains(oid))
            .collect();
        update.cut = Shallow {
            receiver: known,
            boundary,
        };
        Ok(update)
    }
}

/// The commits `oids` peel to.
async fn commits<S: Store + Sync>(store: &S, oids: &[Oid]) -> Result<Vec<Oid>> {
    let mut found = Vec::new();
    for oid in oids {
        if let Some((peeled, ObjectKind::Commit)) = walk::peel(store, *oid).await? {
            found.push(peeled);
        }
    }
    Ok(found)
}

/// A ref by its full name or as `git` abbreviates one.
fn resolve_ref(refs: &BTreeMap<String, Oid>, name: &str) -> Option<Oid> {
    ["", "refs/", "refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|prefix| refs.get(&format!("{prefix}{name}")).copied())
}

/// Those of `targets` that `tips` reach, walking no further than them or past `limit` commits.
async fn reached_among<S: Store + Sync>(
    store: &S,
    tips: &[Oid],
    targets: &[Oid],
    limit: usize,
) -> Result<Vec<Oid>> {
    let targets: HashSet<Oid> = targets.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut stack = tips.to_vec();
    while let Some(oid) = stack.pop() {
        if seen.len() >= limit || found.len() == targets.len() {
            break;
        }
        if !seen.insert(oid) {
            continue;
        }
        if targets.contains(&oid) {
            found.push(oid);
        } else if let Some(node) = store.commit(oid).await? {
            stack.extend(node.parents);
        }
    }
    Ok(found)
}

/// The commits within `depth` of `starts`, and those exactly at it, as `git` cuts by depth.
async fn by_depth<S: Store + Sync>(
    store: &S,
    starts: &[Oid],
    depth: u32,
    limit: usize,
) -> Result<(HashSet<Oid>, Vec<Oid>)> {
    let mut reached = HashSet::new();
    let mut boundary = Vec::new();
    let mut queue: VecDeque<(Oid, u32)> = starts.iter().map(|oid| (*oid, 1)).collect();
    // Breadth first, so each commit is first reached at its least depth.
    while let Some((oid, at)) = queue.pop_front() {
        if !reached.insert(oid) {
            continue;
        }
        if reached.len() > limit {
            return Err(Error::TooLarge("history"));
        }
        if at >= depth {
            boundary.push(oid);
            continue;
        }
        let node = store.commit(oid).await?.ok_or(Error::Missing(oid))?;
        let next = at.saturating_add(1);
        queue.extend(node.parents.into_iter().map(|parent| (parent, next)));
    }
    Ok((reached, boundary))
}

/// The commits `tips` reach without passing one older than `since` or one `excluded` reach,
/// and those of them with a parent left out.
async fn by_exclusion<S: Store + Sync>(
    store: &S,
    tips: &[Oid],
    since: Option<i64>,
    excluded: &[Oid],
    limit: usize,
) -> Result<(HashSet<Oid>, Vec<Oid>)> {
    let lacking: Option<HashSet<Oid>> = if excluded.is_empty() {
        None
    } else {
        let history =
            History::walk(store, tips, excluded, &Shallow::default(), limit, true).await?;
        Some(
            history
                .marks
                .into_iter()
                .filter(|(_, mark)| !mark.has)
                .map(|(oid, _)| oid)
                .collect(),
        )
    };
    let mut seen = HashSet::new();
    let mut included = HashSet::new();
    let mut parents = Vec::new();
    let mut stack = tips.to_vec();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) || lacking.as_ref().is_some_and(|set| !set.contains(&oid)) {
            continue;
        }
        let node = store.commit(oid).await?.ok_or(Error::Missing(oid))?;
        if since.is_some_and(|since| node.time < since) {
            continue;
        }
        included.insert(oid);
        if included.len() > limit {
            return Err(Error::TooLarge("history"));
        }
        stack.extend(node.parents.iter().copied());
        parents.push((oid, node.parents));
    }
    if included.is_empty() {
        return Err(Error::Invalid("no commits selected for the shallow fetch"));
    }
    let boundary = parents
        .into_iter()
        .filter(|(_, parents)| parents.iter().any(|parent| !included.contains(parent)))
        .map(|(oid, _)| oid)
        .collect();
    Ok((included, boundary))
}
