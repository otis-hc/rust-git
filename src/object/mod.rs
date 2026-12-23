//! Objects: kinds, ids, and the commit, tree and tag formats.

mod commit;
mod identity;
mod tag;
mod tree;

pub use commit::Commit;
pub(crate) use commit::{RawCommit, rewrite as rewrite_commit};
pub use identity::Identity;
pub(crate) use tag::RawTag;
pub use tag::Tag;
pub(crate) use tree::Entries;
pub use tree::{TreeEntry, TreeMode, encode_tree, parse_tree};

use tree::valid_tree;

use std::cell::RefCell;

use crate::{Error, ObjectFormat, Oid, Result};

/// The four kinds of object.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ObjectKind {
    /// A snapshot with its history and message.
    Commit,
    /// A directory listing.
    Tree,
    /// File content.
    Blob,
    /// An annotated tag.
    Tag,
}

impl ObjectKind {
    /// The name in object headers and `git cat-file -t`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }

    /// The kind [`name`](Self::name) spells.
    #[must_use]
    pub const fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"commit" => Some(Self::Commit),
            b"tree" => Some(Self::Tree),
            b"blob" => Some(Self::Blob),
            b"tag" => Some(Self::Tag),
            _ => None,
        }
    }

    /// The type number in pack entry headers.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Commit => 1,
            Self::Tree => 2,
            Self::Blob => 3,
            Self::Tag => 4,
        }
    }

    /// The kind with type number `code`.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            4 => Some(Self::Tag),
            _ => None,
        }
    }
}

/// A whole object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Object {
    /// Its id.
    pub oid: Oid,
    /// Its kind.
    pub kind: ObjectKind,
    /// Its content, without the `<kind> <size>\0` header.
    pub body: Vec<u8>,
}

impl Object {
    /// Hashes `body` into an object of `format`.
    ///
    /// # Errors
    ///
    /// [`Error::Collision`] for SHA-1 input crafted for a known collision attack.
    pub fn new(format: ObjectFormat, kind: ObjectKind, body: Vec<u8>) -> Result<Self> {
        Ok(Self {
            oid: hash(format, kind, &body)?,
            kind,
            body,
        })
    }
}

/// The id of a `kind` object holding `body`.
///
/// ```
/// use rust_git::object::{ObjectKind, hash};
/// use rust_git::ObjectFormat;
///
/// let oid = hash(ObjectFormat::Sha1, ObjectKind::Blob, b"hello world\n")?;
/// assert_eq!(oid.to_string(), "3b18e512dba79e4c8300dd08aeb37f8e728b8dad");
/// # Ok::<_, rust_git::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::Collision`] for SHA-1 input crafted for a known collision attack.
pub fn hash(format: ObjectFormat, kind: ObjectKind, body: &[u8]) -> Result<Oid> {
    let header = format!("{} {}\0", kind.name(), body.len());
    crate::crypto::object_id(format, &[header.as_bytes(), body])
}

/// Whether `body` parses as `kind` and links only to objects of `format`, and a tree's
/// entries are in git's order with no name twice and no symlink named as `.gitmodules`, as
/// git's fsck requires.
#[must_use]
pub fn valid(format: ObjectFormat, kind: ObjectKind, body: &[u8]) -> bool {
    match kind {
        ObjectKind::Commit => RawCommit::parse(body).is_some_and(|commit| {
            commit.tree.format() == format
                && commit
                    .parents
                    .iter()
                    .all(|parent| parent.format() == format)
        }),
        ObjectKind::Tree => valid_tree(format, body),
        ObjectKind::Blob => true,
        ObjectKind::Tag => RawTag::parse(body).is_some_and(|tag| tag.object.format() == format),
    }
}

/// The objects `body` links to and the kind each must have. Gitlinks name commits in other
/// repositories, so they are left out.
///
/// # Errors
///
/// [`Error::Invalid`] if `body` doesn't parse as `kind`.
pub fn links(
    format: ObjectFormat,
    kind: ObjectKind,
    body: &[u8],
) -> Result<Vec<(Oid, ObjectKind)>> {
    Links::new(format, kind, body)?.collect()
}

/// [`links`] one at a time, so a large tree's needn't be held at once.
#[derive(Debug)]
pub(crate) enum Links<'a> {
    Tree(Entries<'a>),
    Listed(std::vec::IntoIter<(Oid, ObjectKind)>),
}

