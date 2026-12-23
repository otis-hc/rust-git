//! Ref names and updates.

use std::collections::{BTreeSet, HashSet};
use std::ops::Bound;

use crate::{Error, Oid, Result};

/// Whether `name` is a full ref name `git check-ref-format` accepts, under `refs/`.
///
/// ```
/// use rust_git::refs::valid_ref_name;
///
/// assert!(valid_ref_name("refs/heads/main"));
/// assert!(!valid_ref_name("main"));
/// assert!(!valid_ref_name("refs/heads/../main"));
/// ```
#[must_use]
pub fn valid_ref_name(name: &str) -> bool {
    name.starts_with("refs/")
        && name.len() <= 1024
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("@{")
        && name.split('/').all(|component| {
            !component.is_empty()
                && !component.starts_with('.')
                && component.strip_suffix(".lock").is_none()
                && component.bytes().all(|byte| {
                    byte > b' '
                        && byte != 0x7f
                        && !matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
                })
        })
}

/// A compare-and-swap of one ref.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RefUpdate {
    /// The full ref name.
    pub name: String,
    /// What it must hold now; `None` means it must not exist.
    pub old: Option<Oid>,
    /// What it will hold; `None` deletes it.
    pub new: Option<Oid>,
}

impl RefUpdate {
    /// Checks a batch: valid names, each named once, and each changing something.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if any update breaks those rules.
    pub fn validate(updates: &[Self]) -> Result<()> {
        let mut names = HashSet::with_capacity(updates.len());
        let valid = updates.iter().all(|update| {
            valid_ref_name(&update.name)
                && (update.old.is_some() || update.new.is_some())
                && names.insert(update.name.as_str())
        });
        valid.then_some(()).ok_or(Error::Invalid("ref update"))
    }

    /// Checks that a batch leaves no ref named as a directory of another, such as
    /// `refs/heads/a` beside `refs/heads/a/b`, which git can't hold side by side. `refs_from`
    /// iterates the names of the current refs from `name` on, in order, reading them lazily.
    ///
    /// Long names with many directories are cheap: a lookup skips every directory the ref it
    /// finds rules out, and one shared with the last name isn't looked up again.
    pub(crate) fn check_names<I: Iterator<Item = Result<String>>>(
        updates: &[Self],
        refs_from: impl Fn(&str) -> I,
    ) -> Result<()> {
        let deleted: HashSet<&str> = updates
            .iter()
            .filter(|update| update.new.is_none())
            .map(|update| update.name.as_str())
            .collect();
        let created: BTreeSet<&str> = updates
            .iter()
            .filter(|update| update.old.is_none() && update.new.is_some())
            .map(|update| update.name.as_str())
            .collect();
        let conflict = Err(Error::Invalid("ref name conflicts with another ref"));
        let mut last = "";
        for name in &created {
            let mut unchecked = shared_len(last, name);
            last = name;
            for (end, _) in name.match_indices('/') {
                if end < unchecked {
                    continue;
                }
                let dir = name.get(..end).unwrap_or_default();
                let found = refs_from(dir).next().transpose()?;
                let Some(found) = found.filter(|found| found.starts_with(dir)) else {
                    break;
                };
                let shared = shared_len(&found, name);
                if shared == found.len()
                    && name.as_bytes().get(shared) == Some(&b'/')
                    && !deleted.contains(found.as_str())
                {
                    return conflict;
                }
                // Shorter directories would have been found first.
                unchecked = shared.saturating_add(1);
            }
            let dir = format!("{name}/");
            if created
                .range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded))
                .next()
                .is_some_and(|found| found.starts_with(&dir))
            {
                return conflict;
            }
            for found in refs_from(&dir) {
                let found = found?;
                if !found.starts_with(&dir) {
                    break;
                }
                if !deleted.contains(found.as_str()) {
                    return conflict;
                }
            }
        }
        Ok(())
    }
}

/// How many bytes `a` and `b` start with in common.
fn shared_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count()
}

