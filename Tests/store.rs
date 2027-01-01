//! Unit + model-based tests (port of tests/c/test_flashio.c).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use flashio::{atomic_write_file, clone_file, crc32c, Batch, Durability, Error, Options, Store};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("flashio-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn get(s: &Store, k: &str) -> Option<Vec<u8>> {
    s.get(k.as_bytes()).unwrap()
}

#[test]
fn crc() {
    assert_eq!(crc32c(0, b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xE306_9283);
    assert_eq!(crc32c(0, b""), 0);
}

#[test]
fn basic() {
    let dir = TempDir::new("basic");
    let s = Store::open(&dir.0, Options::default()).unwrap();
    assert_eq!(get(&s, "a"), None);
    s.put(b"a", b"1", Durability::None).unwrap();
    s.put(b"b", b"2", Durability::None).unwrap();
    assert_eq!(get(&s, "a").unwrap(), b"1");
    s.put(b"a", b"one", Durability::Barrier).unwrap();
    assert_eq!(get(&s, "a").unwrap(), b"one");
    s.delete(b"b", Durability::None).unwrap();
    assert_eq!(get(&s, "b"), None);
    s.put(b"empty", b"", Durability::None).unwrap();
    assert_eq!(get(&s, "empty").unwrap(), b"");
    assert_eq!(
        s.put(b"", b"x", Durability::None),
        Err(Error::InvalidArgument)
    );

    assert_eq!(
        Store::open(&dir.0, Options::default()).err(),
        Some(Error::Locked)
    );
    assert_eq!(s.stats().unwrap().keys, 2);
    s.close().unwrap();

    let s = Store::open(&dir.0, Options::default()).unwrap();
    assert_eq!(get(&s, "a").unwrap(), b"one");
    assert_eq!(get(&s, "b"), None);
    assert_eq!(get(&s, "empty").unwrap(), b"");
    assert_eq!(s.stats().unwrap().keys, 2);
    let mut keys = s.keys().unwrap();
    keys.sort();
    assert_eq!(keys, vec![b"a".to_vec(), b"empty".to_vec()]);
}

#[test]
fn batch_atomic_and_torn_tail() {
    let dir = TempDir::new("torn");
    let s = Store::open(&dir.0, Options::default()).unwrap();
    s.put(b"keep", b"yes", Durability::Barrier).unwrap();
    let mut b = Batch::new();
    for i in 0..100 {
        b.put(format!("b{i}").as_bytes(), b"v").unwrap();
    }
    b.delete(b"keep").unwrap();
    s.write(&b, Durability::Barrier).unwrap();
    s.close().unwrap();

    // Simulate a torn write: chop 7 bytes off the end of the last frame.
    let seg = dir.0.join("0000000001.seg");
    let f = OpenOptions::new().write(true).open(&seg).unwrap();
    f.set_len(f.metadata().unwrap().len() - 7).unwrap();
    drop(f);

    let s = Store::open(&dir.0, Options::default()).unwrap();
    // the whole batch is gone (atomic), including its delete of "keep"
    assert_eq!(get(&s, "keep").unwrap(), b"yes");
    assert_eq!(get(&s, "b0"), None);
    assert_eq!(get(&s, "b99"), None);
    let st = s.stats().unwrap();
    assert!(st.recovered_truncated_bytes > 0);
    assert_eq!(st.keys, 1);
    // the store keeps working after the repair
    s.put(b"after", b"ok", Durability::None).unwrap();
    drop(s);
    let s = Store::open(&dir.0, Options::default()).unwrap();
    assert_eq!(get(&s, "after").unwrap(), b"ok");
    drop(s);

    // garbage appended after valid frames is also dropped
    let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
    f.write_all(b"FIO1garbagegarbagegarbage").unwrap();
    drop(f);
    let s = Store::open(&dir.0, Options::default()).unwrap();
    assert_eq!(get(&s, "after").unwrap(), b"ok");
}

#[test]
fn compaction_and_tombstones() {
    let dir = TempDir::new("compact");
    let o = Options {
        segment_size: 64 << 10,
        auto_compact: false,
        ..Options::default()
    };
    let s = Store::open(&dir.0, o).unwrap();

    let val = [b'x'; 1000];
    s.put(b"ghost", b"boo", Durability::None).unwrap();
    // fill several segments, overwriting the same small key space
    for _ in 0..10 {
        for i in 0..50 {
            s.put(format!("k{i}").as_bytes(), &val, Durability::None)
                .unwrap();
        }
    }
    s.delete(b"ghost", Durability::None).unwrap();
    for i in 0..60 {
        s.put(format!("k{}", i % 50).as_bytes(), &val, Durability::None)
            .unwrap();
    }
    let before = s.stats().unwrap();
    assert!(before.segments > 3);
    s.compact().unwrap();
    let after = s.stats().unwrap();
    assert_eq!(after.compactions, 1);
    assert!(after.total_bytes < before.total_bytes);
    assert_eq!(after.keys, 50);
    assert_eq!(get(&s, "ghost"), None);
    // compact again, then reopen: ghost must stay dead
    s.compact().unwrap();
    drop(s);
    let s = Store::open(&dir.0, o).unwrap();
    assert_eq!(get(&s, "ghost"), None);
    assert_eq!(get(&s, "k7").unwrap(), val);
    assert_eq!(s.stats().unwrap().keys, 50);
}

#[test]
fn atomic_file_and_clone() {
    let dir = TempDir::new("files");
    fs::create_dir(&dir.0).unwrap();
    let p = dir.0.join("state.json");
    let q = dir.0.join("copy.json");
    atomic_write_file(&p, br#"{"v":1}"#, Durability::Barrier).unwrap();
    atomic_write_file(&p, br#"{"v":22}"#, Durability::Full).unwrap();
    clone_file(&p, &q).unwrap();
    assert_eq!(fs::read(&q).unwrap(), br#"{"v":22}"#);
    // no temp files left behind
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
}

// ------------------------------------------------------------------
// Model-based randomized test
// ------------------------------------------------------------------
const NKEYS: usize = 300;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 as u32
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn verify_all(s: &Store, model: &[Option<Vec<u8>>]) {
    for (k, want) in model.iter().enumerate() {
        assert_eq!(
            &s.get(format!("key-{k}").as_bytes()).unwrap(),
            want,
            "key-{k}"
        );
    }
    let live = model.iter().filter(|m| m.is_some()).count() as u64;
    assert_eq!(s.stats().unwrap().keys, live);
}

#[test]
fn model() {
    let dir = TempDir::new("model");
    let o = Options {
        segment_size: 128 << 10,
        write_buffer_size: 16 << 10,
        compaction_threshold: 0.4,
        ..Options::default()
    };
    let mut s = Store::open(&dir.0, o).unwrap();
    let mut model: Vec<Option<Vec<u8>>> = vec![None; NKEYS];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    for _ in 0..20000 {
        let r = rng.next() % 1000;
        let k = rng.next() as usize % NKEYS;
        let key = format!("key-{k}");
        if r < 550 {
            let n = if rng.next() % 20 == 0 {
                rng.next() % 70000
            } else {
                rng.next() % 600
            } as usize;
            let v = rng.bytes(n);
            let d = if rng.next() % 3 == 0 {
                Durability::Barrier
            } else {
                Durability::None
            };
            s.put(key.as_bytes(), &v, d).unwrap();
            model[k] = Some(v);
        } else if r < 750 {
            s.delete(key.as_bytes(), Durability::None).unwrap();
            model[k] = None;
        } else if r < 850 {
            let mut b = Batch::new();
            for _ in 0..1 + rng.next() % 20 {
                let kk = rng.next() as usize % NKEYS;
                let kb = format!("key-{kk}");
                if rng.next() % 4 == 0 {
                    b.delete(kb.as_bytes()).unwrap();
                    model[kk] = None;
                } else {
                    let n = (rng.next() % 300) as usize;
                    let v = rng.bytes(n);
                    b.put(kb.as_bytes(), &v).unwrap();
                    model[kk] = Some(v);
                }
            }
            s.write(&b, Durability::None).unwrap();
        } else if r < 990 {
            assert_eq!(s.get(key.as_bytes()).unwrap(), model[k], "{key}");
        } else if r < 995 {
            s.compact().unwrap();
        } else {
            drop(s);
            s = Store::open(&dir.0, o).unwrap();
            verify_all(&s, &model);
        }
    }
    verify_all(&s, &model);
    s.compact().unwrap();
    drop(s);
    let s = Store::open(&dir.0, o).unwrap();
    verify_all(&s, &model);
}

#[test]
fn concurrency() {
    let dir = TempDir::new("conc");
    let o = Options {
        segment_size: 64 << 10,
        ..Options::default()
    };
    let s = Store::open(&dir.0, o).unwrap();
    std::thread::scope(|sc| {
        for id in 0..4 {
            let s = &s;
            sc.spawn(move || {
                for i in 0..3000 {
                    let k = format!("t{id}-{}", i % 50);
                    let v = format!("val-{id}-{i}");
                    s.put(k.as_bytes(), v.as_bytes(), Durability::None).unwrap();
                    assert_eq!(s.get(k.as_bytes()).unwrap().unwrap(), v.as_bytes());
                    if i % 500 == 0 && id == 0 {
                        s.compact().unwrap();
                    }
                }
            });
        }
    });
    assert_eq!(s.stats().unwrap().keys, 200);
}
