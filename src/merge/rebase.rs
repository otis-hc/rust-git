use super::{Labels, Merge, tree_of, trees_within};
use crate::object::{self, Commit, Identity, ObjectKind};
use crate::store::{Transaction, write_object};
use crate::{Error, Oid, Result, diff, walk};

/// Most characters of a subject in conflict markers, as every conflict repeats them.
const MAX_LABEL_SUBJECT: usize = 100;

/// What picking one commit made.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Picked {
    /// The new commit.
    Commit(Oid),
    /// Nothing: what it changes is there already, so it was dropped.
    Empty,
    /// Its changes conflict; this is the merge, for a person to finish.
    Conflict(Merge),
}

/// A rebase, done or stopped at a conflict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rebase {
    /// The last commit made, or `onto` if none was.
    pub tip: Oid,
    /// Each commit picked, oldest first, with what it became; `None` if dropped as empty.
    pub picked: Vec<(Oid, Option<Oid>)>,
    /// The commit that conflicted and its merge onto `tip`, where the rebase stopped.
    pub conflict: Option<(Oid, Merge)>,
}

/// Applies what `commit` changes to `onto` and commits that on `onto`, as `git cherry-pick`
/// does.
///
/// The new commit keeps the author, message and other headers byte for byte, encoding
/// included; `committer` replaces the committer, and signatures are dropped. A commit that
/// was empty already is kept.
///
/// # Errors
///
/// [`Error::Invalid`] for a merge commit, [`Error::Missing`] for missing commits, and
/// [`trees`](super::trees)' errors.
pub async fn cherry_pick<T: Transaction + Send + Sync>(
    txn: &mut T,
    commit: Oid,
    onto: Oid,
    committer: &Identity,
    limit: usize,
) -> Result<Picked> {
    let mut budget = diff::MIN_COST;
    pick(txn, commit, onto, committer, limit, &mut budget).await
}

async fn pick<T: Transaction + Send + Sync>(
    txn: &mut T,
    commit: Oid,
    onto: Oid,
    committer: &Identity,
    limit: usize,
    budget: &mut usize,
) -> Result<Picked> {
    let body = walk::read_kind(&*txn, commit, ObjectKind::Commit).await?;
    let parsed = Commit::parse(&body).ok_or(Error::Corrupt("commit"))?;
    let base = match parsed.parents.as_slice() {
        [] => None,
        [parent] => Some(tree_of(&*txn, *parent).await?),
        _ => return Err(Error::Invalid("picking a merge commit")),
    };
    let ours = tree_of(&*txn, onto).await?;
    let subject: String = parsed.subject().chars().take(MAX_LABEL_SUBJECT).collect();
    let theirs_label = format!("{commit} ({subject})");
    let labels = Labels {
        ours: &onto.to_hex(),
        theirs: &theirs_label,
    };
    let merge = trees_within(txn, base, ours, parsed.tree, labels, limit, budget).await?;
    if !merge.conflicts.is_empty() {
        return Ok(Picked::Conflict(merge));
    }
    if merge.tree == ours && base != Some(parsed.tree) {
        return Ok(Picked::Empty);
    }
    let body = object::rewrite_commit(&body, merge.tree, &[onto], committer)
        .ok_or(Error::Corrupt("commit"))?;
    Ok(Picked::Commit(
        write_object(txn, ObjectKind::Commit, &body).await?,
    ))
}

/// Picks the commits `head` has that `upstream` lacks onto `onto`, oldest first, as
/// `git rebase --onto` does.
///
/// Merge commits are left out, flattening the history, and so are commits whose changes
/// `onto` has already. Stops at the first conflict. Refs are left alone: point the branch at
/// [`Rebase::tip`].
///
/// # Errors
///
/// [`cherry_pick`]'s errors, and [`Error::TooLarge`] past `limit` commits.
pub async fn rebase<T: Transaction + Send + Sync>(
    txn: &mut T,
    upstream: Oid,
    head: Oid,
    onto: Oid,
    committer: &Identity,
    limit: usize,
) -> Result<Rebase> {
    let ahead = walk::compare(&*txn, upstream, head, limit).await?.ahead;
    let mut rebase = Rebase {
        tip: onto,
        picked: Vec::new(),
        conflict: None,
    };
    let mut budget = diff::MIN_COST;
    for commit in ahead {
        let node = txn.commit(commit).await?.ok_or(Error::Missing(commit))?;
        if node.parents.len() > 1 {
            continue;
        }
        match pick(txn, commit, rebase.tip, committer, limit, &mut budget).await? {
            Picked::Commit(new) => {
                rebase.tip = new;
                rebase.picked.push((commit, Some(new)));
            }
            Picked::Empty => rebase.picked.push((commit, None)),
            Picked::Conflict(merge) => {
                rebase.conflict = Some((commit, merge));
                break;
            }
        }
    }
    Ok(rebase)
}
