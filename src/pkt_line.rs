//! The pkt-line framing every smart protocol message uses.
//!
//! Each packet is four hex digits giving its length, header included, then its payload. Lengths
//! zero to two are special packets, as [`Packet`] lists.

use crate::{Error, Result};

const HEADER: usize = 4;
/// The longest packet, header included.
pub const MAX_LINE: usize = 65_520;
/// The longest payload.
pub const MAX_DATA: usize = MAX_LINE - HEADER;

/// One decoded packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Packet<'a> {
    /// A payload.
    Data(&'a [u8]),
    /// `0000`, which ends a message.
    Flush,
    /// `0001`, which separates sections in protocol v2.
    Delimiter,
    /// `0002`, which ends a stateless protocol v2 response.
    ResponseEnd,
}

impl<'a> Packet<'a> {
    /// The payload of a data packet, without one trailing newline.
    #[must_use]
    pub fn line(self) -> Option<&'a [u8]> {
        match self {
            Self::Data(data) => Some(data.strip_suffix(b"\n").unwrap_or(data)),
            _ => None,
        }
    }
}

/// Decodes the packet at the start of `input` and advances past it.
///
/// ```
/// use rust_git::pkt_line::{Packet, decode};
///
/// let mut input = &b"0009done\n0000"[..];
/// assert_eq!(decode(&mut input)?, Some(Packet::Data(b"done\n")));
/// assert_eq!(decode(&mut input)?, Some(Packet::Flush));
/// assert_eq!(decode(&mut input)?, None);
/// # Ok::<_, rust_git::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::Invalid`] for a malformed header. `Ok(None)` means `input` ends before the packet
/// does, leaving `input` as it was.
pub fn decode<'a>(input: &mut &'a [u8]) -> Result<Option<Packet<'a>>> {
    let Some(header) = input.get(..HEADER) else {
        return Ok(None);
    };
    let len = length(header).ok_or(Error::Invalid("pkt-line"))?;
    let packet = match len {
        0 => Packet::Flush,
        1 => Packet::Delimiter,
        2 => Packet::ResponseEnd,
        HEADER..=MAX_LINE => match input.get(HEADER..len) {
            Some(payload) => Packet::Data(payload),
            None => return Ok(None),
        },
        _ => return Err(Error::Invalid("pkt-line")),
    };
    let used = if let Packet::Data(_) = packet {
        len
    } else {
        HEADER
    };
    *input = input.get(used..).unwrap_or_default();
    Ok(Some(packet))
}

/// The length in a packet header: exactly four hex digits.
fn length(header: &[u8]) -> Option<usize> {
    header.iter().try_fold(0, |len: usize, digit| {
        let value = char::from(*digit).to_digit(16)?;
        len.checked_mul(16)?
            .checked_add(usize::try_from(value).ok()?)
    })
}

/// Appends `data` as one packet.
///
/// # Errors
///
/// [`Error::TooLarge`] if `data` is longer than [`MAX_DATA`].
pub fn encode(data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    if data.len() > MAX_DATA {
        return Err(Error::TooLarge("pkt-line"));
    }
    let len = data.len().wrapping_add(HEADER);
    out.extend_from_slice(format!("{len:04x}").as_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Appends a flush packet.
pub fn flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

/// Appends a delimiter packet.
pub fn delimiter(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

/// Appends `data` on side-band channel `band`, split into as many packets as it needs.
///
/// Band 1 carries pack data, 2 progress and 3 a fatal error.
pub fn encode_band(band: u8, mut data: &[u8], out: &mut Vec<u8>) {
    while !data.is_empty() {
        let (chunk, rest) = data.split_at(data.len().min(MAX_DATA - 1));
        let len = chunk.len().wrapping_add(HEADER + 1);
        out.extend_from_slice(format!("{len:04x}").as_bytes());
        out.push(band);
        out.extend_from_slice(chunk);
        data = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_split_across_reads() -> Result<()> {
        let mut payload = vec![0; rand::random_range(1..MAX_DATA)];
        rand::fill(payload.as_mut_slice());
        let mut encoded = Vec::new();
        encode(&payload, &mut encoded)?;
        flush(&mut encoded);

        let cut = rand::random_range(0..encoded.len().saturating_sub(HEADER));
        let mut partial = encoded.get(..cut).unwrap_or_default();
        assert_eq!(decode(&mut partial)?, None);
        assert_eq!(partial.len(), cut);

        let mut input = encoded.as_slice();
        assert_eq!(decode(&mut input)?, Some(Packet::Data(&payload)));
        assert_eq!(decode(&mut input)?, Some(Packet::Flush));
        assert_eq!(input, b"");
        assert!(decode(&mut &b"0003"[..]).is_err());
        assert!(decode(&mut &b"+004"[..]).is_err());
        assert!(encode(&vec![0; MAX_DATA + 1], &mut Vec::new()).is_err());
        Ok(())
    }
}
