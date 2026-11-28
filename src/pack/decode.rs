use std::collections::{HashMap, VecDeque, hash_map};

use deflate_turbo::{DecompressStream, Status};

use super::{Entry, OFS_DELTA, REF_DELTA};
use crate::crypto::Checksum;
use crate::object::{self, ObjectKind};
use crate::{Error, Limits, ObjectFormat, Oid, Result, delta};

const HEADER_SIZE: usize = 12;
const MAX_HEADER_BYTES: usize = 10;
/// A one-byte type and size, then the shortest zlib stream: header, empty block and Adler-32.
const MIN_ENTRY_SIZE: usize = 9;
const INFLATE_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
enum Base {
    Whole(ObjectKind),
    Offset(usize),
    Reference(Oid),
}

#[derive(Debug)]
struct Raw<'a> {
    base: Base,
    /// The inflated body or delta, until the entry is resolved.
    data: Option<Vec<u8>>,
    stored: &'a [u8],
}

/// A resolved object later entries still need as their delta base.
#[derive(Debug)]
struct Kept {
    kind: ObjectKind,
    body: Vec<u8>,
    depth: u8,
    uses: usize,
}

/// An entry's id, kind, and delta base with the delta's length.
type Resolved = (Oid, ObjectKind, Option<(Oid, usize)>);

/// What [`PackDecoder::step`] found.
#[derive(Debug)]
pub enum Step<'a> {
    /// The next resolved object.
    Entry(Entry<'a>),
    /// A thin pack's delta base, which the caller must look up and pass to
    /// [`PackDecoder::provide`].
    NeedBase(Oid),
    /// Every object is resolved.
    Done,
}

/// Verifies a pack and resolves its objects, without doing any I/O itself.
///
/// [`new`](Self::new) checks the trailing checksum and inflates every entry within
/// [`Limits`]. [`step`](Self::step) then yields each object once its delta base is known, and
/// asks for bases a thin pack leaves out. Bodies are kept only while a later delta needs them.
///
/// ```
/// use rust_git::object::{Object, ObjectKind};
/// use rust_git::pack::{PackDecoder, Step};
/// use rust_git::{Limits, ObjectFormat};
///
/// # let pack = rust_git::pack::encode(ObjectFormat::Sha256, &[Object::new(
/// #     ObjectFormat::Sha256, ObjectKind::Blob, b"hi\n".to_vec())?])?;
/// let mut decoder = PackDecoder::new(ObjectFormat::Sha256, &pack, Limits::default())?;
/// while let Step::Entry(entry) = decoder.step()? {
///     assert_eq!(entry.body(), b"hi\n");
/// }
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Debug)]
pub struct PackDecoder<'a> {
    format: ObjectFormat,
    limits: Limits,
    raw: Vec<Raw<'a>>,
    resolved: Vec<Option<(Oid, u8)>>,
    offset_uses: Vec<usize>,
    ref_uses: HashMap<Oid, usize>,
    kept: HashMap<Oid, Kept>,
    queue: VecDeque<usize>,
    waiting_index: HashMap<usize, Vec<usize>>,
    waiting_oid: HashMap<Oid, Vec<usize>>,
    /// Keys of `waiting_oid` in the order deltas first named them, to ask the caller for.
    unasked: Vec<Oid>,
    /// Bases the caller didn't have, with the deltas on them, which may still turn up later in
    /// the pack.
    absent: HashMap<Oid, Vec<usize>>,
    remaining: usize,
    expanded: usize,
    current: Vec<u8>,
}

