//! PostgreSQL physical column `Datum` encoding, `varlena` headers (`varatt.h`),
//! base-10000 `NUMERIC` (`numeric.c`), temporal types, and schema-driven row packing (`heaptuple.c`).

use std::borrow::Cow;
use std::fmt;

use lokey_common::{Oid, RelFileNumber};

use crate::error::StorageError;
use crate::page::MAX_PAGE_ITEM_SIZE;
use crate::pglz::{pglz_compress, pglz_decompress};
use crate::tuple::{HeapTuple, heap_infomask};

/// PostgreSQL TOAST threshold (~2 KB: `BLCKSZ / 4` minus headers, matching `TOAST_TUPLE_THRESHOLD`).
/// Rows exceeding this byte threshold trigger inline `PGLZ` attribute compression (and out-of-line
/// TOAST chunking when a companion TOAST table is attached).
pub const TOAST_TUPLE_THRESHOLD: usize = 2_000;

/// Exact on-disk byte size of a `varattrib_1b_e` external TOAST pointer (`[0x01, 18]` + 16-byte `varatt_external`).
pub const SIZEOF_TOAST_POINTER_VARLENA: usize = 18;

const VARTAG_EXTERNAL_SENTINEL: u8 = 0x01;
const VARTAG_ONDISK: u8 = 18;
const VA_EXTINFO_UNCOMPRESSED_TAG: u32 = 2 << 30;

/// Minimum single-attribute length eligible for inline TOAST compression (`256` bytes in PostgreSQL).
const MIN_INLINE_COMPRESS_ATTR_LEN: usize = 256;

/// Lower 30-bit mask for `va_tcinfo` / `va_extinfo` byte size (`VARLENA_EXTSIZE_MASK`).
const VA_TCINFO_RAWSIZE_MASK: u32 = 0x3FFF_FFFF;

/// 16-byte PostgreSQL out-of-line TOAST pointer payload (`varatt_external` in `varatt.h`),
/// preceded on disk by the 2-byte `varattrib_1b_e` tag `[0x01, 18]` (18 bytes total, 1-byte aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToastPointer {
    /// Original uncompressed attribute byte length (`va_rawsize`).
    pub raw_size: u32,
    /// Total stored byte length across all chunks in the TOAST relation (`va_extinfo & 0x3FFF_FFFF`).
    pub ext_size: u32,
    /// `true` if the chunk stream in the TOAST relation is `PGLZ`-compressed.
    pub is_compressed: bool,
    /// Unique identifier (`chunk_id`) of this value inside the companion TOAST relation (`va_valueid`).
    pub value_id: Oid,
    /// File number / OID of the companion TOAST relation (`va_toastrelid`).
    pub toast_rel_id: RelFileNumber,
}

impl ToastPointer {
    pub fn to_varlena_bytes(self) -> [u8; SIZEOF_TOAST_POINTER_VARLENA] {
        let mut out = [0u8; SIZEOF_TOAST_POINTER_VARLENA];
        out[0] = VARTAG_EXTERNAL_SENTINEL;
        out[1] = VARTAG_ONDISK;
        out[2..6].copy_from_slice(&self.raw_size.to_le_bytes());
        let comp_tag = if self.is_compressed {
            0
        } else {
            VA_EXTINFO_UNCOMPRESSED_TAG
        };
        let va_extinfo = (self.ext_size & VA_TCINFO_RAWSIZE_MASK) | comp_tag;
        out[6..10].copy_from_slice(&va_extinfo.to_le_bytes());
        out[10..14].copy_from_slice(&self.value_id.to_le_bytes());
        out[14..18].copy_from_slice(&self.toast_rel_id.to_le_bytes());
        out
    }

    pub fn from_varlena_bytes(raw: &[u8]) -> Result<Self, StorageError> {
        if raw.len() < SIZEOF_TOAST_POINTER_VARLENA
            || raw[0] != VARTAG_EXTERNAL_SENTINEL
            || raw[1] != VARTAG_ONDISK
        {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid 18-byte varattrib_1b_e external TOAST pointer header",
            });
        }
        let raw_size = u32::from_le_bytes([raw[2], raw[3], raw[4], raw[5]]);
        let va_extinfo = u32::from_le_bytes([raw[6], raw[7], raw[8], raw[9]]);
        let ext_size = va_extinfo & VA_TCINFO_RAWSIZE_MASK;
        let comp_id = va_extinfo >> 30;
        let is_compressed = match comp_id {
            0 => true,
            2 => false,
            _ => {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "unsupported compression tag in varatt_external.va_extinfo",
                });
            }
        };
        let value_id = u32::from_le_bytes([raw[10], raw[11], raw[12], raw[13]]);
        let toast_rel_id = u32::from_le_bytes([raw[14], raw[15], raw[16], raw[17]]);
        Ok(Self {
            raw_size,
            ext_size,
            is_compressed,
            value_id,
            toast_rel_id,
        })
    }
}

// PostgreSQL `NumericChoice` header bitfield masks (`src/backend/utils/adt/numeric.c`).
const NUMERIC_SIGN_MASK: u16 = 0xC000;
const NUMERIC_POS: u16 = 0x0000;
const NUMERIC_NEG: u16 = 0x4000;
const NUMERIC_SHORT: u16 = 0x8000;
const NUMERIC_SPECIAL: u16 = 0xC000;

