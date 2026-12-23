use std::ops::Range;

use crate::diff::{self, LineKind};

/// The names conflict markers give each side, as in `<<<<<<< ours`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Labels<'a> {
    /// Follows `<<<<<<<`.
    pub ours: &'a str,
    /// Follows `>>>>>>>`.
    pub theirs: &'a str,
}

/// A merged file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMerge {
    /// The merged lines, with conflict markers around each conflict.
    pub body: Vec<u8>,
    /// How many conflicts it has.
    pub conflicts: usize,
}

/// A run of base lines one side replaced.
#[derive(Clone, Debug)]
struct Change {
    base: Range<usize>,
    side: Range<usize>,
}

/// Merges the line changes `ours` and `theirs` each made to `base`, as `git merge-file` does.
///
/// Changes that overlap or touch conflict unless both sides made the same one. Lines both
/// sides share within a conflict are left out of it, splitting it where they fall.
///
/// Takes as much memory for files of many short lines as [`diff::hunks`] does.
///
/// ```
/// use rust_git::merge::{self, Labels};
///
/// let labels = Labels { ours: "ours", theirs: "theirs" };
/// let merged = merge::text(b"a\nb\nc\n", b"A\nb\nc\n", b"a\nb\nC\n", labels);
/// assert_eq!((merged.body.as_slice(), merged.conflicts), (&b"A\nb\nC\n"[..], 0));
///
/// let merged = merge::text(b"a\n", b"b\n", b"c\n", labels);
/// assert_eq!(merged.body, b"<<<<<<< ours\nb\n=======\nc\n>>>>>>> theirs\n");
/// ```
#[must_use]
pub fn text(base: &[u8], ours: &[u8], theirs: &[u8], labels: Labels<'_>) -> TextMerge {
    let mut budget = diff::MIN_COST;
    text_within(base, ours, theirs, labels, &mut budget)
}

/// [`text`], diffing within `budget` as [`diff::edits_within`] does.
pub(crate) fn text_within(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: Labels<'_>,
    budget: &mut usize,
) -> TextMerge {
    let (base, ours, theirs) = (diff::lines(base), diff::lines(ours), diff::lines(theirs));
    let mut changes = [
        changes(&base, &ours, budget).into_iter().peekable(),
        changes(&base, &theirs, budget).into_iter().peekable(),
    ];
    let mut merged = TextMerge {
        body: Vec::new(),
        conflicts: 0,
    };
    let mut copied = 0;
    loop {
        let [ours_changes, theirs_changes] = &mut changes;
        let first = match (ours_changes.peek(), theirs_changes.peek()) {
            (None, None) => break,
            (Some(a), Some(b)) => usize::from(b.base.start < a.base.start),
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
        };
        let Some(Some(opening)) = changes.get_mut(first).map(Iterator::next) else {
            break;
        };
        let mut region = opening.base.clone();
        let mut taken: [Vec<Change>; 2] = [Vec::new(), Vec::new()];
        if let Some(side) = taken.get_mut(first) {
            side.push(opening);
        }
        // Changes chain into one region while each starts at or before its end.
        while let Some((index, next)) = changes.iter_mut().enumerate().find_map(|(index, side)| {
            side.next_if(|change| change.base.start <= region.end)
                .map(|change| (index, change))
        }) {
            region.end = region.end.max(next.base.end);
            if let Some(side) = taken.get_mut(index) {
                side.push(next);
            }
        }
        extend(&mut merged.body, base.get(copied..region.start));
        copied = region.end;
        let [ours_taken, theirs_taken] = &taken;
        let ours_lines = side_lines(&base, &ours, ours_taken, &region);
        let theirs_lines = side_lines(&base, &theirs, theirs_taken, &region);
        if ours_taken.is_empty() || ours_lines == theirs_lines {
            extend(&mut merged.body, Some(theirs_lines));
        } else if theirs_taken.is_empty() {
            extend(&mut merged.body, Some(ours_lines));
        } else {
            conflict(&mut merged, ours_lines, theirs_lines, labels, budget);
        }
    }
    extend(&mut merged.body, base.get(copied..));
    merged
}

fn changes(base: &[&[u8]], side: &[&[u8]], budget: &mut usize) -> Vec<Change> {
    let mut changes: Vec<Change> = Vec::new();
    let (mut at_base, mut at_side) = (0usize, 0usize);
    let mut open = false;
    for kind in diff::edits_within(base, side, budget) {
        if kind == LineKind::Context {
            open = false;
        } else if !open {
            changes.push(Change {
                base: at_base..at_base,
                side: at_side..at_side,
            });
            open = true;
        }
        match kind {
            LineKind::Context => {
                at_base = at_base.saturating_add(1);
                at_side = at_side.saturating_add(1);
            }
            LineKind::Delete => at_base = at_base.saturating_add(1),
            LineKind::Insert => at_side = at_side.saturating_add(1),
        }
        if let Some(change) = changes.last_mut().filter(|_| open) {
            change.base.end = at_base;
            change.side.end = at_side;
        }
    }
    changes
}

/// What a side holds in place of the base lines `region`: its changes, and between and
/// around them the base lines it kept.
fn side_lines<'a>(
    base: &'a [&'a [u8]],
    side: &'a [&'a [u8]],
    taken: &[Change],
    region: &Range<usize>,
) -> &'a [&'a [u8]] {
    let (Some(first), Some(last)) = (taken.first(), taken.last()) else {
        return base.get(region.clone()).unwrap_or_default();
    };
    let start = first
        .side
        .start
        .saturating_sub(first.base.start.saturating_sub(region.start));
    let end = last
        .side
        .end
        .saturating_add(region.end.saturating_sub(last.base.end));
    side.get(start..end).unwrap_or_default()
}

fn conflict(
    merged: &mut TextMerge,
    ours: &[&[u8]],
    theirs: &[&[u8]],
    labels: Labels<'_>,
    budget: &mut usize,
) {
    let out = &mut merged.body;
    let mut copied = 0;
    for change in changes(ours, theirs, budget) {
        extend(out, ours.get(copied..change.base.start));
        marker(out, "<<<<<<<", labels.ours);
        terminated(out, ours.get(change.base.clone()));
        marker(out, "=======", "");
        terminated(out, theirs.get(change.side));
        marker(out, ">>>>>>>", labels.theirs);
        copied = change.base.end;
        merged.conflicts = merged.conflicts.saturating_add(1);
    }
    extend(out, ours.get(copied..));
}

fn extend(out: &mut Vec<u8>, lines: Option<&[&[u8]]>) {
    for line in lines.unwrap_or_default() {
        out.extend_from_slice(line);
    }
}

/// Lines before a marker, ending in a line break even if the side's last line has none.
fn terminated(out: &mut Vec<u8>, lines: Option<&[&[u8]]>) {
    extend(out, lines);
    if lines.is_some_and(|lines| !lines.is_empty()) && out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
}

fn marker(out: &mut Vec<u8>, marker: &str, label: &str) {
    out.extend_from_slice(marker.as_bytes());
    if !label.is_empty() {
        out.push(b' ');
        out.extend_from_slice(label.as_bytes());
    }
    out.push(b'\n');
}