impl<'a> PackDecoder<'a> {
    /// Verifies `pack` and inflates its entries.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a malformed pack or a checksum mismatch, and [`Error::TooLarge`]
    /// past `limits`.
    pub fn new(format: ObjectFormat, pack: &'a [u8], limits: Limits) -> Result<Self> {
        let data_len = pack
            .len()
            .checked_sub(format.oid_len())
            .filter(|len| *len >= HEADER_SIZE)
            .ok_or(Error::Invalid("pack"))?;
        let (data, trailer) = pack.split_at(data_len);
        let mut checksum = Checksum::new(format);
        checksum.update(data);
        if checksum.finish()?.as_bytes() != trailer {
            return Err(Error::Invalid("pack checksum"));
        }
        let (header, entries) = data.split_at(HEADER_SIZE);
        let field = |range: std::ops::Range<usize>| -> Result<u32> {
            let bytes = header.get(range).and_then(|bytes| bytes.try_into().ok());
            bytes.map(u32::from_be_bytes).ok_or(Error::Invalid("pack"))
        };
        if header.get(..4) != Some(b"PACK") || !matches!(field(4..8)?, 2 | 3) {
            return Err(Error::Invalid("pack header"));
        }
        let count = usize::try_from(field(8..12)?).map_err(|_| Error::TooLarge("pack"))?;
        if count > limits.objects {
            return Err(Error::TooLarge("pack object count"));
        }
        // The tables below are sized by `count`, so a small pack must not claim a large one.
        if count > entries.len() / MIN_ENTRY_SIZE {
            return Err(Error::Invalid("pack object count"));
        }

        let mut zlib = DecompressStream::new(deflate_turbo::Format::Zlib);
        let mut offsets = Vec::with_capacity(count);
        let mut raw = Vec::with_capacity(count);
        let mut offset_uses = vec![0usize; count];
        let mut ref_uses = HashMap::new();
        let mut inflated = 0usize;
        let mut offset = 0;
        for _ in 0..count {
            offsets.push(offset);
            let (entry, end) = parse_entry(
                format,
                &mut zlib,
                entries,
                offset,
                &offsets,
                limits.object_size,
            )?;
            match entry.base {
                Base::Whole(_) => {}
                Base::Offset(base) => {
                    let uses = offset_uses.get_mut(base).ok_or(Error::Invalid("pack"))?;
                    *uses = uses.wrapping_add(1);
                }
                Base::Reference(base) => {
                    let uses = ref_uses.entry(base).or_insert(0usize);
                    *uses = uses.wrapping_add(1);
                }
            }
            inflated = entry
                .data
                .as_ref()
                .and_then(|data| inflated.checked_add(data.len()))
                .filter(|size| *size <= limits.expanded_size)
                .ok_or(Error::TooLarge("expanded pack"))?;
            raw.push(entry);
            offset = end;
        }
        if offset != entries.len() {
            return Err(Error::Invalid("pack trailing data"));
        }
        Ok(Self {
            format,
            limits,
            raw,
            resolved: vec![None; count],
            offset_uses,
            ref_uses,
            kept: HashMap::new(),
            queue: (0..count).collect(),
            waiting_index: HashMap::new(),
            waiting_oid: HashMap::new(),
            unasked: Vec::new(),
            absent: HashMap::new(),
            remaining: count,
            expanded: 0,
            current: Vec::new(),
        })
    }

