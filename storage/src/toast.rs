//! Out-of-line PostgreSQL TOAST ("The Oversized-Attribute Storage Technique") chunk table manager
//! (`src/include/access/toast_internals.h` & `src/backend/access/table/toast_helper.c`).
//!
//! When a row still exceeds [`TOAST_TUPLE_TARGET`] (`~2,000` bytes) after inline `PGLZ` compression—or
//! contains values larger than an entire 8 KB page—`ToastTable` compresses (if beneficial) and slices
//! the largest `TEXT` / `BYTEA` attributes into [`TOAST_MAX_CHUNK_SIZE`] (`1,996`-byte) chunk tuples
//! stored inside a companion TOAST heap relation (`(chunk_id, chunk_seq, chunk_data)`), replacing
//! each externalized attribute in the main tuple with an 18-byte [`ToastPointer`].

use std::borrow::Cow;

use lokey_common::{
    CommandId, ForkNumber, ItemPointerData, OffsetNumber, Oid, RelFileLocator, RelFileNumber, TxnId,
};

use crate::datum::{
    DataType, Datum, SIZEOF_TOAST_POINTER_VARLENA, TOAST_TUPLE_THRESHOLD, ToastPointer, decode_row,
    encode_row,
};
use crate::error::StorageError;
use crate::fsm::FreeSpaceMap;
use crate::page::Page;
use crate::pglz::{pglz_compress, pglz_decompress};
use crate::smgr::MdStorageManager;
use crate::tuple::{HeapTuple, HeapTupleHeaderData, SIZEOF_HEAP_TUPLE_HEADER, heap_infomask};

/// Target maximum main-heap tuple byte length (~2 KB, aiming for >= 4 tuples per 8 KB page).
pub const TOAST_TUPLE_TARGET: usize = TOAST_TUPLE_THRESHOLD;

/// Maximum payload slice stored per chunk tuple in the companion TOAST relation (`1,996` bytes,
/// allowing 4 chunk tuples + headers to pack cleanly inside one 8 KB TOAST heap page).
pub const TOAST_MAX_CHUNK_SIZE: usize = 1_996;

/// Physical 3-column schema of a PostgreSQL companion `pg_toast_<relid>` heap relation:
/// `(chunk_id OID/INT4, chunk_seq INT4, chunk_data BYTEA)`.
const TOAST_CHUNK_SCHEMA: [DataType; 3] = [DataType::Int4, DataType::Int4, DataType::Bytea];

/// Companion TOAST relation manager storing and reassembling out-of-line large attributes.
#[derive(Debug)]
pub struct ToastTable<'a> {
    smgr: &'a MdStorageManager,
    locator: RelFileLocator,
}

impl<'a> ToastTable<'a> {
    /// Binds to companion TOAST relation `toast_rel_id` within database `db_oid`.
    #[inline]
    pub const fn new(smgr: &'a MdStorageManager, db_oid: Oid, toast_rel_id: RelFileNumber) -> Self {
        Self {
            smgr,
            locator: RelFileLocator::new_in_db(db_oid, toast_rel_id),
        }
    }

    #[inline]
    pub const fn locator(&self) -> RelFileLocator {
        self.locator
    }

