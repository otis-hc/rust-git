use std::cmp::Reverse;
use std::collections::HashMap;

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
/// Inflated bytes [`PackDecoder::new`] keeps for [`PackDecoder::step`]. Entries past it are
/// inflated again when resolved, so a small pack of very compressible entries can't make the
/// decoder hold its whole expanded size up front. Unit tests use a small one, to cross it
/// cheaply.
const KEEP_INFLATED: usize = if cfg!(test) { 64 << 10 } else { 64 << 20 };
/// Delta base bytes [`PackDecoder::step`] keeps. Past it the bases furthest down the stack are
/// dropped and rebuilt from the pack when needed again, as git's `index-pack` does. Unit tests
/// use a small one, to cross it cheaply.
const KEEP_BASES: usize = if cfg!(test) { 64 << 10 } else { 64 << 20 };

#[derive(Debug)]
enum Base {
    Whole(ObjectKind),
    Offset(usize),
    Reference(Oid),
}

#[derive(Debug)]
struct Raw<'a> {
    /// Its kind, or `None` for a delta, whose base the decoder's tables hold.
    whole: Option<ObjectKind>,
    /// The inflated body or delta, if kept until the entry is resolved.
    data: Option<Vec<u8>>,
    /// The inflated length of `stored`.
    size: usize,
    stored: &'a [u8],
}

impl Raw<'_> {
    /// The inflated body or delta, from the pack again.
    fn inflate(&self) -> Result<Vec<u8>> {
        object::decompress(self.stored, self.size).ok_or(Error::Invalid("pack zlib stream"))
    }
}

