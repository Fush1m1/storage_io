//! Log-structured key/value store.
//!
//! On-disk layout: `<dir>/LOCK` and `<dir>/NNNNNNNNNN.seg` segment files.
//! A segment is a sequence of frames:
//!
//! ```text
//!   frame  := magic:u32 crc:u32 payload_len:u32 count:u32 payload
//!   crc    := crc32c(payload_len, count, payload)
//!   payload:= op*
//!   op     := type:u8 klen:u32 vlen:u32 key[klen] value[vlen]
//! ```
//!
//! All integers are little endian. A frame is the unit of atomicity: a write
//! batch becomes exactly one frame. Recovery replays segments in id order and
//! stops (truncating) at the first frame that is incomplete or fails its CRC.
//!
//! The in-memory index maps key -> (segment, value offset, value length).
//! Only the newest segment ("active") is appended to; older ones are sealed
//! and are reclaimed by compaction once enough of their records are dead.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::batch::{
    get_u32, validate_payload, Batch, FRAME_HDR, FRAME_MAGIC, MAX_KEY_SIZE, OP_HDR, OP_PUT,
};
use crate::crc32c::crc32c;
use crate::error::{Error, Result};
use crate::sys::{self, Durability};

const COMPACT_BATCH_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Roll to a new segment file after this many bytes (default 8 MiB).
    pub segment_size: u64,
    /// Coalescing buffer; flushed when full (default 64 KiB = 4 NAND pages).
    pub write_buffer_size: u32,
    /// Compact sealed segments whose garbage ratio >= this (default 0.5).
    pub compaction_threshold: f64,
    /// Run compaction automatically after a segment roll (default true).
    pub auto_compact: bool,
    /// F_PREALLOCATE new segments (default false; measure on your device).
    pub preallocate: bool,
    /// Sync level used when the store is closed (default Barrier).
    pub close_durability: Durability,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            segment_size: 8 << 20,
            write_buffer_size: 64 << 10,
            compaction_threshold: 0.5,
            auto_compact: true,
            preallocate: false,
            close_durability: Durability::Barrier,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// live keys
    pub keys: u64,
    /// segment files
    pub segments: u64,
    /// bytes of records that are still reachable
    pub live_bytes: u64,
    /// bytes in all segment files
    pub total_bytes: u64,
    /// key+value bytes submitted by the app
    pub user_bytes: u64,
    /// frame bytes appended for app writes
    pub log_bytes: u64,
    /// frame bytes appended by compaction
    pub compaction_bytes: u64,
    /// bytes passed to pwrite()
    pub physical_bytes: u64,
    /// pwrite() batches issued
    pub write_calls: u64,
    pub barrier_syncs: u64,
    pub full_syncs: u64,
    pub compactions: u64,
    /// segment bytes deleted by compaction
    pub reclaimed_bytes: u64,
    /// torn tail bytes dropped at open
    pub recovered_truncated_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    seg: u32,  // segment id holding the newest record for this key
    voff: u64, // value offset inside segment file
    vlen: u32,
    rec: u32,   // size of that record (OP_HDR + klen + vlen)
    tomb: bool, // newest record is a delete
}

struct Segment {
    id: u32,
    file: File,
    size: u64, // logical size incl. still-buffered bytes (active only)
    live: u64, // bytes of records referenced by the index
}

struct Inner {
    dir: PathBuf,
    _lock: File,
    opt: Options,

    index: HashMap<Box<[u8]>, Entry>,
    nkeys: u64,

    segs: Vec<Segment>, // sorted by id; last one is active

    wbuf: Vec<u8>, // coalescing buffer for the active segment
    flushed: u64,  // bytes of active segment already on disk

    st: Stats,
    err: Option<Error>, // sticky error: store is poisoned
    compacting: bool,
    compact_pending: bool,
    closed: bool,
}

/// Log-structured key/value store tuned for flash.
///
/// Thread-safe: reads run concurrently, writes are serialized.
pub struct Store {
    inner: RwLock<Inner>,
}

fn seg_pos(segs: &[Segment], id: u32) -> Option<usize> {
    segs.binary_search_by_key(&id, |g| g.id).ok()
}

fn seg_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id:010}.seg"))
}

fn parse_seg_name(name: &[u8]) -> Option<u32> {
    if name.len() != 14 || &name[10..] != b".seg" || !name[..10].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = name[..10]
        .iter()
        .fold(0u64, |v, &c| v * 10 + (c - b'0') as u64);
    if v == 0 || v > u32::MAX as u64 {
        return None;
    }
    Some(v as u32)
}

