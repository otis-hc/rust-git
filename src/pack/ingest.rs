use std::collections::{HashMap, HashSet};

use super::{PackDecoder, Step};
use crate::object::{self, ObjectKind};
use crate::store::Transaction;
use crate::{Error, Limits, Oid, Result};

/// Decodes `pack` into `txn` and checks that everything it adds is connected: each link names
/// an object of the right kind that the pack or the repository holds.
///
/// Thin-pack bases are read from `txn`. The parents of `shallow` commits, which a shallow fetch
/// leaves out, may be missing. Returns how many objects the pack held. Refs are left alone;
/// update them, then [`finish`](Transaction::finish) the transaction.
///
/// # Errors
///
/// Whatever [`PackDecoder`] finds, [`Error::Missing`] for a link to an absent object, and
/// [`Error::Invalid`] for a link to an object of the wrong kind.
pub async fn ingest<T: Transaction + Send>(
    txn: &mut T,
    pack: &[u8],
    limits: Limits,
    shallow: &[Oid],
) -> Result<usize> {
    let format = txn.format();
    let shallow: HashSet<Oid> = shallow.iter().copied().collect();
    let mut decoder = PackDecoder::new(format, pack, limits)?;
    let mut remaining = decoder.len();
    let mut kinds = HashMap::with_capacity(decoder.len());
    // Links neither the store nor the pack so far holds. Each must come later in the pack, so
    // there can't be more of them than entries left, however many links the pack makes.
    let mut pending: HashMap<Oid, ObjectKind> = HashMap::new();
    loop {
        let entry = match decoder.step()? {
            Step::Entry(entry) => entry,
            Step::NeedBase(oid) => {
                let base = txn.read(oid).await?;
                decoder.provide(oid, base.map(|base| (base.kind, base.body)));
                continue;
            }
            Step::Done => break,
        };
        remaining = remaining.saturating_sub(1);
        if pending
            .remove(&entry.oid)
            .is_some_and(|kind| kind != entry.kind)
        {
            return Err(Error::Invalid("link to an object of the wrong kind"));
        }
        let links = object::Links::new(format, entry.kind, entry.body)?;
        let cut = shallow.contains(&entry.oid);
        kinds.insert(entry.oid, entry.kind);
        txn.insert(&entry).await?;
        for link in links {
            let (oid, kind) = link?;
            if cut && kind == ObjectKind::Commit {
                continue;
            }
            let found = match kinds.get(&oid).or_else(|| pending.get(&oid)) {
                Some(found) => Some(*found),
                None => txn.info(oid).await?.map(|info| info.kind),
            };
            match found {
                Some(found) if found == kind => {}
                Some(_) => return Err(Error::Invalid("link to an object of the wrong kind")),
                None => {
                    pending.insert(oid, kind);
                    if pending.len() > remaining {
                        return Err(Error::Missing(oid));
                    }
                }
            }
        }
    }
    if let Some(oid) = pending.keys().next() {
        return Err(Error::Missing(*oid));
    }
    Ok(decoder.len())
}
