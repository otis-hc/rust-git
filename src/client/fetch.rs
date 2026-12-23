use std::collections::HashSet;

use super::{MAX_REFS, Remote, next_packet};
use crate::object::ObjectKind;
use crate::pack::Deepen;
use crate::pkt_line::{self, Packet};
use crate::refs::valid_ref_name;
use crate::store::Store;
use crate::walk::{self, Log};
use crate::{Error, ObjectFormat, Oid, Result};

/// What a fetch asks for when the server offers it; `multi_ack` is left out because one
/// request carries the whole negotiation.
const WANTED: &[&str] = &["side-band-64k", "thin-pack", "ofs-delta", "no-progress"];

/// The `git-upload-pack` request for `wants`, telling the server about `haves`, in one round
/// ending in `done` as stateless HTTP needs and SSH allows. In protocol v2 it is a `fetch`
/// command.
///
/// `shallow` lists the local commits whose parents are missing, and `deepen` makes the fetch
/// shallow, or deepens or unshallows one.
///
/// Returns `None` when there is nothing to want: send a flush, or nothing over HTTP.
///
/// # Errors
///
/// [`Error::Invalid`] for an id of another format than the remote's, or a shallow fetch the
/// server doesn't offer.
pub fn fetch_request(
    remote: &Remote,
    wants: &[Oid],
    haves: &[Oid],
    shallow: &[Oid],
    deepen: Option<&Deepen>,
) -> Result<Option<Vec<u8>>> {
    let format = remote.advertisement.format;
    if wants
        .iter()
        .chain(haves)
        .chain(shallow)
        .any(|oid| oid.format() != format)
    {
        return Err(Error::Invalid("fetch id of another format"));
    }
    let mut seen = HashSet::new();
    let mut wants = wants.iter().filter(|oid| seen.insert(**oid)).peekable();
    if wants.peek().is_none() {
        return Ok(None);
    }
    let shallow_lines = shallow_lines(remote, shallow, deepen)?;
    let mut request = Vec::new();
    if remote.v2 {
        request = remote.command("fetch")?;
        for arg in ["thin-pack", "ofs-delta", "no-progress"] {
            pkt_line::encode(format!("{arg}\n").as_bytes(), &mut request)?;
        }
        for want in wants {
            pkt_line::encode(format!("want {want}\n").as_bytes(), &mut request)?;
        }
        for line in shallow_lines {
            pkt_line::encode(line.as_bytes(), &mut request)?;
        }
    } else {
        let mut capabilities = remote.request(WANTED);
        // v0 asks for it as a capability, v2 as an argument.
        if matches!(deepen, Some(Deepen::Relative(_))) {
            capabilities.push_str(" deepen-relative");
        }
        for (index, want) in wants.enumerate() {
            let line = if index == 0 {
                format!("want {want} {capabilities}\n")
            } else {
                format!("want {want}\n")
            };
            pkt_line::encode(line.as_bytes(), &mut request)?;
        }
        for line in shallow_lines {
            pkt_line::encode(line.as_bytes(), &mut request)?;
        }
        pkt_line::flush(&mut request);
    }
    for have in haves {
        pkt_line::encode(format!("have {have}\n").as_bytes(), &mut request)?;
    }
    pkt_line::encode(b"done\n", &mut request)?;
    if remote.v2 {
        pkt_line::flush(&mut request);
    }
    Ok(Some(request))
}

/// The `shallow` and `deepen` lines, checked against what the server offers.
fn shallow_lines(remote: &Remote, shallow: &[Oid], deepen: Option<&Deepen>) -> Result<Vec<String>> {
    let offers = |feature: &str| {
        if remote.v2 {
            remote.features("fetch").any(|offered| offered == "shallow")
        } else {
            remote.offers(feature)
        }
    };
    let mut lines: Vec<String> = shallow
        .iter()
        .map(|oid| format!("shallow {oid}\n"))
        .collect();
    let mut needs = vec!["shallow"];
    match deepen {
        None => {}
        Some(Deepen::Depth(depth)) => lines.push(format!("deepen {depth}\n")),
        Some(Deepen::Relative(depth)) => {
            needs.push("deepen-relative");
            if remote.v2 {
                lines.push("deepen-relative\n".to_owned());
            }
            lines.push(format!("deepen {depth}\n"));
        }
        Some(Deepen::Exclude { since, not }) => {
            if let Some(since) = since {
                needs.push("deepen-since");
                lines.push(format!("deepen-since {since}\n"));
            }
            for name in not {
                if !valid_ref_name(name) && !valid_ref_name(&format!("refs/heads/{name}")) {
                    return Err(Error::Invalid("deepen-not ref"));
                }
                needs.push("deepen-not");
                lines.push(format!("deepen-not {name}\n"));
            }
        }
    }
    if !lines.is_empty() && !needs.into_iter().all(offers) {
        return Err(Error::Invalid("remote does not offer this shallow fetch"));
    }
    Ok(lines)
}

/// Up to `limit` of the newest commits the local refs reach, to send as haves.
///
/// # Errors
///
/// Backend failures.
pub async fn local_haves<S: Store + Sync>(store: &S, limit: usize) -> Result<Vec<Oid>> {
    let ends = walk::peel_refs(store, &store.refs().await?).await?;
    let tips: Vec<Oid> = ends
        .into_iter()
        .flatten()
        .filter(|(_, kind)| *kind == ObjectKind::Commit)
        .map(|(oid, _)| oid)
        .collect();
    let mut log = Log::new(store, &tips).await?;
    let mut haves = Vec::new();
    while haves.len() < limit
        && let Some((oid, _)) = log.next(store).await?
    {
        haves.push(oid);
    }
    Ok(haves)
}

