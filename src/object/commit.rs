use std::fmt::Write as _;

use super::identity::RawIdentity;
use super::{Identity, header, split_message};
use crate::Oid;

/// A parsed commit. Headers after these (`gpgsig`, `encoding`, `mergetag`) are skipped.
///
/// ```
/// use rust_git::object::{Commit, Identity};
/// use rust_git::ObjectFormat;
///
/// let me = Identity { name: "A U Thor".into(), email: "a@example.com".into(), time: 0, offset: 60 };
/// let commit = Commit {
///     tree: ObjectFormat::Sha256.null(),
///     parents: Vec::new(),
///     author: me.clone(),
///     committer: me,
///     message: "first\n".into(),
/// };
/// assert_eq!(Commit::parse(&commit.to_bytes()), Some(commit));
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Commit {
    /// The root tree.
    pub tree: Oid,
    /// The parents, first parent first.
    pub parents: Vec<Oid>,
    /// Who wrote the change.
    pub author: Identity,
    /// Who committed it; its time is the commit's time.
    pub committer: Identity,
    /// Everything after the headers, lossily decoded as UTF-8.
    pub message: String,
}

impl Commit {
    /// Parses a commit's body, whose headers must start `tree`, `parent`s, `author`,
    /// `committer`, in git's order, so history reads as git reads it.
    #[must_use]
    pub fn parse(body: &[u8]) -> Option<Self> {
        let raw = RawCommit::parse(body)?;
        Some(Self {
            tree: raw.tree,
            parents: raw.parents,
            author: raw.author.decode(),
            committer: raw.committer.decode(),
            message: String::from_utf8_lossy(raw.message).into_owned(),
        })
    }

    /// The message's first line.
    #[must_use]
    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or_default()
    }

    /// The canonical body, ready for [`hash`](super::hash).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = format!("tree {}\n", self.tree);
        for parent in &self.parents {
            let _ = writeln!(out, "parent {parent}");
        }
        let _ = write!(
            out,
            "author {}\ncommitter {}\n\n{}",
            self.author, self.committer, self.message
        );
        out.into_bytes()
    }
}

/// A [`Commit`] whose text stays in the body, so checking or walking one copies none of it.
pub(crate) struct RawCommit<'a> {
    pub(crate) tree: Oid,
    pub(crate) parents: Vec<Oid>,
    author: RawIdentity<'a>,
    pub(crate) committer: RawIdentity<'a>,
    message: &'a [u8],
}

impl<'a> RawCommit<'a> {
    pub(crate) fn parse(body: &'a [u8]) -> Option<Self> {
        // Git's fsck refuses a NUL anywhere in a commit, message included.
        if body.contains(&0) {
            return None;
        }
        let (headers, message) = split_message(body)?;
        let mut lines = headers.split(|byte| *byte == b'\n').peekable();
        let tree = Oid::from_hex(lines.next()?.strip_prefix(b"tree ")?)?;
        let mut parents = Vec::new();
        while let Some(parent) = lines.next_if(|line| line.starts_with(b"parent ")) {
            parents.push(Oid::from_hex(parent.strip_prefix(b"parent ")?)?);
        }
        let author = RawIdentity::parse(lines.next()?.strip_prefix(b"author ")?)?;
        let committer = RawIdentity::parse(lines.next()?.strip_prefix(b"committer ")?)?;
        // Continuation lines of multi-line headers such as `gpgsig` start with a space.
        if !lines.all(|line| line.starts_with(b" ") || header(line).is_some()) {
            return None;
        }
        Some(Self {
            tree,
            parents,
            author,
            committer,
            message,
        })
    }
}

/// `body`, a commit, on `tree` and `parents` and committed by `committer`, keeping every other
/// header and the message byte for byte. Signatures are dropped, as they no longer match.
pub(crate) fn rewrite(
    body: &[u8],
    tree: Oid,
    parents: &[Oid],
    committer: &Identity,
) -> Option<Vec<u8>> {
    let (headers, message) = split_message(body)?;
    let mut out = format!("tree {tree}\n");
    for parent in parents {
        let _ = writeln!(out, "parent {parent}");
    }
    let mut out = out.into_bytes();
    let mut dropping = false;
    for line in headers.split(|byte| *byte == b'\n') {
        // Continuation lines belong to the header before them.
        if !line.starts_with(b" ") {
            let (name, _) = header(line)?;
            dropping = matches!(
                name,
                b"tree" | b"parent" | b"committer" | b"gpgsig" | b"gpgsig-sha256" | b"mergetag"
            );
            if name == b"committer" {
                out.extend_from_slice(format!("committer {committer}\n").as_bytes());
            }
        }
        if !dropping {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    out.push(b'\n');
    out.extend_from_slice(message);
    Some(out)
}
