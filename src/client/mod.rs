//! The fetching and pushing side of Git's smart protocol, v0, v1 and v2, for any transport.
//!
//! Nothing here does I/O: the caller moves bytes, so the same code drives smart HTTP, SSH and
//! `git://`.
//!
//! - **Fetch** (`git-upload-pack`): parse the advertisement with [`Remote::parse`], send
//!   [`fetch_request`], feed the response to a [`FetchResponse`], then store the pack with
//!   [`pack::ingest`](crate::pack::ingest) and move refs with
//!   [`Transaction::update_refs`](crate::store::Transaction::update_refs). A server that
//!   answered in protocol v2 lists its refs only when asked: send
//!   [`Remote::ls_refs_request`] and read the answer with [`Remote::read_ls_refs`] first.
//! - **Shallow clones**: the caller keeps the list of shallow commits, as git keeps
//!   `.git/shallow`. Pass it and a [`Deepen`](crate::pack::Deepen) to [`fetch_request`], update
//!   it with [`FetchResponse::update_shallow`], and pass it to [`Push::new`] and
//!   [`gc::collect`](crate::gc::collect).
//! - **Push** (`git-receive-pack`): parse the advertisement, send what [`Push::new`] plans,
//!   commands first and then its pack, parse the answer with
//!   [`Report::parse`](crate::refs::Report::parse), and check it answers every update with
//!   [`Report::confirms`](crate::refs::Report::confirms).

mod fetch;
mod push;

pub use fetch::{FetchResponse, fetch_request, local_haves};
pub use push::Push;

use crate::pkt_line::{self, Packet};
use crate::refs::valid_ref_name;
use crate::server::{AdvertisedRef, Advertisement};
use crate::{Error, ObjectFormat, Oid, Result};

const AGENT: &str = concat!("agent=rust-git/", env!("CARGO_PKG_VERSION"));
/// Most refs an advertisement may carry.
const MAX_REFS: usize = 1 << 20;

/// What a server advertised: its repository and its capabilities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Remote {
    /// The repository: format, symbolic `HEAD` and refs.
    pub advertisement: Advertisement,
    /// The capabilities, such as `ofs-delta` or `object-format=sha256`.
    pub capabilities: Vec<String>,
    /// Whether the server speaks protocol v2, whose refs [`ls_refs_request`](Self::ls_refs_request)
    /// asks for.
    pub v2: bool,
}

impl Remote {
    /// Parses a ref advertisement through its closing flush, with or without smart HTTP's
    /// `# service=` preamble; or a protocol v2 capability advertisement, which lists no refs.
    ///
    /// ```
    /// use rust_git::client::Remote;
    /// use rust_git::server::Advertisement;
    /// use rust_git::store::{MemoryStore, block_on};
    /// use rust_git::ObjectFormat;
    ///
    /// let store = MemoryStore::new(ObjectFormat::Sha256);
    /// let advertisement = block_on(Advertisement::load(&store))?;
    /// let remote = Remote::parse(&advertisement.upload_pack(true)?)?;
    /// assert_eq!(remote.advertisement.format, ObjectFormat::Sha256);
    /// # Ok::<_, rust_git::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Remote`] for an `ERR` line, [`Error::Invalid`] for anything malformed or
    /// unfinished or a ref name [`valid_ref_name`] rejects, and [`Error::TooLarge`] past a
    /// million refs.
    pub fn parse(mut data: &[u8]) -> Result<Self> {
        let mut capabilities: Option<Vec<String>> = None;
        let mut lines = Vec::new();
        loop {
            let packet =
                pkt_line::decode(&mut data)?.ok_or(Error::Invalid("unfinished advertisement"))?;
            let Some(line) = packet.line() else {
                // HTTP's preamble ends in its own flush.
                if lines.is_empty() && capabilities.is_none() {
                    continue;
                }
                break;
            };
            if let Some(message) = line.strip_prefix(b"ERR ") {
                return Err(remote_error(message));
            }
            if line.starts_with(b"# service=") || line == b"version 1" {
                continue;
            }
            if line == b"version 2" && lines.is_empty() && capabilities.is_none() {
                return Self::parse_v2(data);
            }
            let mut parts = line.splitn(2, |byte| *byte == 0);
            let line = parts.next().unwrap_or_default();
            if let Some(offered) = parts.next() {
                capabilities.get_or_insert_with(|| {
                    String::from_utf8_lossy(offered)
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect()
                });
            }
            let (oid, name) = split_space(line).ok_or(Error::Invalid("advertised ref"))?;
            let name = std::str::from_utf8(name).map_err(|_| Error::Invalid("advertised ref"))?;
            lines.push((
                Oid::from_hex(oid).ok_or(Error::Invalid("advertised ref"))?,
                name.to_owned(),
            ));
            if lines.len() > MAX_REFS {
                return Err(Error::TooLarge("advertised refs"));
            }
        }
        let capabilities = capabilities.unwrap_or_default();
        // Servers leave out `object-format` for SHA-1, Git's default.
        let format = match capabilities
            .iter()
            .find_map(|cap| cap.strip_prefix("object-format="))
        {
            None => ObjectFormat::Sha1,
            Some(name) => ObjectFormat::from_name(name).ok_or(Error::Invalid("object format"))?,
        };
        let head = capabilities
            .iter()
            .find_map(|cap| cap.strip_prefix("symref=HEAD:"))
            .filter(|head| valid_ref_name(head))
            .map(str::to_owned);
        let mut refs: Vec<AdvertisedRef> = Vec::with_capacity(lines.len());
        for (oid, name) in lines {
            if oid.format() != format {
                return Err(Error::Invalid("advertised id of another format"));
            }
            // `.have` marks objects of alternates, not refs.
            if name == "HEAD" || name == "capabilities^{}" || name == ".have" {
                continue;
            }
            let tagged = name.strip_suffix("^{}");
            if !valid_ref_name(tagged.unwrap_or(&name)) {
                return Err(Error::Invalid("advertised ref name"));
            }
            if let Some(tagged) = tagged {
                match refs.last_mut() {
                    Some(last) if last.name == tagged => last.peeled = Some(oid),
                    _ => return Err(Error::Invalid("peeled ref")),
                }
            } else {
                refs.push(AdvertisedRef {
                    name,
                    oid,
                    peeled: None,
                });
            }
        }
        Ok(Self {
            advertisement: Advertisement { format, head, refs },
            capabilities,
            v2: false,
        })
    }

