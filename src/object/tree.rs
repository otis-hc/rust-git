use std::cmp::Ordering;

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
pub fn parse_tree(format: ObjectFormat, body: &[u8]) -> Option<Vec<TreeEntry<'_>>> {
    Entries::new(format, body).collect()
}

/// A tree's entries as [`parse_tree`] reads them, one at a time, so a large tree needn't be
/// held twice. A malformed entry comes out as `None` and ends it.
#[derive(Debug)]
pub(crate) struct Entries<'a> {
    format: ObjectFormat,
    body: &'a [u8],
}

impl<'a> Entries<'a> {
    pub(crate) const fn new(format: ObjectFormat, body: &'a [u8]) -> Self {
        Self { format, body }
    }

    fn entry(&mut self) -> Option<TreeEntry<'a>> {
        let body = self.body;
        let space = body.iter().position(|byte| *byte == b' ')?;
        let mode = TreeMode::parse(body.get(..space)?)?;
        let body = body.get(space.checked_add(1)?..)?;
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
        let body = body.get(nul.checked_add(1)?..)?;
        let (oid, body) = body.split_at_checked(self.format.oid_len())?;
        self.body = body;
        Some(TreeEntry {
            mode,
            name,
            oid: Oid::from_bytes(oid)?,
        })
    }
}

impl<'a> Iterator for Entries<'a> {
    type Item = Option<TreeEntry<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.body.is_empty() {
            return None;
        }
        let entry = self.entry();
        if entry.is_none() {
            self.body = &[];
        }
        Some(entry)
    }
}

/// Whether `body` parses as a tree in git's order with no name twice and no symlink some
/// filesystem reads as `.gitmodules`, as git's fsck requires. A file and a directory of one
/// name sort apart, so order alone doesn't rule out repeats, which could make a checkout or
/// archive write through a symlink.
pub(crate) fn valid_tree(format: ObjectFormat, body: &[u8]) -> bool {
    let mut previous: Option<TreeEntry<'_>> = None;
    // Files a later directory could repeat, as git's fsck tracks them: as directories, to
    // compare as one would, and each a prefix of the next. Most trees hold one at a time.
    let mut files: Vec<TreeEntry<'_>> = Vec::new();
    for entry in Entries::new(format, body) {
        let Some(entry) = entry else { return false };
        if previous.is_some_and(|previous| previous.git_cmp(&entry) != Ordering::Less)
            || gitmodules_symlink(&entry)
        {
            return false;
        }
        while files
            .last()
            .is_some_and(|file| entry.git_cmp(file) == Ordering::Greater)
        {
            files.pop();
        }
        if entry.mode != TreeMode::Tree {
            files.push(TreeEntry {
                mode: TreeMode::Tree,
                ..entry
            });
        } else if files.last().is_some_and(|file| file.name == entry.name) {
            return false;
        }
        previous = Some(entry);
    }
    true
}

/// Code points HFS+ ignores in names, per git's `next_hfs_char`.
const HFS_IGNORED: [char; 16] = [
    '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
    '\u{202e}', '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}', '\u{206e}', '\u{206f}', '\u{feff}',
];

/// Git's `is_hfs_dotgit`, and `is_ntfs_dotgit` on each `\`-separated part, as its fsck checks.
fn is_dotgit(name: &[u8]) -> bool {
    is_hfs_dot(name, ".git") || name.split(|byte| *byte == b'\\').any(is_ntfs_dotgit)
}

/// Whether `entry` is a symlink some filesystem reads as `.gitmodules`, which git's fsck
/// refuses (`gitmodulesSymlink`): old clients follow it out of the checkout. As there, NTFS
/// names are the whole name and what follows each `\`.
fn gitmodules_symlink(entry: &TreeEntry<'_>) -> bool {
    fn after_backslash<'a>(part: &&'a [u8]) -> Option<&'a [u8]> {
        let at = part.iter().position(|byte| *byte == b'\\')?;
        part.get(at.checked_add(1)?..)
    }
    entry.mode == TreeMode::Symlink
        && (is_hfs_dot(entry.name, ".gitmodules")
            || std::iter::successors(Some(entry.name), after_backslash)
                .any(|part| is_ntfs_dot(part, b"gitmodules", b"gi7eba")))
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
    rest.is_some_and(ntfs_tail)
}

