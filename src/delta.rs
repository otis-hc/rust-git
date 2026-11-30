//! Git's delta format: copies from a base object and literal inserts.

const MAX_VARINT_BYTES: usize = 10;

/// `part << shift`, or `None` if that drops set bits.
pub(crate) fn shl_exact(part: usize, shift: u32) -> Option<usize> {
    part.checked_shl(shift)
        .filter(|value| value.checked_shr(shift) == Some(part))
}

fn varint(input: &mut &[u8]) -> Option<usize> {
    let mut value = 0usize;
    let mut shift = 0u32;
    for _ in 0..MAX_VARINT_BYTES {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        value = value.checked_add(shl_exact(usize::from(byte & 0x7f), shift)?)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift = shift.checked_add(7)?;
    }
    None
}

/// The base size and result size a delta declares.
#[must_use]
pub fn sizes(mut delta: &[u8]) -> Option<(usize, usize)> {
    Some((varint(&mut delta)?, varint(&mut delta)?))
}

/// Applies `delta` to `base`, refusing results longer than `limit` bytes.
///
/// ```
/// let delta = [15, 15, 0x91, 0, 6, 4, b'n', b'e', b'w', b' ', 0x91, 10, 5];
/// let result = rust_git::delta::apply(b"hello old world", &delta, 1024);
/// assert_eq!(result.as_deref(), Some(&b"hello new world"[..]));
/// ```
#[must_use]
pub fn apply(base: &[u8], mut delta: &[u8], limit: usize) -> Option<Vec<u8>> {
    if varint(&mut delta)? != base.len() {
        return None;
    }
    let result_len = varint(&mut delta)?;
    if result_len > limit {
        return None;
    }
    // The declared length is unchecked until the end; don't let it reserve memory up front.
    let mut out = Vec::with_capacity(result_len.min(base.len().saturating_add(delta.len())));
    while let Some((&command, rest)) = delta.split_first() {
        delta = rest;
        let chunk = if command & 0x80 == 0 {
            let size = usize::from(command);
            if size == 0 {
                return None;
            }
            let (insert, rest) = delta.split_at_checked(size)?;
            delta = rest;
            insert
        } else {
            let mut field = |bits: &[(u8, u32)]| -> Option<usize> {
                let mut value = 0usize;
                for &(mask, shift) in bits {
                    if command & mask != 0 {
                        let (&byte, rest) = delta.split_first()?;
                        delta = rest;
                        value |= usize::from(byte).checked_shl(shift)?;
                    }
                }
                Some(value)
            };
            let offset = field(&[(1, 0), (2, 8), (4, 16), (8, 24)])?;
            let size = match field(&[(0x10, 0), (0x20, 8), (0x40, 16)])? {
                0 => 0x1_0000,
                size => size,
            };
            base.get(offset..offset.checked_add(size)?)?
        };
        if out.len().checked_add(chunk.len())? > result_len {
            return None;
        }
        out.extend_from_slice(chunk);
    }
    (out.len() == result_len).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overruns_and_malformed_commands() {
        assert!(apply(b"a", &[1, 2, 2, b'a', b'b'], 1).is_none());
        assert!(apply(b"a", &[1, 1, 0], 1).is_none());
        assert!(apply(b"a", &[2, 1, 1, b'a'], 1).is_none());
        assert!(apply(b"a", &[1, 1, 0x91, 1, 1], 1).is_none());
        let past_64_bits = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 0,
        ];
        assert!(sizes(&past_64_bits).is_none());
    }
}
