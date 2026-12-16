//! PostgreSQL physical column `Datum` encoding, `varlena` headers (`varatt.h`),
//! base-10000 `NUMERIC` (`numeric.c`), and schema-driven row packing (`heaptuple.c`).

use std::fmt;

use crate::error::StorageError;
use crate::page::MAX_PAGE_ITEM_SIZE;
use crate::tuple::{HeapTuple, heap_infomask};

// PostgreSQL `NUMERIC_SHORT` bitfield masks (`src/backend/utils/adt/numeric.c`).
const NUMERIC_SHORT_FLAG: u16 = 0x8000;
const NUMERIC_FLAG_MASK: u16 = 0xC000;
const NUMERIC_SHORT_SIGN_MASK: u16 = 0x2000;
const NUMERIC_SHORT_DSCALE_SHIFT: u16 = 7;
const NUMERIC_SHORT_DSCALE_MASK: u16 = 0x1F80;
const NUMERIC_SHORT_MAX_DSCALE: u8 = 63;
const NUMERIC_BASE: i128 = 10_000;

/// Physical SQL column types supported by the heap tuple row codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    /// `BOOLEAN` (`1` byte, 1-byte aligned).
    Boolean,
    /// `SMALLINT` / `INT2` (`2` bytes, 2-byte aligned).
    Int2,
    /// `INTEGER` / `INT4` (`4` bytes, 4-byte aligned).
    Int4,
    /// `BIGINT` / `INT8` (`8` bytes, 8-byte aligned).
    Int8,
    /// `DOUBLE PRECISION` / `FLOAT8` (`8` bytes IEEE-754, 8-byte aligned).
    Float8,
    /// `NUMERIC(p, s)` (`varlena` header + base-10000 `NUMERIC_SHORT` digits).
    Numeric,
    /// `TEXT` / `VARCHAR` (`varlena` header + UTF-8 payload).
    Text,
    /// `BYTEA` (`varlena` header + raw byte payload).
    Bytea,
}

impl DataType {
    /// Returns `true` if this column uses PostgreSQL variable-length (`varlena`, `attlen == -1`) storage.
    #[inline]
    pub const fn is_varlena(self) -> bool {
        matches!(self, Self::Numeric | Self::Text | Self::Bytea)
    }

    /// Fixed byte alignment requirement (`attalign`) for fixed-width types, or `4` (`INTALIGN`)
    /// for 4-byte uncompressed `varlena` values (1-byte short `varlena` requires alignment `1`).
    #[inline]
    pub const fn nominal_align(self) -> usize {
        match self {
            Self::Boolean => 1,
            Self::Int2 => 2,
            Self::Int4 | Self::Numeric | Self::Text | Self::Bytea => 4,
            Self::Int8 | Self::Float8 => 8,
        }
    }
}

/// PostgreSQL `NUMERIC_SHORT` base-10000 arbitrary-precision decimal value (`numeric.c`).
///
/// Value equals: $(-1)^{\text{neg}} \times \sum_{i=0}^{n-1} \text{digits}[i] \times 10000^{\text{weight} - i}$,
/// formatted to `dscale` decimal places (`0..=63`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgNumeric {
    is_negative: bool,
    /// Power of `10,000` corresponding to `digits[0]` (`-64..=63`).
    weight: i8,
    /// Display scale (digits after decimal point, `0..=63`).
    dscale: u8,
    /// Base-10000 digits (`0..10_000`), stripped of leading and trailing zero groups.
    digits: Vec<u16>,
}

