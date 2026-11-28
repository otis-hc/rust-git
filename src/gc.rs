//! Garbage collection: removing objects no ref reaches.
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
//! assert_eq!(block_on(gc::collect(store.begin(), &[]))?, 1);
//! assert!(block_on(rust_git::store::Store::info(&store, orphan))?.is_none());
//! # Ok::<_, rust_git::Error>(())
//! ```

use std::collections::HashSet;

use crate::object::{self, ObjectKind};
use crate::store::{Store, Transaction};
use crate::{Oid, Result};

/// Every object reachable from the refs or from `keep`. Missing objects are skipped, as a
/// shallow repository lacks the parents of its boundary commits.
///
/// # Errors
///
/// [`Error::Invalid`](crate::Error::Invalid) for an object that doesn't parse, and backend
/// failures.
pub async fn live<S: Store + Sync>(store: &S, keep: &[Oid]) -> Result<HashSet<Oid>> {
    let format = store.format();
    let refs = store.refs().await?;
    let mut live = HashSet::new();
    let mut pending: Vec<Oid> = refs.into_values().chain(keep.iter().copied()).collect();
    while let Some(oid) = pending.pop() {
        if live.contains(&oid) {
            continue;
        }
        let Some(found) = store.read(oid).await? else {
            continue;
        };
        live.insert(oid);
        for (linked, kind) in object::links(format, found.kind, &found.body)? {
            // Blobs link nothing, so they aren't read.
            if kind == ObjectKind::Blob {
                live.insert(linked);
            } else if !live.contains(&linked) {
                pending.push(linked);
            }
        }
    }
    Ok(live)
}

/// Removes every object [`live`] leaves out, then finishes `txn`. Returns how many went; a
/// backend may keep some, such as delta bases.
///
/// Make ref changes, such as deleting a branch, in `txn` first to collect what they free.
///
/// # Errors
///
/// [`live`]'s errors, an [`Error::Store`](crate::Error::Store) from backends that can't list or
/// remove objects, and [`Transaction::finish`]'s, such as when another transaction moved refs
/// meanwhile.
pub async fn collect<T: Transaction + Send + Sync>(mut txn: T, keep: &[Oid]) -> Result<usize> {
    let live = live(&txn, keep).await?;
    let garbage: Vec<Oid> = txn
        .objects()
        .await?
        .into_iter()
        .filter(|oid| !live.contains(oid))
        .collect();
    let removed = txn.remove_objects(&garbage).await?;
    txn.finish().await?;
    Ok(removed)
}
