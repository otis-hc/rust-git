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
    let mut kinds = HashMap::with_capacity(decoder.len());
    let mut links = HashSet::new();
    loop {
        match decoder.step()? {
            Step::Entry(entry) => {
                let mut linked = object::links(format, entry.kind, entry.body)?;
                if shallow.contains(&entry.oid) {
                    linked.retain(|(_, kind)| *kind != ObjectKind::Commit);
                }
                links.extend(linked);
                kinds.insert(entry.oid, entry.kind);
                txn.insert(&entry).await?;
            }
            Step::NeedBase(oid) => {
                let base = txn.read(oid).await?;
                decoder.provide(oid, base.map(|base| (base.kind, base.body)));
            }
            Step::Done => break,
        }
    }
    for (oid, kind) in links {
        let found: Option<ObjectKind> = match kinds.get(&oid) {
            Some(kind) => Some(*kind),
            None => txn.info(oid).await?.map(|info| info.kind),
        };
        match found {
            Some(found) if found == kind => {}
            Some(_) => return Err(Error::Invalid("link to an object of the wrong kind")),
            None => return Err(Error::Missing(oid)),
        }
    }
    Ok(decoder.len())
}
