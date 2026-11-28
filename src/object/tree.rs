use std::cmp::Ordering;
use std::collections::HashSet;

use super::ObjectKind;
use crate::{ObjectFormat, Oid};

/// What a tree entry is.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TreeMode {
    /// A subdirectory.
    Tree,
    /// A plain file.
    Regular,
    /// An executable file.
    Executable,
    /// A symbolic link; the blob holds its target.
    Symlink,
    /// A submodule commit, which lives in another repository.
    Gitlink,
}

impl TreeMode {
    /// The mode as `git ls-tree` prints it.
    #[must_use]
    pub const fn octal(self) -> &'static str {
        match self {
            Self::Tree => "040000",
            Self::Regular => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
            Self::Gitlink => "160000",
        }
    }

    /// The mode as tree objects store it, without `octal`'s leading zero.
    #[must_use]
    pub const fn stored(self) -> &'static str {
        match self {
            Self::Tree => "40000",
            mode => mode.octal(),
        }
    }

    /// The kind of object the entry points at.
    #[must_use]
    pub const fn kind(self) -> ObjectKind {
        match self {
            Self::Tree => ObjectKind::Tree,
            Self::Gitlink => ObjectKind::Commit,
            Self::Regular | Self::Executable | Self::Symlink => ObjectKind::Blob,
        }
    }

    const fn parse(mode: &[u8]) -> Option<Self> {
        match mode {
            b"40000" | b"040000" => Some(Self::Tree),
            // Very old git wrote group-writable files as 100664.
            b"100644" | b"100664" => Some(Self::Regular),
            b"100755" => Some(Self::Executable),
            b"120000" => Some(Self::Symlink),
            b"160000" => Some(Self::Gitlink),
            _ => None,
        }
    }
}

/// One entry of a tree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TreeEntry<'a> {
    /// What it is.
    pub mode: TreeMode,
    /// Its name: one path component, never empty, `.`, `..`, containing `/`, or `.git` as any
    /// filesystem may read it.
    pub name: &'a [u8],
    /// The object it points at.
    pub oid: Oid,
}

impl TreeEntry<'_> {
    /// Git's tree order, which sorts a directory as if its name ended in `/`.
    #[must_use]
    pub fn git_cmp(&self, other: &Self) -> Ordering {
        let key = |entry: &Self| {
            let slash: &[u8] = if entry.mode == TreeMode::Tree {
                b"/"
            } else {
                b""
            };
            entry.name.iter().chain(slash)
        };
        key(self).cmp(key(other))
    }
}

/// Parses a tree's body, whose ids are `format` wide.
///
/// Returns `None` for unknown modes and for names that could escape a checkout or write into
/// its `.git`: in any case, as NTFS or HFS+ aliases it, or after a `\`, which Windows splits
/// paths at.
#[must_use]
pub fn parse_tree(format: ObjectFormat, mut body: &[u8]) -> Option<Vec<TreeEntry<'_>>> {
    let mut entries = Vec::new();
    while !body.is_empty() {
        let space = body.iter().position(|byte| *byte == b' ')?;
        let mode = TreeMode::parse(body.get(..space)?)?;
        body = body.get(space.checked_add(1)?..)?;
        let nul = body.iter().position(|byte| *byte == 0)?;
        let name = body.get(..nul)?;
        if name.is_empty()
            || name == b"."
            || name == b".."
            || name.contains(&b'/')
            || is_dotgit(name)
        {
            return None;
        }
        body = body.get(nul.checked_add(1)?..)?;
        let oid = Oid::from_bytes(body.get(..format.oid_len())?)?;
        body = body.get(format.oid_len()..)?;
        entries.push(TreeEntry { mode, name, oid });
    }
    Some(entries)
}

/// Whether `entries` are in git's order with no name twice, as git's fsck requires. A file and
/// a directory of one name sort apart, so order alone doesn't rule out repeats, which could
/// make a checkout or archive write through a symlink.
pub(crate) fn canonical(entries: &[TreeEntry<'_>]) -> bool {
    let mut names = HashSet::with_capacity(entries.len());
    entries
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if a.git_cmp(b) == Ordering::Less))
        && entries.iter().all(|entry| names.insert(entry.name))
}

/// Code points HFS+ ignores in names, per git's `next_hfs_char`.
const HFS_IGNORED: [char; 16] = [
    '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
    '\u{202e}', '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}', '\u{206e}', '\u{206f}', '\u{feff}',
];

/// Git's `is_hfs_dotgit`, and `is_ntfs_dotgit` on each `\`-separated part, as its fsck checks.
fn is_dotgit(name: &[u8]) -> bool {
    is_hfs_dotgit(name) || name.split(|byte| *byte == b'\\').any(is_ntfs_dotgit)
}

/// `.git` or its `git~1` short name, then only dots and spaces up to the end or a `:` stream.
fn is_ntfs_dotgit(part: &[u8]) -> bool {
    fn git(part: &[u8]) -> Option<&[u8]> {
        part.split_at_checked(3)
            .filter(|(git, _)| git.eq_ignore_ascii_case(b"git"))
            .map(|(_, rest)| rest)
    }
    let short_name = || git(part).and_then(|rest| rest.strip_prefix(b"~1"));
    let rest = part.strip_prefix(b".").map_or_else(short_name, git);
    rest.and_then(|rest| rest.split(|byte| *byte == b':').next())
        .is_some_and(|rest| rest.iter().all(|byte| matches!(byte, b'.' | b' ')))
}

/// `.git` in any ASCII case once ignored code points are dropped. Malformed UTF-8 ends the name,
/// as it does for git.
fn is_hfs_dotgit(name: &[u8]) -> bool {
    let valid = name.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    let mut chars = valid.chars().filter(|char| !HFS_IGNORED.contains(char));
    ".git".chars().all(|want| {
        chars
            .next()
            .is_some_and(|char| char.eq_ignore_ascii_case(&want))
    }) && chars.next().is_none()
}

/// The canonical body of a tree holding `entries`, in git's order.
///
/// ```
/// use rust_git::object::{TreeEntry, TreeMode, encode_tree, parse_tree};
/// use rust_git::ObjectFormat;
///
/// let blob = ObjectFormat::Sha1.null();
/// let entries = [
///     TreeEntry { mode: TreeMode::Regular, name: b"b", oid: blob },
///     TreeEntry { mode: TreeMode::Executable, name: b"a", oid: blob },
/// ];
/// let body = encode_tree(&entries);
/// assert_eq!(parse_tree(ObjectFormat::Sha1, &body).unwrap()[0].name, b"a");
/// ```
#[must_use]
pub fn encode_tree(entries: &[TreeEntry<'_>]) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(TreeEntry::git_cmp);
    let mut body = Vec::new();
    for entry in sorted {
        body.extend_from_slice(entry.mode.stored().as_bytes());
        body.push(b' ');
        body.extend_from_slice(entry.name);
        body.push(0);
        body.extend_from_slice(entry.oid.as_bytes());
    }
    body
}