impl PgNumeric {
    /// Constructs a `PgNumeric` from a scaled signed integer `unscaled / 10^dscale`
    /// (for example, BTC price `64231.50000000` is `from_scaled_i128(6_423_150_000_000, 8)`).
    pub fn from_scaled_i128(unscaled: i128, dscale: u8) -> Result<Self, StorageError> {
        if dscale > NUMERIC_SHORT_MAX_DSCALE {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric dscale exceeds NUMERIC_SHORT 6-bit limit (63)",
            });
        }

        if unscaled == 0 {
            return Ok(Self {
                is_negative: false,
                weight: 0,
                dscale,
                digits: Vec::new(),
            });
        }

        let is_negative = unscaled < 0;
        let mut abs_val = unscaled.unsigned_abs();

        // Align the fractional portion to a base-10000 (4 decimal digits) boundary.
        let frac_groups = (dscale as usize).div_ceil(4);
        let pad_decimals = (frac_groups * 4) - (dscale as usize);
        for _ in 0..pad_decimals {
            abs_val = abs_val
                .checked_mul(10)
                .ok_or(StorageError::InvalidTupleLayout {
                    reason: "PgNumeric scaled integer overflow during base-10000 alignment",
                })?;
        }

        let mut rev_digits = Vec::with_capacity(10);
        while abs_val > 0 {
            rev_digits.push((abs_val % 10_000) as u16);
            abs_val /= 10_000;
        }
        rev_digits.reverse();

        let weight_i16 = (rev_digits.len() as i16) - (frac_groups as i16) - 1;
        if !(-64..=63).contains(&weight_i16) {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric base-10000 weight outside NUMERIC_SHORT 7-bit range (-64..=63)",
            });
        }

        // Strip trailing zero base-10000 groups (does not change `weight` of `digits[0]`).
        while rev_digits.last() == Some(&0) {
            rev_digits.pop();
        }

        Ok(Self {
            is_negative,
            weight: weight_i16 as i8,
            dscale,
            digits: rev_digits,
        })
    }

    /// Converts `self` back into a fixed-point `i128` scaled by `10^target_scale`, truncating
    /// extra fractional digits if `target_scale` is smaller than the stored precision.
    pub fn to_scaled_i128(&self, target_scale: u8) -> Result<i128, StorageError> {
        if self.digits.is_empty() {
            return Ok(0);
        }

        let last_group_power = (self.weight as i32) - (self.digits.len() as i32) + 1;
        // Accumulate digits as an integer at scale `max(0, -last_group_power * 4)`.
        let mut acc: i128 = 0;
        for &d in &self.digits {
            acc = acc
                .checked_mul(NUMERIC_BASE)
                .and_then(|v| v.checked_add(d as i128))
                .ok_or(StorageError::InvalidTupleLayout {
                    reason: "PgNumeric value overflows i128",
                })?;
        }

        // `acc` currently represents `value * 10^(-last_group_power * 4)`.
        // Target wants `value * 10^target_scale`, so shift by `decimal_shift` powers of 10.
        let current_scale = -last_group_power * 4;
        let decimal_shift = (target_scale as i32) - current_scale;

        if decimal_shift >= 0 {
            for _ in 0..decimal_shift {
                acc = acc
                    .checked_mul(10)
                    .ok_or(StorageError::InvalidTupleLayout {
                        reason: "PgNumeric value overflows i128 at target scale",
                    })?;
            }
        } else {
            for _ in 0..(-decimal_shift) {
                acc /= 10;
            }
        }

        Ok(if self.is_negative { -acc } else { acc })
    }

    #[inline]
    pub const fn dscale(&self) -> u8 {
        self.dscale
    }

    #[inline]
    pub const fn is_negative(&self) -> bool {
        self.is_negative
    }

    #[inline]
    pub const fn weight(&self) -> i8 {
        self.weight
    }

    #[inline]
    pub fn digits(&self) -> &[u16] {
        &self.digits
    }

    /// Encoded `NUMERIC_SHORT` payload size (excluding the outer 1-byte or 4-byte `varlena` header).
    #[inline]
    pub fn payload_len(&self) -> usize {
        2 + self.digits.len() * 2
    }

    /// Serializes the `NUMERIC_SHORT` header + base-10000 digits into `out`.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        let sign_bit = if self.is_negative {
            NUMERIC_SHORT_SIGN_MASK
        } else {
            0
        };
        let dscale_bits =
            ((self.dscale as u16) << NUMERIC_SHORT_DSCALE_SHIFT) & NUMERIC_SHORT_DSCALE_MASK;
        let weight_bits = (self.weight as i16 as u16) & 0x007F;
        let n_header = NUMERIC_SHORT_FLAG | sign_bit | dscale_bits | weight_bits;

        out.extend_from_slice(&n_header.to_le_bytes());
        for &digit in &self.digits {
            out.extend_from_slice(&digit.to_le_bytes());
        }
    }

    /// Decodes a `NUMERIC_SHORT` payload from raw `varlena` content bytes.
    pub fn decode_payload(raw: &[u8]) -> Result<Self, StorageError> {
        if raw.len() < 2 || !raw.len().is_multiple_of(2) {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric varlena payload must be >= 2 bytes and 2-byte multiple",
            });
        }

        let n_header = u16::from_le_bytes([raw[0], raw[1]]);
        if (n_header & NUMERIC_FLAG_MASK) != NUMERIC_SHORT_FLAG {
            return Err(StorageError::InvalidTupleLayout {
                reason: "unsupported non-NUMERIC_SHORT header format",
            });
        }

        let is_negative = (n_header & NUMERIC_SHORT_SIGN_MASK) != 0;
        let dscale = ((n_header & NUMERIC_SHORT_DSCALE_MASK) >> NUMERIC_SHORT_DSCALE_SHIFT) as u8;
        let raw_weight7 = (n_header & 0x007F) as u8;
        // Sign-extend 7-bit two's complement integer (`-64..=63`).
        let weight = ((raw_weight7 << 1) as i8) >> 1;

        let ndigits = (raw.len() - 2) / 2;
        let mut digits = Vec::with_capacity(ndigits);
        for i in 0..ndigits {
            let off = 2 + i * 2;
            let d = u16::from_le_bytes([raw[off], raw[off + 1]]);
            if d >= 10_000 {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "PgNumeric digit >= 10000",
                });
            }
            digits.push(d);
        }

        Ok(Self {
            is_negative,
            weight,
            dscale,
            digits,
        })
    }
}

