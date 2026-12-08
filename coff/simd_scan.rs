//! Scans CodeView symbol records for references to local type indices.

use fearless_simd::{Level, dispatch, prelude::*};
use std::ops::Range;

const TYPE_BASE: u32 = 0x1000;

#[inline(always)]
fn offer_pos(pos: usize, reached: &mut [bool], queue: &mut Vec<usize>) {
    if !reached[pos] {
        reached[pos] = true;
        queue.push(pos);
    }
}

#[inline(always)]
fn scan_words_scalar(bytes: &[u8], limit: usize, reached: &mut [bool], queue: &mut Vec<usize>) {
    for word in bytes.as_chunks::<4>().0 {
        let pos = u32::from_le_bytes(*word).wrapping_sub(TYPE_BASE) as usize;
        if pos < limit {
            offer_pos(pos, reached, queue);
        }
    }
}

// Inline the whole record walk into dispatch's target-feature context.
#[inline(always)]
fn scan_records<S: Simd>(
    simd: S,
    mut bytes: &[u8],
    mut dead: &[Range<usize>],
    limit: u32,
    reached: &mut [bool],
    queue: &mut Vec<usize>,
) {
    let limit_vector = S::u32s::splat(simd, limit);
    let end = bytes.len();
    while let Some(header) = bytes.first_chunk::<4>() {
        let whole = 2 + u16::from_le_bytes([header[0], header[1]]) as usize;
        let (mut record, rest) = match bytes.split_at_checked(whole) {
            Some((record, rest)) if whole >= 4 => {
                if !dead.is_empty() {
                    let at = end - bytes.len();
                    while let Some((span, next)) = dead.split_first() {
                        if span.end > at {
                            break;
                        }
                        dead = next;
                    }
                    if let Some(span) = dead.first() {
                        if span.start <= at {
                            let skip = (span.end - at).max(whole).min(bytes.len());
                            bytes = &bytes[skip..];
                            continue;
                        }
                    }
                }
                (record, rest)
            }
            // Preserve the best-effort scan of a malformed trailing record.
            _ => (bytes, &[][..]),
        };

        while let Some((block, tail)) = record.split_at_checked(S::u32s::LEN * 4) {
            let mut words = S::u32s::from_bytes(S::u8s::from_slice(simd, block));
            if cfg!(target_endian = "big") {
                words = words.swap_bytes();
            }
            let positions = words - TYPE_BASE;
            let mut mask = positions.simd_lt(limit_vector).to_bitmask() as u32;
            // Reload just the matching words to keep the vector out of the queueing loop.
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let pos = u32::from_le_bytes(block.as_chunks::<4>().0[lane]) - TYPE_BASE;
                offer_pos(pos as usize, reached, queue);
            }
            record = tail;
        }
        scan_words_scalar(record, limit as usize, reached, queue);
        bytes = rest;
    }
}

