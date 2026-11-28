use std::fmt;

use crate::Oid;

/// Everything that can go wrong, by whose fault.
///
/// [`Invalid`](Self::Invalid), [`TooLarge`](Self::TooLarge), [`Collision`](Self::Collision)
/// and [`Remote`](Self::Remote) blame the peer; [`Corrupt`](Self::Corrupt),
/// [`Missing`](Self::Missing) and [`Store`](Self::Store) blame storage.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Input that breaks the Git format or protocol.
    Invalid(&'static str),
    /// Input past one of the [`Limits`](crate::Limits).
    TooLarge(&'static str),
    /// A SHA-1 object crafted for a known collision attack, which Git refuses too.
    Collision,
    /// The peer's own error message, from an `ERR` line or side-band 3.
    Remote(String),
    /// An object that should be in the store isn't.
    Missing(Oid),
    /// The store holds data that fails its own checks.
    Corrupt(&'static str),
    /// The store's own failure.
    Store(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// Wraps a storage backend's error.
    pub fn store(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Store(error.into())
    }

    /// Whether the peer, not storage, caused the error.
    #[must_use]
    pub const fn is_peer_fault(&self) -> bool {
        matches!(
            self,
            Self::Invalid(_) | Self::TooLarge(_) | Self::Collision | Self::Remote(_)
        )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(what) => write!(f, "invalid Git data: {what}"),
            Self::TooLarge(what) => write!(f, "Git data past its limit: {what}"),
            Self::Collision => f.write_str("Git object is a SHA-1 collision attack"),
            Self::Remote(message) => write!(f, "Git peer failed: {message}"),
            Self::Missing(oid) => write!(f, "missing Git object {oid}"),
            Self::Corrupt(what) => write!(f, "corrupt Git store: {what}"),
            Self::Store(error) => write!(f, "Git store failed: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Peer text with control characters masked, so printing it can't drive a terminal.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|char| if char.is_control() { '?' } else { char })
        .collect()
}

/// Results of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;
