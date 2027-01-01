//! Platform layer: Darwin-specific flash friendly syscalls with portable
//! fallbacks (Linux is used for CI / unit tests).

#[cfg(target_vendor = "apple")]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
#[cfg(target_vendor = "apple")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::{Error, Result};

/// How far a write must travel before the call returns.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// Store APIs: the record stays in the in-process coalescing buffer until
    /// it fills, `Store::sync` or close. Helpers: data is in the OS page cache.
    #[default]
    None = 0,
    /// Darwin `F_BARRIERFSYNC`: everything written before is persisted before
    /// anything written after. Linux: `fdatasync()`.
    Barrier = 1,
    /// Darwin `F_FULLFSYNC`: flush the device write cache. Expensive.
    Full = 2,
}

impl Durability {
    pub fn from_raw(v: i32) -> Option<Durability> {
        match v {
            0 => Some(Durability::None),
            1 => Some(Durability::Barrier),
            2 => Some(Durability::Full),
            _ => None,
        }
    }
}

fn check(rc: libc::c_int) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::last_os())
    }
}

// ------------------------------------------------------------------
// sync
// ------------------------------------------------------------------
pub fn fsync(fd: RawFd, d: Durability) -> Result<()> {
    // SAFETY: plain syscalls on a caller-provided descriptor.
    unsafe {
        match d {
            Durability::None => Ok(()),
            #[cfg(target_vendor = "apple")]
            Durability::Barrier => {
                if libc::fcntl(fd, libc::F_BARRIERFSYNC) == 0 {
                    return Ok(());
                }
                // No barrier support on this FS: plain fsync() on Darwin does
                // not order writes, so keep the promise with a full flush.
                if libc::fcntl(fd, libc::F_FULLFSYNC) == 0 {
                    return Ok(());
                }
                check(libc::fsync(fd))
            }
            #[cfg(not(target_vendor = "apple"))]
            Durability::Barrier => check(libc::fdatasync(fd)),
            Durability::Full => {
                #[cfg(target_vendor = "apple")]
                if libc::fcntl(fd, libc::F_FULLFSYNC) == 0 {
                    return Ok(());
                }
                check(libc::fsync(fd))
            }
        }
    }
}

pub fn fsync_dir(dir: &Path, d: Durability) -> Result<()> {
    if d == Durability::None {
        return Ok(());
    }
    let f = File::open(dir)?;
    match fsync(f.as_raw_fd(), d) {
        Ok(()) => Ok(()),
        // Some filesystems reject syncing directories; fsync is the
        // portable minimum.
        Err(_) => match check(unsafe { libc::fsync(f.as_raw_fd()) }) {
            Err(Error::Os(libc::EINVAL)) => Ok(()),
            r => r,
        },
    }
}

// ------------------------------------------------------------------
// positional I/O
// ------------------------------------------------------------------
pub fn pwrite_all(fd: RawFd, mut buf: &[u8], mut off: u64) -> Result<()> {
    while !buf.is_empty() {
        // SAFETY: buf is a valid slice for buf.len() bytes.
        let n = unsafe { libc::pwrite(fd, buf.as_ptr().cast(), buf.len(), off as libc::off_t) };
        if n < 0 {
            let e = Error::last_os();
            if e == Error::Os(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        buf = &buf[n as usize..];
        off += n as u64;
    }
    Ok(())
}

/// Fill `buf` from `off`; hitting EOF early is `Error::Corrupt`.
pub fn pread_all(fd: RawFd, mut buf: &mut [u8], mut off: u64) -> Result<()> {
    while !buf.is_empty() {
        // SAFETY: buf is a valid, writable slice for buf.len() bytes.
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off as libc::off_t) };
        if n < 0 {
            let e = Error::last_os();
            if e == Error::Os(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(Error::Corrupt);
        }
        buf = &mut buf[n as usize..];
        off += n as u64;
    }
    Ok(())
}

// ------------------------------------------------------------------
// hints
// ------------------------------------------------------------------
/// Best-effort: reserve blocks without changing the file size.
pub fn preallocate(fd: RawFd, len: u64) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    unsafe {
        let mut st = libc::fstore_t {
            fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: len as libc::off_t,
            fst_bytesalloc: 0,
        };
        if libc::fcntl(fd, libc::F_PREALLOCATE, &mut st) == 0 {
            return Ok(());
        }
        st.fst_flags = libc::F_ALLOCATEALL;
        check(libc::fcntl(fd, libc::F_PREALLOCATE, &mut st))
    }
    #[cfg(target_os = "linux")]
    unsafe {
        check(libc::fallocate(
            fd,
            libc::FALLOC_FL_KEEP_SIZE,
            0,
            len as libc::off_t,
        ))
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (fd, len);
        Ok(())
    }
}

