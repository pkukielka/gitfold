//! File content kept between the reads of one file. With no open handles
//! (FUSE_NO_OPEN_SUPPORT) reads arrive per inode, possibly in several chunks;
//! the kernel page cache does the real caching after that.
//!
//! - **One load per file:** concurrent first reads of a file wait for the one
//!   loading it (and share its error), rather than each decompressing it.
//! - **Files being read stay:** past `MAX_BYTES`, files no read touched for
//!   `GRACE` go, least recently read first, down to `MAX_BYTES / 2`. Files read
//!   since go only past `HARD_MAX_BYTES`, down to `MAX_BYTES`. So a file read
//!   in chunks isn't evicted between its chunks, which with two large files
//!   read at once would decompress each again for every chunk (files being
//!   read that add up to more than `HARD_MAX_BYTES`, three of 70 MB or one of
//!   200 MB say, still can be). The file just loaded doesn't count towards
//!   either limit, and files a reply is being sent from never go.
//! - **Kept in read order:** eviction takes files from the least recently read
//!   end and stops at the first still being read, so it costs what it frees
//!   (and the files held by replies it steps past), however many files a scan
//!   keeps.
//!
//! With no handles, nothing says a file is still being read but how recently
//! it was: whether reads covered it can't be told reliably (readahead's chunks
//! come out of order, a zip is read from its end, two inodes share a file's
//! entry).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fuser::Errno;
use parking_lot::Mutex;

/// Past it, files idle for `GRACE` are evicted.
const MAX_BYTES: usize = 64 << 20;
/// Past it, files read within `GRACE` are evicted too.
const HARD_MAX_BYTES: usize = 2 * MAX_BYTES;
/// How long after its last read a file counts as being read.
const GRACE: Duration = Duration::from_secs(2);

type Loaded = Result<Arc<Vec<u8>>, Errno>;

enum Slot {
    /// Being loaded; the readers that find it wait for the load. Left empty if
    /// the load panicked: the next reader loads it.
    Loading(Arc<OnceLock<Loaded>>),
    Ready(Entry),
}

struct Entry {
    data: Arc<Vec<u8>>,
    /// Its last read.
    at: Instant,
    /// Its key in `Blobs::by_read`.
    seq: u64,
}

#[derive(Default)]
struct Blobs {
    by_ino: HashMap<u64, Slot>,
    /// The `Ready` entries by last read, the least recent first.
    by_read: BTreeMap<u64, u64>,
    seq: u64,
    /// Bytes of the `Ready` entries.
    bytes: usize,
}

impl Blobs {
    /// A read of `ino` at `now` (taken under the lock, so read order and read
    /// times agree): its content, if it is cached.
    fn read(&mut self, ino: u64, now: Instant) -> Option<Arc<Vec<u8>>> {
        let Some(Slot::Ready(e)) = self.by_ino.get_mut(&ino) else {
            return None;
        };
        self.seq += 1;
        self.by_read.remove(&e.seq);
        self.by_read.insert(self.seq, ino);
        e.seq = self.seq;
        e.at = now;
        Some(e.data.clone())
    }

    fn insert(&mut self, ino: u64, data: Arc<Vec<u8>>, now: Instant) {
        self.seq += 1;
        self.by_read.insert(self.seq, ino);
        self.bytes += data.len();
        let entry = Entry {
            data,
            at: now,
            seq: self.seq,
        };
        self.by_ino.insert(ino, Slot::Ready(entry));
    }

    /// Evicts files idle for `GRACE` until `MAX_BYTES / 2` are left; past
    /// `HARD_MAX_BYTES`, files read since too, until `MAX_BYTES` are, least
    /// recently read first. `loaded`, just loaded, neither goes nor counts;
    /// files held by a reply being sent don't go. Returns them, to be freed
    /// after unlocking.
    fn evict(&mut self, now: Instant, loaded: u64) -> Vec<Arc<Vec<u8>>> {
        let exempt = match self.by_ino.get(&loaded) {
            Some(Slot::Ready(e)) => e.data.len(),
            _ => 0,
        };
        let hard = self.bytes > HARD_MAX_BYTES + exempt;
        let mut freed = Vec::new();
        let mut next = 0;
        while self.bytes > MAX_BYTES / 2 + exempt
            && let Some((&seq, &ino)) = self.by_read.range(next..).next()
        {
            next = seq + 1;
            let Some(Slot::Ready(e)) = self.by_ino.get(&ino) else {
                continue;
            };
            if ino == loaded || Arc::strong_count(&e.data) > 1 {
                continue;
            }
            let idle = now.saturating_duration_since(e.at) >= GRACE;
            // Those after it were read later: being read too.
            if !idle && !(hard && self.bytes > MAX_BYTES + exempt) {
                break;
            }
            self.by_read.remove(&seq);
            if let Some(Slot::Ready(e)) = self.by_ino.remove(&ino) {
                self.bytes -= e.data.len();
                freed.push(e.data);
            }
        }
        freed
    }