    /// Encodes `values` into `data_out` + `null_bitmap_out`, keeping the resulting main-table tuple
    /// at or below [`TOAST_TUPLE_TARGET`] (`~2 KB`) by:
    /// 1. Trying inline `PGLZ` compression first (via [`encode_row`]).
    /// 2. Externalizing the largest remaining `TEXT` / `BYTEA` attributes into `1,996`-byte chunks
    ///    inside this companion TOAST relation and replacing them with 18-byte [`ToastPointer`]s.
    #[allow(clippy::too_many_arguments)]
    pub fn toast_and_encode_row(
        &self,
        next_value_id: &mut Oid,
        xmin: TxnId,
        cid: CommandId,
        schema: &[DataType],
        values: &[Datum<'_>],
        data_out: &mut Vec<u8>,
        null_bitmap_out: &mut Vec<u8>,
    ) -> Result<u16, StorageError> {
        let hoff_est = HeapTupleHeaderData::compute_hoff(
            schema.len() as u16,
            values.iter().any(Datum::is_null),
        ) as usize;

        // Pass 1: Fast path — try inline encoding (which already attempts inline PGLZ if > 2 KB).
        if let Ok(infomask) = encode_row(schema, values, data_out, null_bitmap_out)
            && hoff_est + data_out.len() <= TOAST_TUPLE_TARGET
        {
            return Ok(infomask);
        }

        // Pass 2: Externalize largest variable-length attributes one by one until <= TOAST_TUPLE_TARGET.
        let mut working: Vec<Datum<'_>> = values.to_vec();

        loop {
            let biggest = working
                .iter()
                .enumerate()
                .filter_map(|(idx, val)| match val {
                    Datum::Text(s) if s.len() > SIZEOF_TOAST_POINTER_VARLENA => {
                        Some((idx, s.len()))
                    }
                    Datum::Bytea(b) if b.len() > SIZEOF_TOAST_POINTER_VARLENA => {
                        Some((idx, b.len()))
                    }
                    _ => None,
                })
                .max_by_key(|&(_, len)| len);

            let Some((target_idx, _)) = biggest else {
                // No further attributes eligible for externalization; encode final inline representation.
                return encode_row(schema, &working, data_out, null_bitmap_out);
            };

            let value_id = *next_value_id;
            *next_value_id = next_value_id.wrapping_add(1).max(1);

            let ptr = match &working[target_idx] {
                Datum::Text(s) => self.store_external_bytes(s.as_bytes(), value_id, xmin, cid)?,
                Datum::Bytea(b) => self.store_external_bytes(b, value_id, xmin, cid)?,
                _ => unreachable!(),
            };
            working[target_idx] = Datum::ToastPointer(ptr);

            if let Ok(infomask) = encode_row(schema, &working, data_out, null_bitmap_out)
                && hoff_est + data_out.len() <= TOAST_TUPLE_TARGET
            {
                return Ok(infomask);
            }
        }
    }

    /// Compresses (when beneficial) and slices `raw_bytes` into [`TOAST_MAX_CHUNK_SIZE`] chunks,
    /// persisting them in the companion TOAST heap relation (guided by `<toast_rel>_fsm`) and
    /// returning the 18-byte [`ToastPointer`].
    pub fn store_external_bytes(
        &self,
        raw_bytes: &[u8],
        value_id: Oid,
        xmin: TxnId,
        cid: CommandId,
    ) -> Result<ToastPointer, StorageError> {
        const MAX_TOAST_SIZE: usize = 0x3FFF_FFFF;
        if raw_bytes.len() > MAX_TOAST_SIZE {
            return Err(StorageError::InvalidTupleLayout {
                reason: "attribute exceeds PostgreSQL 1 GiB (30-bit) varlena limit",
            });
        }

        let compressed_opt = pglz_compress(raw_bytes, 16);
        let (stream, is_compressed): (&[u8], bool) = match &compressed_opt {
            Some(c) => (c.as_slice(), true),
            None => (raw_bytes, false),
        };

        let fsm = FreeSpaceMap::new(self.smgr);
        let mut chunk_data_buf = Vec::with_capacity(TOAST_MAX_CHUNK_SIZE + 32);
        let mut chunk_null_buf = Vec::new();
        let hoff = HeapTupleHeaderData::compute_hoff(TOAST_CHUNK_SCHEMA.len() as u16, false);

        for (seq, slice) in stream.chunks(TOAST_MAX_CHUNK_SIZE).enumerate() {
            let chunk_values = [
                Datum::Int4(value_id as i32),
                Datum::Int4(seq as i32),
                Datum::bytea(slice),
            ];
            let infomask = encode_row(
                &TOAST_CHUNK_SCHEMA,
                &chunk_values,
                &mut chunk_data_buf,
                &mut chunk_null_buf,
            )?;

            let hdr = HeapTupleHeaderData {
                t_xmin: xmin,
                t_xmax: 0,
                t_cid: cid,
                t_ctid: ItemPointerData::INVALID,
                t_infomask2: TOAST_CHUNK_SCHEMA.len() as u16,
                t_infomask: infomask
                    | heap_infomask::HEAP_XMIN_COMMITTED
                    | heap_infomask::HEAP_XMAX_INVALID,
                t_hoff: hoff,
            };

            let needed = (hoff as usize) + chunk_data_buf.len() + 16;
            let mut inserted = false;

            if let Some(candidate_blk) = fsm.search_page_with_space(self.locator, needed)? {
                let mut page = Page::new_heap();
                self.smgr
                    .read_page(self.locator, ForkNumber::Main, candidate_blk, &mut page)?;
                if page
                    .insert_heap_tuple(candidate_blk, &hdr, None, &chunk_data_buf)
                    .is_ok()
                {
                    let avail = page.heap_free_space();
                    self.smgr.write_page(
                        self.locator,
                        ForkNumber::Main,
                        candidate_blk,
                        &mut page,
                    )?;
                    fsm.record_free_space(self.locator, candidate_blk, avail)?;
                    inserted = true;
                } else {
                    fsm.record_free_space(self.locator, candidate_blk, page.heap_free_space())?;
                }
            }

            if !inserted {
                let target_blk = self.smgr.nblocks(self.locator, ForkNumber::Main)?;
                let mut fresh_page = Page::new_heap();
                fresh_page.insert_heap_tuple(target_blk, &hdr, None, &chunk_data_buf)?;
                let avail = fresh_page.heap_free_space();
                let actual_blk =
                    self.smgr
                        .extend_page(self.locator, ForkNumber::Main, &mut fresh_page)?;
                fsm.record_free_space(self.locator, actual_blk, avail)?;
            }
        }

        Ok(ToastPointer {
            raw_size: raw_bytes.len() as u32,
            ext_size: stream.len() as u32,
            is_compressed,
            value_id,
            toast_rel_id: self.locator.rel_number,
        })
    }

    /// Reassembles (and decompresses if `ptr.is_compressed`) an externalized attribute from
    /// its chunks inside the companion TOAST relation.
    pub fn fetch_external_bytes(&self, ptr: &ToastPointer) -> Result<Vec<u8>, StorageError> {
        if ptr.toast_rel_id != self.locator.rel_number {
            return Err(StorageError::InvalidTupleLayout {
                reason: "ToastPointer toast_rel_id does not match bound ToastTable relation",
            });
        }

        let total_blocks = self.smgr.nblocks(self.locator, ForkNumber::Main)?;
        let expected_chunks = (ptr.ext_size as usize).div_ceil(TOAST_MAX_CHUNK_SIZE);
        let mut chunks: Vec<(i32, Vec<u8>)> = Vec::with_capacity(expected_chunks);
        let mut page = Page::new_heap();

        for blk in 0..total_blocks {
            self.smgr
                .read_page(self.locator, ForkNumber::Main, blk, &mut page)?;
            let max_off = page.max_offset_number() as OffsetNumber;
            for slot in 1..=max_off {
                let Some(tup) = page.get_heap_tuple(slot)? else {
                    continue;
                };
                if tup.header.t_xmax != 0 {
                    continue;
                }
                let mut cols = Vec::with_capacity(3);
                decode_row(&TOAST_CHUNK_SCHEMA, &tup, &mut cols)?;
                if let (Datum::Int4(cid_i32), Datum::Int4(seq), Datum::Bytea(bytes)) =
                    (&cols[0], &cols[1], &cols[2])
                    && (*cid_i32 as Oid) == ptr.value_id
                {
                    chunks.push((*seq, bytes.to_vec()));
                }
            }
        }

        chunks.sort_unstable_by_key(|(seq, _)| *seq);
        if chunks.len() != expected_chunks {
            return Err(StorageError::PageCorrupted {
                reason: "missing or duplicate TOAST chunks during external value reassembly",
            });
        }

        let mut assembled = Vec::with_capacity(ptr.ext_size as usize);
        for (expected_seq, (actual_seq, slice)) in chunks.into_iter().enumerate() {
            if actual_seq != expected_seq as i32 {
                return Err(StorageError::PageCorrupted {
                    reason: "non-contiguous chunk_seq encountered in TOAST table",
                });
            }
            assembled.extend_from_slice(&slice);
        }

        if assembled.len() != ptr.ext_size as usize {
            return Err(StorageError::PageCorrupted {
                reason: "assembled TOAST chunk stream length disagrees with va_extinfo",
            });
        }

        if ptr.is_compressed {
            pglz_decompress(&assembled, ptr.raw_size as usize)
        } else {
            if assembled.len() != ptr.raw_size as usize {
                return Err(StorageError::PageCorrupted {
                    reason: "uncompressed TOAST external size disagrees with va_rawsize",
                });
            }
            Ok(assembled)
        }
    }

    /// Decodes `tuple` according to `schema` and transparently fetches & decompresses any
    /// [`Datum::ToastPointer`] columns from the companion TOAST relation into owned `Text` / `Bytea`.
    pub fn decode_and_detoast_row<'b>(
        &self,
        schema: &[DataType],
        tuple: &HeapTuple<'b>,
        out: &mut Vec<Datum<'b>>,
    ) -> Result<(), StorageError> {
        decode_row(schema, tuple, out)?;
        if (tuple.header.t_infomask & heap_infomask::HEAP_HASEXTERNAL) == 0 {
            return Ok(());
        }

        for (&ty, datum) in schema.iter().zip(out.iter_mut()) {
            if let Datum::ToastPointer(ptr) = *datum {
                let raw = self.fetch_external_bytes(&ptr)?;
                *datum = match ty {
                    DataType::Text => {
                        let s = String::from_utf8(raw).map_err(|_| {
                            StorageError::InvalidTupleLayout {
                                reason: "invalid UTF-8 in detoasted external TEXT value",
                            }
                        })?;
                        Datum::Text(Cow::Owned(s))
                    }
                    DataType::Bytea => Datum::Bytea(Cow::Owned(raw)),
                    _ => {
                        return Err(StorageError::InvalidTupleLayout {
                            reason: "ToastPointer encountered on non-TEXT/BYTEA column",
                        });
                    }
                };
            }
        }
        Ok(())
    }

