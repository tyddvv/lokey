//! Shared kernel primitives, identifiers, error types, and instrumentation utilities.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png",
    html_favicon_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png"
)]

pub mod types;

pub use types::{
    BOOTSTRAP_TXN_ID, BlockNumber, CommandId, FIRST_NORMAL_TXN_ID, FIRST_OFFSET_NUMBER,
    FROZEN_TXN_ID, INVALID_BLOCK_NUMBER, INVALID_LSN, INVALID_OFFSET_NUMBER, INVALID_TXN_ID,
    ItemPointerData, Lsn, OffsetNumber, TxnId,
};