// `NUMERIC_SHORT` (2-byte header) sub-masks.
const NUMERIC_SHORT_SIGN_MASK: u16 = 0x2000;
const NUMERIC_SHORT_DSCALE_MASK: u16 = 0x1F80;
const NUMERIC_SHORT_DSCALE_SHIFT: u16 = 7;
const NUMERIC_SHORT_MAX_DSCALE: u16 = 63;

// `NUMERIC_LONG` (4-byte header) sub-masks (`dscale` up to 16383).
const NUMERIC_DSCALE_MASK: u16 = 0x3FFF;

// `NUMERIC_SPECIAL` (`NaN`, `+Infinity`, `-Infinity` in PG 14+) sub-masks.
const NUMERIC_EXT_SIGN_MASK: u16 = 0xF000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_PINF: u16 = 0xD000;
const NUMERIC_NINF: u16 = 0xF000;

const NUMERIC_BASE: i128 = 10_000;

/// Days between Unix epoch (`1970-01-01`) and PostgreSQL internal epoch (`2000-01-01`).
pub const POSTGRES_EPOCH_UNIX_DAYS: i32 = 10_957;

/// Microseconds between Unix epoch (`1970-01-01T00:00:00Z`) and PostgreSQL epoch (`2000-01-01T00:00:00Z`).
pub const POSTGRES_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;

/// Maximum valid `TIME` value in microseconds (`24:00:00.000000`, permitted by PostgreSQL).
pub const MAX_TIME_OF_DAY_MICROS: i64 = 86_400_000_000;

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
    /// `REAL` / `FLOAT4` (`4` bytes IEEE-754 single-precision, 4-byte aligned).
    Float4,
    /// `DOUBLE PRECISION` / `FLOAT8` (`8` bytes IEEE-754 double-precision, 8-byte aligned).
    Float8,
    /// `DATE` (`4` bytes signed `i32` days since `2000-01-01`, 4-byte aligned).
    Date,
    /// `TIME` (`8` bytes signed `i64` microseconds since `00:00:00`, 8-byte aligned).
    Time,
    /// `TIMESTAMP` (`8` bytes signed `i64` microseconds since `2000-01-01 00:00:00`, 8-byte aligned).
    Timestamp,
    /// `TIMESTAMPTZ` (`8` bytes signed `i64` microseconds since `2000-01-01 00:00:00 UTC`, 8-byte aligned).
    Timestamptz,
    /// `NUMERIC(p, s)` / `DECIMAL(p, s)` (`varlena` header + base-10000 `NumericChoice` payload).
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
            Self::Int4 | Self::Float4 | Self::Date | Self::Numeric | Self::Text | Self::Bytea => 4,
            Self::Int8 | Self::Float8 | Self::Time | Self::Timestamp | Self::Timestamptz => 8,
        }
    }
}

/// Sign and special-value tag of a PostgreSQL [`PgNumeric`] (`Positive`, `Negative`, `NaN`, `±Infinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericSign {
    Pos,
    Neg,
    NaN,
    PosInf,
    NegInf,
}

/// PostgreSQL base-10000 arbitrary-precision decimal value (`src/backend/utils/adt/numeric.c`).
///
/// Matches the 5-component PostgreSQL `Numeric` structure:
/// - `ndigits`: `digits.len()` (number of base-10000 `u16` digits stored)
/// - `weight`: power of `10,000` of the first digit `digits[0]`
/// - `dscale`: display scale factor (number of digits after the decimal point)
/// - `sign`: [`NumericSign`] (`Pos`, `Neg`, `NaN`, `PosInf`, `NegInf`)
/// - `digits`: base-10000 digit array (`0..10_000`), stripped of leading/trailing zero groups
///
/// Finite values equal `(-1)^neg * sum_{i=0..n-1}(digits[i] * 10000^(weight - i))`.
/// Automatically uses PostgreSQL's compact 2-byte `NUMERIC_SHORT` header when `dscale <= 63`
/// and `weight` is in `-64..=63`, falling back to the 4-byte `NUMERIC_LONG` header otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgNumeric {
    sign: NumericSign,
    weight: i16,
    dscale: u16,
    digits: Vec<u16>,
}

impl PgNumeric {
    /// PostgreSQL `NUMERIC 'NaN'` constant.
    pub const fn nan() -> Self {
        Self {
            sign: NumericSign::NaN,
            weight: 0,
            dscale: 0,
            digits: Vec::new(),
        }
    }

    /// PostgreSQL `NUMERIC 'Infinity'` constant.
    pub const fn pos_infinity() -> Self {
        Self {
            sign: NumericSign::PosInf,
            weight: 0,
            dscale: 0,
            digits: Vec::new(),
        }
    }

    /// PostgreSQL `NUMERIC '-Infinity'` constant.
    pub const fn neg_infinity() -> Self {
        Self {
            sign: NumericSign::NegInf,
            weight: 0,
            dscale: 0,
            digits: Vec::new(),
        }
    }