    /// The number of objects the pack holds.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.resolved.len()
    }

    /// Whether the pack holds no objects.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.resolved.is_empty()
    }

    /// Resolves the next object.
    ///
    /// Entries come out in an order where every delta follows its base, and each comes out
    /// once. Dropped bases are not kept, so the caller must store each entry as it comes.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for an entry that doesn't parse or a bad delta,
    /// [`Error::Collision`] for a SHA-1 collision attack, [`Error::TooLarge`] past the limits,
    /// and [`Error::Missing`] for a base neither the pack nor the caller has.
    pub fn step(&mut self) -> Result<Step<'_>> {
        while let Some(index) = self.queue.pop_front() {
            if let Some((oid, kind, base)) = self.resolve(index)? {
                let stored = self.raw.get(index).ok_or(Error::Invalid("pack"))?.stored;
                let body = match self.kept.get(&oid) {
                    Some(kept) => kept.body.as_slice(),
                    None => self.current.as_slice(),
                };
                return Ok(Step::Entry(Entry {
                    oid,
                    kind,
                    body,
                    base,
                    stored,
                }));
            }
        }
        if self.remaining == 0 {
            return Ok(Step::Done);
        }
        while let Some(oid) = self.unasked.last().copied() {
            if self.waiting_oid.contains_key(&oid) {
                return Ok(Step::NeedBase(oid));
            }
            self.unasked.pop();
        }
        Err(self
            .absent
            .keys()
            .next()
            .map_or(Error::Invalid("pack"), |oid| Error::Missing(*oid)))
    }

    /// Answers [`Step::NeedBase`] with the base's kind and body, or `None` if the caller
    /// doesn't have it. The caller vouches that `body` hashes to `oid`.
    pub fn provide(&mut self, oid: Oid, base: Option<(ObjectKind, Vec<u8>)>) {
        let Some((kind, body)) = base else {
            if let Some(waiting) = self.waiting_oid.remove(&oid) {
                self.absent.insert(oid, waiting);
            }
            return;
        };
        let uses = self.ref_uses.remove(&oid).unwrap_or_default();
        self.kept.insert(
            oid,
            Kept {
                kind,
                body,
                depth: 0,
                uses,
            },
        );
        self.release(oid);
    }

    /// Queues the deltas waiting on `oid`, now that it is known.
    fn release(&mut self, oid: Oid) {
        let waiting = self.waiting_oid.remove(&oid).into_iter();
        self.queue
            .extend(waiting.chain(self.absent.remove(&oid)).flatten());
    }

    /// Resolves entry `index` into `current` or `kept`, or parks it until its base is known.
    fn resolve(&mut self, index: usize) -> Result<Option<Resolved>> {
        let raw = self.raw.get_mut(index).ok_or(Error::Invalid("pack"))?;
        let base_oid = match raw.base {
            Base::Whole(_) => None,
            Base::Offset(base) => {
                let Some((oid, _)) = self.resolved.get(base).copied().flatten() else {
                    self.waiting_index.entry(base).or_default().push(index);
                    return Ok(None);
                };
                Some(oid)
            }
            Base::Reference(base) => {
                if !self.kept.contains_key(&base) {
                    if let Some(waiting) = self.absent.get_mut(&base) {
                        waiting.push(index);
                    } else {
                        let waiting = self.waiting_oid.entry(base).or_insert_with(|| {
                            self.unasked.push(base);
                            Vec::new()
                        });
                        waiting.push(index);
                    }
                    return Ok(None);
                }
                Some(base)
            }
        };
        let data = raw.data.take().ok_or(Error::Invalid("pack"))?;
        let (kind, body, depth, base) = match (base_oid, &raw.base) {
            (None, Base::Whole(kind)) => (*kind, data, 0, None),
            (Some(base_oid), _) => {
                let hash_map::Entry::Occupied(mut slot) = self.kept.entry(base_oid) else {
                    return Err(Error::Invalid("pack"));
                };
                let kept = slot.get_mut();
                let depth = kept
                    .depth
                    .checked_add(1)
                    .filter(|depth| *depth <= self.limits.delta_depth)
                    .ok_or(Error::TooLarge("delta chain"))?;
                let body = delta::apply(&kept.body, &data, self.limits.object_size)
                    .ok_or(Error::Invalid("pack delta"))?;
                let kind = kept.kind;
                kept.uses = kept.uses.saturating_sub(1);
                if kept.uses == 0 {
                    slot.remove();
                }
                (kind, body, depth, Some((base_oid, data.len())))
            }
            (None, _) => return Err(Error::Invalid("pack")),
        };
        if !object::valid(self.format, kind, &body) {
            return Err(Error::Invalid("pack object"));
        }
        let oid = object::hash(self.format, kind, &body)?;
        self.expanded = self
            .expanded
            .checked_add(body.len())
            .filter(|size| *size <= self.limits.expanded_size)
            .ok_or(Error::TooLarge("expanded pack"))?;

        let slot = self.resolved.get_mut(index).ok_or(Error::Invalid("pack"))?;
        *slot = Some((oid, depth));
        self.remaining = self.remaining.saturating_sub(1);
        let uses = self
            .offset_uses
            .get(index)
            .copied()
            .unwrap_or_default()
            .saturating_add(self.ref_uses.remove(&oid).unwrap_or_default());
        if uses == 0 {
            self.current = body;
        } else {
            match self.kept.entry(oid) {
                hash_map::Entry::Occupied(mut kept) => {
                    kept.get_mut().uses = kept.get().uses.saturating_add(uses);
                    self.current = body;
                }
                hash_map::Entry::Vacant(slot) => {
                    slot.insert(Kept {
                        kind,
                        body,
                        depth,
                        uses,
                    });
                }
            }
        }
        if let Some(waiting) = self.waiting_index.remove(&index) {
            self.queue.extend(waiting);
        }
        self.release(oid);
        Ok(Some((oid, kind, base)))
    }
}

