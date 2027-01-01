//! C ABI declared in `include/flashio.h` (imported into Swift as `CFlashIO`).
//!
//! Every entry point validates its pointers, then runs inside
//! `catch_unwind` so that a Rust panic never unwinds into C or Swift.
#![allow(non_camel_case_types, clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr;

use crate::batch::Batch;
use crate::error::*;
use crate::store::{Options, Stats, Store};
use crate::sys::{self, Durability};

pub type fio_batch = Batch;
pub type fio_store = Store;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct fio_options {
    pub segment_size: u64,
    pub write_buffer_size: u32,
    pub compaction_threshold: f64,
    pub auto_compact: c_int,
    pub preallocate: c_int,
    pub close_durability: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct fio_stats {
    pub keys: u64,
    pub segments: u64,
    pub live_bytes: u64,
    pub total_bytes: u64,
    pub user_bytes: u64,
    pub log_bytes: u64,
    pub compaction_bytes: u64,
    pub physical_bytes: u64,
    pub write_calls: u64,
    pub barrier_syncs: u64,
    pub full_syncs: u64,
    pub compactions: u64,
    pub reclaimed_bytes: u64,
    pub recovered_truncated_bytes: u64,
}

pub type fio_key_fn =
    Option<unsafe extern "C" fn(key: *const c_void, klen: usize, ctx: *mut c_void) -> c_int>;

fn guard(f: impl FnOnce() -> Result<()>) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => FIO_OK,
        Ok(Err(e)) => e.code(),
        Err(_) => FIO_ENOMEM,
    }
}

/// `(p, n)` as a slice; `None` if `p` is null while `n > 0`.
unsafe fn bytes<'a>(p: *const c_void, n: usize) -> Option<&'a [u8]> {
    if n == 0 {
        Some(&[])
    } else if p.is_null() {
        None
    } else {
        Some(std::slice::from_raw_parts(p.cast(), n))
    }
}

unsafe fn path<'a>(p: *const c_char) -> Option<&'a Path> {
    if p.is_null() {
        None
    } else {
        Some(Path::new(OsStr::from_bytes(CStr::from_ptr(p).to_bytes())))
    }
}

fn durability(d: c_int) -> Result<Durability> {
    Durability::from_raw(d).ok_or(Error::InvalidArgument)
}

// ---- errors ----

#[no_mangle]
pub extern "C" fn fio_strerror(code: c_int) -> *const c_char {
    let s: &'static CStr = match code {
        FIO_OK => c"ok",
        FIO_ENOTFOUND => c"key not found",
        FIO_ECORRUPT => c"corrupt or truncated data",
        FIO_ELOCKED => c"store is locked by another opener",
        FIO_EINVAL => c"invalid argument",
        FIO_ENOMEM => c"out of memory",
        FIO_EPOISONED => c"store disabled after an earlier I/O failure",
        // SAFETY: strerror returns a pointer to a static message table.
        c if c < 0 && c > -1000 => return unsafe { libc::strerror(-c) },
        _ => c"unknown error",
    };
    s.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn fio_free(p: *mut c_void) {
    libc::free(p)
}

// ---- low level helpers ----

#[no_mangle]
pub unsafe extern "C" fn fio_crc32c(crc: u32, data: *const c_void, len: usize) -> u32 {
    match bytes(data, len) {
        Some(b) => crate::crc32c::crc32c(crc, b),
        None => crc,
    }
}

#[no_mangle]
pub extern "C" fn fio_fsync(fd: c_int, d: c_int) -> c_int {
    guard(|| sys::fsync(fd, durability(d)?))
}

