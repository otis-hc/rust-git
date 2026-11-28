use std::collections::HashSet;

use super::{Remote, next_packet};
use crate::object::ObjectKind;
use crate::pkt_line::{self, Packet};
use crate::store::Store;
use crate::walk::{self, Log};
use crate::{Error, Oid, Result};

/// What a fetch asks for when the server offers it; `multi_ack` is left out because one
/// request carries the whole negotiation.
const WANTED: &[&str] = &["side-band-64k", "thin-pack", "ofs-delta", "no-progress"];

/// The `git-upload-pack` request for `wants`, telling the server about `haves`, in one round
/// ending in `done` as stateless HTTP needs and SSH allows.
///
/// Returns `None` when there is nothing to want: send a flush, or nothing over HTTP.
///
/// # Errors
///
/// [`Error::Invalid`] for an id of another format than the remote's.
pub fn fetch_request(remote: &Remote, wants: &[Oid], haves: &[Oid]) -> Result<Option<Vec<u8>>> {
    let format = remote.advertisement.format;
    if wants.iter().chain(haves).any(|oid| oid.format() != format) {
        return Err(Error::Invalid("fetch id of another format"));
    }
    let mut seen = HashSet::new();
    let mut wants = wants.iter().filter(|oid| seen.insert(**oid));
    let Some(first) = wants.next() else {
        return Ok(None);
    };
    let mut request = Vec::new();
    pkt_line::encode(
        format!("want {first} {}\n", remote.request(WANTED)).as_bytes(),
        &mut request,
    )?;
    for want in wants {
        pkt_line::encode(format!("want {want}\n").as_bytes(), &mut request)?;
    }
    pkt_line::flush(&mut request);
    for have in haves {
        pkt_line::encode(format!("have {have}\n").as_bytes(), &mut request)?;
    }
    pkt_line::encode(b"done\n", &mut request)?;
    Ok(Some(request))
}

/// Up to `limit` of the newest commits the local refs reach, to send as haves.
///
/// # Errors
///
/// Backend failures.
pub async fn local_haves<S: Store + Sync>(store: &S, limit: usize) -> Result<Vec<Oid>> {
    let mut tips = Vec::new();
    for oid in store.refs().await?.into_values() {
        if let Some((peeled, ObjectKind::Commit)) = walk::peel(store, oid).await? {
            tips.push(peeled);
        }
    }
    let mut log = Log::new(store, &tips).await?;
    let mut haves = Vec::new();
    while haves.len() < limit
        && let Some((oid, _)) = log.next(store).await?
    {
        haves.push(oid);
    }
    Ok(haves)
}

/// Reads a `git-upload-pack` response as it arrives: skips the acknowledgements and takes the
/// pack out of its side-band framing.
///
/// The pack is as large as the server makes it, so bound what [`receive`](Self::receive)
/// appends.
#[derive(Debug)]
pub struct FetchResponse {
    sideband: bool,
    input: Vec<u8>,
    state: State,
}

#[derive(Debug, Eq, PartialEq)]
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
            sideband: remote.offers("side-band-64k"),
            input: Vec::new(),
            state: State::Acknowledgements,
        }
    }

    /// Takes the next bytes of the response and appends the pack data in them to `pack`.
    ///
    /// # Errors
    ///
    /// [`Error::Remote`] for the server's error message and [`Error::Invalid`] for a
    /// malformed response.
    pub fn receive(&mut self, data: &[u8], pack: &mut Vec<u8>) -> Result<()> {
        if self.state == State::Pack && !self.sideband {
            pack.extend_from_slice(data);
            return Ok(());
        }
        self.input.extend_from_slice(data);
        let mut rest = self.input.as_slice();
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
            match (&self.state, packet) {
                (State::Acknowledgements, Packet::Data(line))
                    if line.starts_with(b"ACK ") || line.starts_with(b"NAK") => {}
                (_, Packet::Data([1, data @ ..])) if self.sideband => {
                    self.state = State::Pack;
                    pack.extend_from_slice(data);
                }
                (_, Packet::Data([2, ..])) if self.sideband => self.state = State::Pack,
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
        let consumed = self.input.len().saturating_sub(rest.len());
        self.input.drain(..consumed);
        Ok(())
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