impl Inner {
    fn active(&self) -> &Segment {
        self.segs
            .last()
            .expect("store always has an active segment")
    }

    fn poison(&mut self, e: Error) -> Error {
        if self.err.is_none() {
            self.err = Some(e);
        }
        e
    }

    fn check_poison(&self) -> Result<()> {
        match self.err {
            Some(_) => Err(Error::Poisoned),
            None => Ok(()),
        }
    }

    // ------------------------------------------------------------------
    // index application
    // ------------------------------------------------------------------

    /// Apply already-validated ops of a frame at `frame_off` of the newest
    /// segment.
    fn apply_ops(&mut self, frame_off: u64, p: &[u8]) {
        let mut off = 0usize;
        while off < p.len() {
            let ty = p[off];
            let kl = get_u32(&p[off + 1..]) as usize;
            let vl = get_u32(&p[off + 5..]);
            let key = &p[off + OP_HDR..off + OP_HDR + kl];
            let rec = (OP_HDR + kl) as u32 + vl;
            let seg = self.active().id;

            let entry = self.index.get_mut(key);
            if let Some(e) = &entry {
                if let Some(i) = seg_pos(&self.segs, e.seg) {
                    self.segs[i].live -= e.rec as u64;
                }
            }
            if ty == OP_PUT {
                let new = Entry {
                    seg,
                    voff: frame_off + (FRAME_HDR + off + OP_HDR + kl) as u64,
                    vlen: vl,
                    rec,
                    tomb: false,
                };
                match entry {
                    Some(e) => {
                        if e.tomb {
                            self.nkeys += 1;
                        }
                        *e = new;
                    }
                    None => {
                        self.index.insert(key.into(), new);
                        self.nkeys += 1;
                    }
                }
            } else {
                match entry {
                    // nothing to shadow: pure garbage
                    None => {
                        off += rec as usize;
                        continue;
                    }
                    Some(e) => {
                        if !e.tomb {
                            self.nkeys -= 1;
                        }
                        *e = Entry {
                            seg,
                            voff: 0,
                            vlen: 0,
                            rec,
                            tomb: true,
                        };
                    }
                }
            }
            self.segs.last_mut().unwrap().live += rec as u64;
            off += rec as usize;
        }
    }

    // ------------------------------------------------------------------
    // write path
    // ------------------------------------------------------------------
    fn flush_buf(&mut self) -> Result<()> {
        if self.wbuf.is_empty() {
            return Ok(());
        }
        let fd = self.active().file.as_raw_fd();
        if let Err(e) = sys::pwrite_all(fd, &self.wbuf, self.flushed) {
            return Err(self.poison(e));
        }
        let n = self.wbuf.len() as u64;
        self.flushed += n;
        self.st.physical_bytes += n;
        self.st.write_calls += 1;
        self.wbuf.clear();
        Ok(())
    }

    fn do_sync(&mut self, fd: i32, d: Durability) -> Result<()> {
        if d == Durability::None {
            return Ok(());
        }
        if let Err(e) = sys::fsync(fd, d) {
            return Err(self.poison(e));
        }
        if d == Durability::Barrier {
            self.st.barrier_syncs += 1;
        } else {
            self.st.full_syncs += 1;
        }
        Ok(())
    }

    fn sync_locked(&mut self, d: Durability) -> Result<()> {
        self.flush_buf()?;
        let fd = self.active().file.as_raw_fd();
        self.do_sync(fd, d)
    }

