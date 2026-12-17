//! Garbage collection: removing objects no ref reaches.
//!
//! Collection fails closed: an object missing where history needs it, as a damaged store
//! loses one, stops it before anything is removed, as what lies below may only be reachable
//! through it. Restoring the object then repairs the repository.
//!
//! ```
//! use rust_git::store::{MemoryStore, Transaction, block_on, write_object};
//! use rust_git::object::ObjectKind;
//! use rust_git::{ObjectFormat, gc};
//!
//! let store = MemoryStore::new(ObjectFormat::Sha256);
//! let mut txn = store.begin();
//! let orphan = block_on(write_object(&mut txn, ObjectKind::Blob, b"unreachable\n"))?;
//! block_on(txn.finish())?;
//!
//! assert_eq!(block_on(gc::collect(store.begin(), &[], &[]))?, 1);
//! assert!(block_on(rust_git::store::Store::info(&store, orphan))?.is_none());
//! # Ok::<_, rust_git::Error>(())
//! ```

use std::collections::HashSet;

use crate::object::{self, ObjectKind};
use crate::store::{Store, Transaction};
use crate::{Error, Oid, Result};

/// Every object reachable from the refs or from `keep`.
///
/// Only the parents of `shallow` commits, those a shallow clone lacks, may be missing; such
/// parents that exist are kept. Blobs are named by their trees, not read, so they may be
/// missing too: [`collect`] checks them.
///
/// # Errors
///
/// [`Error::Missing`] for any other missing object, [`Error::Invalid`] for an object that
/// doesn't parse, and backend failures.
pub async fn live<S: Store + Sync>(
    store: &S,
    keep: &[Oid],
    shallow: &[Oid],
) -> Result<HashSet<Oid>> {
    let format = store.format();
    let shallow: HashSet<Oid> = shallow.iter().copied().collect();
    let refs = store.refs().await?;
    let mut live = HashSet::new();
    // Each with whether it may be missing.
    let mut pending: Vec<(Oid, bool)> = refs
        .into_values()
        .chain(keep.iter().copied())
        .map(|oid| (oid, false))
        .collect();
    while let Some((oid, optional)) = pending.pop() {
        if live.contains(&oid) {
            continue;
        }
        let found = match store.read(oid).await? {
            Some(found) => found,
            None if optional => continue,
            None => return Err(Error::Missing(oid)),
        };
        live.insert(oid);
        let cut = shallow.contains(&oid);
        for link in object::Links::new(format, found.kind, &found.body)? {
            let (linked, kind) = link?;
            if kind == ObjectKind::Blob {
                live.insert(linked);
            } else if !live.contains(&linked) {
                pending.push((linked, cut && kind == ObjectKind::Commit));
            }
        }
    }
    Ok(live)
}

/// Removes every object [`live`] leaves out, then finishes `txn`. Returns how many went.
///
/// Make ref changes, such as deleting a branch, in `txn` first to collect what they free.
///
/// There is no grace period: what the refs and `keep` don't reach goes at once, as with
/// `git gc --prune=now`, so a branch deleted or force-pushed over can't be restored after.
/// To keep such history recoverable for a while, record the `old` value of each ref update
/// applied, as a reflog does, and pass those not yet expired in `keep`.
///
/// # Errors
///
/// [`live`]'s errors, [`Error::Missing`] for a live blob the store lacks, an
/// [`Error::Store`] from backends that can't list or remove objects, and
/// [`Transaction::finish`]'s, such as when another transaction moved refs meanwhile. On error
/// nothing is removed.
pub async fn collect<T: Transaction + Send + Sync>(
    mut txn: T,
    keep: &[Oid],
    shallow: &[Oid],
) -> Result<usize> {
    let live = live(&txn, keep, shallow).await?;
    let mut objects = txn.objects().await?;
    objects.sort_unstable();
    if let Some(missing) = live.iter().find(|oid| objects.binary_search(oid).is_err()) {
        return Err(Error::Missing(*missing));
    }
    let garbage: Vec<Oid> = objects
        .into_iter()
        .filter(|oid| !live.contains(oid))
        .collect();
    let removed = txn.remove_objects(&garbage).await?;
    txn.finish().await?;
    Ok(removed)
}