impl fmt::Display for PgNumeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scaled = self.to_scaled_i128(self.dscale).map_err(|_| fmt::Error)?;
        if scaled < 0 {
            f.write_str("-")?;
        }
        let abs_val = scaled.unsigned_abs();
        if self.dscale == 0 {
            return write!(f, "{abs_val}");
        }
        let divisor = 10u128.pow(self.dscale as u32);
        let int_part = abs_val / divisor;
        let frac_part = abs_val % divisor;
        write!(
            f,
            "{int_part}.{frac_part:0width$}",
            width = self.dscale as usize
        )
    }
}

/// Zero-copy SQL column value (`Datum`) decoded from or ready to encode into a [`HeapTuple`].
#[derive(Debug, Clone, PartialEq)]
pub enum Datum<'a> {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float8(f64),
    Numeric(PgNumeric),
    Text(&'a str),
    Bytea(&'a [u8]),
}

impl Datum<'_> {
    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

#[inline]
const fn align_offset(offset: usize, align: usize) -> usize {
    (offset + (align - 1)) & !(align - 1)
}

/// Appends a PostgreSQL `varlena` field onto `out`:
/// - Uses a 1-byte short header (`varattrib_1b`, 1-byte aligned, bit 0 = `1`) when `payload.len() <= 126`.
/// - Uses a 4-byte aligned header (`varattrib_4b`, 4-byte `INTALIGN`, low 2 bits = `00`) when `payload.len() > 126`.
fn write_varlena(payload: &[u8], out: &mut Vec<u8>) -> Result<(), StorageError> {
    if payload.len() <= 126 {
        let total_len = (1 + payload.len()) as u8;
        let hdr_1b = (total_len << 1) | 0x01;
        out.push(hdr_1b);
        out.extend_from_slice(payload);
        Ok(())
    } else if 4 + payload.len() <= MAX_PAGE_ITEM_SIZE {
        let aligned = align_offset(out.len(), 4);
        out.resize(aligned, 0);
        let total_len = (4 + payload.len()) as u32;
        let hdr_4b = total_len << 2;
        out.extend_from_slice(&hdr_4b.to_le_bytes());
        out.extend_from_slice(payload);
        Ok(())
    } else {
        Err(StorageError::InvalidTupleLayout {
            reason: "varlena field exceeds single-page MAX_PAGE_ITEM_SIZE (TOAST required)",
        })
    }
}

/// Reads a PostgreSQL `varlena` field starting at `offset` inside `data`, matching `att_align_pointer`
/// (`src/include/access/tupmacs.h`), and returns `(payload_slice, next_offset)`.
fn read_varlena(data: &[u8], mut offset: usize) -> Result<(&[u8], usize), StorageError> {
    if offset >= data.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "unexpected end of tuple data before varlena header",
        });
    }

    // In PostgreSQL `att_align_pointer`: a `0x00` byte at an unaligned offset is zero-padding
    // preceding a 4-byte `INTALIGN` varlena header, whereas a 1-byte short varlena header
    // always has bit 0 set (`!= 0`).
    if data[offset] == 0 {
        offset = align_offset(offset, 4);
        if offset >= data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "truncated padding before 4-byte varlena header",
            });
        }
    }

    let first = data[offset];
    if (first & 0x01) == 0x01 {
        let total_len = (first >> 1) as usize;
        if total_len < 1 || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds 1-byte short varlena length",
            });
        }
        Ok((&data[offset + 1..offset + total_len], offset + total_len))
    } else if (first & 0x03) == 0x00 {
        if !offset.is_multiple_of(4) || offset + 4 > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "unaligned or truncated 4-byte varlena header",
            });
        }
        let hdr_4b = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let total_len = (hdr_4b >> 2) as usize;
        if total_len < 4 || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds 4-byte varlena length",
            });
        }
        Ok((&data[offset + 4..offset + total_len], offset + total_len))
    } else {
        Err(StorageError::InvalidTupleLayout {
            reason: "unsupported compressed/TOAST varlena tag",
        })
    }
}

