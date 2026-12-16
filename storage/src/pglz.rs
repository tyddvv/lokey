//! PostgreSQL-style `PGLZ` byte-oriented LZ77 sliding-window compression (`pg_lzcompress.c`).
//!
//! Used by TOAST both for inline 4-byte `va_compressed` attributes and for compressing
//! oversized values prior to slicing them into out-of-line TOAST chunk tuples.

use crate::error::StorageError;

/// Minimum uncompressed byte length considered for `PGLZ` compression (`PGLZ_Strategy_default`).
pub const PGLZ_MIN_INPUT_BYTES: usize = 32;

const HISTORY_SIZE: usize = 4096;
const HISTORY_MASK: usize = HISTORY_SIZE - 1;
const MAX_OFFSET: usize = 4096;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 273;
const MAX_CHAIN_LEN: usize = 16;
const EMPTY_POS: u32 = u32::MAX;

#[inline]
fn hash3(b0: u8, b1: u8, b2: u8) -> usize {
    (((b0 as usize) << 4) ^ ((b1 as usize) << 2) ^ (b2 as usize)) & HISTORY_MASK
}

/// Compresses `source` using `PGLZ` LZ77 encoding.
///
/// Returns `Some(compressed)` only when compression achieves a net reduction of at least
/// `min_saved_bytes` over `source.len()`; returns `None` for small or incompressible inputs.
pub fn pglz_compress(source: &[u8], min_saved_bytes: usize) -> Option<Vec<u8>> {
    if source.len() < PGLZ_MIN_INPUT_BYTES || source.len() <= min_saved_bytes {
        return None;
    }

    let max_out_len = source.len() - min_saved_bytes;
    let mut head = [EMPTY_POS; HISTORY_SIZE];
    let mut prev = vec![EMPTY_POS; source.len()];
    let mut out = Vec::with_capacity(source.len() / 2);

    let mut pos = 0usize;
    let mut ctrl_pos = 0usize;
    let mut ctrl_byte = 0u8;
    let mut ctrl_bit = 8u8;

    let record_pos = |p: usize, head: &mut [u32; HISTORY_SIZE], prev: &mut [u32]| {
        if p + 2 < source.len() {
            let h = hash3(source[p], source[p + 1], source[p + 2]);
            prev[p] = head[h];
            head[h] = p as u32;
        }
    };

    while pos < source.len() {
        if ctrl_bit == 8 {
            if out.len() + 1 >= max_out_len {
                return None;
            }
            out.push(ctrl_byte);
            if ctrl_pos < out.len() - 1 {
                out[ctrl_pos] = ctrl_byte;
            }
            ctrl_pos = out.len() - 1;
            ctrl_byte = 0;
            ctrl_bit = 0;
        }

        let mut best_len = 0usize;
        let mut best_off = 0usize;

        if pos + MIN_MATCH <= source.len() {
            let h = hash3(source[pos], source[pos + 1], source[pos + 2]);
            let mut cand = head[h];
            let max_len = MAX_MATCH.min(source.len() - pos);
            let mut steps = 0usize;

            while cand != EMPTY_POS && steps < MAX_CHAIN_LEN {
                let cpos = cand as usize;
                let off = pos - cpos;
                if off == 0 || off > MAX_OFFSET {
                    break;
                }

                if source[cpos + best_len] == source[pos + best_len]
                    && source[cpos] == source[pos]
                    && source[cpos + 1] == source[pos + 1]
                    && source[cpos + 2] == source[pos + 2]
                {
                    let mut mlen = 3usize;
                    while mlen < max_len && source[cpos + mlen] == source[pos + mlen] {
                        mlen += 1;
                    }
                    if mlen > best_len {
                        best_len = mlen;
                        best_off = off;
                        if best_len == max_len {
                            break;
                        }
                    }
                }

                cand = prev[cpos];
                steps += 1;
            }
        }

        if best_len >= MIN_MATCH {
            let tag_size = if best_len >= 18 { 3 } else { 2 };
            if out.len() + tag_size >= max_out_len {
                return None;
            }

            ctrl_byte |= 1u8 << ctrl_bit;
            let off_minus_1 = best_off - 1;
            let len_code = (best_len - 3).min(15) as u8;
            let b0 = (((off_minus_1 >> 4) & 0xF0) as u8) | len_code;
            let b1 = (off_minus_1 & 0xFF) as u8;
            out.push(b0);
            out.push(b1);
            if best_len >= 18 {
                out.push((best_len - 18) as u8);
            }

            for step in 0..best_len {
                record_pos(pos + step, &mut head, &mut prev);
            }
            pos += best_len;
        } else {
            if out.len() + 1 >= max_out_len {
                return None;
            }
            out.push(source[pos]);
            record_pos(pos, &mut head, &mut prev);
            pos += 1;
        }

        ctrl_bit += 1;
    }

    out[ctrl_pos] = ctrl_byte;
    if out.len() < max_out_len {
        Some(out)
    } else {
        None
    }
}