/// How a push went, as `report-status` tells the client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Report {
    /// Whether the pack was stored, or why not.
    pub unpack: std::result::Result<(), String>,
    /// Each ref the push named, and whether it was updated or why not.
    pub refs: Vec<(String, std::result::Result<(), String>)>,
}

impl Report {
    /// The same answer for every update.
    #[must_use]
    pub fn uniform(updates: &[RefUpdate], status: std::result::Result<(), &str>) -> Self {
        Self {
            unpack: Ok(()),
            refs: updates
                .iter()
                .map(|update| (update.name.clone(), status.map_err(str::to_owned)))
                .collect(),
        }
    }

    /// Whether the pack and every ref listed went through. A report listing no refs passes,
    /// so a client checks what a server answered with [`confirms`](Self::confirms).
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.unpack.is_ok() && self.refs.iter().all(|(_, status)| status.is_ok())
    }

    /// Whether the pack went through and the report accepts each of `updates` exactly once,
    /// naming no other ref: what a client must see before taking its push as done.
    ///
    /// ```
    /// use rust_git::refs::{RefUpdate, Report};
    ///
    /// let update = RefUpdate {
    ///     name: "refs/heads/main".into(),
    ///     old: None,
    ///     new: Some(rust_git::ObjectFormat::Sha256.null()),
    /// };
    /// let silent = Report { unpack: Ok(()), refs: Vec::new() };
    /// assert!(silent.is_ok() && !silent.confirms(&[update.clone()]));
    /// assert!(Report::uniform(&[update.clone()], Ok(())).confirms(&[update]));
    /// ```
    #[must_use]
    pub fn confirms(&self, updates: &[RefUpdate]) -> bool {
        let mut pending: HashSet<&str> =
            updates.iter().map(|update| update.name.as_str()).collect();
        self.unpack.is_ok()
            && pending.len() == updates.len()
            && self.refs.len() == updates.len()
            && self
                .refs
                .iter()
                .all(|(name, status)| status.is_ok() && pending.remove(name.as_str()))
    }

    /// The report as pkt-lines, ending in a flush.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a reason holding a line break, and [`Error::TooLarge`] for a
    /// line past the pkt-line limit.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let unpack = match &self.unpack {
            Ok(()) => "unpack ok\n".to_owned(),
            Err(reason) => format!("unpack {}\n", one_line(reason)?),
        };
        crate::pkt_line::encode(unpack.as_bytes(), &mut out)?;
        for (name, status) in &self.refs {
            let line = match status {
                Ok(()) => format!("ok {}\n", one_line(name)?),
                Err(reason) => format!("ng {} {}\n", one_line(name)?, one_line(reason)?),
            };
            crate::pkt_line::encode(line.as_bytes(), &mut out)?;
        }
        crate::pkt_line::flush(&mut out);
        Ok(out)
    }

    /// Parses a report through its closing flush, ignoring `report-status-v2` option lines.
    /// Control characters in the peer's text are masked as `?`, so it is safe to print.
    ///
    /// ```
    /// use rust_git::refs::Report;
    ///
    /// let report = Report {
    ///     unpack: Ok(()),
    ///     refs: vec![
    ///         ("refs/heads/main".into(), Ok(())),
    ///         ("refs/heads/old".into(), Err("stale ref".into())),
    ///     ],
    /// };
    /// assert_eq!(Report::parse(&report.encode()?)?, report);
    /// # Ok::<_, rust_git::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a malformed or unfinished report.
    pub fn parse(mut data: &[u8]) -> Result<Self> {
        use crate::pkt_line::{self, Packet};

        let line = |packet: Option<Packet<'_>>| {
            packet
                .and_then(Packet::line)
                .and_then(|line| std::str::from_utf8(line).ok())
                .map(crate::error::printable)
        };
        let unpack = line(pkt_line::decode(&mut data)?).ok_or(Error::Invalid("push report"))?;
        let unpack = match unpack
            .strip_prefix("unpack ")
            .ok_or(Error::Invalid("push report"))?
        {
            "ok" => Ok(()),
            reason => Err(reason.to_owned()),
        };
        let mut refs = Vec::new();
        loop {
            match pkt_line::decode(&mut data)? {
                Some(Packet::Flush) => return Ok(Self { unpack, refs }),
                packet => {
                    let line = line(packet).ok_or(Error::Invalid("push report"))?;
                    if line.starts_with("option ") {
                        continue;
                    }
                    let status = if let Some(name) = line.strip_prefix("ok ") {
                        (name.to_owned(), Ok(()))
                    } else {
                        let (name, reason) = line
                            .strip_prefix("ng ")
                            .and_then(|rest| rest.split_once(' '))
                            .ok_or(Error::Invalid("push report"))?;
                        (name.to_owned(), Err(reason.to_owned()))
                    };
                    refs.push(status);
                }
            }
            if refs.len() > 65_536 {
                return Err(Error::TooLarge("push report"));
            }
        }
    }
}