/// Packs `values` matching `schema` into PostgreSQL heap tuple `data_out` and `null_bitmap_out`
/// (`heap_fill_tuple`), returning the `t_infomask` structural flags (`HEAP_HASNULL`, `HEAP_HASVARWIDTH`).
///
/// If no `Datum::Null` is present in `values`, `null_bitmap_out` is cleared and `HEAP_HASNULL`
/// is omitted (saving the NULL bitmap when possible, identical to PostgreSQL).
pub fn encode_row(
    schema: &[DataType],
    values: &[Datum<'_>],
    data_out: &mut Vec<u8>,
    null_bitmap_out: &mut Vec<u8>,
) -> Result<u16, StorageError> {
    if schema.len() != values.len() || schema.len() > 2047 {
        return Err(StorageError::InvalidTupleLayout {
            reason: "column value count does not match schema or exceeds 2047 limit",
        });
    }

    data_out.clear();
    null_bitmap_out.clear();

    let has_nulls = values.iter().any(Datum::is_null);
    let mut infomask = 0u16;
    if has_nulls {
        infomask |= heap_infomask::HEAP_HASNULL;
        null_bitmap_out.resize(schema.len().div_ceil(8), 0);
    }

    let mut numeric_scratch = Vec::new();

    for (col_idx, (&ty, val)) in schema.iter().zip(values.iter()).enumerate() {
        if val.is_null() {
            // In PostgreSQL `t_bits`, bit == 0 indicates NULL and zero bytes are emitted to `data_out`.
            continue;
        }

        if has_nulls {
            null_bitmap_out[col_idx >> 3] |= 1u8 << (col_idx & 0x07);
        }
        if ty.is_varlena() {
            infomask |= heap_infomask::HEAP_HASVARWIDTH;
        }

        match (ty, val) {
            (DataType::Boolean, Datum::Bool(b)) => {
                data_out.push(u8::from(*b));
            }
            (DataType::Int2, Datum::Int2(v)) => {
                let aligned = align_offset(data_out.len(), 2);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_le_bytes());
            }
            (DataType::Int4, Datum::Int4(v)) => {
                let aligned = align_offset(data_out.len(), 4);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_le_bytes());
            }
            (DataType::Int8, Datum::Int8(v)) => {
                let aligned = align_offset(data_out.len(), 8);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_le_bytes());
            }
            (DataType::Float8, Datum::Float8(v)) => {
                let aligned = align_offset(data_out.len(), 8);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            (DataType::Numeric, Datum::Numeric(num)) => {
                numeric_scratch.clear();
                num.encode_payload(&mut numeric_scratch);
                write_varlena(&numeric_scratch, data_out)?;
            }
            (DataType::Text, Datum::Text(s)) => {
                write_varlena(s.as_bytes(), data_out)?;
            }
            (DataType::Bytea, Datum::Bytea(bytes)) => {
                write_varlena(bytes, data_out)?;
            }
            _ => {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "Datum variant does not match column DataType",
                });
            }
        }
    }

    Ok(infomask)
}

/// Unpacks all columns of `tuple` according to `schema` into `out` (`deform_tuple` in PostgreSQL).
pub fn decode_row<'a>(
    schema: &[DataType],
    tuple: &HeapTuple<'a>,
    out: &mut Vec<Datum<'a>>,
) -> Result<(), StorageError> {
    if (tuple.header.natts() as usize) != schema.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "tuple header natts disagrees with schema column count",
        });
    }

    out.clear();
    out.reserve(schema.len());
    let data = tuple.data;
    let mut offset = 0usize;

    for (col_idx, &ty) in schema.iter().enumerate() {
        if tuple.is_null(col_idx) {
            out.push(Datum::Null);
            continue;
        }
        let (datum, next_offset) = decode_non_null_at(ty, data, offset)?;
        out.push(datum);
        offset = next_offset;
    }

    Ok(())
}

