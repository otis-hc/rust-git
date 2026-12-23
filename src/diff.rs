//! Differences between trees and between files, as `git diff` shows them.
//!
//! Line diffs use Myers' algorithm in linear space, so they are minimal unless the inputs are
//! large and very different; a merge, rebase or blame diffing many files shares one bound on
//! that cost. Renames are found only when a file moves unchanged.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::ops::Range;

use crate::object::{Entries, ObjectKind, TreeMode};
use crate::store::Store;
use crate::{Error, Oid, Result, walk};

/// What one line of a hunk does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineKind {
    /// Unchanged, shown for context.
    Context,
    /// Only in the old file.
    Delete,
    /// Only in the new file.
    Insert,
}

/// A run of changed lines and the context around them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hunk<'a> {
    /// The old file's lines it covers, from 0.
    pub old: Range<usize>,
    /// The new file's lines it covers, from 0.
    pub new: Range<usize>,
    /// Its lines, each with its line break when it has one.
    pub lines: Vec<(LineKind, &'a [u8])>,
}

impl Hunk<'_> {
    /// The `@@ -1,3 +1,4 @@` line that opens the hunk in a patch.
    #[must_use]
    pub fn header(&self) -> String {
        let range = |lines: &Range<usize>| match lines.len() {
            // An empty side names the line it follows.
            0 => format!("{},0", lines.start),
            1 => lines.start.saturating_add(1).to_string(),
            len => format!("{},{len}", lines.start.saturating_add(1)),
        };
        format!("@@ -{} +{} @@", range(&self.old), range(&self.new))
    }
}

/// The lines of `text`, each keeping its line break.
#[must_use]
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|byte| *byte == b'\n').collect()
}

/// Whether Git would treat `body` as binary: it has a NUL in its first 8000 bytes.
#[must_use]
pub fn is_binary(body: &[u8]) -> bool {
    body.iter().take(8000).any(|byte| *byte == 0)
}

/// Whether `body` has more than [`MAX_LINES`] lines.
pub(crate) fn has_too_many_lines(body: &[u8]) -> bool {
    let mut lines = body.split_inclusive(|byte| *byte == b'\n');
    // Most files are too small to need counting.
    body.len() > MAX_LINES && lines.nth(MAX_LINES).is_some()
}

/// The hunks that turn `old` into `new`, with `context` unchanged lines around each change;
/// changes closer than twice that share a hunk.
///
/// Inputs of nothing but line breaks take about 60 times their size in memory, so bound the
/// size of files a peer can have you diff.
///
/// ```
/// use rust_git::diff::{LineKind, hunks};
///
/// let hunks = hunks(b"a\nb\nc\n", b"a\nB\nc\n", 3);
/// assert_eq!(hunks.len(), 1);
/// assert_eq!(hunks[0].header(), "@@ -1,3 +1,3 @@");
/// assert_eq!(hunks[0].lines[1], (LineKind::Delete, &b"b\n"[..]));
/// ```
#[must_use]
pub fn hunks<'a>(old: &'a [u8], new: &'a [u8], context: usize) -> Vec<Hunk<'a>> {
    let (old, new) = (lines(old), lines(new));
    let ops = edits(&old, &new);
    let gap = context.saturating_mul(2);
    let mut spans: Vec<Range<usize>> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        if *op == LineKind::Context {
            continue;
        }
        match spans.last_mut() {
            Some(span) if index.saturating_sub(span.end) <= gap => {
                span.end = index.saturating_add(1);
            }
            _ => spans.push(index..index.saturating_add(1)),
        }
    }
    // Where the last hunk ended: its op, and its line in the old and new files.
    let (mut at, mut i, mut j) = (0usize, 0usize, 0usize);
    let mut hunks = Vec::with_capacity(spans.len());
    for span in spans {
        let start = span.start.saturating_sub(context);
        let end = span.end.saturating_add(context).min(ops.len());
        // Only context lies between hunks.
        let skipped = start.saturating_sub(at);
        (at, i, j) = (end, i.saturating_add(skipped), j.saturating_add(skipped));
        let (old_start, new_start) = (i, j);
        let mut lines = Vec::with_capacity(end.saturating_sub(start));
        for op in ops.get(start..end).unwrap_or_default() {
            let line = if *op == LineKind::Insert {
                new.get(j)
            } else {
                old.get(i)
            };
            lines.extend(line.map(|line| (*op, *line)));
            i = i.saturating_add(usize::from(*op != LineKind::Insert));
            j = j.saturating_add(usize::from(*op != LineKind::Delete));
        }
        hunks.push(Hunk {
            old: old_start..i,
            new: new_start..j,
            lines,
        });
    }
    hunks
}