/// A resolved object with deltas on it left to resolve. On [`PackDecoder`]'s stack, a delta's
/// frame sits right above its base's.
#[derive(Debug)]
struct Frame {
    /// Its pack entry, or `None` for a base the caller provided, which can't be rebuilt.
    index: Option<usize>,
    oid: Oid,
    kind: ObjectKind,
    depth: u8,
    /// `None` once dropped.
    body: Option<Vec<u8>>,
    /// The deltas on it left to resolve, the next last.
    deltas: Vec<usize>,
}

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
/// [`new`](Self::new) checks the trailing checksum and every entry within [`Limits`].
/// [`step`](Self::step) then yields each whole object followed by the deltas on it, depth
/// first, and asks for bases a thin pack leaves out. Delta bases are kept while deltas on them
/// are left, up to 64 MiB; past that the furthest from use are dropped and rebuilt from the
/// pack when needed, so memory stays bounded however the pack arranges its deltas.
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
    /// Offset deltas as (base index, delta index), sorted.
    offset_deltas: Vec<(usize, usize)>,
    /// Reference deltas by the base they name, until it resolves.
    ref_deltas: HashMap<Oid, Vec<usize>>,
    /// Bases reference deltas name, in the order first named, to ask the caller for.
    unasked: Vec<Oid>,
    /// Where to look on for the next whole entry.
    next_whole: usize,
    stack: Vec<Frame>,
    /// Body bytes `stack` holds.
    held: usize,
    /// Body bytes rebuilt after being dropped; at most `limits.expanded_size`, which bounds the
    /// work a pack can cause by arranging its deltas.
    rebuilt: usize,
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
        let mut offset_deltas = Vec::new();
        let mut ref_deltas: HashMap<Oid, Vec<usize>> = HashMap::new();
        let mut unasked = Vec::new();
        let mut inflated = 0usize;
        let mut keep = KEEP_INFLATED;
        let mut offset = 0;
        for index in 0..count {
            offsets.push(offset);
            let (entry, base, end) = parse_entry(
                format,
                &mut zlib,
                entries,
                offset,
                &offsets,
                limits.object_size,
                &mut keep,
            )?;
            match base {
                Base::Whole(_) => {}
                Base::Offset(base) => offset_deltas.push((base, index)),
                Base::Reference(base) => ref_deltas
                    .entry(base)
                    .or_insert_with(|| {
                        unasked.push(base);
                        Vec::new()
                    })
                    .push(index),
            }
            inflated = inflated
                .checked_add(entry.size)
                .filter(|size| *size <= limits.expanded_size)
                .ok_or(Error::TooLarge("expanded pack"))?;
            raw.push(entry);
            offset = end;
        }
        if offset != entries.len() {
            return Err(Error::Invalid("pack trailing data"));
        }
        offset_deltas.sort_unstable();
        unasked.reverse();
        Ok(Self {
            format,
            limits,
            raw,
            offset_deltas,
            ref_deltas,
            unasked,
            next_whole: 0,
            stack: Vec::new(),
            held: 0,
            rebuilt: 0,
            remaining: count,
            expanded: 0,
            current: Vec::new(),
        })
    }

    /// The number of objects the pack holds.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.raw.len()
    }

    /// Whether the pack holds no objects.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Resolves the next object.
    ///
    /// Entries come out in an order where every delta follows its base, and each comes out
    /// once. Their bodies are not kept for the caller, who must store each entry as it comes.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for an entry that doesn't parse or a bad delta,
    /// [`Error::Collision`] for a SHA-1 collision attack, [`Error::TooLarge`] past the limits,
    /// and [`Error::Missing`] for a base neither the pack nor the caller has.
    pub fn step(&mut self) -> Result<Step<'_>> {
        loop {
            let next = match self.stack.last_mut() {
                Some(top) => top.deltas.pop(),
                None => self.next_whole(),
            };
            if let Some(index) = next {
                return self.resolve(index);
            }
            let Some(done) = self.stack.pop() else { break };
            self.held = self
                .held
                .saturating_sub(done.body.map_or(0, |body| body.len()));
        }
        if self.remaining == 0 {
            return Ok(Step::Done);
        }
        while let Some(oid) = self.unasked.pop() {
            if self.ref_deltas.contains_key(&oid) {
                return Ok(Step::NeedBase(oid));
            }
        }
        Err(self
            .ref_deltas
            .keys()
            .next()
            .map_or(Error::Invalid("pack"), |oid| Error::Missing(*oid)))
    }

    /// Answers [`Step::NeedBase`] with the base's kind and body, or `None` if the caller
    /// doesn't have it. The caller vouches that `body` hashes to `oid`.
    pub fn provide(&mut self, oid: Oid, base: Option<(ObjectKind, Vec<u8>)>) {
        // Without it, the deltas stay: the base may still turn up as a delta on another.
        let Some((kind, body)) = base else { return };
        let Some(deltas) = self.ref_deltas.remove(&oid) else {
            return;
        };
        self.held = self.held.saturating_add(body.len());
        self.stack.push(Frame {
            index: None,
            oid,
            kind,
            depth: 0,
            body: Some(body),
            deltas,
        });
    }

    fn next_whole(&mut self) -> Option<usize> {
        while let Some(raw) = self.raw.get(self.next_whole) {
            let index = self.next_whole;
            self.next_whole = index.saturating_add(1);
            if raw.whole.is_some() {
                return Some(index);
            }
        }
        None
    }

    /// Resolves entry `index`, a whole object or a delta on the top of the stack, and pushes
    /// it if deltas on it are left.
    fn resolve(&mut self, index: usize) -> Result<Step<'_>> {
        let raw = self.raw.get_mut(index).ok_or(Error::Invalid("pack"))?;
        let data = match raw.data.take() {
            Some(data) => data,
            None => raw.inflate()?,
        };
        let stored = raw.stored;
        let (kind, body, depth, base) = if let Some(kind) = raw.whole {
            (kind, data, 0, None)
        } else {
            self.rebuild_top()?;
            let top = self.stack.last_mut().ok_or(Error::Invalid("pack"))?;
            let depth = top
                .depth
                .checked_add(1)
                .filter(|depth| *depth <= self.limits.delta_depth)
                .ok_or(Error::TooLarge("delta chain"))?;
            let base_body = top.body.as_deref().ok_or(Error::Invalid("pack"))?;
            let body = delta::apply(base_body, &data, self.limits.object_size)
                .ok_or(Error::Invalid("pack delta"))?;
            // Past its last delta a base is only needed to rebuild the frames above it.
            if top.deltas.is_empty()
                && top.index.is_some()
                && let Some(done) = top.body.take()
            {
                self.held = self.held.saturating_sub(done.len());
            }
            (top.kind, body, depth, Some((top.oid, data.len())))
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
        self.remaining = self.remaining.saturating_sub(1);

        let mut deltas = self.ref_deltas.remove(&oid).unwrap_or_default();
        deltas.extend(deltas_on(&self.offset_deltas, index));
        // Deltas with deltas on them go last, so the rest are done before the chain moves on
        // and this base can be dropped.
        deltas.sort_by_cached_key(|delta| Reverse(deltas_on(&self.offset_deltas, *delta).next()));
        let kept = !deltas.is_empty();
        if kept {
            self.held = self.held.saturating_add(body.len());
            self.stack.push(Frame {
                index: Some(index),
                oid,
                kind,
                depth,
                body: Some(body),
                deltas,
            });
            self.evict(self.stack.len().saturating_sub(1));
        } else {
            self.current = body;
        }
        let body = if kept {
            let top = self.stack.last().and_then(|top| top.body.as_deref());
            top.ok_or(Error::Invalid("pack"))?
        } else {
            self.current.as_slice()
        };
        Ok(Step::Entry(Entry {
            oid,
            kind,
            body,
            base,
            stored,
        }))
    }

    /// Rebuilds the top frame's body if it was dropped, up from the nearest frame below that
    /// kept its own.
    fn rebuild_top(&mut self) -> Result<()> {
        let from = match self.stack.iter().rposition(|frame| frame.body.is_some()) {
            Some(at) if at.saturating_add(1) == self.stack.len() => return Ok(()),
            Some(at) => at.saturating_add(1),
            None => 0,
        };
        for at in from..self.stack.len() {
            let frame = self.stack.get(at).ok_or(Error::Invalid("pack"))?;
            let raw = frame
                .index
                .and_then(|index| self.raw.get(index))
                .ok_or(Error::Invalid("pack"))?;
            let data = raw.inflate()?;
            let body = if raw.whole.is_some() {
                data
            } else {
                let below = at.checked_sub(1).and_then(|below| self.stack.get(below));
                let base = below.and_then(|below| below.body.as_deref());
                let base = base.ok_or(Error::Invalid("pack"))?;
                delta::apply(base, &data, self.limits.object_size)
                    .ok_or(Error::Invalid("pack delta"))?
            };
            self.rebuilt = self
                .rebuilt
                .checked_add(body.len())
                .filter(|size| *size <= self.limits.expanded_size)
                .ok_or(Error::TooLarge("delta base rebuilds"))?;
            self.held = self.held.saturating_add(body.len());
            if let Some(frame) = self.stack.get_mut(at) {
                frame.body = Some(body);
            }
            self.evict(at);
        }
        Ok(())
    }

    /// Drops bodies of frames below `keep`, bottom first, until the stack holds at most
    /// [`KEEP_BASES`]. Provided bases are kept, as they can't be rebuilt.
    fn evict(&mut self, keep: usize) {
        for frame in self.stack.iter_mut().take(keep) {
            if self.held <= KEEP_BASES {
                break;
            }
            if frame.index.is_some()
                && let Some(body) = frame.body.take()
            {
                self.held = self.held.saturating_sub(body.len());
            }
        }
    }
}