/// Reads a `git-upload-pack` response as it arrives: skips the acknowledgements, keeps the
/// shallow updates, and takes the pack out of its side-band framing.
///
/// The pack is as large as the server makes it, so bound what [`receive`](Self::receive)
/// appends.
#[derive(Debug)]
pub struct FetchResponse {
    format: ObjectFormat,
    v2: bool,
    sideband: bool,
    input: Vec<u8>,
    state: State,
    acknowledged: bool,
    shallow: Vec<Oid>,
    unshallow: Vec<Oid>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Acknowledgements,
    Pack,
    Done,
}

impl FetchResponse {
    /// A reader for the response to [`fetch_request`] sent to `remote`.
    #[must_use]
    pub fn new(remote: &Remote) -> Self {
        Self {
            format: remote.advertisement.format,
            v2: remote.v2,
            sideband: remote.v2 || remote.offers("side-band-64k"),
            input: Vec::new(),
            state: State::Acknowledgements,
            acknowledged: false,
            shallow: Vec::new(),
            unshallow: Vec::new(),
        }
    }

    /// Takes the next bytes of the response and appends the pack data in them to `pack`.
    ///
    /// # Errors
    ///
    /// [`Error::Remote`] for the server's error message, [`Error::Invalid`] for a
    /// malformed response, and [`Error::TooLarge`] past a million shallow updates.
    pub fn receive(&mut self, data: &[u8], pack: &mut Vec<u8>) -> Result<()> {
        if self.state == State::Pack && !self.sideband {
            pack.extend_from_slice(data);
            return Ok(());
        }
        self.input.extend_from_slice(data);
        let mut input = std::mem::take(&mut self.input);
        let mut rest = input.as_slice();
        while self.state != State::Done {
            if self.state == State::Acknowledgements && !self.sideband && rest.starts_with(b"PACK")
            {
                self.state = State::Pack;
                pack.extend_from_slice(rest);
                rest = &[];
                break;
            }
            let Some(packet) = next_packet(&mut rest)? else {
                break;
            };
            match (self.state, packet) {
                (State::Acknowledgements, Packet::Data(line)) if self.preamble(line)? => {}
                // v0 ends its shallow list in a flush, before any acknowledgement.
                (State::Acknowledgements, Packet::Flush) if !self.v2 && !self.acknowledged => {}
                (State::Acknowledgements, Packet::Delimiter) if self.v2 => {}
                (State::Acknowledgements, Packet::Data(b"packfile\n")) if self.v2 => {
                    self.state = State::Pack;
                }
                (State::Pack, Packet::Data([1, data @ ..])) if self.sideband => {
                    pack.extend_from_slice(data);
                }
                (_, Packet::Data([1, data @ ..])) if self.sideband && !self.v2 => {
                    self.state = State::Pack;
                    pack.extend_from_slice(data);
                }
                (_, Packet::Data([2, ..])) if self.sideband && !self.v2 => self.state = State::Pack,
                (State::Pack, Packet::Data([2, ..])) if self.sideband => {}
                (_, Packet::Data([3, message @ ..])) if self.sideband => {
                    return Err(super::remote_error(message));
                }
                (State::Pack, Packet::Flush) => self.state = State::Done,
                _ => return Err(Error::Invalid("fetch response")),
            }
        }
        if self.state == State::Done && !rest.is_empty() {
            return Err(Error::Invalid("data after the fetch response"));
        }
        // Drained rather than copied, so a packet sent a byte at a time isn't copied per byte.
        let used = input.len().saturating_sub(rest.len());
        input.drain(..used);
        self.input = input;
        Ok(())
    }

    /// Takes an acknowledgement or shallow line; `false` for anything else.
    fn preamble(&mut self, line: &[u8]) -> Result<bool> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let oid = |prefix: &[u8]| {
            line.strip_prefix(prefix)
                .map(|hex| {
                    Oid::from_hex(hex)
                        .filter(|oid| oid.format() == self.format)
                        .ok_or(Error::Invalid("shallow id"))
                })
                .transpose()
        };
        if let Some(oid) = oid(b"shallow ")? {
            self.shallow.push(oid);
        } else if let Some(oid) = oid(b"unshallow ")? {
            self.unshallow.push(oid);
        } else if line.starts_with(b"ACK ") || line == b"NAK" {
            self.acknowledged = true;
        } else {
            return Ok(self.v2 && matches!(line, b"acknowledgments" | b"ready" | b"shallow-info"));
        }
        if self.shallow.len().saturating_add(self.unshallow.len()) > MAX_REFS {
            return Err(Error::TooLarge("shallow updates"));
        }
        Ok(true)
    }

    /// Applies the server's shallow updates to `shallow`, the local commits whose parents are
    /// missing, once the pack is stored.
    pub fn update_shallow(&self, shallow: &mut Vec<Oid>) {
        let unshallow: HashSet<Oid> = self.unshallow.iter().copied().collect();
        shallow.retain(|oid| !unshallow.contains(oid));
        let mut known: HashSet<Oid> = shallow.iter().copied().collect();
        shallow.extend(self.shallow.iter().filter(|oid| known.insert(**oid)));
    }

    /// Checks the response ended where it may, once the connection has closed.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if it stopped before the pack did.
    pub fn finish(self) -> Result<()> {
        let complete = if self.sideband {
            self.state == State::Done
        } else {
            self.state == State::Pack
        };
        if complete && self.input.is_empty() {
            Ok(())
        } else {
            Err(Error::Invalid("unfinished fetch response"))
        }
    }
}