/// Reads an entry's type and size: four size bits beside the type, then seven per byte.
fn entry_header(input: &mut &[u8], limit: usize) -> Result<(u8, usize)> {
    let (&first, rest) = input.split_first().ok_or(Error::Invalid("pack entry"))?;
    *input = rest;
    let kind = (first >> 4) & 7;
    let mut size = usize::from(first & 0x0f);
    let mut byte = first;
    let mut shift = 4u32;
    for _ in 1..MAX_HEADER_BYTES {
        if byte & 0x80 == 0 {
            return if size <= limit {
                Ok((kind, size))
            } else {
                Err(Error::TooLarge("pack object"))
            };
        }
        let (&next, rest) = input.split_first().ok_or(Error::Invalid("pack entry"))?;
        *input = rest;
        byte = next;
        let part = delta::shl_exact(usize::from(byte & 0x7f), shift)
            .ok_or(Error::TooLarge("pack object"))?;
        size = size
            .checked_add(part)
            .ok_or(Error::TooLarge("pack object"))?;
        shift = shift.wrapping_add(7);
    }
    Err(Error::Invalid("pack entry"))
}

/// Reads an offset delta's base distance and returns the base's offset.
fn offset_base(input: &mut &[u8], offset: usize) -> Result<usize> {
    let (&first, rest) = input.split_first().ok_or(Error::Invalid("pack entry"))?;
    *input = rest;
    let mut byte = first;
    let mut distance = usize::from(byte & 0x7f);
    for _ in 1..MAX_HEADER_BYTES {
        if byte & 0x80 == 0 {
            return offset
                .checked_sub(distance)
                .filter(|_| distance != 0)
                .ok_or(Error::Invalid("pack delta offset"));
        }
        let (&next, rest) = input.split_first().ok_or(Error::Invalid("pack entry"))?;
        *input = rest;
        byte = next;
        distance = distance
            .checked_add(1)
            .and_then(|n| n.checked_mul(128))
            .and_then(|n| n.checked_add(usize::from(byte & 0x7f)))
            .ok_or(Error::Invalid("pack delta offset"))?;
    }
    Err(Error::Invalid("pack entry"))
}