impl<'a> Links<'a> {
    /// # Errors
    ///
    /// [`Error::Invalid`] if `body` isn't a commit or tag of `kind`; a malformed tree fails
    /// where it breaks.
    pub(crate) fn new(format: ObjectFormat, kind: ObjectKind, body: &'a [u8]) -> Result<Self> {
        Ok(match kind {
            ObjectKind::Blob => Self::Listed(Vec::new().into_iter()),
            ObjectKind::Tree => Self::Tree(Entries::new(format, body)),
            ObjectKind::Commit => {
                let commit = RawCommit::parse(body).ok_or(Error::Invalid("commit"))?;
                let parents = commit.parents.into_iter();
                let links = std::iter::once((commit.tree, ObjectKind::Tree))
                    .chain(parents.map(|parent| (parent, ObjectKind::Commit)));
                Self::Listed(links.collect::<Vec<_>>().into_iter())
            }
            ObjectKind::Tag => {
                let tag = RawTag::parse(body).ok_or(Error::Invalid("tag"))?;
                Self::Listed(vec![(tag.object, tag.kind)].into_iter())
            }
        })
    }
}

impl Iterator for Links<'_> {
    type Item = Result<(Oid, ObjectKind)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Listed(links) => links.next().map(Ok),
            Self::Tree(entries) => loop {
                match entries.next()? {
                    None => return Some(Err(Error::Invalid("tree"))),
                    Some(entry) if entry.mode == TreeMode::Gitlink => {}
                    Some(entry) => return Some(Ok((entry.oid, entry.mode.kind()))),
                }
            },
        }
    }
}

/// `body` as one zlib stream, as loose objects and pack entries hold it.
#[must_use]
pub fn compress(body: &[u8]) -> Vec<u8> {
    // Reused, as building one zeroes tables far larger than most objects.
    thread_local! {
        static COMPRESSOR: RefCell<deflate_turbo::Compressor> =
            RefCell::new(deflate_turbo::Compressor::new(deflate_turbo::Level::DEFAULT));
    }
    COMPRESSOR.with_borrow_mut(|c| c.compress(body, deflate_turbo::Format::Zlib))
}

/// Inflates a zlib stream that must hold exactly `size` bytes.
#[must_use]
pub fn decompress(data: &[u8], size: usize) -> Option<Vec<u8>> {
    // Reused so its fixed Huffman tables are built once per thread, not once per object.
    thread_local! {
        static DECOMPRESSOR: RefCell<deflate_turbo::Decompressor> =
            const { RefCell::new(deflate_turbo::Decompressor::new()) };
    }
    let mut body = vec![0; size];
    let written = DECOMPRESSOR
        .with_borrow_mut(|d| d.decompress_into(data, &mut body, deflate_turbo::Format::Zlib))
        .ok()?;
    (written == size).then_some(body)
}

/// The header line `name value` of a commit or tag.
fn header(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let space = line.iter().position(|byte| *byte == b' ')?;
    Some((line.get(..space)?, line.get(space.checked_add(1)?..)?))
}

/// The headers and the message, split at the first blank line. As in git's fsck, the headers
/// hold no NUL, and without a blank line the message is empty if the last header ends its line.
fn split_message(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let (headers, message) = match body.windows(2).position(|pair| pair == b"\n\n") {
        Some(split) => (body.get(..split)?, body.get(split.checked_add(2)?..)?),
        None => (body.strip_suffix(b"\n")?, &[][..]),
    };
    (!headers.contains(&0)).then_some((headers, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_parse_as_git_fsck_takes_them() {
        let id = Oid::Sha256(rand::random());
        let who = "A <a@b> 0 +0000";
        let commit = format!("tree {id}\nauthor {who}\ncommitter {who}\n");
        let tag = format!("object {id}\ntype commit\ntag v1\ntagger {who}\n");
        let mut message = vec![b'\n'];
        message.extend(rand::random::<[u8; 16]>());
        message.push(0);
        let with_message = |headers: &str| [headers.as_bytes(), &message].concat();

        assert!(Commit::parse(commit.as_bytes()).is_some_and(|commit| commit.message.is_empty()));
        assert!(Tag::parse(tag.as_bytes()).is_some());
        assert!(Commit::parse(commit.trim_end().as_bytes()).is_none());
        assert!(Tag::parse(&with_message(&tag)).is_some());
        assert!(Commit::parse(&with_message(&commit)).is_none());
    }
}