    /// Constructs a finite `PgNumeric` from a scaled signed integer `unscaled / 10^dscale`
    /// (for example, `64231.50000000` is `from_scaled_i128(6_423_150_000_000, 8)`).
    pub fn from_scaled_i128(unscaled: i128, dscale: u16) -> Result<Self, StorageError> {
        if dscale > NUMERIC_DSCALE_MASK {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric dscale exceeds PostgreSQL 14-bit limit (16383)",
            });
        }

        if unscaled == 0 {
            return Ok(Self {
                sign: NumericSign::Pos,
                weight: 0,
                dscale,
                digits: Vec::new(),
            });
        }

        let sign = if unscaled < 0 {
            NumericSign::Neg
        } else {
            NumericSign::Pos
        };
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

        let weight_i32 = (rev_digits.len() as i32) - (frac_groups as i32) - 1;
        let weight = i16::try_from(weight_i32).map_err(|_| StorageError::InvalidTupleLayout {
            reason: "PgNumeric base-10000 weight overflows 16-bit signed range",
        })?;

        // Strip trailing zero base-10000 groups (does not change `weight` of `digits[0]`).
        while rev_digits.last() == Some(&0) {
            rev_digits.pop();
        }

        Ok(Self {
            sign,
            weight,
            dscale,
            digits: rev_digits,
        })
    }

    /// Constructs a `PgNumeric` directly from explicit base-10000 components.
    pub fn from_parts(
        sign: NumericSign,
        weight: i16,
        dscale: u16,
        mut digits: Vec<u16>,
    ) -> Result<Self, StorageError> {
        if dscale > NUMERIC_DSCALE_MASK {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric dscale exceeds PostgreSQL 14-bit limit (16383)",
            });
        }
        if matches!(
            sign,
            NumericSign::NaN | NumericSign::PosInf | NumericSign::NegInf
        ) {
            return Ok(Self {
                sign,
                weight: 0,
                dscale: 0,
                digits: Vec::new(),
            });
        }
        if digits.iter().any(|&d| d >= 10_000) {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric base-10000 digit must be < 10000",
            });
        }
        while digits.last() == Some(&0) {
            digits.pop();
        }
        let normalized_sign = if digits.is_empty() {
            NumericSign::Pos
        } else {
            sign
        };
        Ok(Self {
            sign: normalized_sign,
            weight: if digits.is_empty() { 0 } else { weight },
            dscale,
            digits,
        })
    }

    /// Converts a finite `PgNumeric` back into a fixed-point `i128` scaled by `10^target_scale`.
    pub fn to_scaled_i128(&self, target_scale: u16) -> Result<i128, StorageError> {
        if !self.is_finite() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "cannot convert NaN or Infinity PgNumeric to scaled i128",
            });
        }
        if self.digits.is_empty() {
            return Ok(0);
        }

        let last_group_power = (self.weight as i32) - (self.digits.len() as i32) + 1;
        let mut acc: i128 = 0;
        for &d in &self.digits {
            acc = acc
                .checked_mul(NUMERIC_BASE)
                .and_then(|v| v.checked_add(d as i128))
                .ok_or(StorageError::InvalidTupleLayout {
                    reason: "PgNumeric value overflows i128",
                })?;
        }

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

        Ok(if self.sign == NumericSign::Neg {
            -acc
        } else {
            acc
        })
    }

    #[inline]
    pub const fn sign(&self) -> NumericSign {
        self.sign
    }

    #[inline]
    pub const fn is_finite(&self) -> bool {
        matches!(self.sign, NumericSign::Pos | NumericSign::Neg)
    }

    #[inline]
    pub const fn is_nan(&self) -> bool {
        matches!(self.sign, NumericSign::NaN)
    }

    #[inline]
    pub const fn is_negative(&self) -> bool {
        matches!(self.sign, NumericSign::Neg | NumericSign::NegInf)
    }

    #[inline]
    pub const fn dscale(&self) -> u16 {
        self.dscale
    }

    #[inline]
    pub const fn weight(&self) -> i16 {
        self.weight
    }

    #[inline]
    pub fn ndigits(&self) -> usize {
        self.digits.len()
    }

    #[inline]
    pub fn digits(&self) -> &[u16] {
        &self.digits
    }

    #[inline]
    const fn fits_short_header(&self) -> bool {
        self.is_finite()
            && self.dscale <= NUMERIC_SHORT_MAX_DSCALE
            && self.weight >= -64
            && self.weight <= 63
    }

    /// Encoded `NumericChoice` payload size (excluding the outer 1-byte or 4-byte `varlena` header).
    #[inline]
    pub fn payload_len(&self) -> usize {
        if !self.is_finite() {
            2
        } else if self.fits_short_header() {
            2 + self.digits.len() * 2
        } else {
            4 + self.digits.len() * 2
        }
    }

    /// Serializes the PostgreSQL `NumericChoice` (`NUMERIC_SHORT`, `NUMERIC_LONG`, or `NUMERIC_SPECIAL`)
    /// header + base-10000 digits into `out`.
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        match self.sign {
            NumericSign::NaN => {
                out.extend_from_slice(&NUMERIC_NAN.to_le_bytes());
                return;
            }
            NumericSign::PosInf => {
                out.extend_from_slice(&NUMERIC_PINF.to_le_bytes());
                return;
            }
            NumericSign::NegInf => {
                out.extend_from_slice(&NUMERIC_NINF.to_le_bytes());
                return;
            }
            NumericSign::Pos | NumericSign::Neg => {}
        }

        if self.fits_short_header() {
            let sign_bit = if self.sign == NumericSign::Neg {
                NUMERIC_SHORT_SIGN_MASK
            } else {
                0
            };
            let dscale_bits =
                (self.dscale << NUMERIC_SHORT_DSCALE_SHIFT) & NUMERIC_SHORT_DSCALE_MASK;
            let weight_bits = (self.weight as u16) & 0x007F;
            let n_header = NUMERIC_SHORT | sign_bit | dscale_bits | weight_bits;
            out.extend_from_slice(&n_header.to_le_bytes());
        } else {
            let sign_bits = if self.sign == NumericSign::Neg {
                NUMERIC_NEG
            } else {
                NUMERIC_POS
            };
            let n_sign_dscale = sign_bits | (self.dscale & NUMERIC_DSCALE_MASK);
            out.extend_from_slice(&n_sign_dscale.to_le_bytes());
            out.extend_from_slice(&self.weight.to_le_bytes());
        }

        for &digit in &self.digits {
            out.extend_from_slice(&digit.to_le_bytes());
        }
    }

    /// Decodes a PostgreSQL `NumericChoice` payload from raw `varlena` content bytes.
    pub fn decode_payload(raw: &[u8]) -> Result<Self, StorageError> {
        if raw.len() < 2 || !raw.len().is_multiple_of(2) {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric varlena payload must be >= 2 bytes and 2-byte multiple",
            });
        }

        let first_word = u16::from_le_bytes([raw[0], raw[1]]);
        match first_word & NUMERIC_SIGN_MASK {
            NUMERIC_SPECIAL => {
                if raw.len() != 2 {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "special NaN/Inf PgNumeric must not carry trailing digits",
                    });
                }
                let sign = match first_word & NUMERIC_EXT_SIGN_MASK {
                    NUMERIC_NAN => NumericSign::NaN,
                    NUMERIC_PINF => NumericSign::PosInf,
                    NUMERIC_NINF => NumericSign::NegInf,
                    _ => {
                        return Err(StorageError::InvalidTupleLayout {
                            reason: "unrecognized NUMERIC_SPECIAL bit pattern",
                        });
                    }
                };
                Ok(Self {
                    sign,
                    weight: 0,
                    dscale: 0,
                    digits: Vec::new(),
                })
            }
            NUMERIC_SHORT => {
                let sign = if (first_word & NUMERIC_SHORT_SIGN_MASK) != 0 {
                    NumericSign::Neg
                } else {
                    NumericSign::Pos
                };
                let dscale = (first_word & NUMERIC_SHORT_DSCALE_MASK) >> NUMERIC_SHORT_DSCALE_SHIFT;
                let raw_weight7 = (first_word & 0x007F) as u8;
                let weight = (((raw_weight7 << 1) as i8) >> 1) as i16;
                let digits = decode_base10000_digits(&raw[2..])?;
                Ok(Self {
                    sign,
                    weight,
                    dscale,
                    digits,
                })
            }
            NUMERIC_POS | NUMERIC_NEG => {
                if raw.len() < 4 {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "NUMERIC_LONG payload must be at least 4 bytes",
                    });
                }
                let sign = if (first_word & NUMERIC_SIGN_MASK) == NUMERIC_NEG {
                    NumericSign::Neg
                } else {
                    NumericSign::Pos
                };
                let dscale = first_word & NUMERIC_DSCALE_MASK;
                let weight = i16::from_le_bytes([raw[2], raw[3]]);
                let digits = decode_base10000_digits(&raw[4..])?;
                Ok(Self {
                    sign,
                    weight,
                    dscale,
                    digits,
                })
            }
            _ => unreachable!(),
        }
    }
}

