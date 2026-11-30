//! Three-way merges of commits, trees and files, cherry-picks and rebases.
//!
//! Each writes the objects it makes to a transaction and leaves refs alone, so the caller
//! decides what a result is committed as and which ref moves to it.
//!
//! Renames are found only when a file moves unchanged, as in [`diff`]; a file
//! moved and changed on one side and changed on the other conflicts as a deletion.
//!
//! ```
//! use rust_git::merge::{self, Labels};
//! # use rust_git::store::{MemoryStore, Transaction, block_on};
//! # let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
//! # let mut txn = store.begin();
//! # let (ours, theirs) = (store_commit(&mut txn)?, store_commit(&mut txn)?);
//! # fn store_commit<T: Transaction + Send>(txn: &mut T) -> rust_git::Result<rust_git::Oid> {
//! #     use rust_git::object::{Commit, Identity, ObjectKind};
//! #     use rust_git::store::write_object;
//! #     let tree = block_on(write_object(txn, ObjectKind::Tree, b""))?;
//! #     let who = Identity { name: "A".into(), email: "a@example.com".into(), time: 0, offset: 0 };
//! #     let commit = Commit { tree, parents: vec![], author: who.clone(), committer: who, message: String::new() };
//! #     block_on(write_object(txn, ObjectKind::Commit, &commit.to_bytes()))
//! # }
//! let labels = Labels { ours: "main", theirs: "topic" };
//! let merged = block_on(merge::commits(&mut txn, ours, theirs, labels, 100_000))?;
//! if merged.conflicts.is_empty() {
//!     // Commit `merged.tree` with parents `ours` and `theirs`.
//! }
//! # Ok::<_, rust_git::Error>(())
//! ```

mod rebase;
mod text;
mod tree;

use std::cmp::Reverse;
use std::collections::HashSet;

pub use rebase::{Picked, Rebase, cherry_pick, rebase};
pub use text::{Labels, TextMerge, text};
pub use tree::trees;
use tree::trees_within;

use crate::object::TreeMode;
use crate::store::{Store, Transaction};
use crate::{Error, Oid, Result, diff, walk};

/// Most merges of merge bases one merge makes. Each walks history whole, and a ladder of
/// criss-cross merges nests them as deep as it is long.
const MAX_VIRTUAL_MERGES: usize = 256;

/// A merged tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Merge {
    /// The result; conflicted files hold ours, or the merged lines with conflict markers.
    pub tree: Oid,
    /// The paths that need a person, sorted.
    pub conflicts: Vec<Conflict>,
}

/// A path the merge couldn't settle, with what each side held there, like the stages of a
/// conflicted index entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Conflict {
    /// Its path in the merged tree.
    pub path: Vec<u8>,
    /// The merge base's version.
    pub base: Option<(Oid, TreeMode)>,
    /// Our version.
    pub ours: Option<(Oid, TreeMode)>,
    /// Their version.
    pub theirs: Option<(Oid, TreeMode)>,
}

/// The best common ancestors of `ours` and `theirs`, newest first, as `git merge-base --all`
/// finds them: no other common ancestor descends from one. Usually there is one; none for
/// unrelated histories.
///
/// Walks both histories whole; missing commits, as in shallow repositories, are skipped.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` commits on either side, and backend failures.
pub async fn bases<S: Store + Sync>(
    store: &S,
    ours: Oid,
    theirs: Oid,
    limit: usize,
) -> Result<Vec<Oid>> {
    best_common(store, &[ours], &[theirs], limit).await
}

async fn best_common<S: Store + Sync>(
    store: &S,
    ours: &[Oid],
    theirs: &[Oid],
    limit: usize,
) -> Result<Vec<Oid>> {
    let ours: HashSet<Oid> = walk::reachable(store, ours, limit)
        .await?
        .into_iter()
        .collect();
    let mut common = Vec::new();
    let mut below = HashSet::new();
    for oid in walk::reachable(store, theirs, limit).await? {
        if !ours.contains(&oid) {
            continue;
        }
        let node = store.commit(oid).await?.ok_or(Error::Missing(oid))?;
        below.extend(node.parents.iter().copied());
        common.push((oid, node));
    }
    // Common ancestors are closed under parents, so a parent of one is never the best.
    common.retain(|(oid, _)| !below.contains(oid));
    common.sort_by_key(|(oid, node)| Reverse((node.generation, node.time, *oid)));
    Ok(common.into_iter().map(|(oid, _)| oid).collect())
}

/// Merges commit `theirs` into `ours`. Several merge bases are merged first into a virtual
/// one, as git's `ort` strategy does; conflicts there stay in it as markers.
///
/// # Errors
///
/// [`Error::TooLarge`] past 256 merges of merge bases, and [`bases`]' and [`trees`]' errors.
pub async fn commits<T: Transaction + Send + Sync>(
    txn: &mut T,
    ours: Oid,
    theirs: Oid,
    labels: Labels<'_>,
    limit: usize,
) -> Result<Merge> {
    let found = bases(&*txn, ours, theirs, limit).await?;
    let mut budget = Budget {
        merges: MAX_VIRTUAL_MERGES,
        diff: diff::MIN_COST,
    };
    let base = virtual_base(txn, found, limit, &mut budget).await?;
    let (ours, theirs) = (tree_of(&*txn, ours).await?, tree_of(&*txn, theirs).await?);
    trees_within(txn, base, ours, theirs, labels, limit, &mut budget.diff).await
}

/// What is left for one merge of commits to spend.
struct Budget {
    merges: usize,
    diff: usize,
}

async fn virtual_base<T: Transaction + Send + Sync>(
    txn: &mut T,
    mut bases: Vec<Oid>,
    limit: usize,
    budget: &mut Budget,
) -> Result<Option<Oid>> {
    // Oldest first, as git merges them.
    bases.reverse();
    let Some((first, rest)) = bases.split_first() else {
        return Ok(None);
    };
    let mut tree = tree_of(&*txn, *first).await?;
    let mut merged = vec![*first];
    for next in rest {
        budget.merges = budget
            .merges
            .checked_sub(1)
            .ok_or(Error::TooLarge("merge bases"))?;
        let inner = best_common(&*txn, &merged, &[*next], limit).await?;
        let inner = Box::pin(virtual_base(txn, inner, limit, budget)).await?;
        let next_tree = tree_of(&*txn, *next).await?;
        let labels = Labels {
            ours: "Temporary merge branch 1",
            theirs: "Temporary merge branch 2",
        };
        tree = trees_within(txn, inner, tree, next_tree, labels, limit, &mut budget.diff)
            .await?
            .tree;
        merged.push(*next);
    }
    Ok(Some(tree))
}

async fn tree_of<S: Store + Sync>(store: &S, commit: Oid) -> Result<Oid> {
    Ok(store
        .commit(commit)
        .await?
        .ok_or(Error::Missing(commit))?
        .tree)
}
