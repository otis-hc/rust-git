//! pax tar per POSIX.1-2024 `pax`, optionally gzipped.

use std::ops::Range;

use deflate_turbo::{CompressStream, Flush, Level, Status};

use super::Entry;
use crate::object::TreeMode;
use crate::{Error, Result};

const BLOCK: usize = 512;
/// The latest time a ustar header holds; later ones are clamped to it, as `git archive` does.
const USTAR_MAX_TIME: i64 = 0o777_7777_7777;

pub(super) fn gzip() -> CompressStream {
    CompressStream::new(Level::DEFAULT, deflate_turbo::Format::Gzip)
}

/// The exact length of an uncompressed archive of files with these name lengths, sizes and
/// modes; a symlink's size is its target's length.
pub(super) fn len(files: impl Iterator<Item = (usize, u64, TreeMode)>) -> u64 {
    let block = |len: u64| len.div_ceil(512).saturating_mul(512);
    let to64 = |len: usize| u64::try_from(len).unwrap_or(u64::MAX);
    let mut total = to64(BLOCK * 2);
    for (name, size, mode) in files {
        let symlink = mode == TreeMode::Symlink;
        let link = if symlink {
            usize::try_from(size).unwrap_or(usize::MAX)
        } else {
            0
        };
        let extended = pax_len("path", name).saturating_add(pax_len("linkpath", link));
        if extended > 0 {
            total = total
                .saturating_add(to64(BLOCK))
                .saturating_add(block(to64(extended)));
        }
        total = total.saturating_add(to64(BLOCK));
        if !symlink {
            total = total.saturating_add(block(size));
        }
    }
    total
}

pub(super) fn entry(
    entry: &Entry<'_>,
    mut gzip: Option<&mut CompressStream>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut tar = Vec::new();
    let name = entry.name.as_slice();
    let symlink = entry.mode == TreeMode::Symlink;
    let link: &[u8] = if symlink { entry.body } else { &[] };
    let mut extended = pax_record("path", name);
    extended.extend(pax_record("linkpath", link));
    if !extended.is_empty() {
        let size = u64::try_from(extended.len()).map_err(|_| Error::TooLarge("tar header"))?;
        tar.extend_from_slice(&header(
            b"././@PaxHeader",
            0o644,
            size,
            b'x',
            &[],
            entry.time,
        )?);
        tar.extend_from_slice(&extended);
        pad(&mut tar);
    }
    let size = if symlink { 0 } else { entry.body.len() };
    let size = u64::try_from(size).map_err(|_| Error::TooLarge("tar entry"))?;
    let kind = if symlink { b'2' } else { b'0' };
    let mode = u64::from(entry.unix_mode() & 0o7777);
    tar.extend_from_slice(&header(name, mode, size, kind, link, entry.time)?);
    write(&tar, gzip.as_deref_mut(), Flush::None, out)?;
    if !symlink {
        let len = entry.body.len();
        let padding = len.next_multiple_of(BLOCK).saturating_sub(len);
        write(entry.body, gzip.as_deref_mut(), Flush::None, out)?;
        write(
            [0; BLOCK].get(..padding).unwrap_or_default(),
            gzip,
            Flush::None,
            out,
        )?;
    }
    Ok(())
}

pub(super) fn finish(gzip: Option<&mut CompressStream>, out: &mut Vec<u8>) -> Result<()> {
    write(&[0; BLOCK * 2], gzip, Flush::Finish, out)
}

fn write(
    mut input: &[u8],
    gzip: Option<&mut CompressStream>,
    flush: Flush,
    out: &mut Vec<u8>,
) -> Result<()> {
    let Some(gzip) = gzip else {
        out.extend_from_slice(input);
        return Ok(());
    };
    loop {
        // Deflate rarely outgrows its input by much; the loop takes what doesn't fit.
        let start = out.len();
        let room = input.len().saturating_add(1024).min(64 * 1024);
        out.resize(start.saturating_add(room), 0);
        let result = gzip.compress(input, out.get_mut(start..).unwrap_or_default(), flush);
        if result.written > room {
            return Err(Error::Corrupt("gzip output"));
        }
        out.truncate(start.saturating_add(result.written));
        input = input
            .get(result.consumed..)
            .ok_or(Error::Corrupt("gzip progress"))?;
        let done = match flush {
            Flush::Finish => result.status == Status::StreamEnd,
            _ => input.is_empty(),
        };
        if done {
            return Ok(());
        }
        if result.consumed == 0 && result.written == 0 {
            return Err(Error::Corrupt("gzip made no progress"));
        }
    }
}

fn pad(tar: &mut Vec<u8>) {
    let padded = tar.len().div_ceil(BLOCK).saturating_mul(BLOCK);
    tar.resize(padded, 0);
}

/// A ustar header. Names and link targets past its 100 bytes are cut short here and given
/// whole in a pax header before it.
fn header(
    name: &[u8],
    mode: u64,
    size: u64,
    kind: u8,
    link: &[u8],
    time: i64,
) -> Result<[u8; BLOCK]> {
    let mut header = [0u8; BLOCK];
    let field = |header: &mut [u8; BLOCK], range: Range<usize>, value: &[u8]| -> Result<()> {
        let value = value
            .get(..value.len().min(range.len()))
            .unwrap_or_default();
        header
            .get_mut(range.start..range.start.saturating_add(value.len()))
            .ok_or(Error::TooLarge("tar field"))?
            .copy_from_slice(value);
        Ok(())
    };
    let octal = |header: &mut [u8; BLOCK], range: Range<usize>, value: u64| -> Result<()> {
        let digits = range.len().saturating_sub(1);
        let text = format!("{value:0digits$o}\0");
        if text.len() != range.len() {
            return Err(Error::TooLarge("tar field"));
        }
        field(header, range, text.as_bytes())
    };
    field(&mut header, 0..100, name)?;
    octal(&mut header, 100..108, mode)?;
    octal(&mut header, 108..116, 0)?;
    octal(&mut header, 116..124, 0)?;
    octal(&mut header, 124..136, size)?;
    octal(
        &mut header,
        136..148,
        u64::try_from(time.min(USTAR_MAX_TIME)).unwrap_or_default(),
    )?;
    field(&mut header, 148..156, b"        ")?;
    field(&mut header, 156..157, &[kind])?;
    field(&mut header, 157..257, link)?;
    field(&mut header, 257..265, b"ustar\x0000")?;
    let checksum = header.iter().map(|byte| u64::from(*byte)).sum();
    octal(&mut header, 148..155, checksum)?;
    Ok(header)
}

/// `"<length> <key>=<value>\n"`, whose length counts its own digits, when `value` doesn't fit
/// a ustar field.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let len = pax_len(key, value.len());
    if len == 0 {
        return Vec::new();
    }
    let mut record = format!("{len} {key}=").into_bytes();
    record.extend_from_slice(value);
    record.push(b'\n');
    record
}

fn pax_len(key: &str, value: usize) -> usize {
    if value <= 100 {
        return 0;
    }
    let rest = key.len().saturating_add(value).saturating_add(3);
    let mut len = rest.saturating_add(1);
    loop {
        let next = rest.saturating_add(len.to_string().len());
        if next == len {
            return len;
        }
        len = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_past_ustar_are_clamped() -> Result<()> {
        let time = rand::random_range(USTAR_MAX_TIME..=i64::MAX);
        let header = header(b"file", 0o644, 0, b'0', &[], time)?;
        assert_eq!(header.get(136..148), Some(&b"77777777777\0"[..]));
        Ok(())
    }
}