    fn create_segment(&mut self, id: u32) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(seg_path(&self.dir, id))?;
        if self.opt.preallocate {
            let _ = sys::preallocate(file.as_raw_fd(), self.opt.segment_size);
        }
        self.segs.push(Segment {
            id,
            file,
            size: 0,
            live: 0,
        });
        self.flushed = 0;
        // make the new directory entry persistent (cheaply, ordered)
        sys::fsync_dir(&self.dir, Durability::Barrier)
    }

    fn roll(&mut self) -> Result<()> {
        // Seal the active segment. The barrier guarantees that a later FULL
        // sync on any newer segment also covers this one, and that compaction
        // output is ordered before the unlink of its victims.
        self.sync_locked(Durability::Barrier)?;
        let id = self.active().id + 1;
        if let Err(e) = self.create_segment(id) {
            return Err(self.poison(e));
        }
        if !self.compacting {
            self.compact_pending = true;
        }
        Ok(())
    }

    fn append_frame(&mut self, payload: &[u8], count: u32, from_compaction: bool) -> Result<()> {
        let flen = FRAME_HDR + payload.len();
        let a = self.active();
        if a.size > 0 && a.size + flen as u64 > self.opt.segment_size {
            self.roll()?;
        }
        self.wbuf.try_reserve(flen).map_err(|_| Error::NoMem)?;

        let start = self.wbuf.len();
        self.wbuf.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
        self.wbuf.extend_from_slice(&[0; 4]);
        self.wbuf
            .extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.wbuf.extend_from_slice(&count.to_le_bytes());
        self.wbuf.extend_from_slice(payload);
        let crc = crc32c(0, &self.wbuf[start + 8..]);
        self.wbuf[start + 4..start + 8].copy_from_slice(&crc.to_le_bytes());

        let a = self.segs.last_mut().unwrap();
        let frame_off = a.size;
        a.size += flen as u64;
        if from_compaction {
            self.st.compaction_bytes += flen as u64;
        } else {
            self.st.log_bytes += flen as u64;
        }
        self.apply_ops(frame_off, payload);

        if self.wbuf.len() >= self.opt.write_buffer_size as usize {
            return self.flush_buf();
        }
        Ok(())
    }

    fn write_batch_locked(&mut self, b: &Batch, d: Durability) -> Result<()> {
        self.check_poison()?;
        if !b.is_empty() {
            self.append_frame(&b.buf, b.count, false)?;
            self.st.user_bytes += b.user_bytes;
        }
        // None leaves the record in the coalescing buffer; it reaches the
        // file when the buffer fills, on sync() or on close.
        if d != Durability::None {
            self.sync_locked(d)?;
        }
        if self.opt.auto_compact && self.compact_pending {
            self.compact_locked()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // compaction
    // ------------------------------------------------------------------
    fn compact_one(&mut self, vid: u32, min_remaining: u32, b: &mut Batch) -> Result<()> {
        let Some(i) = seg_pos(&self.segs, vid) else {
            return Ok(());
        };
        if self.segs[i].live == 0 {
            return Ok(()); // nothing references it
        }
        let vsize = self.segs[i].size;

        // One large sequential read through an uncached fd, so cold data
        // does not evict the app's hot pages.
        let f = File::open(seg_path(&self.dir, vid))?;
        let _ = sys::set_nocache(f.as_raw_fd(), true);
        let mut mem = Vec::new();
        mem.try_reserve_exact(vsize as usize)
            .map_err(|_| Error::NoMem)?;
        mem.resize(vsize as usize, 0);
        sys::pread_all(f.as_raw_fd(), &mut mem, 0)?;
        drop(f);

        // Snapshot first: rewriting a record updates the index entry.
        let records: Vec<(Box<[u8]>, Entry)> = self
            .index
            .iter()
            .filter(|(_, e)| e.seg == vid)
            .map(|(k, e)| (k.clone(), *e))
            .collect();
        for (key, e) in records {
            if !e.tomb {
                let end = e.voff + e.vlen as u64;
                if end > vsize {
                    return Err(Error::Corrupt);
                }
                b.put(&key, &mem[e.voff as usize..end as usize])?;
            } else if min_remaining < vid {
                // an older segment may still hold a value: keep shadowing it
                b.delete(&key)?;
            } else {
                // nothing older survives: drop the tombstone
                self.index.remove(&key);
                continue;
            }
            if b.buf.len() >= COMPACT_BATCH_BYTES {
                self.append_frame(&b.buf, b.count, true)?;
                b.clear();
            }
        }
        if !b.is_empty() {
            self.append_frame(&b.buf, b.count, true)?;
            b.clear();
        }
        Ok(())
    }

    fn compact_locked(&mut self) -> Result<()> {
        if self.segs.len() < 2 {
            return Ok(());
        }
        self.compact_pending = false;

        let sealed = &self.segs[..self.segs.len() - 1];
        let mut min_remaining = self.active().id;
        let mut victims = Vec::new();
        for g in sealed {
            let garbage = if g.size > 0 {
                1.0 - g.live as f64 / g.size as f64
            } else {
                1.0
            };
            if garbage >= self.opt.compaction_threshold {
                victims.push(g.id);
            } else if g.id < min_remaining {
                min_remaining = g.id;
            }
        }
        if victims.is_empty() {
            return Ok(());
        }

        self.compacting = true;
        let mut b = Batch::new();
        let mut r = Ok(());
        for &vid in &victims {
            r = self.compact_one(vid, min_remaining, &mut b);
            if r.is_err() {
                break;
            }
        }
        // rewritten records must be persistent before the victims disappear
        if r.is_ok() {
            r = self.sync_locked(Durability::Barrier);
        }
        self.compacting = false;
        if let Err(e) = r {
            return Err(self.poison(e));
        }

        for vid in victims {
            // ascending id order
            let Some(i) = seg_pos(&self.segs, vid) else {
                continue;
            };
            let g = self.segs.remove(i);
            let size = g.size;
            drop(g.file);
            match fs::remove_file(seg_path(&self.dir, vid)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(self.poison(e.into())),
                _ => {}
            }
            // Order the unlinks: an older victim must never outlive a newer
            // one whose dropped tombstones were shadowing it.
            if let Err(e) = sys::fsync_dir(&self.dir, Durability::Barrier) {
                return Err(self.poison(e));
            }
            self.st.reclaimed_bytes += size;
        }
        self.st.compactions += 1;
        Ok(())
    }

    // ------------------------------------------------------------------
    // recovery
    // ------------------------------------------------------------------
    fn load_segment(&mut self, id: u32) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(seg_path(&self.dir, id))?;
        let size = file.metadata()?.len();
        let fd = file.as_raw_fd();
        self.segs.push(Segment {
            id,
            file,
            size: 0,
            live: 0,
        });

        let mut mem = Vec::new();
        mem.try_reserve_exact(size as usize)
            .map_err(|_| Error::NoMem)?;
        mem.resize(size as usize, 0);
        if size > 0 {
            let _ = sys::read_advise(fd, 0, size);
        }
        sys::pread_all(fd, &mut mem, 0)?;

        let mut off = 0usize;
        while mem.len() - off >= FRAME_HDR {
            let f = &mem[off..];
            if get_u32(f) != FRAME_MAGIC {
                break;
            }
            let plen = get_u32(&f[8..]) as usize;
            let count = get_u32(&f[12..]);
            if f.len() - FRAME_HDR < plen {
                break; // torn
            }
            if crc32c(0, &f[8..FRAME_HDR + plen]) != get_u32(&f[4..]) {
                break; // torn
            }
            let payload = &f[FRAME_HDR..FRAME_HDR + plen];
            if !validate_payload(payload, count) {
                break;
            }
            self.apply_ops(off as u64, payload);
            off += FRAME_HDR + plen;
        }
        let off = off as u64;
        let g = self.segs.last_mut().unwrap();
        if off < size {
            g.file.set_len(off)?;
            self.st.recovered_truncated_bytes += size - off;
        }
        g.size = off;
        Ok(())
    }
}

