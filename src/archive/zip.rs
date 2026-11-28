//! ZIP per PKWARE's APPNOTE 6.3.10, with stored entries.

use super::Entry;
use crate::{Error, Result};

static CRC32: crc_turbo_rs::Crc<u32> =
    crc_turbo_rs::Crc::new(&crc_turbo_rs::catalogue::CRC_32_ISO_HDLC);

const LOCAL_HEADER: u64 = 30;
const CENTRAL_HEADER: u64 = 46;
/// The end of central directory record, and the ZIP64 record and locator before it.
const END: u64 = 22;
const ZIP64_END: u64 = 56 + 20;
/// The entry count the classic end record can't hold (APPNOTE 4.4.1.4).
const ZIP64_ENTRIES: u64 = 0xffff;

/// The exact length of an archive of files with these name lengths and sizes.
pub(super) fn len(files: impl Iterator<Item = (usize, u64)>) -> u64 {
    let mut count = 0u64;
    let mut len = END;
    for (name, size) in files {
        let name = u64::try_from(name).unwrap_or(u64::MAX);
        len = len
            .saturating_add(LOCAL_HEADER + CENTRAL_HEADER)
            .saturating_add(name.saturating_mul(2))
            .saturating_add(size);
        count = count.saturating_add(1);
    }
    if count >= ZIP64_ENTRIES {
        len = len.saturating_add(ZIP64_END);
    }
    len
}

#[derive(Debug, Default)]
pub(super) struct Writer {
    central: Vec<u8>,
    count: u64,
    written: u64,
}

impl Writer {
    pub(super) fn entry(&mut self, entry: &Entry<'_>, out: &mut Vec<u8>) -> Result<()> {
        let too_large = || Error::TooLarge("ZIP archive past 4 GiB");
        let name = entry.name.as_slice();
        let name_len = u16::try_from(name.len()).map_err(|_| Error::TooLarge("ZIP path"))?;
        let size = u32::try_from(entry.body.len()).map_err(|_| too_large())?;
        let offset = u32::try_from(self.written).map_err(|_| too_large())?;
        let crc = CRC32.checksum(entry.body);
        let (time, date) = dos_time(entry.time);
        // Bit 11 marks UTF-8 names; git allows any bytes.
        let flags: u16 = if std::str::from_utf8(name).is_ok() {
            0x0800
        } else {
            0
        };
        // Version 2.0 to extract; stored.
        let common = [
            &20u16.to_le_bytes()[..],
            &flags.to_le_bytes(),
            &0u16.to_le_bytes(),
            &time.to_le_bytes(),
            &date.to_le_bytes(),
            &crc.to_le_bytes(),
            &size.to_le_bytes(),
            &size.to_le_bytes(),
            &name_len.to_le_bytes(),
        ]
        .concat();
        let start = out.len();
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&common);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(entry.body);
        let added = u64::try_from(out.len().saturating_sub(start)).map_err(|_| too_large())?;
        self.written = self.written.checked_add(added).ok_or_else(too_large)?;

        self.central.extend_from_slice(b"PK\x01\x02");
        // Made by Unix, version 2.0.
        self.central.extend_from_slice(&0x0314u16.to_le_bytes());
        self.central.extend_from_slice(&common);
        // Extra and comment lengths, disk number, internal attributes.
        self.central.extend_from_slice(&[0; 8]);
        self.central
            .extend_from_slice(&(entry.unix_mode() << 16).to_le_bytes());
        self.central.extend_from_slice(&offset.to_le_bytes());
        self.central.extend_from_slice(name);
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    pub(super) fn finish(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let too_large = || Error::TooLarge("ZIP archive past 4 GiB");
        let central_offset = u32::try_from(self.written).map_err(|_| too_large())?;
        let central_size = u32::try_from(self.central.len()).map_err(|_| too_large())?;
        out.append(&mut self.central);
        if self.count >= ZIP64_ENTRIES {
            let record = self.written.saturating_add(u64::from(central_size));
            out.extend_from_slice(b"PK\x06\x06");
            out.extend_from_slice(&44u64.to_le_bytes());
            // Made by Unix, version 4.5; 4.5 needed to read.
            out.extend_from_slice(&0x032du16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&self.count.to_le_bytes());
            out.extend_from_slice(&self.count.to_le_bytes());
            out.extend_from_slice(&u64::from(central_size).to_le_bytes());
            out.extend_from_slice(&u64::from(central_offset).to_le_bytes());
            out.extend_from_slice(b"PK\x06\x07");
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&record.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
        }
        let short_count = u16::try_from(self.count.min(ZIP64_ENTRIES)).unwrap_or(u16::MAX);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&short_count.to_le_bytes());
        out.extend_from_slice(&short_count.to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        Ok(())
    }
}

/// MS-DOS time and date fields for a Unix time, in UTC, clamped to the 1980 to 2107 they
/// can hold.
fn dos_time(unix: i64) -> (u16, u16) {
    let min = 315_532_800; // 1980-01-01
    let max = 4_354_819_199; // 2107-12-31 23:59:59
    let unix = unix.clamp(min, max);
    let (days, seconds) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days.strict_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.strict_sub(era.strict_mul(146_097));
    let yoe = doe
        .strict_sub(doe.strict_div(1460))
        .strict_add(doe.strict_div(36_524))
        .strict_sub(doe.strict_div(146_096))
        .strict_div(365);
    let doy = doe.strict_sub(
        yoe.strict_mul(365)
            .strict_add(yoe.strict_div(4))
            .strict_sub(yoe.strict_div(100)),
    );
    let mp = doy.strict_mul(5).strict_add(2).strict_div(153);
    let day = doy
        .strict_sub(mp.strict_mul(153).strict_add(2).strict_div(5))
        .strict_add(1);
    let month = if mp < 10 {
        mp.strict_add(3)
    } else {
        mp.strict_sub(9)
    };
    let year = yoe
        .strict_add(era.strict_mul(400))
        .strict_add(i64::from(month <= 2));
    let field = |value: i64| u16::try_from(value).unwrap_or_default();
    let date = field(year.strict_sub(1980)) << 9 | field(month) << 5 | field(day);
    let time = field(seconds.strict_div(3600)) << 11
        | field(seconds.rem_euclid(3600).strict_div(60)) << 5
        | field(seconds.rem_euclid(60).strict_div(2));
    (time, date)
}