    /// The capability lines after `version 2`.
    fn parse_v2(mut data: &[u8]) -> Result<Self> {
        let mut capabilities = Vec::new();
        loop {
            match next_packet(&mut data)? {
                Some(Packet::Flush) => break,
                Some(Packet::Data(line)) => {
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    let line =
                        std::str::from_utf8(line).map_err(|_| Error::Invalid("capability"))?;
                    capabilities.push(line.to_owned());
                    if capabilities.len() > MAX_REFS {
                        return Err(Error::TooLarge("capabilities"));
                    }
                }
                _ => return Err(Error::Invalid("unfinished advertisement")),
            }
        }
        let format = match capabilities
            .iter()
            .find_map(|cap| cap.strip_prefix("object-format="))
        {
            None => ObjectFormat::Sha1,
            Some(name) => ObjectFormat::from_name(name).ok_or(Error::Invalid("object format"))?,
        };
        if !capabilities.iter().any(|cap| cap.starts_with("fetch")) {
            return Err(Error::Invalid("protocol v2 server without fetch"));
        }
        Ok(Self {
            advertisement: Advertisement {
                format,
                head: None,
                refs: Vec::new(),
            },
            capabilities,
            v2: true,
        })
    }

    /// The protocol v2 `ls-refs` request, for the refs starting with one of `prefixes`, or all
    /// with none; with `HEAD`'s target and peeled tags.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the server doesn't speak protocol v2.
    pub fn ls_refs_request(&self, prefixes: &[&str]) -> Result<Vec<u8>> {
        let mut request = self.command("ls-refs")?;
        let mut args = vec!["symrefs".to_owned(), "peel".to_owned()];
        if self.features("ls-refs").any(|feature| feature == "unborn") {
            args.push("unborn".to_owned());
        }
        args.extend(prefixes.iter().map(|prefix| format!("ref-prefix {prefix}")));
        for arg in args {
            pkt_line::encode(format!("{arg}\n").as_bytes(), &mut request)?;
        }
        pkt_line::flush(&mut request);
        Ok(request)
    }

