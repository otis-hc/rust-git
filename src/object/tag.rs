use std::fmt::Write as _;

use super::identity::RawIdentity;
use super::{Identity, ObjectKind, header, split_message};
use crate::Oid;

/// A parsed annotated tag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tag {
    /// What it tags.
    pub object: Oid,
    /// The kind of [`object`](Self::object).
    pub kind: ObjectKind,
    /// The tag's name, without `refs/tags/`.
    pub name: String,
    /// Who tagged it; very old tags have no tagger.
    pub tagger: Option<Identity>,
    /// The message, with any signature after it, lossily decoded as UTF-8.
    pub message: String,
}

impl Tag {
    /// Parses a tag's body, whose headers must start `object`, `type`, `tag`, then an optional
    /// `tagger`, in git's order.
    #[must_use]
    pub fn parse(body: &[u8]) -> Option<Self> {
        let raw = RawTag::parse(body)?;
        Some(Self {
            object: raw.object,
            kind: raw.kind,
            name: String::from_utf8_lossy(raw.name).into_owned(),
            tagger: raw.tagger.map(RawIdentity::decode),
            message: String::from_utf8_lossy(raw.message).into_owned(),
        })
    }

    /// The canonical body, ready for [`hash`](super::hash). Line breaks in
    /// [`name`](Self::name) are dropped, so it can't add headers.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let name: String = self.name.chars().filter(|char| *char != '\n').collect();
        let mut out = format!(
            "object {}\ntype {}\ntag {name}\n",
            self.object,
            self.kind.name(),
        );
        if let Some(tagger) = &self.tagger {
            let _ = writeln!(out, "tagger {tagger}");
        }
        let _ = write!(out, "\n{}", self.message);
        out.into_bytes()
    }
}

/// A [`Tag`] whose text stays in the body, so checking or peeling one copies none of it.
pub(crate) struct RawTag<'a> {
    pub(crate) object: Oid,
    pub(super) kind: ObjectKind,
    name: &'a [u8],
    tagger: Option<RawIdentity<'a>>,
    message: &'a [u8],
}

impl<'a> RawTag<'a> {
    pub(crate) fn parse(body: &'a [u8]) -> Option<Self> {
        let (headers, message) = split_message(body)?;
        let mut lines = headers.split(|byte| *byte == b'\n').peekable();
        let object = Oid::from_hex(lines.next()?.strip_prefix(b"object ")?)?;
        let kind = ObjectKind::from_name(lines.next()?.strip_prefix(b"type ")?)?;
        let name = lines
            .next()?
            .strip_prefix(b"tag ")
            .filter(|name| !name.is_empty())?;
        let tagger = match lines.next_if(|line| line.starts_with(b"tagger ")) {
            Some(line) => Some(RawIdentity::parse(line.strip_prefix(b"tagger ")?)?),
            None => None,
        };
        if !lines.all(|line| header(line).is_some()) {
            return None;
        }
        Some(Self {
            object,
            kind,
            name,
            tagger,
            message,
        })
    }
}
