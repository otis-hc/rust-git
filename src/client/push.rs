use super::Remote;
use crate::pack::{PackOptions, PackStream};
use crate::pkt_line;
use crate::refs::RefUpdate;
use crate::store::Store;
use crate::{Error, Oid, Result};

/// A planned push: the commands to send, then the pack's chunks.
#[derive(Debug)]
pub struct Push<'s, S> {
    /// The ref update commands, ending in a flush.
    pub commands: Vec<u8>,
    /// The objects the remote lacks, absent when the push only deletes.
    pub pack: Option<PackStream<'s, S>>,
}

impl<'s, S: Store + Sync> Push<'s, S> {
    /// Plans `updates` against `remote`. Each `old` must be what the remote advertised.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for malformed updates, deletes the server doesn't offer, or another
    /// object format; and [`PackStream::new`]'s.
    pub async fn new(store: &'s S, remote: &Remote, updates: &[RefUpdate]) -> Result<Self> {
        let format = store.format();
        if remote.advertisement.format != format {
            return Err(Error::Invalid("remote of another object format"));
        }
        RefUpdate::validate(updates)?;
        if updates.iter().any(|update| update.new.is_none()) && !remote.offers("delete-refs") {
            return Err(Error::Invalid("remote does not allow deleting refs"));
        }
        let hex = |oid: Option<Oid>| oid.unwrap_or_else(|| format.null()).to_hex();
        let mut commands = Vec::new();
        for (index, update) in updates.iter().enumerate() {
            let mut line = format!("{} {} {}", hex(update.old), hex(update.new), update.name);
            if index == 0 {
                line.push('\0');
                line.push_str(&remote.request(&["report-status", "atomic"]));
            }
            line.push('\n');
            pkt_line::encode(line.as_bytes(), &mut commands)?;
        }
        pkt_line::flush(&mut commands);

        let wants: Vec<Oid> = updates.iter().filter_map(|update| update.new).collect();
        if wants.is_empty() {
            return Ok(Self {
                commands,
                pack: None,
            });
        }
        let mut haves = Vec::new();
        for reference in &remote.advertisement.refs {
            for oid in std::iter::once(reference.oid).chain(reference.peeled) {
                if store.info(oid).await?.is_some() {
                    haves.push(oid);
                }
            }
        }
        let options = PackOptions {
            thin: !remote.offers("no-thin"),
            ofs_delta: remote.offers("ofs-delta"),
            ..PackOptions::default()
        };
        let pack = PackStream::new(store, &wants, &haves, options).await?;
        Ok(Self {
            commands,
            pack: Some(pack),
        })
    }
}