fn decode_base10000_digits(raw_digits: &[u8]) -> Result<Vec<u16>, StorageError> {
    let ndigits = raw_digits.len() / 2;
    let mut digits = Vec::with_capacity(ndigits);
    for i in 0..ndigits {
        let off = i * 2;
        let d = u16::from_le_bytes([raw_digits[off], raw_digits[off + 1]]);
        if d >= 10_000 {
            return Err(StorageError::InvalidTupleLayout {
                reason: "PgNumeric digit >= 10000",
            });
        }
        digits.push(d);
    }
    Ok(digits)
}

impl fmt::Display for PgNumeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.sign {
            NumericSign::NaN => return f.write_str("NaN"),
            NumericSign::PosInf => return f.write_str("Infinity"),
            NumericSign::NegInf => return f.write_str("-Infinity"),
            NumericSign::Pos | NumericSign::Neg => {}
        }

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

/// SQL column value (`Datum`) decoded from or ready to encode into a [`HeapTuple`].
///
/// Uncompressed inline `Text` and `Bytea` attributes borrow directly (`Cow::Borrowed`) from the
/// pinned 8 KB page buffer with zero heap allocation, while `PGLZ`-compressed or external TOAST
/// attributes materialize seamlessly as `Cow::Owned`.
#[derive(Debug, Clone, PartialEq)]
pub enum Datum<'a> {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    /// Days since `2000-01-01` (`POSTGRES_EPOCH_UNIX_DAYS` = `10,957` days after `1970-01-01`).
    Date(i32),
    /// Microseconds since `00:00:00` (`0..=MAX_TIME_OF_DAY_MICROS`).
    Time(i64),
    /// Microseconds since `2000-01-01 00:00:00` without time zone.
    Timestamp(i64),
    /// Microseconds since `2000-01-01 00:00:00 UTC` (`TIMESTAMP WITH TIME ZONE`).
    Timestamptz(i64),
    Numeric(PgNumeric),
    Text(Cow<'a, str>),
    Bytea(Cow<'a, [u8]>),
    /// Out-of-line 18-byte external TOAST pointer (`varattrib_1b_e`) referencing chunks in a TOAST table.
    ToastPointer(ToastPointer),
}

impl<'a> Datum<'a> {
    #[inline]
    pub const fn text(s: &'a str) -> Self {
        Self::Text(Cow::Borrowed(s))
    }

    #[inline]
    pub const fn bytea(b: &'a [u8]) -> Self {
        Self::Bytea(Cow::Borrowed(b))
    }

    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

#[inline]
const fn align_offset(offset: usize, align: usize) -> usize {
    (offset + (align - 1)) & !(align - 1)
}

/// Appends a PostgreSQL uncompressed `varlena` field onto `out`, or an inline `PGLZ`-compressed
/// `va_compressed` 4-byte header (`low 2 bits == 0b10` + 4-byte `va_tcinfo`) when `try_compress` is true
/// and `PGLZ` reduces the attribute's footprint.
fn write_varlena(
    payload: &[u8],
    try_compress: bool,
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    if try_compress
        && payload.len() >= MIN_INLINE_COMPRESS_ATTR_LEN
        && (payload.len() as u64) <= (VA_TCINFO_RAWSIZE_MASK as u64)
        && let Some(compressed) = pglz_compress(payload, 8)
        && 8 + compressed.len() <= MAX_PAGE_ITEM_SIZE
    {
        let aligned = align_offset(out.len(), 4);
        out.resize(aligned, 0);
        let total_len = (8 + compressed.len()) as u32;
        let va_header = (total_len << 2) | 0x02;
        let va_tcinfo = (payload.len() as u32) & VA_TCINFO_RAWSIZE_MASK;
        out.extend_from_slice(&va_header.to_le_bytes());
        out.extend_from_slice(&va_tcinfo.to_le_bytes());
        out.extend_from_slice(&compressed);
        return Ok(());
    }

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
            reason: "varlena field exceeds single-page MAX_PAGE_ITEM_SIZE (external TOAST table required)",
        })
    }
}

