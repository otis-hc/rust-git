use super::MAX_REQUEST_IDS;
use crate::object::ObjectKind;
use crate::pkt_line::{self, Packet};
use crate::refs::{RefUpdate, Report};
use crate::store::Transaction;
use crate::{Error, Limits, Oid, Result, pack};

/// A parsed `git-receive-pack` request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PushRequest<'a> {
    /// The ref updates, in the order the client sent them.
    pub updates: Vec<RefUpdate>,
    /// Whether the client asked for a [`Report`]; git always does.
    pub report_status: bool,
    /// The commits a shallow client has without their parents, which it names first.
    pub shallow: Vec<Oid>,
    /// The pack, absent when the push only deletes refs.
    pub pack: Option<&'a [u8]>,
}

impl<'a> PushRequest<'a> {
    /// Parses a whole request: the commands, a flush, then the pack if any.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a malformed or unfinished request, and [`Error::TooLarge`] past
    /// 65 536 updates.
    pub fn parse(mut request: &'a [u8]) -> Result<Self> {
        let mut updates = Vec::new();
        let mut shallow = Vec::new();
        let mut report_status = false;
        loop {
            match pkt_line::decode(&mut request)?.ok_or(Error::Invalid("unfinished push"))? {
                Packet::Flush => break,
                Packet::Data(line) if updates.is_empty() && line.starts_with(b"shallow ") => {
                    shallow.push(
                        super::oid_field(line, b"shallow ").ok_or(Error::Invalid("shallow"))?,
                    );
                    if shallow.len() > MAX_REQUEST_IDS {
                        return Err(Error::TooLarge("push shallow commits"));
                    }
                }
                Packet::Data(line) => {
                    let mut parts = line.splitn(2, |byte| *byte == 0);
                    let command = parts.next().unwrap_or_default();
                    let capabilities = parts.next().unwrap_or_default();
                    if updates.is_empty() {
                        report_status = capabilities
                            .split(|byte| matches!(byte, b' ' | b'\n'))
                            .any(|field| matches!(field, b"report-status" | b"report-status-v2"));
                    }
                    updates.push(command_update(command.trim_ascii_end())?);
                    if updates.len() > MAX_REQUEST_IDS {
                        return Err(Error::TooLarge("push ref updates"));
                    }
                }
                Packet::Delimiter | Packet::ResponseEnd => {
                    return Err(Error::Invalid("unsupported push request"));
                }
            }
        }
        let pack = match request {
            [] => None,
            pack if pack.starts_with(b"PACK") => Some(pack),
            _ => return Err(Error::Invalid("push pack")),
        };
        Ok(Self {
            updates,
            report_status,
            shallow,
            pack,
        })
    }
}

fn command_update(command: &[u8]) -> Result<RefUpdate> {
    let mut fields = command.split(|byte| *byte == b' ');
    let mut oid = || -> Result<Option<Oid>> {
        let hex = fields.next().unwrap_or_default();
        if is_null_hex(hex) {
            Ok(None)
        } else {
            Oid::from_hex(hex)
                .map(Some)
                .ok_or(Error::Invalid("push object id"))
        }
    };
    let (old, new) = (oid()?, oid()?);
    let name = fields
        .next()
        .and_then(|name| std::str::from_utf8(name).ok());
    match (name, fields.next()) {
        (Some(name), None) => Ok(RefUpdate {
            name: name.to_owned(),
            old,
            new,
        }),
        _ => Err(Error::Invalid("push command")),
    }
}

fn is_null_hex(hex: &[u8]) -> bool {
    matches!(hex.len(), 40 | 64) && hex.iter().all(|byte| *byte == b'0')
}

/// Stores a push's pack, applies its updates atomically and, if both went through, finishes
/// `txn`. As git does, a pack sent with no updates or only deletions isn't stored: no ref
/// could name what it holds.
///
/// A push the client got wrong is refused in the report; only backend failures are errors.
/// To check pushed objects against a policy before refs move, run [`pack::ingest`],
/// [`apply_updates`] and [`Transaction::finish`] yourself.
///
/// ```
/// use rust_git::server::{PushRequest, receive};
/// use rust_git::store::{MemoryStore, block_on};
/// use rust_git::{Limits, ObjectFormat};
///
/// let store = MemoryStore::new(ObjectFormat::Sha256);
/// let request = PushRequest::parse(b"0000")?;
/// let report = block_on(receive(store.begin(), &request, Limits::default()))?;
/// assert!(report.is_ok());
/// # Ok::<_, rust_git::Error>(())
/// ```
///
/// # Errors
///
/// Backend failures, including [`Transaction::finish`]'s.
pub async fn receive<T: Transaction + Send>(
    mut txn: T,
    request: &PushRequest<'_>,
    limits: Limits,
) -> Result<Report> {
    let keeps_pack = request.updates.iter().any(|update| update.new.is_some());
    if let Some(pack) = request.pack.filter(|_| keeps_pack) {
        match pack::ingest(&mut txn, pack, limits, &[]).await {
            Ok(_) => {}
            // A push whose objects link outside it and the store lacks a base or link.
            Err(error @ Error::Missing(_)) => return Ok(unpack_failed(&request.updates, &error)),
            Err(error) if error.is_peer_fault() => {
                return Ok(unpack_failed(&request.updates, &error));
            }
            Err(error) => return Err(error),
        }
    }
    let report = apply_updates(&mut txn, &request.updates).await?;
    if report.is_ok() {
        txn.finish().await?;
    }
    Ok(report)
}

fn unpack_failed(updates: &[RefUpdate], error: &Error) -> Report {
    Report {
        unpack: Err(error.to_string()),
        ..Report::uniform(updates, Err("unpacker error"))
    }
}