    /// Marks all chunks belonging to `ptr.value_id` as deleted (`t_xmax = deleter_xid`), and
    /// optionally reclaims their line pointers & compacts space immediately into `<toast_rel>_fsm`.
    pub fn delete_external_value(
        &self,
        ptr: &ToastPointer,
        deleter_xid: TxnId,
        cid: CommandId,
        reclaim_immediately: bool,
    ) -> Result<usize, StorageError> {
        if ptr.toast_rel_id != self.locator.rel_number {
            return Err(StorageError::InvalidTupleLayout {
                reason: "ToastPointer toast_rel_id does not match bound ToastTable relation",
            });
        }

        use crate::datum::decode_column;

        let total_blocks = self.smgr.nblocks(self.locator, ForkNumber::Main)?;
        let fsm = FreeSpaceMap::new(self.smgr);
        let mut page = Page::new_heap();
        let mut deleted_chunks = 0usize;

        for blk in 0..total_blocks {
            self.smgr
                .read_page(self.locator, ForkNumber::Main, blk, &mut page)?;
            let max_off = page.max_offset_number() as OffsetNumber;
            let mut touched_slots = Vec::new();

            for slot in 1..=max_off {
                let Some(tup) = page.get_heap_tuple(slot)? else {
                    continue;
                };
                if tup.header.t_xmax != 0 || (tup.header.t_hoff as usize) < SIZEOF_HEAP_TUPLE_HEADER
                {
                    continue;
                }
                if let Datum::Int4(cid_i32) = decode_column(&TOAST_CHUNK_SCHEMA, &tup, 0)?
                    && (cid_i32 as Oid) == ptr.value_id
                {
                    touched_slots.push(slot);
                }
            }

            if !touched_slots.is_empty() {
                for &slot in &touched_slots {
                    page.mark_tuple_deleted(slot, deleter_xid, cid)?;
                    if reclaim_immediately {
                        page.mark_item_unused(slot)?;
                    }
                    deleted_chunks += 1;
                }
                if reclaim_immediately {
                    page.repair_fragmentation()?;
                }
                let avail = page.heap_free_space();
                self.smgr
                    .write_page(self.locator, ForkNumber::Main, blk, &mut page)?;
                if reclaim_immediately {
                    fsm.record_free_space(self.locator, blk, avail)?;
                }
            }
        }

        Ok(deleted_chunks)
    }
}
