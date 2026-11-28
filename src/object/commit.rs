use std::fmt::Write as _;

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
        let (headers, message) = split_message(body)?;
        let mut lines = headers.split(|byte| *byte == b'\n').peekable();
        let tree = Oid::from_hex(lines.next()?.strip_prefix(b"tree ")?)?;
        let mut parents = Vec::new();
        while let Some(parent) = lines.next_if(|line| line.starts_with(b"parent ")) {
            parents.push(Oid::from_hex(parent.strip_prefix(b"parent ")?)?);
        }
        let author = Identity::parse(lines.next()?.strip_prefix(b"author ")?)?;
        let committer = Identity::parse(lines.next()?.strip_prefix(b"committer ")?)?;
        // Continuation lines of multi-line headers such as `gpgsig` start with a space.
        if !lines.all(|line| line.starts_with(b" ") || header(line).is_some()) {
            return None;
        }
        Some(Self {
            tree,
            parents,
            author,
            committer,
            message: String::from_utf8_lossy(message).into_owned(),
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
