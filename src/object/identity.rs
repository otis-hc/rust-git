use std::fmt;

/// Who wrote or committed something, and when: `Name <email> 1700000000 +0100`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Identity {
    /// The name, as written.
    pub name: String,
    /// The email, without its angle brackets.
    pub email: String,
    /// Seconds since the Unix epoch, as the writer claims.
    pub time: i64,
    /// The writer's offset from UTC, in minutes.
    pub offset: i16,
}

impl Identity {
    /// Parses the value of an `author`, `committer` or `tagger` header.
    #[must_use]
    pub fn parse(value: &[u8]) -> Option<Self> {
        RawIdentity::parse(value).map(RawIdentity::decode)
    }
}

/// An [`Identity`] still in the header it was read from.
#[derive(Clone, Copy)]
pub(crate) struct RawIdentity<'a> {
    name: &'a [u8],
    email: &'a [u8],
    pub(crate) time: i64,
    offset: i16,
}

impl<'a> RawIdentity<'a> {
    pub(super) fn parse(value: &'a [u8]) -> Option<Self> {
        let mut fields = value.rsplitn(3, |byte| *byte == b' ');
        let zone = fields.next()?;
        let time = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        let who = fields.next()?;
        let offset = parse_offset(zone)?;
        let open = who.windows(2).rposition(|pair| pair == b" <")?;
        let email = who.get(open.checked_add(2)?..)?.strip_suffix(b">")?;
        Some(Self {
            name: who.get(..open)?,
            email,
            time,
            offset,
        })
    }

    pub(super) fn decode(self) -> Identity {
        Identity {
            name: String::from_utf8_lossy(self.name).into_owned(),
            email: String::from_utf8_lossy(self.email).into_owned(),
            time: self.time,
            offset: self.offset,
        }
    }
}

/// `+hhmm` or `-hhmm` in minutes.
fn parse_offset(zone: &[u8]) -> Option<i16> {
    let [sign, h1, h2, m1, m2] = zone else {
        return None;
    };
    let digit = |byte: &u8| {
        byte.is_ascii_digit()
            .then(|| i16::from(byte.wrapping_sub(b'0')))
    };
    let hours = digit(h1)?.checked_mul(10)?.checked_add(digit(h2)?)?;
    let minutes = digit(m1)?.checked_mul(10)?.checked_add(digit(m2)?)?;
    let total = hours.checked_mul(60)?.checked_add(minutes)?;
    match sign {
        b'+' => Some(total),
        b'-' => total.checked_neg(),
        _ => None,
    }
}

/// Writes the header value. Line breaks and angle brackets are dropped from the name and
/// email, as git drops them, so neither can end the field or add headers.
impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clean = |text: &str| -> String {
            text.chars()
                .filter(|char| !matches!(char, '\n' | '<' | '>'))
                .collect()
        };
        let sign = if self.offset < 0 { '-' } else { '+' };
        let minutes = self.offset.unsigned_abs();
        let (hours, minutes) = (minutes.div_euclid(60), minutes.rem_euclid(60));
        write!(
            f,
            "{} <{}> {} {sign}{hours:02}{minutes:02}",
            clean(&self.name),
            clean(&self.email),
            self.time
        )
    }
}