/// Myers steps an edit script may take per byte of input, plus a floor once per operation,
/// before the search for the shortest one stops and what is left shows as deleted and
/// inserted. Without a bound, large unrelated inputs take time quadratic in their length.
/// Counted in bytes, as a peer gets lines of one byte almost for free.
const COST_PER_BYTE: usize = 2;
pub(crate) const MIN_COST: usize = 1 << 24;

/// The most lines a file is merged or blamed with. Each costs up to 60 bytes of memory.
pub(crate) const MAX_LINES: usize = 1 << 21;

/// An edit script from `old` to `new`, one op per line, where `Context` keeps a line. It is
/// minimal unless finding that would cost more than a bound linear in the input's bytes.
#[must_use]
pub fn edits(old: &[&[u8]], new: &[&[u8]]) -> Vec<LineKind> {
    let mut budget = MIN_COST;
    edits_within(old, new, &mut budget)
}

/// [`edits`], adding its share to `budget`, which operations diffing many inputs share so
/// that [`MIN_COST`] is spent once, not per input.
pub(crate) fn edits_within(old: &[&[u8]], new: &[&[u8]], budget: &mut usize) -> Vec<LineKind> {
    let lines = old.len().saturating_add(new.len());
    let bytes = old.iter().chain(new).map(|line| line.len());
    let bytes = bytes.fold(0, usize::saturating_add);
    *budget = budget.saturating_add(bytes.saturating_mul(COST_PER_BYTE));
    let mut ops = Vec::with_capacity(lines);
    let (prefix, old, new, suffix) = trim(old, new);
    // Comparing small ids is cheaper than comparing lines.
    let mut ids = HashMap::new();
    let old = intern(&mut ids, old);
    let new = intern(&mut ids, new);
    ops.extend(std::iter::repeat_n(LineKind::Context, prefix));
    diff(&old, &new, &mut ops, budget);
    ops.extend(std::iter::repeat_n(LineKind::Context, suffix));
    ops
}

/// How many lines `a` and `b` start with in common, what is left of each, and how many they
/// end with in common.
fn trim<'a, T: PartialEq>(a: &'a [T], b: &'a [T]) -> (usize, &'a [T], &'a [T], usize) {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let a = a.get(prefix..).unwrap_or_default();
    let b = b.get(prefix..).unwrap_or_default();
    let ends = a.iter().rev().zip(b.iter().rev());
    let suffix = ends.take_while(|(x, y)| x == y).count();
    let a = a.get(..a.len().saturating_sub(suffix)).unwrap_or_default();
    let b = b.get(..b.len().saturating_sub(suffix)).unwrap_or_default();
    (prefix, a, b, suffix)
}

fn intern<'a>(ids: &mut HashMap<&'a [u8], u32>, lines: &[&'a [u8]]) -> Vec<u32> {
    lines
        .iter()
        .map(|line| {
            let next = u32::try_from(ids.len()).unwrap_or(u32::MAX);
            *ids.entry(*line).or_insert(next)
        })
        .collect()
}

fn diff(a: &[u32], b: &[u32], ops: &mut Vec<LineKind>, budget: &mut usize) {
    let (prefix, a, b, suffix) = trim(a, b);
    ops.extend(std::iter::repeat_n(LineKind::Context, prefix));
    if let Some((x, y)) = middle_snake(a, b, budget) {
        diff(
            a.get(..x).unwrap_or_default(),
            b.get(..y).unwrap_or_default(),
            ops,
            budget,
        );
        diff(
            a.get(x..).unwrap_or_default(),
            b.get(y..).unwrap_or_default(),
            ops,
            budget,
        );
    } else {
        ops.extend(std::iter::repeat_n(LineKind::Delete, a.len()));
        ops.extend(std::iter::repeat_n(LineKind::Insert, b.len()));
    }
    ops.extend(std::iter::repeat_n(LineKind::Context, suffix));
}