/// Bypass the unified buffer cache for this fd (streaming / cold reads).
pub fn set_nocache(fd: RawFd, enable: bool) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    unsafe {
        check(libc::fcntl(fd, libc::F_NOCACHE, enable as libc::c_int))
    }
    #[cfg(target_os = "linux")]
    {
        if !enable {
            return Ok(());
        }
        match unsafe { libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED) } {
            0 => Ok(()),
            e => Err(Error::Os(e)),
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (fd, enable);
        Ok(())
    }
}

/// Read-ahead hint (F_RDADVISE / POSIX_FADV_WILLNEED).
pub fn read_advise(fd: RawFd, off: u64, len: u64) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    unsafe {
        let mut ra = libc::radvisory {
            ra_offset: off as libc::off_t,
            ra_count: len.min(i32::MAX as u64) as libc::c_int,
        };
        check(libc::fcntl(fd, libc::F_RDADVISE, &mut ra))
    }
    #[cfg(target_os = "linux")]
    {
        match unsafe {
            libc::posix_fadvise(
                fd,
                off as libc::off_t,
                len as libc::off_t,
                libc::POSIX_FADV_WILLNEED,
            )
        } {
            0 => Ok(()),
            e => Err(Error::Os(e)),
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (fd, off, len);
        Ok(())
    }
}

// ------------------------------------------------------------------
// whole-file helpers
// ------------------------------------------------------------------
fn dir_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Replace `path` atomically: tmp file -> sync(d) -> rename -> dir sync(d).
pub fn atomic_write_file(path: &Path, data: &[u8], d: Durability) -> Result<()> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".fio-tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = Path::new(&tmp);

    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(tmp)?;
    // The sync below orders the file contents before the rename: after a
    // crash the reader sees either the old file or the complete new one.
    let r = pwrite_all(f.as_raw_fd(), data, 0)
        .and_then(|_| fsync(f.as_raw_fd(), d))
        .and_then(|_| {
            drop(f);
            fs::rename(tmp, path).map_err(Error::from)
        });
    if let Err(e) = r {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    fsync_dir(dir_of(path), d)
}

fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    let mut input = File::open(src)?;
    let mode = input.metadata()?.permissions().mode() & 0o777;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dst)?;
    if let Err(e) = io::copy(&mut input, &mut out) {
        drop(out);
        let _ = fs::remove_file(dst);
        return Err(e.into());
    }
    Ok(())
}

/// APFS clonefile(2) (zero bytes written to flash); falls back to a copy.
pub fn clone_file(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        let s = CString::new(src.as_os_str().as_bytes()).map_err(|_| Error::InvalidArgument)?;
        let d = CString::new(dst.as_os_str().as_bytes()).map_err(|_| Error::InvalidArgument)?;
        // SAFETY: both are valid NUL-terminated paths.
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        match Error::last_os() {
            Error::Os(libc::ENOTSUP) | Error::Os(libc::EXDEV) => {}
            e => return Err(e),
        }
    }
    copy_file(src, dst)
}
