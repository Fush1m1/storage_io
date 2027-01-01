//! FlashIO — disk I/O middleware tuned for flash storage (iOS / APFS on NAND).
//!
//! Core ideas
//!   - Never overwrite in place: all mutations are appended to a log of
//!     segment files (sequential writes are cheapest for a NAND FTL and for
//!     APFS copy-on-write).
//!   - Coalesce small writes in memory and issue them as large `pwrite`s.
//!   - Make durability explicit and cheap: `None` (page cache), `Barrier`
//!     (`F_BARRIERFSYNC`: ordering only), `Full` (`F_FULLFSYNC`).
//!   - Detect torn writes with CRC32C framing and truncate them on recovery.
//!   - Reclaim space with compaction that you can schedule (e.g. from a
//!     `BGProcessingTask` while charging) to control write amplification.
//!
//! The same functionality is exported as a C ABI (`include/flashio.h`),
//! which the Swift package imports as `CFlashIO`.

mod batch;
mod crc32c;
mod error;
pub mod ffi;
mod store;
mod sys;

pub use batch::{Batch, MAX_KEY_SIZE, MAX_VALUE_SIZE};
pub use crc32c::crc32c;
pub use error::{Error, Result};
pub use store::{Options, Stats, Store};
pub use sys::{atomic_write_file, clone_file, Durability};

/// Low level helpers, usable without the store.
pub mod io {
    pub use crate::sys::{
        fsync, fsync_dir, pread_all, preallocate, pwrite_all, read_advise, set_nocache,
    };
}