/// Scans surviving CodeView records for type indices in `0x1000..0x1000 + limit`
/// and adds newly reached indices to `queue`.
pub(crate) fn scan_debug_s_records(
    level: Level,
    bytes: &[u8],
    dead: &[Range<usize>],
    limit: usize,
    reached: &mut [bool],
    queue: &mut Vec<usize>,
) {
    if limit == 0 || bytes.len() < 4 {
        return;
    }
    debug_assert!(reached.len() >= limit);
    // Clamp to the number of representable indices so values below TYPE_BASE
    // wrap to positions outside the accepted range.
    let limit = limit.min((u32::MAX - TYPE_BASE + 1) as usize) as u32;
    dispatch!(level, simd => scan_records(simd, bytes, dead, limit, reached, queue));
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 257;
    const LAST: u32 = TYPE_BASE + LIMIT as u32 - 1;

    fn scan_scalar(
        bytes: &[u8],
        dead: &[Range<usize>],
        limit: usize,
        reached: &mut [bool],
        queue: &mut Vec<usize>,
    ) {
        let mut at = 0;
        let mut dead_idx = 0;
        while at + 4 <= bytes.len() {
            let whole = 2 + u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
            let end = if whole < 4 || at + whole > bytes.len() {
                bytes.len()
            } else {
                while dead_idx < dead.len() && dead[dead_idx].end <= at {
                    dead_idx += 1;
                }
                if dead_idx < dead.len() && dead[dead_idx].start <= at {
                    at = dead[dead_idx].end.max(at + whole);
                    continue;
                }
                at + whole
            };
            for word in bytes[at..end].as_chunks::<4>().0 {
                let value = u32::from_le_bytes(*word);
                if value >= TYPE_BASE {
                    let pos = (value - TYPE_BASE) as usize;
                    if pos < limit && !reached[pos] {
                        reached[pos] = true;
                        queue.push(pos);
                    }
                }
            }
            at = end;
        }
    }

    fn assert_matches_scalar(bytes: &[u8], dead: &[Range<usize>], limit: usize) -> Vec<usize> {
        let mut expected = vec![false; limit];
        let mut expected_queue = Vec::new();
        scan_scalar(bytes, dead, limit, &mut expected, &mut expected_queue);

        let native = Level::new();
        let levels = [native, Level::baseline(), Level::fallback()];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let levels = levels.into_iter().chain(native.as_avx2().map(Level::Avx2));
        for level in levels {
            let mut reached = vec![false; limit];
            let mut queue = Vec::new();
            scan_debug_s_records(level, bytes, dead, limit, &mut reached, &mut queue);
            assert_eq!(queue, expected_queue, "queue at {level:?}, {} bytes", bytes.len());
            assert_eq!(reached, expected, "reachability at {level:?}, {} bytes", bytes.len());

            scan_debug_s_records(level, bytes, dead, limit, &mut reached, &mut queue);
            assert_eq!(queue, expected_queue, "duplicate indices at {level:?}");
            assert_eq!(reached, expected, "repeated scan at {level:?}");
        }
        expected_queue
    }

    fn push_record(bytes: &mut Vec<u8>, size: usize, words: impl Iterator<Item = u32>) {
        let start = bytes.len();
        bytes.extend_from_slice(&((size - 2) as u16).to_le_bytes());
        bytes.extend_from_slice(&0x110fu16.to_le_bytes());
        for word in words.take(size / 4 - 1) {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.resize(start + size, 0xff);
    }

    #[test]
    fn scans_all_widths_and_preserves_queue_order() {
        let values = [
            0,
            0x0fff,
            LAST,
            TYPE_BASE,
            LAST + 1,
            0x7fff_ffff,
            0x8000_0000,
            0x8000_1000,
            u32::MAX,
            LAST,
        ];
        let mut mixed = Vec::new();
        for size in 4..=147 {
            for offset in 0..values.len() {
                let start = mixed.len();
                push_record(&mut mixed, size, values.into_iter().cycle().skip(offset));
                assert_matches_scalar(&mixed[start..], &[], LIMIT);
            }
        }
        mixed.extend_from_slice(&[0, 0x10, 0]);
        assert_eq!(assert_matches_scalar(&mixed, &[], LIMIT), [LIMIT - 1, 0]);
        assert!(assert_matches_scalar(&mixed, &[], 0).is_empty());
        for size in 0..4 {
            assert!(assert_matches_scalar(&mixed[..size], &[], LIMIT).is_empty());
        }
    }

    #[test]
    fn skips_dead_spans_and_scans_malformed_suffixes() {
        let mut bytes = Vec::new();
        for i in 0..8 {
            push_record(&mut bytes, 20, std::iter::repeat(TYPE_BASE + i));
        }

        let dead = [0..20, 40..80, 60..100, 140..160];
        assert_eq!(assert_matches_scalar(&bytes, &dead, LIMIT), [1, 5, 6]);

        for length in [0u16, 1, 180] {
            let mut malformed = bytes.clone();
            malformed.extend_from_slice(&length.to_le_bytes());
            malformed.extend_from_slice(&0x110fu16.to_le_bytes());
            for value in [LAST, TYPE_BASE + 1, TYPE_BASE, LAST + 1].repeat(5) {
                malformed.extend_from_slice(&value.to_le_bytes());
            }
            malformed.extend_from_slice(&[0xff, 0xff, 0xff]);
            let mut dead = dead.to_vec();
            dead.push(160..200);
            assert_eq!(assert_matches_scalar(&malformed, &dead, LIMIT), [1, 5, 6, LIMIT - 1, 0],);
        }
    }
}