/// Inflates the zlib stream at the start of `input`, returning it and the bytes it took.
///
/// The buffer grows only as output appears, so a header cannot reserve its declared size with a
/// tiny stream. One byte of room past `size` catches a stream longer than its header says.
fn inflate(zlib: &mut DecompressStream, input: &[u8], size: usize) -> Result<(Vec<u8>, usize)> {
    zlib.reset();
    let room = size.checked_add(1).ok_or(Error::TooLarge("pack object"))?;
    let mut output = vec![0; room.min(INFLATE_CHUNK)];
    let (mut consumed, mut written) = (0usize, 0usize);
    loop {
        let result = zlib
            .decompress(
                input.get(consumed..).unwrap_or_default(),
                output.get_mut(written..).unwrap_or_default(),
            )
            .map_err(|_| Error::Invalid("pack zlib stream"))?;
        consumed = consumed.saturating_add(result.consumed);
        written = written.saturating_add(result.written);
        if result.status == Status::StreamEnd {
            break;
        }
        // Room left over means the input ran out: the stream is truncated.
        if written < output.len() || output.len() == room {
            return Err(Error::Invalid("pack zlib stream"));
        }
        output.resize(room.min(output.len().saturating_mul(2)), 0);
    }
    if written != size {
        return Err(Error::Invalid("pack object size"));
    }
    output.truncate(size);
    Ok((output, consumed))
}

/// Parses the entry at `offset` within `entries`, the pack between its header and trailer.
fn parse_entry<'a>(
    format: ObjectFormat,
    zlib: &mut DecompressStream,
    entries: &'a [u8],
    offset: usize,
    offsets: &[usize],
    limit: usize,
) -> Result<(Raw<'a>, usize)> {
    let mut input = entries.get(offset..).ok_or(Error::Invalid("pack"))?;
    let (code, size) = entry_header(&mut input, limit)?;
    let base = match code {
        OFS_DELTA => {
            let base = offset_base(&mut input, offset)?;
            Base::Offset(
                offsets
                    .binary_search(&base)
                    .map_err(|_| Error::Invalid("pack delta offset"))?,
            )
        }
        REF_DELTA => {
            let (oid, rest) = input
                .split_at_checked(format.oid_len())
                .ok_or(Error::Invalid("pack entry"))?;
            input = rest;
            Base::Reference(Oid::from_bytes(oid).ok_or(Error::Invalid("pack entry"))?)
        }
        code => Base::Whole(ObjectKind::from_code(code).ok_or(Error::Invalid("pack entry"))?),
    };
    let (data, consumed) = inflate(zlib, input, size)?;
    let stored = input.get(..consumed).ok_or(Error::Invalid("pack"))?;
    let end = entries
        .len()
        .saturating_sub(input.len())
        .saturating_add(consumed);
    Ok((
        Raw {
            base,
            data: Some(data),
            stored,
        },
        end,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::pack::{write_header, write_ref_delta_header};

    #[test]
    fn entry_sizes_past_64_bits_are_too_large() {
        let header = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
        let parsed = entry_header(&mut &header[..], usize::MAX);
        assert!(matches!(parsed, Err(Error::TooLarge(_))));
    }

    #[test]
    fn thin_pack_asks_once_for_each_missing_base() -> Result<()> {
        let format = ObjectFormat::Sha256;
        let delta = [1, 1, 1, b'x'];
        let stored = object::compress(&delta);
        let bases: Vec<Oid> = (0..50_000).map(|_| Oid::Sha256(rand::random())).collect();
        let mut pack = Vec::new();
        write_header(bases.len(), &mut pack)?;
        for base in &bases {
            write_ref_delta_header(delta.len(), *base, &mut pack);
            pack.extend_from_slice(&stored);
        }
        let mut checksum = Checksum::new(format);
        checksum.update(&pack);
        pack.extend_from_slice(checksum.finish()?.as_bytes());

        let mut decoder = PackDecoder::new(format, &pack, Limits::default())?;
        let mut asked = HashSet::new();
        let missing = loop {
            match decoder.step() {
                Ok(Step::NeedBase(oid)) => {
                    assert!(asked.insert(oid));
                    decoder.provide(oid, None);
                }
                Ok(_) => return Err(Error::Invalid("a pack of absent bases resolved")),
                Err(Error::Missing(oid)) => break oid,
                Err(error) => return Err(error),
            }
        };
        assert_eq!(asked, bases.iter().copied().collect());
        assert!(asked.contains(&missing));
        Ok(())
    }
}
