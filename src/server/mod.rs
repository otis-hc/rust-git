//! The serving side of Git's smart protocol, v0, v1 and v2, for any transport.
//!
//! Nothing here does I/O: each step takes the bytes the client sent and returns the bytes to
//! answer with, so the same code serves smart HTTP, SSH and `git://`.
//!
//! - **Fetch and clone** (`git-upload-pack`): send [`Advertisement::upload_pack`], feed the
//!   request to an [`UploadSession`], then send the [`PackStream`](crate::pack::PackStream)
//!   that [`PackRequest::stream`] opens. Shallow clones and fetches are served too.
//! - **Protocol v2 fetch**: to a client that asked for version 2, send
//!   [`Advertisement::upload_pack_v2`] and feed its commands to a [`CommandSession`]
//!   instead.
//! - **Push** (`git-receive-pack`): send [`Advertisement::receive_pack`], parse the request
//!   with [`PushRequest::parse`], apply it with [`receive`], and send the
//!   [`Report`](crate::refs::Report).

mod receive;
mod upload;
mod v2;

pub use receive::{PushCommands, PushRequest, apply_updates, receive};
pub use upload::{PackRequest, UploadSession};
pub use v2::CommandSession;

use crate::refs::valid_ref_name;
use crate::store::Store;
use crate::{Error, ObjectFormat, Oid, Result, pkt_line, walk};

const AGENT: &str = concat!("agent=rust-git/", env!("CARGO_PKG_VERSION"));
const UPLOAD_CAPABILITIES: &str = "multi_ack_detailed side-band-64k thin-pack ofs-delta \
    no-progress include-tag shallow deepen-since deepen-not deepen-relative";
const RECEIVE_CAPABILITIES: &str = "report-status report-status-v2 delete-refs atomic ofs-delta";
/// Most object ids or ref updates one request may carry.
const MAX_REQUEST_IDS: usize = 65_536;

/// A ref as the client first sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdvertisedRef {
    /// The full ref name.
    pub name: String,
    /// What it points at.
    pub oid: Oid,
    /// For an annotated tag, the object it finally tags.
    pub peeled: Option<Oid>,
}

/// A repository as a client first sees it: its object format, symbolic `HEAD` and refs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Advertisement {
    /// The object format.
    pub format: ObjectFormat,
    /// The ref `HEAD` points at.
    pub head: Option<String>,
    /// The refs, sorted by name.
    pub refs: Vec<AdvertisedRef>,
}

impl Advertisement {
    /// Reads the advertisement from `store`, peeling annotated tags.
    ///
    /// # Errors
    ///
    /// Backend failures and corrupt tags.
    pub async fn load<S: Store + Sync>(store: &S) -> Result<Self> {
        let refs = store.refs().await?;
        let ends = walk::peel_refs(store, &refs).await?;
        let refs = refs
            .into_iter()
            .zip(ends)
            .map(|((name, oid), end)| AdvertisedRef {
                name,
                oid,
                peeled: end.map(|(end, _)| end).filter(|end| *end != oid),
            })
            .collect();
        Ok(Self {
            format: store.format(),
            head: store.head().await?,
            refs,
        })
    }

    /// The `git-upload-pack` advertisement. `http` adds the `# service=` preamble that smart
    /// HTTP's `info/refs` starts with.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a ref or `HEAD` name [`valid_ref_name`] rejects, which could
    /// otherwise add lines or capabilities.
    pub fn upload_pack(&self, http: bool) -> Result<Vec<u8>> {
        let mut caps = format!(
            "{UPLOAD_CAPABILITIES} {AGENT} object-format={}",
            self.format.name()
        );
        if let Some(head) = &self.head {
            if !valid_ref_name(head) {
                return Err(Error::Invalid("advertised HEAD"));
            }
            caps = format!("{caps} symref=HEAD:{head}");
        }
        let head = self
            .head
            .as_ref()
            .and_then(|head| self.refs.iter().find(|reference| reference.name == *head));
        let lines =
            head.map(|head| (head.oid, "HEAD", None))
                .into_iter()
                .chain(self.refs.iter().flat_map(|reference| {
                    std::iter::once((reference.oid, reference.name.as_str(), None)).chain(
                        reference
                            .peeled
                            .map(|peeled| (peeled, reference.name.as_str(), Some("^{}"))),
                    )
                }));
        self.encode("git-upload-pack", http, &caps, lines)
    }

    /// The `git-receive-pack` advertisement; `http` as for
    /// [`upload_pack`](Self::upload_pack).
    ///
    /// # Errors
    ///
    /// As [`upload_pack`](Self::upload_pack).
    pub fn receive_pack(&self, http: bool) -> Result<Vec<u8>> {
        let caps = format!(
            "{RECEIVE_CAPABILITIES} {AGENT} object-format={}",
            self.format.name()
        );
        let lines = self
            .refs
            .iter()
            .map(|reference| (reference.oid, reference.name.as_str(), None));
        self.encode("git-receive-pack", http, &caps, lines)
    }

    /// A copy of the refs in name order, which a caller may have changed, for [`find_ref`].
    fn sorted_refs(&self) -> Vec<AdvertisedRef> {
        let mut refs = self.refs.clone();
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        refs
    }

    fn encode<'a>(
        &self,
        service: &str,
        http: bool,
        caps: &str,
        lines: impl Iterator<Item = (Oid, &'a str, Option<&'a str>)>,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        if http {
            pkt_line::encode(format!("# service={service}\n").as_bytes(), &mut out)?;
            pkt_line::flush(&mut out);
        }
        let mut first = true;
        for (oid, name, suffix) in lines {
            if name != "HEAD" && !valid_ref_name(name) {
                return Err(Error::Invalid("advertised ref name"));
            }
            let caps = if first {
                format!("\0{caps}")
            } else {
                String::new()
            };
            first = false;
            let line = format!("{oid} {name}{}{caps}\n", suffix.unwrap_or_default());
            pkt_line::encode(line.as_bytes(), &mut out)?;
        }
        // An empty repository still names its capabilities, on a placeholder ref.
        if first {
            let line = format!("{} capabilities^{{}}\0{caps}\n", self.format.null());
            pkt_line::encode(line.as_bytes(), &mut out)?;
        }
        pkt_line::flush(&mut out);
        Ok(out)
    }
}

/// The ref called `name` in `refs`, sorted by name.
fn find_ref<'a>(refs: &'a [AdvertisedRef], name: &str) -> Option<&'a AdvertisedRef> {
    let at = refs.binary_search_by(|reference| reference.name.as_str().cmp(name));
    refs.get(at.ok()?)
}

/// Inflates a gzip body (RFC 1952), as git sends larger smart HTTP fetch requests with
/// `Content-Encoding: gzip`.
///
/// # Errors
///
/// [`Error::Invalid`] for a malformed stream or one failing its checks,
/// and [`Error::TooLarge`] past `limit` bytes inflated.
pub fn gunzip(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;

    let mut body = Vec::new();
    let room = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    deflate_turbo::io::Decoder::new(data, deflate_turbo::Format::Gzip)
        .take(room)
        .read_to_end(&mut body)
        .map_err(|_| Error::Invalid("gzip body"))?;
    if body.len() > limit {
        return Err(Error::TooLarge("gzip body"));
    }
    Ok(body)
}

/// The id after `prefix` on a protocol line, up to the first space.
fn oid_field(line: &[u8], prefix: &[u8]) -> Option<Oid> {
    let hex = line
        .strip_prefix(prefix)?
        .split(|byte| *byte == b' ')
        .next()?;
    Oid::from_hex(hex.trim_ascii_end())
}
