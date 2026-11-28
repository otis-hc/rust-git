use std::fmt;
use std::str::FromStr;

use hex_turbo::LOWER_CASE;

use crate::Error;

/// A repository's hash function, fixed when it is created.
///
/// Git's default is still SHA-1; SHA-256 repositories come from
/// `git init --object-format=sha256`.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ObjectFormat {
    /// SHA-1, with collision detection on every object id.
    Sha1,
    /// SHA-256.
    #[default]
    Sha256,
}

impl ObjectFormat {
    /// The name in `object-format=` and `git init --object-format`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    /// The format named `name`, as [`name`](Self::name) spells it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    /// Bytes in an object id, and in a pack's trailing checksum.
    #[must_use]
    pub const fn oid_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    /// Hex digits in an object id.
    #[must_use]
    pub const fn hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        }
    }

    /// The all-zero id, which stands for "no object" in advertisements and ref updates.
    #[must_use]
    pub const fn null(self) -> Oid {
        match self {
            Self::Sha1 => Oid::Sha1([0; 20]),
            Self::Sha256 => Oid::Sha256([0; 32]),
        }
    }
}

/// An object id. Its length says its format, as SHA-1 and SHA-256 ids differ in size.
///
/// ```
/// use rust_git::{ObjectFormat, Oid};
///
/// let oid: Oid = "3b18e512dba79e4c8300dd08aeb37f8e728b8dad".parse()?;
/// assert_eq!(oid.format(), ObjectFormat::Sha1);
/// assert_eq!(oid.to_string(), "3b18e512dba79e4c8300dd08aeb37f8e728b8dad");
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Oid {
    /// A SHA-1 id.
    Sha1([u8; 20]),
    /// A SHA-256 id.
    Sha256([u8; 32]),
}

impl Oid {
    /// The raw id.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha1(bytes) => bytes,
            Self::Sha256(bytes) => bytes,
        }
    }

    /// The format, from the length.
    #[must_use]
    pub const fn format(&self) -> ObjectFormat {
        match self {
            Self::Sha1(_) => ObjectFormat::Sha1,
            Self::Sha256(_) => ObjectFormat::Sha256,
        }
    }

    /// Whether this is the all-zero id that means "no object".
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.as_bytes().iter().all(|byte| *byte == 0)
    }

    /// The id in `bytes`: 20 bytes for SHA-1, 32 for SHA-256.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes.len() {
            20 => bytes.try_into().ok().map(Self::Sha1),
            32 => bytes.try_into().ok().map(Self::Sha256),
            _ => None,
        }
    }

    /// The id spelled by 40 or 64 lowercase hex digits.
    #[must_use]
    pub fn from_hex(hex: &[u8]) -> Option<Self> {
        // Git writes ids in lowercase; anything else names no object.
        if !hex
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        let mut bytes = [0; 32];
        let len = LOWER_CASE.decode_slice(hex, &mut bytes).ok()?;
        Self::from_bytes(bytes.get(..len)?)
    }

    /// The id in lowercase hex.
    #[must_use]
    pub fn to_hex(&self) -> String {
        LOWER_CASE.encode(self.as_bytes())
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut hex = [0; 64];
        let len = LOWER_CASE
            .encode_slice(self.as_bytes(), &mut hex)
            .map_err(|_| fmt::Error)?;
        let hex = hex.get(..len).ok_or(fmt::Error)?;
        f.write_str(std::str::from_utf8(hex).map_err(|_| fmt::Error)?)
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({self})")
    }
}

impl FromStr for Oid {
    type Err = Error;

    fn from_str(hex: &str) -> Result<Self, Error> {
        Self::from_hex(hex.as_bytes()).ok_or(Error::Invalid("object id"))
    }
}