/// Where a shortest edit path from `a` to `b` crosses its middle, found by searching from
/// both ends at once (Myers 1986, section 4b). `None` when the path can't be split further:
/// one side is empty, they share nothing, or the search spent `budget`.
fn middle_snake(old: &[u32], new: &[u32], budget: &mut usize) -> Option<(usize, usize)> {
    if old.is_empty() || new.is_empty() {
        return None;
    }
    let signed = |len: usize| isize::try_from(len).ok();
    let (old_len, new_len) = (signed(old.len())?, signed(new.len())?);
    let max_d = old_len.strict_add(new_len).strict_add(1).strict_div(2);
    let offset = max_d;
    // Two spare slots keep `offset + 1` in range for one-line inputs.
    let len = max_d.strict_mul(2).strict_add(2);
    let mut forward = vec![-1isize; usize::try_from(len).ok()?];
    let mut backward = forward.clone();
    let get = |v: &[isize], k: isize| {
        usize::try_from(k)
            .ok()
            .and_then(|k| v.get(k))
            .copied()
            .unwrap_or(-1)
    };
    let set = |v: &mut [isize], k: isize, x: isize| {
        if let Some(slot) = usize::try_from(k).ok().and_then(|k| v.get_mut(k)) {
            *slot = x;
        }
    };
    let same = |x: isize, y: isize| {
        let old_line = usize::try_from(x).ok().and_then(|x| old.get(x));
        old_line.is_some() && old_line == usize::try_from(y).ok().and_then(|y| new.get(y))
    };
    set(&mut forward, offset.strict_add(1), 0);
    set(&mut backward, offset.strict_add(1), 0);
    let delta = old_len.strict_sub(new_len);
    let odd = delta.rem_euclid(2) == 1;
    let (mut k1_start, mut k1_end, mut k2_start, mut k2_end) = (0isize, 0isize, 0isize, 0isize);
    for d in 0..max_d {
        for k1 in (d.strict_neg().strict_add(k1_start)..=d.strict_sub(k1_end)).step_by(2) {
            *budget = budget.checked_sub(1)?;
            let at = offset.strict_add(k1);
            let mut x = if k1 == d.strict_neg()
                || (k1 != d && get(&forward, at.strict_sub(1)) < get(&forward, at.strict_add(1)))
            {
                get(&forward, at.strict_add(1))
            } else {
                get(&forward, at.strict_sub(1)).strict_add(1)
            };
            let mut y = x.strict_sub(k1);
            while x < old_len && y < new_len && same(x, y) {
                *budget = budget.checked_sub(1)?;
                x = x.strict_add(1);
                y = y.strict_add(1);
            }
            set(&mut forward, at, x);
            if x > old_len {
                k1_end = k1_end.strict_add(2);
            } else if y > new_len {
                k1_start = k1_start.strict_add(2);
            } else if odd {
                let back = get(&backward, offset.strict_add(delta).strict_sub(k1));
                if back != -1 && x >= old_len.strict_sub(back) {
                    return split(old, new, x, y);
                }
            }
        }
        for k2 in (d.strict_neg().strict_add(k2_start)..=d.strict_sub(k2_end)).step_by(2) {
            *budget = budget.checked_sub(1)?;
            let at = offset.strict_add(k2);
            let mut x = if k2 == d.strict_neg()
                || (k2 != d && get(&backward, at.strict_sub(1)) < get(&backward, at.strict_add(1)))
            {
                get(&backward, at.strict_add(1))
            } else {
                get(&backward, at.strict_sub(1)).strict_add(1)
            };
            let mut y = x.strict_sub(k2);
            while x < old_len
                && y < new_len
                && same(
                    old_len.strict_sub(x).strict_sub(1),
                    new_len.strict_sub(y).strict_sub(1),
                )
            {
                *budget = budget.checked_sub(1)?;
                x = x.strict_add(1);
                y = y.strict_add(1);
            }
            set(&mut backward, at, x);
            if x > old_len {
                k2_end = k2_end.strict_add(2);
            } else if y > new_len {
                k2_start = k2_start.strict_add(2);
            } else if !odd {
                let k1_at = offset.strict_add(delta).strict_sub(k2);
                let x1 = get(&forward, k1_at);
                if x1 != -1 && x1 >= old_len.strict_sub(x) {
                    let y1 = offset.strict_add(x1).strict_sub(k1_at);
                    return split(old, new, x1, y1);
                }
            }
        }
    }
    None
}

