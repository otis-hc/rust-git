//! Packfiles: decoding and storing received packs, and planning and writing packs to send.

mod decode;
mod ingest;
mod shallow;
mod write;

pub use decode::{PackDecoder, Step};
pub use ingest::ingest;
pub(crate) use shallow::ShallowUpdate;
pub use shallow::{Deepen, Shallow};
pub use write::{PackOptions, PackStream, Tags, encode};

use crate::object::ObjectKind;
use crate::{Error, Oid, Result};

const OFS_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;

/// One object from a pack, as [`PackDecoder`] resolves it.
///
/// Only this crate builds one, and only after hashing `body` with collision detection, so a
/// [`Transaction`](crate::store::Transaction) can trust its id.
#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
    pub(crate) oid: Oid,
    pub(crate) kind: ObjectKind,
    pub(crate) body: &'a [u8],
    pub(crate) base: Option<(Oid, usize)>,
    pub(crate) stored: &'a [u8],
}

impl<'a> Entry<'a> {
    /// Its id, which `body` was hashed to.
    #[must_use]
    pub const fn oid(&self) -> Oid {
        self.oid
    }

    /// Its kind.
    #[must_use]
    pub const fn kind(&self) -> ObjectKind {
        self.kind
    }

    /// The whole body, already parsed as `kind`.
    #[must_use]
    pub const fn body(&self) -> &'a [u8] {
        self.body
    }

    /// The base and inflated delta length, when the pack holds a delta.
    #[must_use]
    pub const fn base(&self) -> Option<(Oid, usize)> {
        self.base
    }

    /// The entry's zlib stream exactly as the pack holds it: the delta against `base` when
    /// there is one, otherwise the body. A backend may keep it to skip recompressing.
    #[must_use]
    pub const fn stored(&self) -> &'a [u8] {
        self.stored
    }
}

/// Writes the 12-byte header of a version 2 pack with `count` entries.
pub(crate) fn write_header(count: usize, out: &mut Vec<u8>) -> Result<()> {
    let count = u32::try_from(count).map_err(|_| Error::TooLarge("pack"))?;
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    Ok(())
}

/// Writes an entry's type and size: four size bits beside the type, then seven per byte.
fn write_type_and_size(code: u8, size: usize, out: &mut Vec<u8>) {
    let low = size.to_le_bytes().first().copied().unwrap_or_default() & 0x0f;
    let mut rest = size >> 4;
    out.push(code << 4 | low | if rest == 0 { 0 } else { 0x80 });
    while rest != 0 {
        let byte = rest.to_le_bytes().first().copied().unwrap_or_default() & 0x7f;
        rest >>= 7;
        out.push(byte | if rest == 0 { 0 } else { 0x80 });
    }
}

/// Writes the header of a whole entry.
pub(crate) fn write_entry_header(kind: ObjectKind, size: usize, out: &mut Vec<u8>) {
    write_type_and_size(kind.code(), size, out);
}

/// Writes the header of a reference delta against `base`.
pub(crate) fn write_ref_delta_header(size: usize, base: Oid, out: &mut Vec<u8>) {
    write_type_and_size(REF_DELTA, size, out);
    out.extend_from_slice(base.as_bytes());
}

/// Writes the header of an offset delta whose base starts `distance` bytes earlier, in git's
/// base-128 encoding where every continuation byte also adds one.
pub(crate) fn write_ofs_delta_header(size: usize, distance: u64, out: &mut Vec<u8>) {
    write_type_and_size(OFS_DELTA, size, out);
    let low7 = |value: u64| value.to_le_bytes().first().copied().unwrap_or_default() & 0x7f;
    let mut encoded = vec![low7(distance)];
    let mut rest = distance >> 7;
    while rest != 0 {
        rest = rest.wrapping_sub(1);
        encoded.push(0x80 | low7(rest));
        rest >>= 7;
    }
    out.extend(encoded.iter().rev());
}