impl Store {
    /// Open (or create) the store in `dir`. Fails with `Error::Locked` if
    /// another opener holds the directory.
    pub fn open(dir: impl AsRef<Path>, opt: Options) -> Result<Store> {
        let dir = dir.as_ref();
        let mut opt = opt;
        opt.segment_size = opt.segment_size.max(64 << 10);
        opt.write_buffer_size = opt.write_buffer_size.max(4096);
        if opt.compaction_threshold.is_nan() || opt.compaction_threshold <= 0.0 {
            opt.compaction_threshold = 0.5;
        }
        opt.compaction_threshold = opt.compaction_threshold.min(1.0);

        match DirBuilder::new().mode(0o755).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(dir.join("LOCK"))?;
        // SAFETY: flock on a descriptor we own.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(match Error::last_os() {
                Error::Os(libc::EWOULDBLOCK) => Error::Locked,
                e => e,
            });
        }

        let mut ids = Vec::new();
        for de in fs::read_dir(dir)? {
            if let Some(id) = parse_seg_name(de?.file_name().as_bytes()) {
                ids.push(id);
            }
        }
        ids.sort_unstable();

        let mut s = Inner {
            dir: dir.to_path_buf(),
            _lock: lock,
            opt,
            index: HashMap::with_capacity(1024),
            nkeys: 0,
            segs: Vec::new(),
            wbuf: Vec::new(),
            flushed: 0,
            st: Stats::default(),
            err: None,
            compacting: false,
            compact_pending: false,
            closed: false,
        };
        for id in ids {
            s.load_segment(id)?;
        }
        if s.segs.is_empty() {
            s.create_segment(1)?;
        }
        s.flushed = s.active().size;
        Ok(Store {
            inner: RwLock::new(s),
        })
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, Inner>> {
        self.inner.read().map_err(|_| Error::Poisoned)
    }

    fn write_lock(&self) -> Result<RwLockWriteGuard<'_, Inner>> {
        self.inner.write().map_err(|_| Error::Poisoned)
    }

    pub fn put(&self, key: &[u8], value: &[u8], d: Durability) -> Result<()> {
        let mut b = Batch::new();
        b.put(key, value)?;
        self.write(&b, d)
    }

    pub fn delete(&self, key: &[u8], d: Durability) -> Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut s = self.write_lock()?;
        s.check_poison()?;
        match s.index.get(key) {
            // nothing to delete: write nothing (saves flash), still honour d
            None | Some(Entry { tomb: true, .. }) => {
                if d != Durability::None {
                    s.sync_locked(d)?;
                }
                Ok(())
            }
            Some(_) => {
                let mut b = Batch::new();
                b.delete(key)?;
                s.write_batch_locked(&b, d)
            }
        }
    }

    /// Apply `b` atomically.
    pub fn write(&self, b: &Batch, d: Durability) -> Result<()> {
        self.write_lock()?.write_batch_locked(b, d)
    }

    /// The value stored under `key`, or `None` if absent.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if key.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let s = self.read()?;
        s.check_poison()?;
        let e = match s.index.get(key) {
            None | Some(Entry { tomb: true, .. }) => return Ok(None),
            Some(e) => *e,
        };
        let Some(i) = seg_pos(&s.segs, e.seg) else {
            return Err(Error::Corrupt);
        };
        let mut out = Vec::new();
        out.try_reserve_exact(e.vlen as usize)
            .map_err(|_| Error::NoMem)?;
        if e.vlen == 0 {
            return Ok(Some(out));
        }
        if i == s.segs.len() - 1 && e.voff >= s.flushed {
            let start = (e.voff - s.flushed) as usize;
            out.extend_from_slice(&s.wbuf[start..start + e.vlen as usize]);
        } else {
            out.resize(e.vlen as usize, 0);
            sys::pread_all(s.segs[i].file.as_raw_fd(), &mut out, e.voff)?;
        }
        Ok(Some(out))
    }

    /// Flush the coalescing buffer and sync at level `d`.
    pub fn sync(&self, d: Durability) -> Result<()> {
        let mut s = self.write_lock()?;
        s.check_poison()?;
        s.sync_locked(d)
    }

    /// Rewrite live records out of mostly-dead segments and delete them.
    pub fn compact(&self) -> Result<()> {
        let mut s = self.write_lock()?;
        s.check_poison()?;
        s.compact_locked()
    }

    pub fn stats(&self) -> Result<Stats> {
        let s = self.read()?;
        let mut out = s.st;
        out.keys = s.nkeys;
        out.segments = s.segs.len() as u64;
        out.live_bytes = s.segs.iter().map(|g| g.live).sum();
        out.total_bytes = s.segs.iter().map(|g| g.size).sum();
        Ok(out)
    }

    /// Visit live keys (unordered) under the read lock. Return `true` from
    /// `f` to stop early. Do not call into the store from `f`.
    pub fn for_each_key(&self, mut f: impl FnMut(&[u8]) -> bool) -> Result<()> {
        let s = self.read()?;
        for (k, e) in &s.index {
            if !e.tomb && f(k) {
                break;
            }
        }
        Ok(())
    }

    /// All live keys (unordered).
    pub fn keys(&self) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        self.for_each_key(|k| {
            out.push(k.to_vec());
            false
        })?;
        Ok(out)
    }

    /// Flush with `close_durability` and release the directory lock.
    /// Dropping the store does the same but ignores errors.
    pub fn close(mut self) -> Result<()> {
        self.close_inner()
    }

    fn close_inner(&mut self) -> Result<()> {
        let s = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return Ok(());
        }
        s.closed = true;
        if s.err.is_some() {
            return Ok(());
        }
        let d = s.opt.close_durability;
        s.sync_locked(d)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names() {
        assert_eq!(parse_seg_name(b"0000000001.seg"), Some(1));
        assert_eq!(parse_seg_name(b"4294967295.seg"), Some(u32::MAX));
        assert_eq!(parse_seg_name(b"4294967296.seg"), None);
        assert_eq!(parse_seg_name(b"0000000000.seg"), None);
        assert_eq!(parse_seg_name(b"000000001a.seg"), None);
        assert_eq!(parse_seg_name(b"LOCK"), None);
        assert_eq!(
            seg_path(Path::new("/d"), 42),
            Path::new("/d/0000000042.seg")
        );
    }
}