/// Decompresses a `PGLZ` stream of exact uncompressed length `expected_raw_len`.
///
/// Validates every back-reference offset and output bound against corrupted disk bytes.
pub fn pglz_decompress(
    compressed: &[u8],
    expected_raw_len: usize,
) -> Result<Vec<u8>, StorageError> {
    if expected_raw_len == 0 {
        return if compressed.is_empty() {
            Ok(Vec::new())
        } else {
            Err(StorageError::InvalidTupleLayout {
                reason: "non-empty PGLZ payload with zero expected raw size",
            })
        };
    }

    let mut out = Vec::with_capacity(expected_raw_len);
    let mut in_pos = 0usize;

    while in_pos < compressed.len() && out.len() < expected_raw_len {
        let ctrl = compressed[in_pos];
        in_pos += 1;

        for bit in 0..8u8 {
            if out.len() == expected_raw_len {
                break;
            }

            if (ctrl & (1u8 << bit)) == 0 {
                if in_pos >= compressed.len() {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "truncated PGLZ literal byte",
                    });
                }
                out.push(compressed[in_pos]);
                in_pos += 1;
            } else {
                if in_pos + 2 > compressed.len() {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "truncated PGLZ 2-byte match tag",
                    });
                }
                let b0 = compressed[in_pos];
                let b1 = compressed[in_pos + 1];
                in_pos += 2;

                let off = ((((b0 & 0xF0) as usize) << 4) | (b1 as usize)) + 1;
                let len_code = (b0 & 0x0F) as usize;
                let match_len = if len_code == 15 {
                    if in_pos >= compressed.len() {
                        return Err(StorageError::InvalidTupleLayout {
                            reason: "truncated PGLZ extended match length byte",
                        });
                    }
                    let extra = compressed[in_pos] as usize;
                    in_pos += 1;
                    18 + extra
                } else {
                    3 + len_code
                };

                if off > out.len() || out.len() + match_len > expected_raw_len {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "corrupted PGLZ back-reference exceeds window or output bounds",
                    });
                }

                // Byte-by-byte copy intentionally supports overlapping RLE runs (`match_len > off`).
                for _ in 0..match_len {
                    let b = out[out.len() - off];
                    out.push(b);
                }
            }
        }
    }

    if out.len() != expected_raw_len || in_pos != compressed.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "PGLZ decompressed byte count did not match expected raw size",
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pglz_round_trips_repetitive_and_mixed_text() {
        let input = "SELECT id, contents FROM documents WHERE status = 'active';\n".repeat(120);
        let compressed = pglz_compress(input.as_bytes(), 8).expect("should compress");
        assert!(compressed.len() < input.len() / 5);

        let decompressed =
            pglz_decompress(&compressed, input.len()).expect("decompress must succeed");
        assert_eq!(decompressed, input.as_bytes());
    }

    #[test]
    fn pglz_rejects_incompressible_and_corrupted_streams() {
        // Pseudo-random sequence should decline compression cleanly.
        let mut noisy = vec![0u8; 512];
        let mut state = 0x9E37_79B9u32;
        for b in &mut noisy {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *b = (state >> 24) as u8;
        }
        assert!(pglz_compress(&noisy, 8).is_none());

        // Corrupted back-reference offset (> current output length) must return an error.
        let bad_stream = [0x01u8, 0x10, 0x05];
        assert!(pglz_decompress(&bad_stream, 10).is_err());
    }
}