fn one_line(text: &str) -> Result<&str> {
    if text.contains(['\n', '\r', '\0']) {
        Err(Error::Invalid("report line break"))
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::ObjectFormat;

    /// Checks a batch against `refs`, and returns how many lookups that took too.
    fn check(refs: &BTreeSet<String>, updates: &[RefUpdate]) -> (bool, usize) {
        let lookups = Cell::new(0usize);
        let passed = RefUpdate::check_names(updates, |from| {
            lookups.update(|count: usize| count.saturating_add(1));
            refs.range(from.to_owned()..).map(|name| Ok(name.clone()))
        });
        (passed.is_ok(), lookups.get())
    }

    fn update(name: &str, exists: bool) -> RefUpdate {
        let oid = Some(ObjectFormat::Sha256.null());
        RefUpdate {
            name: name.to_owned(),
            old: oid.filter(|_| exists),
            new: oid.filter(|_| !exists),
        }
    }

    #[test]
    fn a_batch_passes_only_if_no_created_ref_nests() {
        // `!` sorts before `/`, and `0` after it.
        let component = || match rand::random_range(0..4) {
            0 => "a",
            1 => "a!",
            2 => "a0",
            _ => "b",
        };
        let name = || {
            let components = (0..rand::random_range(1..5)).map(|_| component());
            format!("refs/{}", components.collect::<Vec<_>>().join("/"))
        };
        for _ in 0..20_000 {
            let refs: BTreeSet<String> = (0..rand::random_range(0..6)).map(|_| name()).collect();
            let touched: BTreeSet<String> = (0..rand::random_range(1..5)).map(|_| name()).collect();
            let deleted = refs.iter().filter(|_| rand::random_ratio(1, 4));
            let updates: Vec<RefUpdate> = touched
                .difference(&refs)
                .map(|name| update(name, false))
                .chain(deleted.map(|name| update(name, true)))
                .collect();
            let is_deleted = |name: &str| updates.iter().any(|u| u.new.is_none() && u.name == name);
            let created: Vec<&str> = touched.difference(&refs).map(String::as_str).collect();
            let left = refs
                .iter()
                .map(String::as_str)
                .filter(|name| !is_deleted(name));
            let nests = left.chain(created.iter().copied()).any(|a| {
                created
                    .iter()
                    .any(|b| a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/")))
            });
            assert_eq!(check(&refs, &updates).0, !nests, "{refs:?} {updates:?}");
        }
    }

    #[test]
    fn deep_names_take_few_lookups() {
        let updates: Vec<RefUpdate> = (0..100)
            .map(|index| update(&format!("refs/{index}{}", "/a".repeat(500)), false))
            .collect();
        let refs = BTreeSet::from(["refs/0!".to_owned(), "refs/heads/main".to_owned()]);
        let (passed, lookups) = check(&refs, &updates);
        assert!(passed);
        assert!(lookups <= 4 * updates.len(), "{lookups} lookups");
    }
}