/// Git's `is_ntfs_dot_generic`: `.` and `name`, its first six characters then `~1` to `~4`, or
/// eight characters of a fallback short name: a prefix of `short` up to its sixth character,
/// `~`, then digits not starting with `0`. Any case, then [`ntfs_tail`].
fn is_ntfs_dot(part: &[u8], name: &[u8], short: &[u8]) -> bool {
    fn strip<'a>(part: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
        part.split_at_checked(prefix.len())
            .filter(|(head, _)| head.eq_ignore_ascii_case(prefix))
            .map(|(_, rest)| rest)
    }
    if let Some(rest) = part.strip_prefix(b".").and_then(|rest| strip(rest, name)) {
        return ntfs_tail(rest);
    }
    if let Some([b'~', b'1'..=b'4', rest @ ..]) = name.get(..6).and_then(|six| strip(part, six)) {
        return ntfs_tail(rest);
    }
    let Some((head, rest)) = part.split_at_checked(8) else {
        return false;
    };
    let Some(tilde) = head
        .iter()
        .position(|byte| *byte == b'~')
        .filter(|at| *at <= 6)
    else {
        return false;
    };
    let (prefix, digits) = head.split_at(tilde);
    short
        .get(..tilde)
        .is_some_and(|want| prefix.eq_ignore_ascii_case(want))
        && matches!(digits, [b'~', b'1'..=b'9', more @ ..] if more.iter().all(u8::is_ascii_digit))
        && ntfs_tail(rest)
}

/// Only dots and spaces up to the end or a `:` stream, which NTFS drops from a name.
fn ntfs_tail(rest: &[u8]) -> bool {
    rest.split(|byte| *byte == b':')
        .next()
        .is_some_and(|rest| rest.iter().all(|byte| matches!(byte, b'.' | b' ')))
}

/// Git's `is_hfs_dot_generic`: `dotted` in any ASCII case once ignored code points are dropped.
/// Malformed UTF-8 ends the name, as it does for git.
fn is_hfs_dot(name: &[u8], dotted: &str) -> bool {
    let valid = name.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    let mut chars = valid.chars().filter(|char| !HFS_IGNORED.contains(char));
    dotted.chars().all(|want| {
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn streamed_checks_match_sorting_and_a_name_set() {
        const MODES: [TreeMode; 4] = [
            TreeMode::Tree,
            TreeMode::Regular,
            TreeMode::Symlink,
            TreeMode::Gitlink,
        ];
        // Few short names, so files and directories of one name meet with others between.
        let name = || -> Vec<u8> {
            let len = rand::random_range(1..4);
            (0..len)
                .map(|_| {
                    b"a-.0"
                        .get(rand::random_range(0..4))
                        .copied()
                        .unwrap_or(b'a')
                })
                .collect()
        };
        let mut rejected = 0;
        for _ in 0..20_000 {
            let names: Vec<Vec<u8>> = (0..rand::random_range(0..8)).map(|_| name()).collect();
            let mut entries: Vec<TreeEntry<'_>> = names
                .iter()
                .map(|name| TreeEntry {
                    mode: MODES
                        .get(rand::random_range(0..4))
                        .copied()
                        .unwrap_or(TreeMode::Tree),
                    name,
                    oid: Oid::Sha1(rand::random()),
                })
                .collect();
            if rand::random() {
                entries.sort_by(TreeEntry::git_cmp);
            }
            let mut body = Vec::new();
            for entry in &entries {
                body.extend_from_slice(entry.mode.stored().as_bytes());
                body.push(b' ');
                body.extend_from_slice(entry.name);
                body.push(0);
                body.extend_from_slice(entry.oid.as_bytes());
            }
            let expected = parse_tree(ObjectFormat::Sha1, &body).is_some_and(|entries| {
                let mut names = HashSet::new();
                entries
                    .windows(2)
                    .all(|pair| matches!(pair, [a, b] if a.git_cmp(b) == Ordering::Less))
                    && entries.iter().all(|entry| names.insert(entry.name))
                    && !entries.iter().any(gitmodules_symlink)
            });
            assert_eq!(
                valid_tree(ObjectFormat::Sha1, &body),
                expected,
                "{entries:?}"
            );
            rejected += usize::from(!expected);
        }
        assert!(rejected > 0);
    }
}
