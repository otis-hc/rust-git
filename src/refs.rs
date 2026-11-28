//! Ref names and updates.

use std::collections::HashSet;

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

    /// Whether the pack and every ref went through.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.unpack.is_ok() && self.refs.iter().all(|(_, status)| status.is_ok())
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
