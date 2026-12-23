use std::collections::HashSet;

use super::{AdvertisedRef, Advertisement, MAX_REQUEST_IDS, find_ref, oid_field};
use crate::pack::{Deepen, PackOptions, PackStream, Shallow, ShallowUpdate, Tags};
use crate::pkt_line::{self, Packet};
use crate::store::Store;
use crate::{Error, ObjectFormat, Oid, Result};

/// Most request bytes buffered while waiting for a whole packet.
const MAX_BUFFER: usize = 8 << 20;

/// One protocol v0 or v1 `git-upload-pack` negotiation, in `multi_ack_detailed` mode or, for a
/// client that doesn't ask for it, without `multi_ack`.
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
    /// Sorted by name, for `deepen-not`.
    refs: Vec<AdvertisedRef>,
    wants: Vec<Oid>,
    shallow: ShallowArgs,
    update: ShallowUpdate,
    multi_ack: bool,
    /// Haves of the current round, answered at its flush or `done`.
    haves: Vec<Oid>,
    common: Vec<Oid>,
    common_set: HashSet<Oid>,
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
    /// Where the client's history and the pack's stop, for shallow clones.
    pub shallow: Shallow,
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
        PackStream::new(
            store,
            &self.wants,
            &self.common,
            &self.shallow,
            self.options,
        )
        .await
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
            refs: advertisement.sorted_refs(),
            wants: Vec::new(),
            shallow: ShallowArgs::default(),
            update: ShallowUpdate::default(),
            multi_ack: false,
            haves: Vec::new(),
            common: Vec::new(),
            common_set: HashSet::new(),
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
        let mut input = std::mem::take(&mut self.input);
        let mut rest = input.as_slice();
        let mut out = Vec::new();
        while let Some(packet) = pkt_line::decode(&mut rest)? {
            if self.packet(store, packet, &mut out).await? {
                break;
            }
            let ids = self.wants.len().saturating_add(self.haves.len());
            if ids.saturating_add(self.common.len()) > MAX_REQUEST_IDS
                || self.shallow.len() > MAX_REQUEST_IDS
            {
                return Err(Error::TooLarge("upload request ids"));
            }
        }
        // Drained rather than copied, so a packet sent a byte at a time isn't copied per byte.
        let used = input.len().saturating_sub(rest.len());
        input.drain(..used);
        self.input = input;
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
                    if has(b"include-tag") {
                        self.options.tags = Tags::Included;
                    }
                    self.multi_ack = has(b"multi_ack_detailed");
                    // v0 asks for it as a capability, v2 as an argument.
                    self.shallow.relative = has(b"deepen-relative");
                }
                self.wants.push(oid);
            }
            Packet::Data(line) if !self.wants_complete && self.shallow.parse(line)? => {}
            Packet::Data(line) if line.starts_with(b"have ") && self.wants_complete => {
                let oid = oid_field(line, b"have ")
                    .filter(|oid| oid.format() == self.format)
                    .ok_or(Error::Invalid("have"))?;
                self.haves.push(oid);
            }
            Packet::Data(b"done\n" | b"done") if self.wants_complete => {
                self.acknowledge(store, out).await?;
                match self.common.last() {
                    Some(last) if self.multi_ack => {
                        pkt_line::encode(format!("ACK {last}\n").as_bytes(), out)?;
                    }
                    Some(_) => {}
                    None => pkt_line::encode(b"NAK\n", out)?,
                }
                let update = std::mem::take(&mut self.update);
                let mut wants = std::mem::take(&mut self.wants);
                wants.extend(update.wants);
                self.pack = Some(PackRequest {
                    wants: unique(wants),
                    common: std::mem::take(&mut self.common),
                    shallow: update.cut,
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
            Packet::Flush if !self.wants_complete => {
                self.wants_complete = true;
                self.update = self
                    .shallow
                    .update(store, &self.wants, &self.refs, self.options.limit)
                    .await?;
                if self.shallow.deepen()?.is_some() {
                    self.update.encode(out)?;
                    pkt_line::flush(out);
                }
            }
            Packet::Flush => {
                self.acknowledge(store, out).await?;
                if self.multi_ack || self.common.is_empty() {
                    pkt_line::encode(b"NAK\n", out)?;
                }
            }
            Packet::Data(_) | Packet::Delimiter | Packet::ResponseEnd => {
                return Err(Error::Invalid("unsupported upload request"));
            }
        }
        Ok(false)
    }

    /// Without `multi_ack` only the first common commit is acknowledged, as git does.
    async fn acknowledge<S: Store + Sync>(&mut self, store: &S, out: &mut Vec<u8>) -> Result<()> {
        for oid in unique(std::mem::take(&mut self.haves)) {
            if self.common_set.contains(&oid) || store.info(oid).await?.is_none() {
                continue;
            }
            if self.multi_ack {
                pkt_line::encode(format!("ACK {oid} common\n").as_bytes(), out)?;
            } else if self.common.is_empty() {
                pkt_line::encode(format!("ACK {oid}\n").as_bytes(), out)?;
            }
            self.common.push(oid);
            self.common_set.insert(oid);
        }
        Ok(())
    }
}

