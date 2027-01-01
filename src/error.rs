use std::fmt;
use std::io;

pub const FIO_OK: i32 = 0;
pub const FIO_ENOTFOUND: i32 = -1001;
pub const FIO_ECORRUPT: i32 = -1002;
pub const FIO_ELOCKED: i32 = -1003;
pub const FIO_EINVAL: i32 = -1004;
pub const FIO_ENOMEM: i32 = -1005;
pub const FIO_EPOISONED: i32 = -1006;

/// Errors reported by the store. Each maps to one of the `FIO_E*` codes of
/// the C API (`Os` maps to a negative errno).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// key does not exist
    NotFound,
    /// malformed on-disk data / short read
    Corrupt,
    /// store directory is opened by someone else
    Locked,
    /// invalid argument
    InvalidArgument,
    /// allocation failure
    NoMem,
    /// an earlier write/sync failed; reopen the store
    Poisoned,
    /// OS error (errno)
    Os(i32),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn code(self) -> i32 {
        match self {
            Error::NotFound => FIO_ENOTFOUND,
            Error::Corrupt => FIO_ECORRUPT,
            Error::Locked => FIO_ELOCKED,
            Error::InvalidArgument => FIO_EINVAL,
            Error::NoMem => FIO_ENOMEM,
            Error::Poisoned => FIO_EPOISONED,
            Error::Os(e) => -e,
        }
    }

    pub(crate) fn last_os() -> Error {
        Error::from(io::Error::last_os_error())
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        match e.raw_os_error() {
            Some(n) => Error::Os(n),
            None if e.kind() == io::ErrorKind::UnexpectedEof => Error::Corrupt,
            None if e.kind() == io::ErrorKind::OutOfMemory => Error::NoMem,
            None => Error::Os(libc::EIO),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound => f.write_str("key not found"),
            Error::Corrupt => f.write_str("corrupt or truncated data"),
            Error::Locked => f.write_str("store is locked by another opener"),
            Error::InvalidArgument => f.write_str("invalid argument"),
            Error::NoMem => f.write_str("out of memory"),
            Error::Poisoned => f.write_str("store disabled after an earlier I/O failure"),
            Error::Os(e) => write!(f, "{}", io::Error::from_raw_os_error(*e)),
        }
    }
}

impl std::error::Error for Error {}
