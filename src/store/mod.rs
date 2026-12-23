//! Storage: the traits a repository implements, and ready implementations.
//!
//! [`Store`] reads a repository and [`Transaction`] changes one. Both are async so a backend
//! can sit on a network database; a synchronous backend implements [`BlockingStore`] and
//! [`BlockingTransaction`] instead and gets the async traits for free, with futures that are
//! ready at once. Every operation in this crate is generic over [`Store`], and [`block_on`]
//! runs any of them from synchronous code.

mod block_on;
mod memory;
#[cfg(feature = "tachyon-db")]
mod tachyon;

use std::collections::BTreeMap;
use std::future::{self, Future};

pub use block_on::block_on;
pub use memory::{MemoryStore, MemoryTransaction};
#[cfg(feature = "tachyon-db")]
#[cfg_attr(docsrs, doc(cfg(feature = "tachyon-db")))]
pub use tachyon::{TachyonSnapshot, TachyonStore, TachyonTransaction};

use crate::object::{Commit, Object, ObjectKind, RawCommit};
use crate::pack::Entry;
use crate::refs::RefUpdate;
use crate::{Error, ObjectFormat, Oid, Result};

/// An object's kind and size, without its body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Info {
    /// Its kind.
    pub kind: ObjectKind,
    /// Its body's length in bytes.
    pub size: u64,
}

/// An object as a backend keeps it, so packs can send it without recompressing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stored {
    /// The object's kind.
    pub kind: ObjectKind,
    /// The object `data` is a delta against, or `None` when it holds the whole body.
    pub base: Option<Oid>,
    /// The inflated length of `data`.
    pub len: usize,
    /// One zlib stream.
    pub data: Vec<u8>,
}

/// What history walks need of a commit. A backend may index these to skip parsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitNode {
    /// The root tree.
    pub tree: Oid,
    /// The parents, first parent first.
    pub parents: Vec<Oid>,
    /// The committer's time.
    pub time: i64,
    /// One more than the highest parent's, starting at 1, when the backend indexes it. Walks
    /// use it to stop early.
    pub generation: Option<u64>,
}

impl CommitNode {
    /// The node of a parsed commit, without a generation.
    #[must_use]
    pub fn of(commit: &Commit) -> Self {
        Self {
            tree: commit.tree,
            parents: commit.parents.clone(),
            time: commit.committer.time,
            generation: None,
        }
    }

    /// The node of the commit `body` holds, if it is one.
    pub(crate) fn parse(body: &[u8]) -> Option<Self> {
        let commit = RawCommit::parse(body)?;
        Some(Self {
            tree: commit.tree,
            parents: commit.parents,
            time: commit.committer.time,
            generation: None,
        })
    }
}

/// Read access to a repository.
///
/// Implementations return verified objects: a body must hash to the id it was asked for.
/// Backend failures go in [`Error::Store`].
pub trait Store {
    /// The repository's object format.
    fn format(&self) -> ObjectFormat;

    /// The ref `HEAD` points at, such as `refs/heads/main`, which need not exist yet.
    fn head(&self) -> impl Future<Output = Result<Option<String>>> + Send;

    /// Every ref, by full name.
    fn refs(&self) -> impl Future<Output = Result<BTreeMap<String, Oid>>> + Send;

    /// An object's kind and size, or `None` if it is missing.
    fn info(&self, oid: Oid) -> impl Future<Output = Result<Option<Info>>> + Send;

    /// A whole object, or `None` if it is missing.
    fn read(&self, oid: Oid) -> impl Future<Output = Result<Option<Object>>> + Send;

    /// The object as stored, for backends that keep packed data. Packs copy it as it is, so
    /// check it first, such as against a checksum kept with it. Defaults to `None`, which makes
    /// packs compress the body from [`read`](Self::read).
    fn stored(&self, oid: Oid) -> impl Future<Output = Result<Option<Stored>>> + Send {
        let _ = oid;
        future::ready(Ok(None))
    }

    /// A commit's [`CommitNode`]. Defaults to parsing [`read`](Self::read).
    fn commit(&self, oid: Oid) -> impl Future<Output = Result<Option<CommitNode>>> + Send {
        let read = self.read(oid);
        async move { read.await?.map(|object| commit_node(&object)).transpose() }
    }