/// Skips a `varlena` attribute at `offset` in $O(1)$ without decompressing `va_compressed` payloads.
fn skip_varlena(data: &[u8], mut offset: usize) -> Result<usize, StorageError> {
    if offset >= data.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "unexpected end of tuple data before varlena header",
        });
    }
    if data[offset] == 0 {
        offset = align_offset(offset, 4);
        if offset >= data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "truncated padding before 4-byte varlena header",
            });
        }
    }

    let first = data[offset];
    if first == VARTAG_EXTERNAL_SENTINEL {
        if offset + SIZEOF_TOAST_POINTER_VARLENA > data.len() || data[offset + 1] != VARTAG_ONDISK {
            return Err(StorageError::InvalidTupleLayout {
                reason: "truncated or invalid external TOAST pointer",
            });
        }
        Ok(offset + SIZEOF_TOAST_POINTER_VARLENA)
    } else if (first & 0x01) == 0x01 {
        let total_len = (first >> 1) as usize;
        if total_len < 1 || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds 1-byte short varlena length",
            });
        }
        Ok(offset + total_len)
    } else if (first & 0x03) == 0x00 || (first & 0x03) == 0x02 {
        let min_hdr = if (first & 0x03) == 0x02 { 8 } else { 4 };
        if !offset.is_multiple_of(4) || offset + min_hdr > data.len() {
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
        if total_len < min_hdr || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds 4-byte varlena length",
            });
        }
        Ok(offset + total_len)
    } else {
        Err(StorageError::InvalidTupleLayout {
            reason: "unsupported varlena tag",
        })
    }
}

enum DecodedVarlena<'a> {
    Inline(Cow<'a, [u8]>),
    External(ToastPointer),
}