/// A split strictly inside the inputs, so the recursion always shrinks.
fn split(a: &[u32], b: &[u32], x: isize, y: isize) -> Option<(usize, usize)> {
    let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
    let whole = (x == 0 && y == 0) || (x == a.len() && y == b.len());
    (!whole && x <= a.len() && y <= b.len()).then_some((x, y))
}

/// A file that differs between two trees.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    /// Its path in the new tree, or the old one if it was deleted. Git names are bytes, not
    /// necessarily UTF-8.
    pub path: Vec<u8>,
    /// Its path in the old tree, when it was renamed.
    pub old_path: Option<Vec<u8>>,
    /// Its blob and mode in the old tree; `None` if added.
    pub old: Option<(Oid, TreeMode)>,
    /// Its blob and mode in the new tree; `None` if deleted.
    pub new: Option<(Oid, TreeMode)>,
}

/// The files that differ from `old` to `new`, sorted by path; `None` stands for an empty tree,
/// as a root commit's parent. Unchanged files that moved come back as renames; submodules are
/// left out.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` tree entries or a GiB of paths, and backend failures and
/// corrupt trees.
pub async fn trees<S: Store + Sync>(
    store: &S,
    old: Option<Oid>,
    new: Option<Oid>,
    limit: usize,
) -> Result<Vec<FileChange>> {
    changes(store, old, new, limit, false).await
}