/// Extracts a single 0-based `target_col` from `tuple` (`nocachegetattr` in PostgreSQL),
/// skipping earlier attributes without allocating a `Vec`.
pub fn decode_column<'a>(
    schema: &[DataType],
    tuple: &HeapTuple<'a>,
    target_col: usize,
) -> Result<Datum<'a>, StorageError> {
    if (tuple.header.natts() as usize) != schema.len() || target_col >= schema.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "column index out of bounds or natts mismatch",
        });
    }
    if tuple.is_null(target_col) {
        return Ok(Datum::Null);
    }

    let data = tuple.data;
    let mut offset = 0usize;
    for (col_idx, &ty) in schema.iter().enumerate() {
        if tuple.is_null(col_idx) {
            continue;
        }
        if col_idx == target_col {
            let (datum, _) = decode_non_null_at(ty, data, offset)?;
            return Ok(datum);
        }
        offset = skip_non_null_at(ty, data, offset)?;
    }

    Err(StorageError::InvalidTupleLayout {
        reason: "unreachable column offset during attribute walk",
    })
}

fn skip_non_null_at(ty: DataType, data: &[u8], offset: usize) -> Result<usize, StorageError> {
    match ty {
        DataType::Boolean => {
            if offset + 1 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated BOOLEAN datum",
                });
            }
            Ok(offset + 1)
        }
        DataType::Int2 => {
            let pos = align_offset(offset, 2);
            if pos + 2 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated INT2 datum",
                });
            }
            Ok(pos + 2)
        }
        DataType::Int4 => {
            let pos = align_offset(offset, 4);
            if pos + 4 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated INT4 datum",
                });
            }
            Ok(pos + 4)
        }
        DataType::Int8 | DataType::Float8 => {
            let pos = align_offset(offset, 8);
            if pos + 8 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated 8-byte datum",
                });
            }
            Ok(pos + 8)
        }
        DataType::Numeric | DataType::Text | DataType::Bytea => {
            let (_, next) = read_varlena(data, offset)?;
            Ok(next)
        }
    }
}