/// Reads a PostgreSQL `varlena` field starting at `offset` inside `data`, matching `att_align_pointer`
/// (`src/include/access/tupmacs.h`), returning zero-copy `Cow::Borrowed`, `PGLZ`-decompressed `Cow::Owned`,
/// or an external [`ToastPointer`].
fn read_varlena(
    data: &[u8],
    mut offset: usize,
) -> Result<(DecodedVarlena<'_>, usize), StorageError> {
    if offset >= data.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "unexpected end of tuple data before varlena header",
        });
    }

    if data[offset] == 0 {
        offset = align_offset(offset, 4);
        if offset >= data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "truncated padding before 4-byte varlena header",
            });
        }
    }

    let first = data[offset];
    if first == VARTAG_EXTERNAL_SENTINEL {
        if offset + SIZEOF_TOAST_POINTER_VARLENA > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "truncated 18-byte external TOAST pointer",
            });
        }
        let ptr =
            ToastPointer::from_varlena_bytes(&data[offset..offset + SIZEOF_TOAST_POINTER_VARLENA])?;
        Ok((
            DecodedVarlena::External(ptr),
            offset + SIZEOF_TOAST_POINTER_VARLENA,
        ))
    } else if (first & 0x01) == 0x01 {
        let total_len = (first >> 1) as usize;
        if total_len < 1 || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds 1-byte short varlena length",
            });
        }
        Ok((
            DecodedVarlena::Inline(Cow::Borrowed(&data[offset + 1..offset + total_len])),
            offset + total_len,
        ))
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
        Ok((
            DecodedVarlena::Inline(Cow::Borrowed(&data[offset + 4..offset + total_len])),
            offset + total_len,
        ))
    } else if (first & 0x03) == 0x02 {
        if !offset.is_multiple_of(4) || offset + 8 > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "unaligned or truncated 4-byte compressed varlena header",
            });
        }
        let va_header = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        let total_len = (va_header >> 2) as usize;
        if total_len < 8 || offset + total_len > data.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "invalid or out-of-bounds compressed varlena length",
            });
        }
        let va_tcinfo = u32::from_le_bytes([
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ]);
        let compression_id = va_tcinfo >> 30;
        if compression_id != 0 {
            return Err(StorageError::InvalidTupleLayout {
                reason: "unsupported TOAST compression algorithm ID in va_tcinfo",
            });
        }
        let raw_len = (va_tcinfo & VA_TCINFO_RAWSIZE_MASK) as usize;
        let decompressed = pglz_decompress(&data[offset + 8..offset + total_len], raw_len)?;
        Ok((
            DecodedVarlena::Inline(Cow::Owned(decompressed)),
            offset + total_len,
        ))
    } else {
        Err(StorageError::InvalidTupleLayout {
            reason: "unsupported external/TOAST varlena tag",
        })
    }
}

fn estimate_uncompressed_row_bytes(values: &[Datum<'_>]) -> usize {
    let mut est = 24usize;
    for v in values {
        est += match v {
            Datum::Null => 0,
            Datum::Bool(_) => 1,
            Datum::Int2(_) => 2,
            Datum::Int4(_) | Datum::Float4(_) | Datum::Date(_) => 4,
            Datum::Int8(_)
            | Datum::Float8(_)
            | Datum::Time(_)
            | Datum::Timestamp(_)
            | Datum::Timestamptz(_) => 8,
            Datum::Numeric(n) => 1 + n.payload_len(),
            Datum::Text(s) => 4 + s.len(),
            Datum::Bytea(b) => 4 + b.len(),
            Datum::ToastPointer(_) => SIZEOF_TOAST_POINTER_VARLENA,
        };
    }
    est
}

/// Packs `values` matching `schema` into PostgreSQL heap tuple `data_out` and `null_bitmap_out`
/// (`heap_fill_tuple`), returning the `t_infomask` structural flags (`HEAP_HASNULL`, `HEAP_HASVARWIDTH`).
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

    let try_inline_compress = estimate_uncompressed_row_bytes(values) > TOAST_TUPLE_THRESHOLD;
    let mut numeric_scratch = Vec::new();

    for (col_idx, (&ty, val)) in schema.iter().zip(values.iter()).enumerate() {
        if val.is_null() {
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
            (DataType::Int4, Datum::Int4(v)) | (DataType::Date, Datum::Date(v)) => {
                let aligned = align_offset(data_out.len(), 4);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_le_bytes());
            }
            (DataType::Float4, Datum::Float4(v)) => {
                let aligned = align_offset(data_out.len(), 4);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            (DataType::Int8, Datum::Int8(v))
            | (DataType::Timestamp, Datum::Timestamp(v))
            | (DataType::Timestamptz, Datum::Timestamptz(v)) => {
                let aligned = align_offset(data_out.len(), 8);
                data_out.resize(aligned, 0);
                data_out.extend_from_slice(&v.to_le_bytes());
            }
            (DataType::Time, Datum::Time(v)) => {
                if !(0..=MAX_TIME_OF_DAY_MICROS).contains(v) {
                    return Err(StorageError::InvalidTupleLayout {
                        reason: "TIME value outside 00:00:00..=24:00:00 microsecond range",
                    });
                }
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
                write_varlena(&numeric_scratch, false, data_out)?;
            }
            (DataType::Text, Datum::Text(s)) => {
                write_varlena(s.as_bytes(), try_inline_compress, data_out)?;
            }
            (DataType::Bytea, Datum::Bytea(bytes)) => {
                write_varlena(bytes, try_inline_compress, data_out)?;
            }
            (DataType::Text | DataType::Bytea, Datum::ToastPointer(ptr)) => {
                infomask |= heap_infomask::HEAP_HASEXTERNAL;
                data_out.extend_from_slice(&ptr.to_varlena_bytes());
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
        DataType::Int4 | DataType::Float4 | DataType::Date => {
            let pos = align_offset(offset, 4);
            if pos + 4 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated 4-byte datum",
                });
            }
            Ok(pos + 4)
        }
        DataType::Int8
        | DataType::Float8
        | DataType::Time
        | DataType::Timestamp
        | DataType::Timestamptz => {
            let pos = align_offset(offset, 8);
            if pos + 8 > data.len() {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "truncated 8-byte datum",
                });
            }
            Ok(pos + 8)
        }
        DataType::Numeric | DataType::Text | DataType::Bytea => skip_varlena(data, offset),
    }
}