    /// The trees and blobs below commit `oid`'s tree that its first parent's tree lacks at the
    /// same path, when the backend indexes them, so packs skip walking that tree. Defaults to
    /// `None`.
    ///
    /// The list must hold only objects below the commit's tree, and every one of those that
    /// the first parent's tree lacks; repeats and objects the parent has too are allowed.
    fn introduced(&self, oid: Oid) -> impl Future<Output = Result<Option<Vec<Oid>>>> + Send {
        let _ = oid;
        future::ready(Ok(None))
    }

    /// Every object's id, for [`gc::collect`](crate::gc::collect). Defaults to an
    /// [`Error::Store`] for backends that can't list them.
    fn objects(&self) -> impl Future<Output = Result<Vec<Oid>>> + Send {
        future::ready(Err(unsupported()))
    }
}

/// A change to a repository, which reads its own writes.
///
/// Dropping it without [`finish`](Self::finish) must leave the repository unchanged.
///
/// Every object a repository holds must have the objects it links to, as git requires of
/// a repository, but for the parents of shallow commits: pushes take any object they find as
/// complete. [`pack::ingest`](crate::pack::ingest) and [`gc::collect`](crate::gc::collect)
/// keep it so.
pub trait Transaction: Store {
    /// Adds an object from a pack. Adding one that exists already is not an error.
    fn insert(&mut self, entry: &Entry<'_>) -> impl Future<Output = Result<()>> + Send;

    /// Applies every update, or none if any ref doesn't hold its update's `old` value.
    /// Returns whether they were applied.
    ///
    /// Backends must refuse with [`Error::Invalid`] a batch that would leave a ref named as a
    /// directory of another, such as `refs/heads/a` beside `refs/heads/a/b`.
    fn update_refs(&mut self, updates: &[RefUpdate]) -> impl Future<Output = Result<bool>> + Send;

    /// Points `HEAD` at `target`, a full ref name. Backends should refuse a name
    /// [`valid_ref_name`](crate::refs::valid_ref_name) rejects, as `target` may come from a peer.
    fn set_head(&mut self, target: &str) -> impl Future<Output = Result<()>> + Send;

    /// Removes the objects `oids` that exist, for [`gc::collect`](crate::gc::collect), and
    /// returns how many went. All of them must go: one kept, say as a delta base, would stay
    /// without the objects it links to. It must make [`finish`](Self::finish) fail if a
    /// transaction that finished meanwhile could have made one of them reachable. Defaults to
    /// an [`Error::Store`] for backends that can't remove objects.
    fn remove_objects(&mut self, oids: &[Oid]) -> impl Future<Output = Result<usize>> + Send {
        let _ = oids;
        future::ready(Err(unsupported()))
    }

    /// Makes the changes durable.
    fn finish(self) -> impl Future<Output = Result<()>> + Send;
}

/// [`Store`] for synchronous backends.
pub trait BlockingStore {
    /// See [`Store::format`].
    fn format(&self) -> ObjectFormat;
    /// See [`Store::head`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn head(&self) -> Result<Option<String>>;
    /// See [`Store::refs`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn refs(&self) -> Result<BTreeMap<String, Oid>>;
    /// See [`Store::info`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn info(&self, oid: Oid) -> Result<Option<Info>>;
    /// See [`Store::read`].
    ///
    /// # Errors
    ///
    /// Backend failures and corrupt objects.
    fn read(&self, oid: Oid) -> Result<Option<Object>>;
    /// See [`Store::stored`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn stored(&self, oid: Oid) -> Result<Option<Stored>> {
        let _ = oid;
        Ok(None)
    }
    /// See [`Store::commit`].
    ///
    /// # Errors
    ///
    /// Backend failures, and [`Error::Corrupt`] if `oid` is not a valid commit.
    fn commit(&self, oid: Oid) -> Result<Option<CommitNode>> {
        self.read(oid)?
            .map(|object| commit_node(&object))
            .transpose()
    }
    /// See [`Store::introduced`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn introduced(&self, oid: Oid) -> Result<Option<Vec<Oid>>> {
        let _ = oid;
        Ok(None)
    }
    /// See [`Store::objects`].
    ///
    /// # Errors
    ///
    /// Backend failures, and [`Error::Store`] by default.
    fn objects(&self) -> Result<Vec<Oid>> {
        Err(unsupported())
    }
}