/// The offset deltas on entry `index`.
fn deltas_on(offset_deltas: &[(usize, usize)], index: usize) -> impl Iterator<Item = usize> {
    let start = offset_deltas.partition_point(|(base, _)| *base < index);
    offset_deltas
        .get(start..)
        .unwrap_or_default()
        .iter()
        .take_while(move |(base, _)| *base == index)
        .map(|(_, delta)| *delta)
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

/// Checks that the zlib stream at the start of `input` holds `size` bytes, and returns the
/// bytes it took and, if `keep`, what it holds.
///
/// A kept body's buffer grows only as output appears, so a header cannot reserve its declared
/// size with a tiny stream; otherwise one chunk is reused. One byte of room past `size` catches
/// a stream longer than its header says.
fn inflate(
    zlib: &mut DecompressStream,
    input: &[u8],
    size: usize,
    keep: bool,
) -> Result<(Option<Vec<u8>>, usize)> {
    zlib.reset();
    let room = size.checked_add(1).ok_or(Error::TooLarge("pack object"))?;
    let mut output = vec![0; room.min(INFLATE_CHUNK)];
    // `discarded` counts output already dropped from a reused chunk.
    let (mut consumed, mut written, mut discarded) = (0usize, 0usize, 0usize);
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
        if written < output.len() || discarded.saturating_add(written) >= room {
            return Err(Error::Invalid("pack zlib stream"));
        }
        if keep {
            let grown = room.min(output.len().saturating_mul(2));
            output.reserve_exact(grown.saturating_sub(output.len()));
            output.resize(grown, 0);
        } else {
            discarded = discarded.saturating_add(written);
            written = 0;
        }
    }
    if discarded.saturating_add(written) != size {
        return Err(Error::Invalid("pack object size"));
    }
    output.truncate(written);
    Ok((keep.then_some(output), consumed))
}