fn decode_non_null_at<'a>(
    ty: DataType,
    data: &'a [u8],
    offset: usize,
) -> Result<(Datum<'a>, usize), StorageError> {
    match ty {
        DataType::Boolean => {
            if offset + 1 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated BOOLEAN datum",
                });
            }
            Ok((Datum::Bool(data[offset] != 0), offset + 1))
        }
        DataType::Int2 => {
            let pos = align_offset(offset, 2);
            if pos + 2 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated INT2 datum",
                });
            }
            let v = i16::from_le_bytes([data[pos], data[pos + 1]]);
            Ok((Datum::Int2(v), pos + 2))
        }
        DataType::Int4 => {
            let pos = align_offset(offset, 4);
            if pos + 4 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated INT4 datum",
                });
            }
            let v = i32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
            Ok((Datum::Int4(v), pos + 4))
        }
        DataType::Int8 => {
            let pos = align_offset(offset, 8);
            if pos + 8 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated INT8 datum",
                });
            }
            let v = i64::from_le_bytes([
                data[pos],
                data[pos + 1],
                data[pos + 2],
                data[pos + 3],
                data[pos + 4],
                data[pos + 5],
                data[pos + 6],
                data[pos + 7],
            ]);
            Ok((Datum::Int8(v), pos + 8))
        }
        DataType::Float8 => {
            let pos = align_offset(offset, 8);
            if pos + 8 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated FLOAT8 datum",
                });
            }
            let bits = u64::from_le_bytes([
                data[pos],
                data[pos + 1],
                data[pos + 2],
                data[pos + 3],
                data[pos + 4],
                data[pos + 5],
                data[pos + 6],
                data[pos + 7],
            ]);
            Ok((Datum::Float8(f64::from_bits(bits)), pos + 8))
        }
        DataType::Numeric => {
            let (raw, next) = read_varlena(data, offset)?;
            let num = PgNumeric::decode_payload(raw)?;
            Ok((Datum::Numeric(num), next))
        }
        DataType::Text => {
            let (raw, next) = read_varlena(data, offset)?;
            let s = std::str::from_utf8(raw).map_err(|_| StorageError::InvalidTupleLayout {
                reason: "invalid UTF-8 in TEXT varlena datum",
            })?;
            Ok((Datum::Text(s), next))
        }
        DataType::Bytea => {
            let (raw, next) = read_varlena(data, offset)?;
            Ok((Datum::Bytea(raw), next))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_numeric_base_10000_round_trips_btc_usdt_values() {
        // BTC price: 64231.50000000 (scale 8)
        let price = PgNumeric::from_scaled_i128(6_423_150_000_000, 8).expect("valid numeric");
        assert_eq!(price.weight(), 1);
        assert_eq!(price.digits(), &[6, 4231, 5000]);
        assert_eq!(price.to_string(), "64231.50000000");
        assert_eq!(price.to_scaled_i128(8).expect("scale 8"), 6_423_150_000_000);

        // Small BTC qty: 0.00125000 (scale 8)
        let qty = PgNumeric::from_scaled_i128(125_000, 8).expect("valid qty");
        assert_eq!(qty.weight(), -1);
        assert_eq!(qty.digits(), &[12, 5000]);
        assert_eq!(qty.to_string(), "0.00125000");

        // Negative net flow: -250432.12345678
        let flow = PgNumeric::from_scaled_i128(-25_043_212_345_678, 8).expect("valid neg");
        let mut buf = Vec::new();
        flow.encode_payload(&mut buf);
        let decoded = PgNumeric::decode_payload(&buf).expect("decode ok");
        assert_eq!(decoded, flow);
        assert_eq!(decoded.to_string(), "-250432.12345678");

        // Zero value: 0.00000000 -> 0 digits (2-byte header only!)
        let zero = PgNumeric::from_scaled_i128(0, 8).expect("zero");
        assert!(zero.digits().is_empty());
        assert_eq!(zero.payload_len(), 2);
        assert_eq!(zero.to_string(), "0.00000000");
    }

    #[test]
    fn mixed_alignment_and_long_4b_varlena_round_trip() {
        let schema = [
            DataType::Boolean,
            DataType::Int8,
            DataType::Text,
            DataType::Bytea,
            DataType::Int4,
        ];
        // 300-byte blob forces a 4-byte `varattrib_4b` header with `INTALIGN` padding!
        let big_blob = [0xABu8; 252]; // total_len = 256 -> low byte of (256 << 2) is 0x00!
        let values = [
            Datum::Bool(true),
            Datum::Null,
            Datum::Text("BTCUSDT"),
            Datum::Bytea(&big_blob),
            Datum::Int4(-99),
        ];

        let mut data = Vec::new();
        let mut nulls = Vec::new();
        let infomask = encode_row(&schema, &values, &mut data, &mut nulls).expect("encode ok");
        assert_ne!(infomask & heap_infomask::HEAP_HASNULL, 0);
        assert_ne!(infomask & heap_infomask::HEAP_HASVARWIDTH, 0);

        let hdr = crate::tuple::HeapTupleHeaderData {
            t_xmin: 3,
            t_xmax: 0,
            t_cid: 0,
            t_ctid: lokey_common::ItemPointerData::new(0, 1),
            t_infomask2: schema.len() as u16,
            t_infomask: infomask,
            t_hoff: crate::tuple::HeapTupleHeaderData::compute_hoff(schema.len() as u16, true),
        };
        let mut raw_tup = Vec::new();
        HeapTuple::encode(&hdr, Some(&nulls), &data, &mut raw_tup).expect("tuple encode");

        let mut page = crate::page::Page::new_heap();
        let (slot, _) = page
            .insert_heap_tuple(0, &hdr, Some(&nulls), &data)
            .expect("insert");
        let parsed = page.get_heap_tuple(slot).expect("ok").expect("live");

        let mut out = Vec::new();
        decode_row(&schema, &parsed, &mut out).expect("decode row");
        assert_eq!(out, values);

        assert_eq!(
            decode_column(&schema, &parsed, 4).expect("col 4"),
            Datum::Int4(-99)
        );
        assert_eq!(
            decode_column(&schema, &parsed, 1).expect("col 1"),
            Datum::Null
        );
    }
}
