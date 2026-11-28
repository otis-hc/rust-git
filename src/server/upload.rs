use std::collections::HashSet;

use super::{Advertisement, MAX_REQUEST_IDS, oid_field};
use crate::pack::{PackOptions, PackStream};
use crate::pkt_line::{self, Packet};
use crate::store::Store;
use crate::{Error, ObjectFormat, Oid, Result};

/// Most request bytes buffered while waiting for a whole packet.
const MAX_BUFFER: usize = 8 << 20;

/// One `git-upload-pack` negotiation, in `multi_ack_detailed` mode.
///
/// Over SSH or `git://` one session spans the connection. Smart HTTP is stateless: every
/// request replays the client's state, so give each one a new session.
///
/// ```
/// # use rust_git::store::{MemoryStore, block_on};
/// # use rust_git::server::{Advertisement, UploadSession};
/// # let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
/// # let request = b"0000";
/// block_on(async {
///     let advertisement = Advertisement::load(&store).await?;
///     let mut session = UploadSession::new(&advertisement);
///     let mut response = session.receive(&store, request).await?;
///     if let Some(pack) = session.take_pack() {
///         let mut stream = pack.stream(&store).await?;
///         while let Some(chunk) = stream.next().await? {
///             response.extend(chunk);
///         }
///     }
///     Ok::<_, rust_git::Error>(())
/// })?;
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Debug)]
pub struct UploadSession {
    format: ObjectFormat,
    advertised: HashSet<Oid>,
    wants: Vec<Oid>,
    /// Haves of the current round, answered at its flush or `done`.
    haves: Vec<Oid>,
    common: Vec<Oid>,
    input: Vec<u8>,
    wants_complete: bool,
    options: PackOptions,
    finished: bool,
    pack: Option<PackRequest>,
}

/// What a finished negotiation asked for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackRequest {
    /// What the client wants.
    pub wants: Vec<Oid>,
    /// What the client has that the store has too.
    pub common: Vec<Oid>,
    /// How to write the pack, from the client's capabilities.
    pub options: PackOptions,
}

impl PackRequest {
    /// Plans the pack.
    ///
    /// # Errors
    ///
    /// As [`PackStream::new`].
    pub async fn stream<'s, S: Store + Sync>(&self, store: &'s S) -> Result<PackStream<'s, S>> {
        PackStream::new(store, &self.wants, &self.common, self.options).await
    }
}

impl UploadSession {
    /// A session over what `advertisement` offered; only advertised objects may be wanted.
    #[must_use]
    pub fn new(advertisement: &Advertisement) -> Self {
        Self {
            format: advertisement.format,
            advertised: advertisement
                .refs
                .iter()
                .flat_map(|reference| std::iter::once(reference.oid).chain(reference.peeled))
                .collect(),
            wants: Vec::new(),
            haves: Vec::new(),
            common: Vec::new(),
            input: Vec::new(),
            wants_complete: false,
            options: PackOptions::default(),
            finished: false,
            pack: None,
        }
    }

    /// Whether the negotiation is over: the client said `done`, or wanted nothing.
    #[must_use]
    pub const fn finished(&self) -> bool {
        self.finished
    }

    /// The pack to send after the last response, once the client said `done`.
    pub const fn take_pack(&mut self) -> Option<PackRequest> {
        self.pack.take()
    }

    /// Takes more of the request, which may end mid-packet, and returns what to answer so far.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a malformed or unsupported request or an unadvertised want,
    /// [`Error::TooLarge`] past 65 536 ids, and backend failures.
    pub async fn receive<S: Store + Sync>(&mut self, store: &S, data: &[u8]) -> Result<Vec<u8>> {
        if self.finished {
            return Err(Error::Invalid("upload request after the negotiation ended"));
        }
        if self.input.len().saturating_add(data.len()) > MAX_BUFFER {
            return Err(Error::TooLarge("upload request"));
        }
        self.input.extend_from_slice(data);
        let input = std::mem::take(&mut self.input);
        let mut rest = input.as_slice();
        let mut out = Vec::new();
        while let Some(packet) = pkt_line::decode(&mut rest)? {
            if self.packet(store, packet, &mut out).await? {
                break;
            }
            let ids = self.wants.len().saturating_add(self.haves.len());
            if ids.saturating_add(self.common.len()) > MAX_REQUEST_IDS {
                return Err(Error::TooLarge("upload request ids"));
            }
        }
        self.input = rest.to_vec();
        Ok(out)
    }

    /// Handles one packet; `true` ends the negotiation.
    async fn packet<S: Store + Sync>(
        &mut self,
        store: &S,
        packet: Packet<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        match packet {
            Packet::Data(line) if line.starts_with(b"want ") && !self.wants_complete => {
                let oid = oid_field(line, b"want ").ok_or(Error::Invalid("want"))?;
                if !self.advertised.contains(&oid) {
                    return Err(Error::Invalid("want of an unadvertised object"));
                }
                if self.wants.is_empty() {
                    let has = |name: &[u8]| {
                        line.split(|byte| *byte == b' ')
                            .any(|field| field.trim_ascii_end() == name)
                    };
                    self.options.sideband = has(b"side-band-64k");
                    self.options.thin = has(b"thin-pack");
                    self.options.ofs_delta = has(b"ofs-delta");
                }
                self.wants.push(oid);
            }
            Packet::Data(line) if line.starts_with(b"have ") && self.wants_complete => {
                let oid = oid_field(line, b"have ")
                    .filter(|oid| oid.format() == self.format)
                    .ok_or(Error::Invalid("have"))?;
                self.haves.push(oid);
            }
            Packet::Data(b"done\n" | b"done") if self.wants_complete => {
                self.acknowledge(store, out).await?;
                let last = self
                    .common
                    .last()
                    .map_or_else(|| "NAK\n".to_owned(), |oid| format!("ACK {oid}\n"));
                pkt_line::encode(last.as_bytes(), out)?;
                self.pack = Some(PackRequest {
                    wants: unique(std::mem::take(&mut self.wants)),
                    common: unique(std::mem::take(&mut self.common)),
                    options: self.options,
                });
                self.finished = true;
                return Ok(true);
            }
            // A flush before any want: `ls-remote`, or a client already up to date.
            Packet::Flush if self.wants.is_empty() => {
                self.finished = true;
                return Ok(true);
            }
            Packet::Flush if !self.wants_complete => self.wants_complete = true,
            Packet::Flush => {
                self.acknowledge(store, out).await?;
                pkt_line::encode(b"NAK\n", out)?;
            }
            Packet::Data(line) if line.starts_with(b"shallow ") || line.starts_with(b"deepen") => {
                return Err(Error::Invalid("shallow clones are not supported"));
            }
            Packet::Data(_) | Packet::Delimiter | Packet::ResponseEnd => {
                return Err(Error::Invalid("unsupported upload request"));
            }
        }
        Ok(false)
    }

    async fn acknowledge<S: Store + Sync>(&mut self, store: &S, out: &mut Vec<u8>) -> Result<()> {
        for oid in unique(std::mem::take(&mut self.haves)) {
            if store.info(oid).await?.is_some() {
                pkt_line::encode(format!("ACK {oid} common\n").as_bytes(), out)?;
                self.common.push(oid);
            }
        }
        Ok(())
    }
}

fn unique(mut oids: Vec<Oid>) -> Vec<Oid> {
    let mut seen = HashSet::new();
    oids.retain(|oid| seen.insert(*oid));
    oids
}