/// [`trees`], with submodules counted as files if `submodules`.
pub(crate) async fn changes<S: Store + Sync>(
    store: &S,
    old: Option<Oid>,
    new: Option<Oid>,
    limit: usize,
    submodules: bool,
) -> Result<Vec<FileChange>> {
    type Side = Option<(Oid, TreeMode)>;
    async fn tree_body<S: Store + Sync>(store: &S, tree: Option<Oid>) -> Result<Vec<u8>> {
        match tree {
            Some(tree) => walk::read_kind(store, tree, ObjectKind::Tree).await,
            None => Ok(Vec::new()),
        }
    }
    let only = |entry: Side, tree: bool| {
        entry.filter(|(_, mode)| {
            (*mode == TreeMode::Tree) == tree && (submodules || *mode != TreeMode::Gitlink)
        })
    };

    let mut changes = Vec::new();
    let mut visited = 0usize;
    let mut budget = walk::MAX_PATH_BYTES;
    let mut stack = vec![(Vec::new(), old, new)];
    while let Some((prefix, old, new)) = stack.pop() {
        if old == new {
            continue;
        }
        let (old_body, new_body) = (tree_body(store, old).await?, tree_body(store, new).await?);
        let mut entries: BTreeMap<&[u8], [Side; 2]> = BTreeMap::new();
        for (side, body) in [&old_body, &new_body].into_iter().enumerate() {
            for entry in Entries::new(store.format(), body) {
                let entry = entry.ok_or(Error::Corrupt("tree"))?;
                visited = visited.saturating_add(1);
                if visited > limit {
                    return Err(Error::TooLarge("tree"));
                }
                if let Some(slot) = entries.entry(entry.name).or_default().get_mut(side) {
                    *slot = Some((entry.oid, entry.mode));
                }
            }
        }
        for (name, [old, new]) in entries {
            if old == new {
                continue;
            }
            let path = walk::join_path(&[&prefix, name], &mut budget)?;
            let (old_tree, new_tree) = (only(old, true), only(new, true));
            if old_tree != new_tree {
                stack.push((
                    walk::join_path(&[&path, b"/"], &mut budget)?,
                    old_tree.map(|(oid, _)| oid),
                    new_tree.map(|(oid, _)| oid),
                ));
            }
            let (old_file, new_file) = (only(old, false), only(new, false));
            if old_file != new_file {
                changes.push(FileChange {
                    path,
                    old_path: None,
                    old: old_file,
                    new: new_file,
                });
            }
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(pair_renames(changes))
}

/// Folds each deletion into an addition of the same blob and mode.
fn pair_renames(changes: Vec<FileChange>) -> Vec<FileChange> {
    let mut deleted: HashMap<(Oid, TreeMode), Vec<usize>> = HashMap::new();
    for (index, change) in changes.iter().enumerate().rev() {
        if let (Some(old), None) = (change.old, change.new) {
            deleted.entry(old).or_default().push(index);
        }
    }
    let mut renamed_from = vec![None; changes.len()];
    let mut consumed = vec![false; changes.len()];
    for (index, change) in changes.iter().enumerate() {
        if let (None, Some(new)) = (change.old, change.new)
            && let Some(from) = deleted.get_mut(&new).and_then(Vec::pop)
        {
            if let Some(slot) = renamed_from.get_mut(index) {
                *slot = Some(from);
            }
            if let Some(slot) = consumed.get_mut(from) {
                *slot = true;
            }
        }
    }
    let old_paths: Vec<Vec<u8>> = changes.iter().map(|change| change.path.clone()).collect();
    changes
        .into_iter()
        .zip(renamed_from.into_iter().zip(consumed))
        .filter(|(_, (_, consumed))| !consumed)
        .map(|(mut change, (from, _))| {
            if let Some(from) = from {
                change.old = change.new;
                change.old_path = old_paths.get(from).cloned();
            }
            change
        })
        .collect()
}

/// One file's part of a `git diff` patch, with `context` lines around each change. `old` and
/// `new` are the bodies of [`FileChange::old`] and [`FileChange::new`], empty when absent.
///
/// The output applies with `git apply`; binary files are only named, as without `--binary`.
#[must_use]
pub fn patch(change: &FileChange, old: &[u8], new: &[u8], context: usize) -> Vec<u8> {
    let old_path = change.old_path.as_deref().unwrap_or(&change.path);
    let (a, b) = (quote("a/", old_path), quote("b/", &change.path));
    let mut out = Vec::new();
    let mut line = |text: String| {
        out.extend_from_slice(text.as_bytes());
        out.push(b'\n');
    };
    line(format!("diff --git {a} {b}"));
    match (change.old, change.new) {
        (None, Some((oid, mode))) => {
            line(format!("new file mode {}", mode.octal()));
            line(format!("index {}..{oid}", oid.format().null()));
        }
        (Some((oid, mode)), None) => {
            line(format!("deleted file mode {}", mode.octal()));
            line(format!("index {oid}..{}", oid.format().null()));
        }
        (Some((old_oid, old_mode)), Some((new_oid, new_mode))) => {
            if change.old_path.is_some() {
                line("similarity index 100%".to_owned());
                line(format!("rename from {}", quote("", old_path)));
                line(format!("rename to {}", quote("", &change.path)));
            }
            if old_mode != new_mode {
                line(format!("old mode {}", old_mode.octal()));
                line(format!("new mode {}", new_mode.octal()));
            }
            if old_oid != new_oid {
                let mode = if old_mode == new_mode {
                    format!(" {}", new_mode.octal())
                } else {
                    String::new()
                };
                line(format!("index {old_oid}..{new_oid}{mode}"));
            }
        }
        (None, None) => {}
    }
    if change.old.map(|(oid, _)| oid) == change.new.map(|(oid, _)| oid) {
        return out;
    }
    let side = |present: bool, path: String| {
        if present {
            path
        } else {
            "/dev/null".to_owned()
        }
    };
    let (from, to) = (side(change.old.is_some(), a), side(change.new.is_some(), b));
    if is_binary(old) || is_binary(new) {
        line(format!("Binary files {from} and {to} differ"));
        return out;
    }
    line(format!("--- {from}"));
    line(format!("+++ {to}"));
    for hunk in hunks(old, new, context) {
        out.extend_from_slice(hunk.header().as_bytes());
        out.push(b'\n');
        for (kind, text) in hunk.lines {
            out.push(match kind {
                LineKind::Context => b' ',
                LineKind::Delete => b'-',
                LineKind::Insert => b'+',
            });
            out.extend_from_slice(text);
            if !text.ends_with(b"\n") {
                out.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// `prefix` and `path` as patch headers name them: C-quoted, as git writes them by default,
/// when `path` holds a byte outside printable ASCII, `"` or `\`, so no name can break a header
/// line.
fn quote(prefix: &str, path: &[u8]) -> String {
    let plain = |byte: u8| matches!(byte, b' '..=b'~') && !matches!(byte, b'"' | b'\\');
    let mut quoted = String::from(prefix);
    for &byte in path {
        match byte {
            b'\x07' => quoted.push_str("\\a"),
            b'\x08' => quoted.push_str("\\b"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\x0b' => quoted.push_str("\\v"),
            b'\x0c' => quoted.push_str("\\f"),
            b'\r' => quoted.push_str("\\r"),
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            byte if plain(byte) => quoted.push(char::from(byte)),
            byte => {
                let _ = write!(quoted, "\\{byte:03o}");
            }
        }
    }
    if path.iter().all(|byte| plain(*byte)) {
        quoted
    } else {
        format!("\"{quoted}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcs(a: &[&[u8]], b: &[&[u8]]) -> usize {
        let mut row = vec![0usize; b.len().saturating_add(1)];
        for x in a {
            let mut diagonal = 0usize;
            for (j, y) in b.iter().enumerate() {
                let above = row.get(j.saturating_add(1)).copied().unwrap_or_default();
                let left = row.get(j).copied().unwrap_or_default();
                let best = if x == y {
                    diagonal.saturating_add(1)
                } else {
                    above.max(left)
                };
                diagonal = above;
                if let Some(cell) = row.get_mut(j.saturating_add(1)) {
                    *cell = best;
                }
            }
        }
        row.last().copied().unwrap_or_default()
    }

    #[test]
    fn edit_scripts_are_minimal_and_rebuild_the_new_side() {
        for _ in 0..500 {
            let text = |len| -> Vec<u8> {
                (0..len)
                    .flat_map(|_| [b'a'.saturating_add(rand::random_range(0..4)), b'\n'])
                    .collect()
            };
            let (old, new) = (
                text(rand::random_range(0..40)),
                text(rand::random_range(0..40)),
            );
            let (old_lines, new_lines) = (lines(&old), lines(&new));
            let ops = edits(&old_lines, &new_lines);
            let changed = ops.iter().filter(|op| **op != LineKind::Context).count();
            let common = lcs(&old_lines, &new_lines);
            assert_eq!(
                changed,
                old_lines
                    .len()
                    .saturating_add(new_lines.len())
                    .saturating_sub(common.saturating_mul(2))
            );

            assert_eq!(rebuild(&old_lines, &new_lines, &ops), new);
        }
    }

    #[test]
    fn edit_scripts_of_large_similar_inputs_stop_at_the_budget() {
        let text = || -> Vec<u8> {
            (0..50_000)
                .flat_map(|_| [b'a'.saturating_add(rand::random_range(0..2)), b'\n'])
                .collect()
        };
        let (old, new) = (text(), text());
        let (old_lines, new_lines) = (lines(&old), lines(&new));
        let ops = edits(&old_lines, &new_lines);
        assert_eq!(rebuild(&old_lines, &new_lines, &ops), new);
    }

    fn rebuild(old: &[&[u8]], new: &[&[u8]], ops: &[LineKind]) -> Vec<u8> {
        let mut rebuilt = Vec::new();
        let (mut old, mut new) = (old.iter(), new.iter());
        for op in ops {
            match op {
                LineKind::Context => {
                    rebuilt.extend_from_slice(old.next().copied().unwrap_or_default());
                    new.next();
                }
                LineKind::Delete => drop(old.next()),
                LineKind::Insert => {
                    rebuilt.extend_from_slice(new.next().copied().unwrap_or_default());
                }
            }
        }
        rebuilt
    }
}