/// [`Transaction`] for synchronous backends.
pub trait BlockingTransaction: BlockingStore {
    /// See [`Transaction::insert`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn insert(&mut self, entry: &Entry<'_>) -> Result<()>;
    /// See [`Transaction::update_refs`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn update_refs(&mut self, updates: &[RefUpdate]) -> Result<bool>;
    /// See [`Transaction::set_head`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn set_head(&mut self, target: &str) -> Result<()>;
    /// See [`Transaction::remove_objects`].
    ///
    /// # Errors
    ///
    /// Backend failures, and [`Error::Store`] by default.
    fn remove_objects(&mut self, oids: &[Oid]) -> Result<usize> {
        let _ = oids;
        Err(unsupported())
    }
    /// See [`Transaction::finish`].
    ///
    /// # Errors
    ///
    /// Backend failures.
    fn finish(self) -> Result<()>;
}

impl<T: BlockingStore> Store for T {
    fn format(&self) -> ObjectFormat {
        BlockingStore::format(self)
    }

    fn head(&self) -> impl Future<Output = Result<Option<String>>> + Send {
        future::ready(BlockingStore::head(self))
    }

    fn refs(&self) -> impl Future<Output = Result<BTreeMap<String, Oid>>> + Send {
        future::ready(BlockingStore::refs(self))
    }

    fn info(&self, oid: Oid) -> impl Future<Output = Result<Option<Info>>> + Send {
        future::ready(BlockingStore::info(self, oid))
    }

    fn read(&self, oid: Oid) -> impl Future<Output = Result<Option<Object>>> + Send {
        future::ready(BlockingStore::read(self, oid))
    }

    fn stored(&self, oid: Oid) -> impl Future<Output = Result<Option<Stored>>> + Send {
        future::ready(BlockingStore::stored(self, oid))
    }

    fn commit(&self, oid: Oid) -> impl Future<Output = Result<Option<CommitNode>>> + Send {
        future::ready(BlockingStore::commit(self, oid))
    }

    fn introduced(&self, oid: Oid) -> impl Future<Output = Result<Option<Vec<Oid>>>> + Send {
        future::ready(BlockingStore::introduced(self, oid))
    }

    fn objects(&self) -> impl Future<Output = Result<Vec<Oid>>> + Send {
        future::ready(BlockingStore::objects(self))
    }
}

impl<T: BlockingTransaction> Transaction for T {
    fn insert(&mut self, entry: &Entry<'_>) -> impl Future<Output = Result<()>> + Send {
        future::ready(BlockingTransaction::insert(self, entry))
    }

    fn update_refs(&mut self, updates: &[RefUpdate]) -> impl Future<Output = Result<bool>> + Send {
        future::ready(BlockingTransaction::update_refs(self, updates))
    }

    fn set_head(&mut self, target: &str) -> impl Future<Output = Result<()>> + Send {
        future::ready(BlockingTransaction::set_head(self, target))
    }

    fn remove_objects(&mut self, oids: &[Oid]) -> impl Future<Output = Result<usize>> + Send {
        future::ready(BlockingTransaction::remove_objects(self, oids))
    }

    fn finish(self) -> impl Future<Output = Result<()>> + Send {
        future::ready(BlockingTransaction::finish(self))
    }
}

/// Checks, hashes, compresses and inserts one object, as `git hash-object -w` does.
///
/// The objects it links to aren't checked, so write them first: pushes take every object a
/// repository holds to have them.
///
/// # Errors
///
/// [`Error::Invalid`] for a body that isn't a valid `kind` of the store's format, as pushes
/// refuse it, [`Error::Collision`] for a SHA-1 collision attack, and backend failures.
pub async fn write_object<T: Transaction + Send>(
    txn: &mut T,
    kind: ObjectKind,
    body: &[u8],
) -> Result<Oid> {
    if !crate::object::valid(txn.format(), kind, body) {
        return Err(Error::Invalid("object"));
    }
    let oid = crate::object::hash(txn.format(), kind, body)?;
    let stored = crate::object::compress(body);
    let entry = Entry {
        oid,
        kind,
        body,
        base: None,
        stored: &stored,
    };
    txn.insert(&entry).await?;
    Ok(oid)
}

fn commit_node(object: &Object) -> Result<CommitNode> {
    if object.kind != ObjectKind::Commit {
        return Err(Error::Corrupt("not a commit"));
    }
    CommitNode::parse(&object.body).ok_or(Error::Corrupt("commit"))
}

fn unsupported() -> Error {
    Error::store("the backend can't list or remove objects")
}