fn read_le_4(data: &[u8], offset: usize) -> Result<([u8; 4], usize), StorageError> {
    let pos = align_offset(offset, 4);
    if pos + 4 > data.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "truncated 4-byte aligned datum",
        });
    }
    Ok((
        [data[pos], data[pos + 1], data[pos + 2], data[pos + 3]],
        pos + 4,
    ))
}

fn read_le_8(data: &[u8], offset: usize) -> Result<([u8; 8], usize), StorageError> {
    let pos = align_offset(offset, 8);
    if pos + 8 > data.len() {
        return Err(StorageError::InvalidTupleLayout {
            reason: "truncated 8-byte aligned datum",
        });
    }
    Ok((
        [
            data[pos],
            data[pos + 1],
            data[pos + 2],
            data[pos + 3],
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ],
        pos + 8,
    ))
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
            let (b, next) = read_le_4(data, offset)?;
            Ok((Datum::Int4(i32::from_le_bytes(b)), next))
        }
        DataType::Float4 => {
            let (b, next) = read_le_4(data, offset)?;
            Ok((Datum::Float4(f32::from_bits(u32::from_le_bytes(b))), next))
        }
        DataType::Date => {
            let (b, next) = read_le_4(data, offset)?;
            Ok((Datum::Date(i32::from_le_bytes(b)), next))
        }
        DataType::Int8 => {
            let (b, next) = read_le_8(data, offset)?;
            Ok((Datum::Int8(i64::from_le_bytes(b)), next))
        }
        DataType::Float8 => {
            let (b, next) = read_le_8(data, offset)?;
            Ok((Datum::Float8(f64::from_bits(u64::from_le_bytes(b))), next))
        }
        DataType::Time => {
            let (b, next) = read_le_8(data, offset)?;
            let v = i64::from_le_bytes(b);
            if !(0..=MAX_TIME_OF_DAY_MICROS).contains(&v) {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "decoded TIME outside 00:00:00..=24:00:00 microsecond range",
                });
            }
            Ok((Datum::Time(v), next))
        }
        DataType::Timestamp => {
            let (b, next) = read_le_8(data, offset)?;
            Ok((Datum::Timestamp(i64::from_le_bytes(b)), next))
        }
        DataType::Timestamptz => {
            let (b, next) = read_le_8(data, offset)?;
            Ok((Datum::Timestamptz(i64::from_le_bytes(b)), next))
        }
        DataType::Numeric => match read_varlena(data, offset)? {
            (DecodedVarlena::Inline(raw), next) => {
                let num = PgNumeric::decode_payload(&raw)?;
                Ok((Datum::Numeric(num), next))
            }
            (DecodedVarlena::External(_), _) => Err(StorageError::InvalidTupleLayout {
                reason: "external TOAST pointer not supported for NUMERIC attribute",
            }),
        },
        DataType::Text => match read_varlena(data, offset)? {
            (DecodedVarlena::Inline(raw), next) => {
                let cow_str = match raw {
                    Cow::Borrowed(slice) => {
                        let s = std::str::from_utf8(slice).map_err(|_| {
                            StorageError::InvalidTupleLayout {
                                reason: "invalid UTF-8 in TEXT varlena datum",
                            }
                        })?;
                        Cow::Borrowed(s)
                    }
                    Cow::Owned(vec) => {
                        let s = String::from_utf8(vec).map_err(|_| {
                            StorageError::InvalidTupleLayout {
                                reason: "invalid UTF-8 in decompressed TEXT varlena datum",
                            }
                        })?;
                        Cow::Owned(s)
                    }
                };
                Ok((Datum::Text(cow_str), next))
            }
            (DecodedVarlena::External(ptr), next) => Ok((Datum::ToastPointer(ptr), next)),
        },
        DataType::Bytea => match read_varlena(data, offset)? {
            (DecodedVarlena::Inline(raw), next) => Ok((Datum::Bytea(raw), next)),
            (DecodedVarlena::External(ptr), next) => Ok((Datum::ToastPointer(ptr), next)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_numeric_short_long_and_nan_round_trip() {
        // Positive decimal: 64231.50000000 (scale 8) -> NUMERIC_SHORT
        let amount = PgNumeric::from_scaled_i128(6_423_150_000_000, 8).expect("valid numeric");
        assert_eq!(amount.ndigits(), 3);
        assert_eq!(amount.weight(), 1);
        assert_eq!(amount.digits(), &[6, 4231, 5000]);
        assert_eq!(amount.to_string(), "64231.50000000");
        assert_eq!(
            amount.to_scaled_i128(8).expect("scale 8"),
            6_423_150_000_000
        );

        // Fractional value < 1: 0.00125000 (scale 8)
        let frac = PgNumeric::from_scaled_i128(125_000, 8).expect("valid fractional");
        assert_eq!(frac.weight(), -1);
        assert_eq!(frac.digits(), &[12, 5000]);
        assert_eq!(frac.to_string(), "0.00125000");

        // Negative decimal: -250432.12345678
        let delta = PgNumeric::from_scaled_i128(-25_043_212_345_678, 8).expect("valid neg");
        let mut buf = Vec::new();
        delta.encode_payload(&mut buf);
        let decoded = PgNumeric::decode_payload(&buf).expect("decode ok");
        assert_eq!(decoded, delta);
        assert_eq!(decoded.to_string(), "-250432.12345678");

        // Zero value: 0.00000000 -> 0 digits (2-byte header only)
        let zero = PgNumeric::from_scaled_i128(0, 8).expect("zero");
        assert!(zero.digits().is_empty());
        assert_eq!(zero.payload_len(), 2);
        assert_eq!(zero.to_string(), "0.00000000");

        // Arbitrary precision beyond NUMERIC_SHORT (dscale = 120 > 63, weight = 100 > 63) -> NUMERIC_LONG!
        let huge = PgNumeric::from_parts(NumericSign::Neg, 100, 120, vec![42, 9999]).expect("long");
        assert_eq!(huge.payload_len(), 4 + 4);
        buf.clear();
        huge.encode_payload(&mut buf);
        assert_eq!(PgNumeric::decode_payload(&buf).expect("decode long"), huge);

        // Special values: NaN, +Infinity, -Infinity
        for special in [
            PgNumeric::nan(),
            PgNumeric::pos_infinity(),
            PgNumeric::neg_infinity(),
        ] {
            buf.clear();
            special.encode_payload(&mut buf);
            assert_eq!(buf.len(), 2);
            assert_eq!(
                PgNumeric::decode_payload(&buf).expect("decode special"),
                special
            );
        }
        assert_eq!(PgNumeric::nan().to_string(), "NaN");
    }

    #[test]
    fn mixed_alignment_float4_temporal_and_long_4b_varlena_round_trip() {
        let schema = [
            DataType::Boolean,
            DataType::Float4,
            DataType::Date,
            DataType::Time,
            DataType::Timestamp,
            DataType::Timestamptz,
            DataType::Int8,
            DataType::Text,
            DataType::Bytea,
            DataType::Int4,
        ];
        // 252-byte blob -> total_len = 256 -> 4-byte `varattrib_4b` header with `INTALIGN` padding!
        let big_blob = [0xABu8; 252];
        let values = [
            Datum::Bool(true),
            Datum::Float4(3.25_f32),
            Datum::Date(9_845),          // 2026-12-16 (days since 2000-01-01)
            Datum::Time(52_680_000_000), // 14:38:00.000000
            Datum::Timestamp(850_747_080_000_000), // 2026-12-16 14:38:00
            Datum::Timestamptz(850_727_280_000_000), // 2026-12-16 09:08:00 UTC
            Datum::Null,
            Datum::text("postgres"),
            Datum::bytea(&big_blob),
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

        let mut page = crate::page::Page::new_heap();
        let (slot, _) = page
            .insert_heap_tuple(0, &hdr, Some(&nulls), &data)
            .expect("insert");
        let parsed = page.get_heap_tuple(slot).expect("ok").expect("live");

        let mut out = Vec::new();
        decode_row(&schema, &parsed, &mut out).expect("decode row");
        assert_eq!(out, values);

        assert_eq!(
            decode_column(&schema, &parsed, 5).expect("col 5"),
            Datum::Timestamptz(850_727_280_000_000)
        );
        assert_eq!(
            decode_column(&schema, &parsed, 9).expect("col 9"),
            Datum::Int4(-99)
        );
        assert_eq!(
            decode_column(&schema, &parsed, 6).expect("col 6"),
            Datum::Null
        );
    }

    #[test]
    fn inline_toast_pglz_compresses_12kb_text_into_single_8kb_page() {
        let schema = [DataType::Int4, DataType::Text, DataType::Int4];
        // 12 KB repetitive text exceeds BLCKSZ (8192 B), so uncompressed it could NEVER fit on a page!
        // With >2KB TOAST inline PGLZ (`va_compressed`), it compresses below 500 B and fits easily!
        let large_text = "PostgreSQL TOAST inline va_compressed PGLZ payload line.\n".repeat(220);
        assert!(large_text.len() > 12_000);

        let values = [Datum::Int4(7), Datum::text(&large_text), Datum::Int4(99)];
        let mut data = Vec::new();
        let mut nulls = Vec::new();
        let infomask = encode_row(&schema, &values, &mut data, &mut nulls).expect("compressed ok");
        assert!(data.len() < 1_000);

        let hdr = crate::tuple::HeapTupleHeaderData {
            t_xmin: 5,
            t_xmax: 0,
            t_cid: 0,
            t_ctid: lokey_common::ItemPointerData::INVALID,
            t_infomask2: schema.len() as u16,
            t_infomask: infomask,
            t_hoff: crate::tuple::HeapTupleHeaderData::compute_hoff(schema.len() as u16, false),
        };
        let mut page = crate::page::Page::new_heap();
        let (slot, _) = page
            .insert_heap_tuple(0, &hdr, None, &data)
            .expect("fits in 8KB page");
        let tup = page.get_heap_tuple(slot).expect("ok").expect("live");

        // `decode_column` on col 2 skips col 1 in O(1) without decompressing col 1!
        assert_eq!(
            decode_column(&schema, &tup, 2).expect("col 2"),
            Datum::Int4(99)
        );

        let mut decoded = Vec::new();
        decode_row(&schema, &tup, &mut decoded).expect("decode compressed row");
        assert_eq!(decoded, values);
    }
}