/// The `shallow` and `deepen` lines of a fetch request.
#[derive(Debug, Default)]
pub(super) struct ShallowArgs {
    receiver: Vec<Oid>,
    depth: Option<u32>,
    pub(super) relative: bool,
    since: Option<i64>,
    not: Vec<String>,
    not_bytes: usize,
}

impl ShallowArgs {
    /// Takes `line` if it is one of these; `false` if it isn't.
    pub(super) fn parse(&mut self, line: &[u8]) -> Result<bool> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let text = || std::str::from_utf8(line).map_err(|_| Error::Invalid("deepen"));
        if line.starts_with(b"shallow ") {
            let oid = oid_field(line, b"shallow ").ok_or(Error::Invalid("shallow"))?;
            self.receiver.push(oid);
        } else if line == b"deepen-relative" {
            self.relative = true;
        } else if let Some(depth) = text()?.strip_prefix("deepen ") {
            self.depth = Some(depth.parse().map_err(|_| Error::Invalid("deepen"))?);
        } else if let Some(since) = text()?.strip_prefix("deepen-since ") {
            self.since = Some(since.parse().map_err(|_| Error::Invalid("deepen-since"))?);
        } else if let Some(name) = text()?.strip_prefix("deepen-not ") {
            self.not_bytes = self.not_bytes.saturating_add(name.len());
            if self.not_bytes > MAX_BUFFER {
                return Err(Error::TooLarge("deepen-not names"));
            }
            self.not.push(name.to_owned());
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// How many lines were taken, to bound them.
    pub(super) const fn len(&self) -> usize {
        self.receiver.len().saturating_add(self.not.len())
    }

    /// Whether the request named anything shallow.
    pub(super) const fn any(&self) -> bool {
        !self.receiver.is_empty()
            || self.depth.is_some()
            || self.since.is_some()
            || !self.not.is_empty()
    }

    pub(super) fn deepen(&self) -> Result<Option<Deepen>> {
        let exclude = self.since.is_some() || !self.not.is_empty();
        Ok(match (self.depth, self.relative) {
            (Some(_), _) if exclude => {
                return Err(Error::Invalid("deepen with deepen-since or deepen-not"));
            }
            (Some(depth), false) => Some(Deepen::Depth(depth)),
            (Some(depth), true) => Some(Deepen::Relative(depth)),
            (None, _) if exclude => Some(Deepen::Exclude {
                since: self.since,
                not: self.not.clone(),
            }),
            (None, _) => None,
        })
    }

    pub(super) async fn update<S: Store + Sync>(
        &self,
        store: &S,
        wants: &[Oid],
        refs: &[AdvertisedRef],
        limit: usize,
    ) -> Result<ShallowUpdate> {
        let deepen = self.deepen()?;
        let not = self
            .not
            .iter()
            .map(|name| resolve_ref(refs, name).ok_or(Error::Invalid("deepen-not ref")))
            .collect::<Result<Vec<_>>>()?;
        ShallowUpdate::new(store, wants, &self.receiver, deepen.as_ref(), &not, limit).await
    }
}

/// A ref by its full name or as `git` abbreviates one.
fn resolve_ref(refs: &[AdvertisedRef], name: &str) -> Option<Oid> {
    ["", "refs/", "refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|prefix| find_ref(refs, &format!("{prefix}{name}")))
        .map(|reference| reference.oid)
}

impl ShallowUpdate {
    /// The `shallow` and `unshallow` lines.
    pub(super) fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        for oid in &self.shallow {
            pkt_line::encode(format!("shallow {oid}\n").as_bytes(), out)?;
        }
        for oid in &self.unshallow {
            pkt_line::encode(format!("unshallow {oid}\n").as_bytes(), out)?;
        }
        Ok(())
    }
}

pub(super) fn unique(mut oids: Vec<Oid>) -> Vec<Oid> {
    let mut seen = HashSet::new();
    oids.retain(|oid| seen.insert(*oid));
    oids
}