/// Parses the entry at `offset` within `entries`, the pack between its header and trailer,
/// keeping it inflated if it fits in what is left of `keep`.
fn parse_entry<'a>(
    format: ObjectFormat,
    zlib: &mut DecompressStream,
    entries: &'a [u8],
    offset: usize,
    offsets: &[usize],
    limit: usize,
    keep: &mut usize,
) -> Result<(Raw<'a>, Base, usize)> {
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
    let kept = keep.checked_sub(size);
    if let Some(left) = kept {
        *keep = left;
    }
    let (data, consumed) = inflate(zlib, input, size, kept.is_some())?;
    let stored = input.get(..consumed).ok_or(Error::Invalid("pack"))?;
    let end = entries
        .len()
        .saturating_sub(input.len())
        .saturating_add(consumed);
    let whole = if let Base::Whole(kind) = base {
        Some(kind)
    } else {
        None
    };
    Ok((
        Raw {
            whole,
            data,
            size,
            stored,
        },
        base,
        end,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::pack::{
        write_entry_header, write_header, write_ofs_delta_header, write_ref_delta_header,
    };

    #[test]
    fn entry_sizes_past_64_bits_are_too_large() {
        let header = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
        let parsed = entry_header(&mut &header[..], usize::MAX);
        assert!(matches!(parsed, Err(Error::TooLarge(_))));
    }

    #[test]
    fn entries_past_the_kept_bytes_inflate_again() -> Result<()> {
        let format = ObjectFormat::Sha256;
        let blob = |len: usize| {
            let byte = rand::random();
            object::Object::new(format, ObjectKind::Blob, vec![byte; len])
        };
        let objects = [
            blob(KEEP_INFLATED - rand::random_range(0..16))?,
            blob(rand::random_range(16..4096))?,
        ];
        let pack = crate::pack::encode(format, &objects)?;
        let mut decoder = PackDecoder::new(format, &pack, Limits::default())?;
        let kept: Vec<bool> = decoder.raw.iter().map(|raw| raw.data.is_some()).collect();
        assert_eq!(kept, [true, false]);
        for object in &objects {
            let Step::Entry(entry) = decoder.step()? else {
                return Err(Error::Invalid("pack ended early"));
            };
            assert_eq!(
                (entry.oid(), entry.body()),
                (object.oid, object.body.as_slice())
            );
        }
        Ok(())
    }

    /// A delta on a `base_len` byte base: its first `copy` bytes, then `insert`.
    fn delta(base_len: usize, copy: u16, insert: [u8; 8]) -> Vec<u8> {
        let mut out = Vec::new();
        for mut size in [base_len, usize::from(copy).saturating_add(insert.len())] {
            loop {
                let [low, ..] = size.to_le_bytes();
                size >>= 7;
                if size == 0 {
                    out.push(low & 0x7f);
                    break;
                }
                out.push(low | 0x80);
            }
        }
        let [low, high] = copy.to_le_bytes();
        out.extend([0x80 | 0x30, low, high, 8]);
        out.extend(insert);
        out
    }

    #[test]
    fn delta_bases_past_the_kept_bytes_are_rebuilt() -> Result<()> {
        let format = ObjectFormat::Sha256;
        let mut root = vec![0; KEEP_BASES / 4];
        rand::fill(root.as_mut_slice());
        let mut entries = Vec::new();
        write_entry_header(ObjectKind::Blob, root.len(), &mut entries);
        entries.extend(object::compress(&root));
        let mut bodies = vec![root];
        let mut offsets = vec![0];
        let mut add = |base: usize, copy: Option<u16>| {
            let base_body: &Vec<u8> = bodies.get(base).ok_or(Error::Invalid("base"))?;
            let copy = match copy {
                Some(copy) => copy,
                None => u16::try_from(base_body.len()).map_err(|_| Error::TooLarge("base"))?,
            };
            let insert = rand::random();
            let data = delta(base_body.len(), copy, insert);
            let at = entries.len();
            let base_at = offsets.get(base).copied().unwrap_or_default();
            let distance = u64::try_from(at.saturating_sub(base_at)).unwrap_or(u64::MAX);
            write_ofs_delta_header(data.len(), distance, &mut entries);
            entries.extend(object::compress(&data));
            let mut body = base_body
                .get(..usize::from(copy))
                .unwrap_or_default()
                .to_vec();
            body.extend(insert);
            let index = bodies.len();
            bodies.push(body);
            offsets.push(at);
            Ok::<_, Error>(index)
        };
        // Each chain level has a side delta whose own delta sits at the pack's end, so the
        // decoder climbs the whole chain with every level still pending.
        let mut chain = 0;
        let mut sides = Vec::new();
        for _ in 0..rand::random_range(16..24) {
            let next = add(chain, None)?;
            sides.push(add(chain, Some(64))?);
            chain = next;
        }
        for side in sides {
            add(side, Some(32))?;
        }
        let mut pack = Vec::new();
        write_header(bodies.len(), &mut pack)?;
        pack.extend(entries);
        let mut checksum = Checksum::new(format);
        checksum.update(&pack);
        pack.extend_from_slice(checksum.finish()?.as_bytes());

        let largest = bodies.iter().map(Vec::len).max().unwrap_or_default();
        let mut expected = HashMap::new();
        for body in bodies {
            expected.insert(object::hash(format, ObjectKind::Blob, &body)?, body);
        }
        let mut decoder = PackDecoder::new(format, &pack, Limits::default())?;
        while let Step::Entry(entry) = decoder.step()? {
            assert_eq!(expected.remove(&entry.oid()).as_deref(), Some(entry.body()));
            assert!(decoder.held.saturating_sub(largest) <= KEEP_BASES);
        }
        assert!(expected.is_empty());
        assert!(decoder.rebuilt > 0);
        Ok(())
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