    /// Empties it but for loads still running; returns what it held, to be
    /// freed after unlocking.
    fn trim(&mut self) -> Vec<(u64, Slot)> {
        self.bytes = 0;
        self.by_read.clear();
        // That of a load that panicked goes too, unless waited on.
        let idle = |_: &u64, slot: &mut Slot| match slot {
            Slot::Ready(_) => true,
            Slot::Loading(once) => once.get().is_none() && Arc::strong_count(once) == 1,
        };
        self.by_ino.extract_if(idle).collect()
    }
}

pub struct ContentCache {
    blobs: Arc<Mutex<Blobs>>,
    /// Incremented by every read; lets the trimmer detect when reads have stopped.
    activity: Arc<AtomicU64>,
}

impl ContentCache {
    /// Also starts the idle trimmer: once reads go quiet, it drops the cache and
    /// returns freed heap to the OS. Without it, buffers from a burst of reads stay
    /// in malloc arenas: ~250 MB after one pass over chromium.
    pub fn new() -> Self {
        let cache = Self::untrimmed();
        // Weak, so the thread exits once the cache is dropped.
        let (blobs, activity) = (Arc::downgrade(&cache.blobs), cache.activity.clone());
        std::thread::spawn(move || {
            let (mut seen, mut trimmed) = (0, 0);
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(blobs) = blobs.upgrade() else { return };
                let now = activity.load(Ordering::Relaxed);
                if now == seen && now != trimmed {
                    // Freed after unlocking: reads don't wait on the frees.
                    // Loads still running keep their slots, for their waiters.
                    let old = blobs.lock().trim();
                    drop(old);
                    unsafe { libc::malloc_trim(0) };
                    trimmed = now;
                }
                seen = now;
            }
        });
        cache
    }

    /// Without the idle trimmer (tests, which it would empty).
    fn untrimmed() -> Self {
        ContentCache {
            blobs: Arc::default(),
            activity: Arc::default(),
        }
    }

    /// The content of `ino`, loaded by `load` unless cached.
    pub fn get_or_load(&self, ino: u64, load: impl FnOnce() -> Loaded) -> Loaded {
        self.activity.fetch_add(1, Ordering::Relaxed);
        let once = {
            let mut blobs = self.blobs.lock();
            if let Some(data) = blobs.read(ino, Instant::now()) {
                return Ok(data);
            }
            match blobs.by_ino.get(&ino) {
                Some(Slot::Loading(once)) => once.clone(),
                _ => {
                    let once = Arc::<OnceLock<Loaded>>::default();
                    blobs.by_ino.insert(ino, Slot::Loading(once.clone()));
                    once
                }
            }
        };
        // Loaded here, or by the read that found the slot first.
        let result = once.get_or_init(load).clone();
        self.settle(ino, &once, &result);
        result
    }

    /// After the load `once` of `ino`: its slot, if still `once`, to `Ready`
    /// (or gone, if the load failed), else read.
    fn settle(&self, ino: u64, once: &Arc<OnceLock<Loaded>>, result: &Loaded) {
        let mut freed = Vec::new();
        let mut blobs = self.blobs.lock();
        let now = Instant::now();
        let ours = matches!(blobs.by_ino.get(&ino), Some(Slot::Loading(o)) if Arc::ptr_eq(o, once));
        match result {
            Ok(data) if ours => {
                blobs.insert(ino, data.clone(), now);
                // It doesn't count (see `evict`).
                if blobs.bytes > MAX_BYTES + data.len() {
                    freed = blobs.evict(now, ino);
                }
            }
            Err(_) if ours => {
                blobs.by_ino.remove(&ino);
            }
            // Not if loaded again since (evicted meanwhile).
            Ok(data) => {
                if matches!(blobs.by_ino.get(&ino), Some(Slot::Ready(e)) if Arc::ptr_eq(&e.data, data))
                {
                    blobs.read(ino, now);
                }
            }
            Err(_) => {}
        }
        // Freed after unlocking.
        drop(blobs);
        drop(freed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    const MB: usize = 1 << 20;

    fn blob(len: usize) -> Loaded {
        Ok(Arc::new(vec![0; len]))
    }

    /// Reads `ino` (of `len` bytes), counting its loads; returns its content.
    fn read(cache: &ContentCache, ino: u64, len: usize, loads: &AtomicUsize) -> Arc<Vec<u8>> {
        let data = cache
            .get_or_load(ino, || {
                loads.fetch_add(1, Ordering::Relaxed);
                blob(len)
            })
            .unwrap();
        assert_eq!(data.len(), len);
        data
    }

    /// Makes `ino`'s last read `ago` ago (keeping its place in read order).
    fn backdate(cache: &ContentCache, ino: u64, ago: Duration) {
        if let Some(Slot::Ready(e)) = cache.blobs.lock().by_ino.get_mut(&ino) {
            e.at = Instant::now().checked_sub(ago).expect("a clock that old");
        }
    }

    fn cached(cache: &ContentCache) -> Vec<u64> {
        let blobs = cache.blobs.lock();
        let by_read: Vec<u64> = blobs.by_read.values().copied().collect();
        let mut by_ino: Vec<u64> = blobs.by_ino.keys().copied().collect();
        by_ino.sort_unstable();
        let mut sorted = by_read.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, by_ino, "by_read and by_ino disagree");
        by_read
    }

    #[test]
    fn two_large_files_read_at_once_load_once_each() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        // 40 chunks of each, in turn.
        for _ in 0..40 {
            read(&cache, 1, 40 * MB, &loads);
            read(&cache, 2, 40 * MB, &loads);
        }
        assert_eq!(loads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn idle_files_go_first() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        read(&cache, 2, 20 * MB, &loads);
        read(&cache, 3, 10 * MB, &loads);
        backdate(&cache, 2, 2 * GRACE);
        backdate(&cache, 3, GRACE);
        read(&cache, 1, 40 * MB, &loads);
        // 70 MB besides the 10 MB of 4, just loaded: 2 (read least recently)
        // goes, then 3, down to 32 MB plus those 10; 1 is being read.
        read(&cache, 4, 10 * MB, &loads);
        assert_eq!(cached(&cache), [1, 4]);
        assert_eq!(cache.blobs.lock().bytes, 50 * MB);
    }

    #[test]
    fn files_being_read_go_past_the_hard_limit() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        // Read in turn, the oldest first. Past 128 MB, plus the 30 MB of the
        // one just loaded, the oldest go, down to 64 MB plus those 30.
        for ino in 1..=6 {
            read(&cache, ino, 30 * MB, &loads);
        }
        assert_eq!(cached(&cache), [4, 5, 6]);
        assert_eq!(cache.blobs.lock().bytes, 90 * MB);
    }

    #[test]
    fn a_file_read_again_moves_to_the_back() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        for ino in 1..=3 {
            read(&cache, ino, 10, &loads);
        }
        read(&cache, 1, 10, &loads);
        assert_eq!(cached(&cache), [2, 3, 1]);
        assert_eq!(loads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn files_held_by_a_reply_stay() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        let _replying = read(&cache, 1, 40 * MB, &loads);
        read(&cache, 3, 30 * MB, &loads);
        backdate(&cache, 1, GRACE);
        backdate(&cache, 3, GRACE);
        // 70 MB besides 2, just loaded: both idle, but 1 is held, so only 3
        // goes.
        read(&cache, 2, 40 * MB, &loads);
        assert_eq!(cached(&cache), [1, 2]);
    }

    #[test]
    fn trimming_keeps_loads_running() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        read(&cache, 1, 10, &loads);
        let running = Arc::<OnceLock<Loaded>>::default();
        let mut blobs = cache.blobs.lock();
        blobs.by_ino.insert(2, Slot::Loading(running.clone()));
        assert_eq!(blobs.trim().len(), 1);
        assert_eq!(blobs.bytes, 0);
        assert!(blobs.by_read.is_empty());
        assert!(matches!(blobs.by_ino.get(&2), Some(Slot::Loading(_))));
    }

    #[test]
    fn concurrent_first_reads_load_once() {
        let cache = ContentCache::untrimmed();
        let loads = AtomicUsize::new(0);
        let start = Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    cache
                        .get_or_load(7, || {
                            loads.fetch_add(1, Ordering::Relaxed);
                            std::thread::sleep(Duration::from_millis(100));
                            blob(10)
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        assert_eq!(cached(&cache), [7]);
    }

    #[test]
    fn a_failed_load_fails_its_waiters_and_is_not_kept() {
        let cache = ContentCache::untrimmed();
        let start = Barrier::new(4);
        let loads = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    start.wait();
                    let result = cache.get_or_load(7, || {
                        loads.fetch_add(1, Ordering::Relaxed);
                        // Fails once every reader waits on it: the map's
                        // reference and the 4 readers'.
                        while !matches!(cache.blobs.lock().by_ino.get(&7),
                            Some(Slot::Loading(once)) if Arc::strong_count(once) == 5)
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(Errno::EIO)
                    });
                    assert_eq!(result.unwrap_err(), Errno::EIO);
                });
            }
        });
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        assert!(cache.blobs.lock().by_ino.is_empty());
        assert!(cache.get_or_load(7, || blob(3)).is_ok());
    }

    #[test]
    fn a_panicking_load_is_loaded_again() {
        let cache = ContentCache::untrimmed();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cache.get_or_load(7, || panic!("load"));
        }));
        assert!(caught.is_err());
        assert_eq!(cache.get_or_load(7, || blob(3)).unwrap().len(), 3);
    }
}