/// Applies `updates` all or none, after checking each is well formed and points branches at
/// commits the transaction has, and that no ref would be named as a directory of another.
///
/// # Errors
///
/// Backend failures.
pub async fn apply_updates<T: Transaction + Send>(
    txn: &mut T,
    updates: &[RefUpdate],
) -> Result<Report> {
    if RefUpdate::validate(updates).is_err() {
        return Ok(Report::uniform(updates, Err("invalid ref update")));
    }
    let mut refusals = Vec::with_capacity(updates.len());
    for update in updates {
        let refusal = match update.new {
            None => None,
            Some(new) if new.format() != txn.format() => Some("wrong object format"),
            Some(new) => match txn.info(new).await?.map(|info| info.kind) {
                None => Some("missing object"),
                Some(kind)
                    if kind != ObjectKind::Commit && update.name.starts_with("refs/heads/") =>
                {
                    Some("branch must point at a commit")
                }
                Some(_) => None,
            },
        };
        refusals.push(refusal);
    }
    if refusals.iter().any(Option::is_some) {
        let refs = updates
            .iter()
            .zip(refusals)
            .map(|(update, refusal)| {
                (
                    update.name.clone(),
                    Err(refusal.unwrap_or("atomic push failed").to_owned()),
                )
            })
            .collect();
        return Ok(Report {
            unpack: Ok(()),
            refs,
        });
    }
    match txn.update_refs(updates).await {
        Ok(true) => Ok(Report::uniform(updates, Ok(()))),
        Ok(false) => Ok(Report::uniform(updates, Err("stale ref"))),
        Err(Error::Invalid(reason)) => Ok(Report::uniform(updates, Err(reason))),
        Err(error) => Err(error),
    }
}

/// Spots, as it arrives, a push that carries no pack: its commands only delete refs, so the
/// client sends nothing after them and waits for the report with its side still open.
///
/// Stream transports such as SSH use it to know when the request is whole.
#[derive(Debug, Default)]
pub struct PushCommands {
    partial: Vec<u8>,
    carries_pack: bool,
}

impl PushCommands {
    /// Whether `data`, the next bytes received, completes such a push. Each byte is looked at
    /// once; after it returns `false` for a push with a pack, it always will.
    pub fn complete_without_pack(&mut self, data: &[u8]) -> bool {
        if self.carries_pack {
            return false;
        }
        self.partial.extend_from_slice(data);
        let mut rest = self.partial.as_slice();
        loop {
            let mut next = rest;
            match pkt_line::decode(&mut next) {
                Ok(Some(Packet::Flush)) if next.is_empty() => return true,
                // A shallow client names its shallow commits even when it only deletes.
                Ok(Some(Packet::Data(command)))
                    if command.starts_with(b"shallow ")
                        || command
                            .split(|byte| *byte == b' ')
                            .nth(1)
                            .is_some_and(is_null_hex) =>
                {
                    rest = next;
                }
                Ok(None) if rest.len() < pkt_line::MAX_LINE => break,
                _ => {
                    self.carries_pack = true;
                    self.partial = Vec::new();
                    return false;
                }
            }
        }
        let parsed = self.partial.len().saturating_sub(rest.len());
        self.partial.drain(..parsed);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectFormat;
    use crate::object::{self, Object};
    use crate::store::{MemoryStore, Store, block_on, write_object};

    #[test]
    fn pushes_naming_nothing_new_store_no_pack() -> Result<()> {
        let format = ObjectFormat::Sha256;
        let store = MemoryStore::new(format);
        let mut txn = store.begin();
        let tagged = block_on(write_object(&mut txn, ObjectKind::Blob, b"tagged\n"))?;
        let create = RefUpdate {
            name: "refs/tags/x".into(),
            old: None,
            new: Some(tagged),
        };
        assert!(block_on(txn.update_refs(&[create]))?);
        block_on(txn.finish())?;

        let mut body = vec![0; 64];
        rand::fill(body.as_mut_slice());
        let oid = object::hash(format, ObjectKind::Blob, &body)?;
        let pack = pack::encode(
            format,
            &[Object {
                oid,
                kind: ObjectKind::Blob,
                body,
            }],
        )?;
        let delete = RefUpdate {
            name: "refs/tags/x".into(),
            old: Some(tagged),
            new: None,
        };
        for updates in [Vec::new(), vec![delete]] {
            let request = PushRequest {
                updates,
                report_status: true,
                shallow: Vec::new(),
                pack: Some(&pack),
            };
            assert!(block_on(receive(store.begin(), &request, Limits::default()))?.is_ok());
            assert!(block_on(store.info(oid))?.is_none());
        }
        assert!(block_on(store.refs())?.is_empty());
        Ok(())
    }

    #[test]
    fn shallow_clients_deleting_refs_send_no_pack() -> Result<()> {
        let null = ObjectFormat::Sha1.null();
        let request = |new: Oid| -> Result<Vec<u8>> {
            let mut out = Vec::new();
            let shallow = format!("shallow {}\n", Oid::Sha1(rand::random()));
            pkt_line::encode(shallow.as_bytes(), &mut out)?;
            let old = Oid::Sha1(rand::random());
            let command = format!("{old} {new} refs/heads/gone\0report-status\n");
            pkt_line::encode(command.as_bytes(), &mut out)?;
            pkt_line::flush(&mut out);
            Ok(out)
        };
        assert!(PushCommands::default().complete_without_pack(&request(null)?));
        let update = request(Oid::Sha1(rand::random()))?;
        assert!(!PushCommands::default().complete_without_pack(&update));
        Ok(())
    }
}
