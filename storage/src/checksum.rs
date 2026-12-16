//! PostgreSQL 32-lane SIMD-friendly FNV-1a page checksums (`checksum_impl.h`) and Castagnoli CRC32C.

use lokey_common::BlockNumber;

use crate::error::StorageError;
use crate::page::{BLCKSZ, Page};

const FNV_PRIME: u32 = 0x0100_0193;
const N_SUMS: usize = 32;

/// Precomputed initial lane seeds from PostgreSQL `src/include/storage/checksum_impl.h`.
const CHECKSUM_BASE_OFFSETS: [u32; N_SUMS] = [
    0x5B1F_36E9,
    0xB852_5960,
    0x02AB_50AA,
    0x1DE6_6D2A,
    0x79FF_467A,
    0x9BB9_F8A3,
    0x217E_7CD2,
    0x83E1_3D2C,
    0xF8D4_474F,
    0xE39E_B970,
    0x42C6_AE16,
    0x9932_16FA,
    0x7B09_3B5D,
    0x98DA_FF3C,
    0xF718_902A,
    0x0B1C_9CDB,
    0xE58F_764B,
    0x1876_36BC,
    0x5D7B_3BB1,
    0xE73D_E7DE,
    0x92BE_C979,
    0xCCA6_C0B2,
    0x304A_0979,
    0x85AA_43D4,
    0x7831_25BB,
    0x6CA8_EAA2,
    0xE407_DAE6,
    0x4B5C_F79E,
    0x1FBF_8C76,
    0x15CA_20BE,
    0xF2CA_9FD3,
    0x959B_D756,
];

#[inline(always)]
const fn fnv_uchar(val: u32, sum: u32) -> u32 {
    (sum ^ val).wrapping_mul(FNV_PRIME)
}

/// Computes PostgreSQL's 16-bit page checksum over an 8 KB buffer and its target `block_num`.
///
/// Follows `pg_checksum_page` (`src/include/storage/checksum_impl.h`):
/// - Treats `pd_checksum` (bytes `8..10`) as zero regardless of its current in-memory value.
/// - Runs 32 independent `u32` FNV-1a lanes (`128` bytes per outer iteration) so LLVM vectorizes
///   the inner loop across NEON / AVX2 SIMD registers without loop-carried dependencies.
/// - Mixes `block_num` into the final fold to detect misdirected writes to the wrong block offset.
/// - Maps output into `1..=65535` (`(result % 65535) + 1`) so valid checksums are never `0`.
pub fn pg_checksum_page(bytes: &[u8; BLCKSZ], block_num: BlockNumber) -> u16 {
    let mut sums = CHECKSUM_BASE_OFFSETS;

    let chunks_128 = BLCKSZ / (N_SUMS * 4);
    for chunk_idx in 0..chunks_128 {
        let base = chunk_idx * (N_SUMS * 4);
        for (lane, lane_sum) in sums.iter_mut().enumerate() {
            let off = base + lane * 4;
            let mut word_bytes = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
            // Zero `pd_checksum` at page byte offset 8..10 (chunk 0, lane 2, bytes 0..2).
            if chunk_idx == 0 && lane == 2 {
                word_bytes[0] = 0;
                word_bytes[1] = 0;
            }
            let word = u32::from_le_bytes(word_bytes);
            *lane_sum = fnv_uchar(word, *lane_sum);
        }
    }

    let mut result = 0u32;
    result = fnv_uchar(block_num, result);
    for &lane_sum in &sums {
        result ^= lane_sum;
    }
    // Two final FNV mixing rounds matching `pg_checksum_block`.
    result = fnv_uchar(0, result);
    result = fnv_uchar(0, result);

    ((result % 65_535) + 1) as u16
}

const fn build_crc32c_table() -> [u32; 256] {
    const POLY: u32 = 0x82F6_3B78; // Reversed Castagnoli polynomial
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32C_TABLE: [u32; 256] = build_crc32c_table();

/// Computes Castagnoli CRC-32C over `data` (used for `global/pg_control` and WAL records).
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

impl Page {
    /// Returns `true` if the page is newly zero-extended on disk (`pd_upper == 0`, matching `PageIsNew`).
    #[inline]
    pub fn is_new_uninitialized(&self) -> bool {
        self.header().pd_upper == 0
    }

    /// Computes and writes `pd_checksum` for `block_num`, returning the stamped non-zero checksum.
    #[inline]
    pub fn set_checksum(&mut self, block_num: BlockNumber) -> u16 {
        let csum = pg_checksum_page(&self.bytes, block_num);
        self.header_mut().pd_checksum = csum;
        csum
    }

    /// Verifies `pd_checksum` against `block_num` when `checksums_enabled` is true.
    /// Newly zero-extended pages (`is_new_uninitialized()`) bypass checksum verification, matching PostgreSQL.
    pub fn verify_checksum(
        &self,
        block_num: BlockNumber,
        checksums_enabled: bool,
    ) -> Result<(), StorageError> {
        if !checksums_enabled || self.is_new_uninitialized() {
            return Ok(());
        }
        let expected = self.header().pd_checksum;
        let actual = pg_checksum_page(&self.bytes, block_num);
        if expected != actual {
            return Err(StorageError::ChecksumMismatch {
                block_num,
                expected,
                actual,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_rfc3720_standard_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0x0000_0000);
    }

    #[test]
    fn page_checksum_detects_bitflip_and_misdirected_block() {
        let mut page = Page::new_heap();
        page.add_item(&[0x42; 32]).expect("insert");

        let csum = page.set_checksum(17);
        assert_ne!(csum, 0);
        page.verify_checksum(17, true).expect("valid at block 17");

        // Misdirected read/write to block 18 must fail verification.
        assert!(matches!(
            page.verify_checksum(18, true),
            Err(StorageError::ChecksumMismatch { block_num: 18, .. })
        ));

        // Single bit flip in payload must fail verification.
        page.bytes[4096] ^= 0x01;
        assert!(matches!(
            page.verify_checksum(17, true),
            Err(StorageError::ChecksumMismatch { block_num: 17, .. })
        ));
    }
}