#[no_mangle]
pub unsafe extern "C" fn fio_fsync_dir(dir_path: *const c_char, d: c_int) -> c_int {
    guard(|| {
        sys::fsync_dir(
            path(dir_path).ok_or(Error::InvalidArgument)?,
            durability(d)?,
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_pwrite_all(
    fd: c_int,
    buf: *const c_void,
    len: usize,
    off: u64,
) -> c_int {
    guard(|| sys::pwrite_all(fd, bytes(buf, len).ok_or(Error::InvalidArgument)?, off))
}

#[no_mangle]
pub unsafe extern "C" fn fio_pread_all(fd: c_int, buf: *mut c_void, len: usize, off: u64) -> c_int {
    guard(|| {
        if len == 0 {
            return Ok(());
        }
        if buf.is_null() {
            return Err(Error::InvalidArgument);
        }
        sys::pread_all(fd, std::slice::from_raw_parts_mut(buf.cast(), len), off)
    })
}

#[no_mangle]
pub extern "C" fn fio_preallocate(fd: c_int, len: u64) -> c_int {
    guard(|| sys::preallocate(fd, len))
}

#[no_mangle]
pub extern "C" fn fio_set_nocache(fd: c_int, enable: c_int) -> c_int {
    guard(|| sys::set_nocache(fd, enable != 0))
}

#[no_mangle]
pub extern "C" fn fio_read_advise(fd: c_int, off: u64, len: u64) -> c_int {
    guard(|| sys::read_advise(fd, off, len))
}

#[no_mangle]
pub unsafe extern "C" fn fio_atomic_write_file(
    p: *const c_char,
    data: *const c_void,
    len: usize,
    d: c_int,
) -> c_int {
    guard(|| {
        let p = path(p).ok_or(Error::InvalidArgument)?;
        sys::atomic_write_file(
            p,
            bytes(data, len).ok_or(Error::InvalidArgument)?,
            durability(d)?,
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_clone_file(src: *const c_char, dst: *const c_char) -> c_int {
    guard(|| match (path(src), path(dst)) {
        (Some(s), Some(d)) => sys::clone_file(s, d),
        _ => Err(Error::InvalidArgument),
    })
}

// ---- write batch ----

#[no_mangle]
pub extern "C" fn fio_batch_new() -> *mut fio_batch {
    catch_unwind(|| Box::into_raw(Box::new(Batch::new()))).unwrap_or(ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn fio_batch_put(
    b: *mut fio_batch,
    key: *const c_void,
    klen: usize,
    val: *const c_void,
    vlen: usize,
) -> c_int {
    guard(|| {
        let b = b.as_mut().ok_or(Error::InvalidArgument)?;
        if key.is_null() {
            return Err(Error::InvalidArgument);
        }
        b.put(
            bytes(key, klen).unwrap(),
            bytes(val, vlen).ok_or(Error::InvalidArgument)?,
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_batch_delete(
    b: *mut fio_batch,
    key: *const c_void,
    klen: usize,
) -> c_int {
    guard(|| {
        let b = b.as_mut().ok_or(Error::InvalidArgument)?;
        if key.is_null() {
            return Err(Error::InvalidArgument);
        }
        b.delete(bytes(key, klen).unwrap())
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_batch_count(b: *const fio_batch) -> usize {
    b.as_ref().map_or(0, Batch::count)
}

#[no_mangle]
pub unsafe extern "C" fn fio_batch_clear(b: *mut fio_batch) {
    if let Some(b) = b.as_mut() {
        b.clear();
    }
}

#[no_mangle]
pub unsafe extern "C" fn fio_batch_free(b: *mut fio_batch) {
    if !b.is_null() {
        drop(Box::from_raw(b));
    }
}

// ---- store ----

impl From<Options> for fio_options {
    fn from(o: Options) -> fio_options {
        fio_options {
            segment_size: o.segment_size,
            write_buffer_size: o.write_buffer_size,
            compaction_threshold: o.compaction_threshold,
            auto_compact: o.auto_compact as c_int,
            preallocate: o.preallocate as c_int,
            close_durability: o.close_durability as c_int,
        }
    }
}

impl TryFrom<&fio_options> for Options {
    type Error = Error;
    fn try_from(o: &fio_options) -> Result<Options> {
        Ok(Options {
            segment_size: o.segment_size,
            write_buffer_size: o.write_buffer_size,
            compaction_threshold: o.compaction_threshold,
            auto_compact: o.auto_compact != 0,
            preallocate: o.preallocate != 0,
            close_durability: durability(o.close_durability)?,
        })
    }
}

impl From<Stats> for fio_stats {
    fn from(s: Stats) -> fio_stats {
        fio_stats {
            keys: s.keys,
            segments: s.segments,
            live_bytes: s.live_bytes,
            total_bytes: s.total_bytes,
            user_bytes: s.user_bytes,
            log_bytes: s.log_bytes,
            compaction_bytes: s.compaction_bytes,
            physical_bytes: s.physical_bytes,
            write_calls: s.write_calls,
            barrier_syncs: s.barrier_syncs,
            full_syncs: s.full_syncs,
            compactions: s.compactions,
            reclaimed_bytes: s.reclaimed_bytes,
            recovered_truncated_bytes: s.recovered_truncated_bytes,
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fio_options_init(o: *mut fio_options) {
    if let Some(o) = o.as_mut() {
        *o = Options::default().into();
    }
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_open(
    dir: *const c_char,
    opt: *const fio_options,
    out: *mut *mut fio_store,
) -> c_int {
    if dir.is_null() || out.is_null() {
        return FIO_EINVAL;
    }
    *out = ptr::null_mut();
    guard(|| {
        let opt = match opt.as_ref() {
            Some(o) => Options::try_from(o)?,
            None => Options::default(),
        };
        let s = Store::open(path(dir).unwrap(), opt)?;
        *out = Box::into_raw(Box::new(s));
        Ok(())
    })
}

/// Flushes with close_durability and releases the directory lock.
#[no_mangle]
pub unsafe extern "C" fn fio_store_close(s: *mut fio_store) {
    if !s.is_null() {
        let s = Box::from_raw(s);
        let _ = catch_unwind(AssertUnwindSafe(move || drop(s)));
    }
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_put(
    s: *mut fio_store,
    key: *const c_void,
    klen: usize,
    val: *const c_void,
    vlen: usize,
    d: c_int,
) -> c_int {
    guard(|| {
        let s = s.as_ref().ok_or(Error::InvalidArgument)?;
        if key.is_null() {
            return Err(Error::InvalidArgument);
        }
        let v = bytes(val, vlen).ok_or(Error::InvalidArgument)?;
        s.put(bytes(key, klen).unwrap(), v, durability(d)?)
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_delete(
    s: *mut fio_store,
    key: *const c_void,
    klen: usize,
    d: c_int,
) -> c_int {
    guard(|| {
        let s = s.as_ref().ok_or(Error::InvalidArgument)?;
        if key.is_null() {
            return Err(Error::InvalidArgument);
        }
        s.delete(bytes(key, klen).unwrap(), durability(d)?)
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_write(
    s: *mut fio_store,
    b: *const fio_batch,
    d: c_int,
) -> c_int {
    guard(|| {
        let s = s.as_ref().ok_or(Error::InvalidArgument)?;
        let d = durability(d)?;
        match b.as_ref() {
            Some(b) => s.write(b, d),
            None => s.write(&Batch::new(), d),
        }
    })
}

/// `*val` is malloc'd; release with `fio_free()`.
#[no_mangle]
pub unsafe extern "C" fn fio_store_get(
    s: *mut fio_store,
    key: *const c_void,
    klen: usize,
    val: *mut *mut c_void,
    vlen: *mut usize,
) -> c_int {
    if s.is_null() || key.is_null() || klen == 0 || val.is_null() || vlen.is_null() {
        return FIO_EINVAL;
    }
    *val = ptr::null_mut();
    *vlen = 0;
    guard(|| {
        let v = (*s)
            .get(bytes(key, klen).unwrap())?
            .ok_or(Error::NotFound)?;
        let out = libc::malloc(v.len().max(1)).cast::<u8>();
        if out.is_null() {
            return Err(Error::NoMem);
        }
        ptr::copy_nonoverlapping(v.as_ptr(), out, v.len());
        *val = out.cast();
        *vlen = v.len();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_sync(s: *mut fio_store, d: c_int) -> c_int {
    guard(|| {
        s.as_ref()
            .ok_or(Error::InvalidArgument)?
            .sync(durability(d)?)
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_compact(s: *mut fio_store) -> c_int {
    guard(|| s.as_ref().ok_or(Error::InvalidArgument)?.compact())
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_stats(s: *mut fio_store, out: *mut fio_stats) -> c_int {
    guard(|| {
        let s = s.as_ref().ok_or(Error::InvalidArgument)?;
        let out = out.as_mut().ok_or(Error::InvalidArgument)?;
        *out = s.stats()?.into();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn fio_store_foreach_key(
    s: *mut fio_store,
    f: fio_key_fn,
    ctx: *mut c_void,
) -> c_int {
    guard(|| {
        let s = s.as_ref().ok_or(Error::InvalidArgument)?;
        let f = f.ok_or(Error::InvalidArgument)?;
        s.for_each_key(|k| f(k.as_ptr().cast(), k.len(), ctx) != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn c_layout() {
        assert_eq!(size_of::<fio_options>(), 40);
        assert_eq!(offset_of!(fio_options, write_buffer_size), 8);
        assert_eq!(offset_of!(fio_options, compaction_threshold), 16);
        assert_eq!(offset_of!(fio_options, auto_compact), 24);
        assert_eq!(offset_of!(fio_options, close_durability), 32);
        assert_eq!(size_of::<fio_stats>(), 14 * 8);
    }

    #[test]
    fn strerror() {
        let s = |c| unsafe { CStr::from_ptr(fio_strerror(c)) }.to_str().unwrap();
        assert_eq!(s(FIO_ELOCKED), "store is locked by another opener");
        assert_eq!(s(12345), "unknown error");
        assert!(!s(-libc::ENOENT).is_empty());
    }
}