    /// Reads a whole `ls-refs` response into [`advertisement`](Self::advertisement).
    ///
    /// # Errors
    ///
    /// [`Error::Remote`] for an `ERR` line, [`Error::Invalid`] for anything malformed or
    /// unfinished or a ref name [`valid_ref_name`] rejects, and [`Error::TooLarge`] past a
    /// million refs.
    pub fn read_ls_refs(&mut self, mut response: &[u8]) -> Result<()> {
        let format = self.advertisement.format;
        let (mut head, mut refs) = (None, Vec::new());
        loop {
            let line = match next_packet(&mut response)? {
                Some(Packet::Flush) if response.is_empty() => break,
                Some(Packet::Data(line)) => line.strip_suffix(b"\n").unwrap_or(line),
                _ => return Err(Error::Invalid("ls-refs response")),
            };
            let line = std::str::from_utf8(line).map_err(|_| Error::Invalid("ls-refs ref"))?;
            let mut fields = line.split(' ');
            let (id, name) = (fields.next().unwrap_or_default(), fields.next());
            let name = name.ok_or(Error::Invalid("ls-refs ref"))?;
            let (mut target, mut peeled) = (None, None);
            for attribute in fields {
                if let Some(value) = attribute.strip_prefix("symref-target:") {
                    target = Some(value);
                } else if let Some(value) = attribute.strip_prefix("peeled:") {
                    peeled = Some(oid_of(value.as_bytes(), format)?);
                }
            }
            if name == "HEAD" {
                head = target
                    .filter(|target| valid_ref_name(target))
                    .map(str::to_owned);
                continue;
            }
            if !valid_ref_name(name) {
                return Err(Error::Invalid("advertised ref name"));
            }
            refs.push(AdvertisedRef {
                name: name.to_owned(),
                oid: oid_of(id.as_bytes(), format)?,
                peeled,
            });
            if refs.len() > MAX_REFS {
                return Err(Error::TooLarge("advertised refs"));
            }
        }
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        self.advertisement.head = head;
        self.advertisement.refs = refs;
        Ok(())
    }

    /// A protocol v2 command's header, through its delimiter.
    fn command(&self, name: &str) -> Result<Vec<u8>> {
        if !self.v2 {
            return Err(Error::Invalid("not a protocol v2 server"));
        }
        let mut request = Vec::new();
        pkt_line::encode(format!("command={name}\n").as_bytes(), &mut request)?;
        if self.offers("agent") {
            pkt_line::encode(format!("{AGENT}\n").as_bytes(), &mut request)?;
        }
        if self.offers("object-format") {
            let format = format!("object-format={}\n", self.advertisement.format.name());
            pkt_line::encode(format.as_bytes(), &mut request)?;
        }
        pkt_line::delimiter(&mut request);
        Ok(request)
    }

    /// The features a protocol v2 server lists for `command`, as in `fetch=shallow`.
    fn features<'a>(&'a self, command: &'a str) -> impl Iterator<Item = &'a str> {
        self.capabilities
            .iter()
            .filter_map(move |cap| cap.strip_prefix(command)?.strip_prefix('='))
            .flat_map(|features| features.split(' '))
    }

    /// Whether the server offers `capability`, by name; `object-format` matches
    /// `object-format=sha256`.
    #[must_use]
    pub fn offers(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|offered| {
            offered == capability
                || offered
                    .split_once('=')
                    .is_some_and(|(name, _)| name == capability)
        })
    }

    /// What `name`, a full ref name, points at.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Oid> {
        self.advertisement
            .refs
            .iter()
            .find(|reference| reference.name == name)
            .map(|reference| reference.oid)
    }

    /// The capabilities to ask for, of `wanted`, that the server offers; plus the object format
    /// when it named one, and our agent.
    fn request(&self, wanted: &[&str]) -> String {
        let mut asked: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|cap| self.offers(cap))
            .collect();
        asked.push(AGENT);
        let mut request = asked.join(" ");
        // Git names the format only to a server that named it first.
        if self.offers("object-format") {
            request.push_str(" object-format=");
            request.push_str(self.advertisement.format.name());
        }
        request
    }
}

fn oid_of(hex: &[u8], format: ObjectFormat) -> Result<Oid> {
    Oid::from_hex(hex)
        .filter(|oid| oid.format() == format)
        .ok_or(Error::Invalid("advertised id"))
}

fn split_space(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let space = line.iter().position(|byte| *byte == b' ')?;
    Some((line.get(..space)?, line.get(space.checked_add(1)?..)?))
}

/// A peer's error message, cut short and stripped of control characters so it is safe to
/// print.
fn remote_error(message: &[u8]) -> Error {
    let message = String::from_utf8_lossy(message);
    let message: String = message.trim_end().chars().take(1024).collect();
    Error::Remote(crate::error::printable(&message))
}

/// Decodes the next packet, failing on an `ERR` line.
fn next_packet<'a>(data: &mut &'a [u8]) -> Result<Option<Packet<'a>>> {
    match pkt_line::decode(data)? {
        Some(Packet::Data(line)) if line.starts_with(b"ERR ") => {
            Err(remote_error(line.get(4..).unwrap_or_default()))
        }
        packet => Ok(packet),
    }
}
