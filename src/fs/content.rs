//! File content kept between the reads of one file. With no open handles
//! (FUSE_NO_OPEN_SUPPORT) reads arrive per inode, possibly in several chunks;
//! the kernel page cache does the real caching after that.
//!
//! - **One load per file, waited for by replies, not threads:** concurrent
//!   first reads of a file wait for the one loading it (and share its error),
//!   rather than each decompressing it. Their replies wait with the load, not
//!   their threads, and run where it ends: on a pool, if the caller loads
//!   there. A read `here` (in a view) is the exception: it runs a load still
//!   queued itself, and waits on its thread for one running.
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
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fuser::Errno;
use log::error;
use parking_lot::Mutex;

/// Past it, files idle for `GRACE` are evicted.
const MAX_BYTES: usize = 64 << 20;
/// Past it, files read within `GRACE` are evicted too.
const HARD_MAX_BYTES: usize = 2 * MAX_BYTES;
/// How long after its last read a file counts as being read.
const GRACE: Duration = Duration::from_secs(2);

pub type Loaded = Result<Arc<Vec<u8>>, Errno>;

/// A reply waiting for a load.
type Waiter = Box<dyn FnOnce(&Loaded) + Send>;

/// A file being loaded: its result once loaded, and until then the replies
/// waiting for it.
#[derive(Default)]
struct Load {
    result: OnceLock<Loaded>,
    waiters: Mutex<Vec<Waiter>>,
}

impl Load {
    /// Runs `reply` with the result: once loaded, or now if it is.
    fn wait(&self, reply: Waiter) {
        let mut waiters = self.waiters.lock();
        match self.result.get() {
            Some(result) => {
                drop(waiters);
                reply(result);
            }
            None => waiters.push(reply),
        }
    }

    /// Loads `ino` with `load`, unless another `finish` did (or does: this
    /// waits for it), then runs the replies waiting. The one that loads
    /// updates the cache first.
    fn finish(&self, blobs: &Mutex<Blobs>, ino: u64, load: impl FnOnce() -> Loaded) {
        let mut loaded = false;
        let result = self.result.get_or_init(|| {
            loaded = true;
            guarded(load)
        });
        // A slot left `Loading` would hold its reads' replies for good.
        if loaded && catch_unwind(AssertUnwindSafe(|| settle(blobs, ino, result))).is_err() {
            error!("caching a loaded file panicked");
            let mut blobs = blobs.lock();
            if matches!(blobs.by_ino.get(&ino), Some(Slot::Loading(_))) {
                blobs.by_ino.remove(&ino);
            }
        }
        let waiters = std::mem::take(&mut *self.waiters.lock());
        // Reads besides the one that loaded it: read now, for eviction.
        if waiters.len() > 1
            && let Ok(data) = result
        {
            let mut blobs = blobs.lock();
            if matches!(blobs.by_ino.get(&ino), Some(Slot::Ready(e)) if Arc::ptr_eq(&e.data, data))
            {
                blobs.read(ino, Instant::now());
            }
        }
        // Each reply is a request's: one that panics leaves the rest.
        for reply in waiters {
            if catch_unwind(AssertUnwindSafe(|| reply(result))).is_err() {
                error!("replying to a read panicked");
            }
        }
    }
}

enum Slot {
    /// Being loaded; the reads that find it wait for the load.
    Loading(Arc<Load>),
    Ready(Entry),
}

/// What a read finds in the cache.
enum Found {
    Cached(Arc<Vec<u8>>),
    /// Loading by another read.
    Loading(Arc<Load>),
    /// Not cached: this read loads it.
    New(Arc<Load>),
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
        let ready = |_: &u64, slot: &mut Slot| matches!(slot, Slot::Ready(_));
        self.by_ino.extract_if(ready).collect()
    }

    /// A read of `ino`: what it finds (see `Found`).
    fn find(&mut self, ino: u64) -> Found {
        if let Some(data) = self.read(ino, Instant::now()) {
            return Found::Cached(data);
        }
        match self.by_ino.get(&ino) {
            Some(Slot::Loading(load)) => Found::Loading(load.clone()),
            _ => {
                let load = Arc::<Load>::default();
                self.by_ino.insert(ino, Slot::Loading(load.clone()));
                Found::New(load)
            }
        }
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
        crate::spawn::thread("trimmer", move || {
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
        })
        .expect("a thread for the cache trimmer");
        cache
    }

    /// Without the idle trimmer (tests, which it would empty).
    fn untrimmed() -> Self {
        ContentCache {
            blobs: Arc::default(),
            activity: Arc::default(),
        }
    }

    /// Replies with the content of `ino`. Unless cached, `plan` says how to
    /// load it: the load, and where, here or on a pool (`reply` then running
    /// there); its error fails the read. A read that finds it loading returns
    /// at once, its reply running where the load ends; unless `here`: then it
    /// runs the load here if it hasn't started (one queued on a pool finds it
    /// done), or waits for it here.
    pub fn read<'p, L: FnOnce() -> Loaded + Send + 'static>(
        &self,
        ino: u64,
        reply: impl FnOnce(&Loaded) + Send + 'static,
        plan: impl FnOnce() -> Result<(L, Option<&'p rayon::ThreadPool>), Errno>,
        here: bool,
    ) {
        self.activity.fetch_add(1, Ordering::Relaxed);
        let found = self.blobs.lock().find(ino);
        let (l, new) = match found {
            Found::Cached(data) => return reply(&Ok(data)),
            Found::Loading(l) if !here => return l.wait(Box::new(reply)),
            Found::Loading(l) => (l, false),
            Found::New(l) => (l, true),
        };
        let plan = planned(plan);
        // Its error is its own: the load it found isn't failed by it, nor
        // waited for (a read `here` doesn't wait for a pool).
        if let (false, Err(e)) = (new, &plan) {
            return reply(&Err(*e));
        }
        // Not pushed: a read `here` may have finished the load meanwhile.
        l.wait(Box::new(reply));
        match plan {
            Ok((load, Some(pool))) if new => {
                // Weak: a load done meanwhile (by a read `here`) needn't wait
                // for this job to free its data.
                let (blobs, l) = (self.blobs.clone(), Arc::downgrade(&l));
                pool.spawn(move || {
                    if let Some(l) = l.upgrade() {
                        l.finish(&blobs, ino, load);
                    }
                });
            }
            Ok((load, _)) => l.finish(&self.blobs, ino, load),
            Err(e) => l.finish(&self.blobs, ino, || Err(e)),
        }
    }
}

/// `plan()`; one that panics fails.
fn planned<T>(plan: impl FnOnce() -> Result<T, Errno>) -> Result<T, Errno> {
    catch_unwind(AssertUnwindSafe(plan)).unwrap_or_else(|_| {
        error!("planning a file's load panicked");
        Err(Errno::EIO)
    })
}

/// `load()`; one that panics fails.
fn guarded(load: impl FnOnce() -> Loaded) -> Loaded {
    catch_unwind(AssertUnwindSafe(load)).unwrap_or_else(|_| {
        error!("loading a file panicked");
        Err(Errno::EIO)
    })
}

/// After `ino` loaded: its slot to `Ready`, or gone if the load failed.
fn settle(blobs: &Mutex<Blobs>, ino: u64, result: &Loaded) {
    let mut freed = Vec::new();
    let mut blobs = blobs.lock();
    match result {
        Ok(data) => {
            let now = Instant::now();
            blobs.insert(ino, data.clone(), now);
            // It doesn't count (see `evict`).
            if blobs.bytes > MAX_BYTES + data.len() {
                freed = blobs.evict(now, ino);
            }
        }
        Err(_) => {
            blobs.by_ino.remove(&ino);
        }
    }
    // Freed after unlocking.
    drop(blobs);
    drop(freed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    const MB: usize = 1 << 20;

    fn blob(len: usize) -> Loaded {
        Ok(Arc::new(vec![0; len]))
    }

    fn pool() -> rayon::ThreadPool {
        crate::spawn::pool().num_threads(2).build().unwrap()
    }

    /// Reads `ino`, loaded by `load` (on `pool`, if any); returns its reply's
    /// channel.
    fn start(
        cache: &ContentCache,
        ino: u64,
        pool: Option<&rayon::ThreadPool>,
        load: impl FnOnce() -> Loaded + Send + 'static,
    ) -> mpsc::Receiver<Loaded> {
        let (tx, rx) = mpsc::channel();
        cache.read(
            ino,
            move |r| tx.send(r.clone()).unwrap(),
            || Ok((load, pool)),
            false,
        );
        rx
    }

    /// As `start`, here; waits for the reply.
    fn get(
        cache: &ContentCache,
        ino: u64,
        load: impl FnOnce() -> Loaded + Send + 'static,
    ) -> Loaded {
        start(cache, ino, None, load).recv().unwrap()
    }

    /// Reads `ino` (of `len` bytes), counting its loads; returns its content.
    fn read(cache: &ContentCache, ino: u64, len: usize, loads: &Arc<AtomicUsize>) -> Arc<Vec<u8>> {
        let loads = loads.clone();
        let load = move || {
            loads.fetch_add(1, Ordering::Relaxed);
            blob(len)
        };
        let data = get(cache, ino, load).unwrap();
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
        let loads = Arc::<AtomicUsize>::default();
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
        let loads = Arc::<AtomicUsize>::default();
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
        let loads = Arc::<AtomicUsize>::default();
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
        let loads = Arc::<AtomicUsize>::default();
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
        let loads = Arc::<AtomicUsize>::default();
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
        let loads = Arc::<AtomicUsize>::default();
        read(&cache, 1, 10, &loads);
        let running = Arc::<Load>::default();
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
        let loads = Arc::<AtomicUsize>::default();
        let start = Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                crate::spawn::scoped(s, "load", || {
                    start.wait();
                    let loads = loads.clone();
                    let load = move || {
                        loads.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(100));
                        blob(10)
                    };
                    get(&cache, 7, load).unwrap();
                })
                .unwrap();
            }
        });
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        assert_eq!(cached(&cache), [7]);
    }

    /// Starts a read of `ino` on `pool` that loads `result` once `go` gets
    /// a message.
    fn held(
        cache: &ContentCache,
        ino: u64,
        pool: &rayon::ThreadPool,
        result: Loaded,
    ) -> (mpsc::Sender<()>, mpsc::Receiver<Loaded>) {
        let (go, wait) = mpsc::channel::<()>();
        let load = move || {
            wait.recv().unwrap();
            result
        };
        (go, start(cache, ino, Some(pool), load))
    }

    #[test]
    fn reads_return_before_the_load_and_reply_when_it_ends() {
        let (cache, pool) = (ContentCache::untrimmed(), pool());
        let loads = Arc::<AtomicUsize>::default();
        let (go, first) = held(&cache, 7, &pool, blob(10));
        // Here, but loading already: they wait with it.
        let others: Vec<_> = (0..3)
            .map(|_| {
                let loads = loads.clone();
                start(&cache, 7, None, move || {
                    loads.fetch_add(1, Ordering::Relaxed);
                    blob(10)
                })
            })
            .collect();
        assert!(first.try_recv().is_err());
        assert!(others.iter().all(|r| r.try_recv().is_err()));
        go.send(()).unwrap();
        for reply in others.iter().chain([&first]) {
            assert_eq!(reply.recv().unwrap().unwrap().len(), 10);
        }
        assert_eq!(loads.load(Ordering::Relaxed), 0);
        assert_eq!(cached(&cache), [7]);
    }

    #[test]
    fn a_failed_load_fails_its_waiters_and_is_not_kept() {
        let (cache, pool) = (ContentCache::untrimmed(), pool());
        let (go, first) = held(&cache, 7, &pool, Err(Errno::EIO));
        let second = start(&cache, 7, None, || blob(3));
        go.send(()).unwrap();
        assert_eq!(first.recv().unwrap().unwrap_err(), Errno::EIO);
        assert_eq!(second.recv().unwrap().unwrap_err(), Errno::EIO);
        assert!(cache.blobs.lock().by_ino.is_empty());
        assert_eq!(get(&cache, 7, || blob(3)).unwrap().len(), 3);
    }

    #[test]
    fn a_panicking_load_fails_its_waiters_and_is_loaded_again() {
        let (cache, pool) = (ContentCache::untrimmed(), pool());
        let (go, wait) = mpsc::channel::<()>();
        let first = start(&cache, 7, Some(&pool), move || {
            wait.recv().unwrap();
            panic!("load")
        });
        let second = start(&cache, 7, None, || blob(3));
        go.send(()).unwrap();
        assert_eq!(first.recv().unwrap().unwrap_err(), Errno::EIO);
        assert_eq!(second.recv().unwrap().unwrap_err(), Errno::EIO);
        assert_eq!(get(&cache, 7, || panic!("load")).unwrap_err(), Errno::EIO);
        assert_eq!(get(&cache, 7, || blob(3)).unwrap().len(), 3);
    }

    #[test]
    fn plans_only_what_is_not_cached_and_its_error_fails_the_read() {
        let cache = ContentCache::untrimmed();
        let failed = |cache: &ContentCache| {
            let (tx, rx) = mpsc::channel();
            let plan = || Err::<(fn() -> Loaded, _), _>(Errno::ENOENT);
            cache.read(7, move |r| tx.send(r.clone()).unwrap(), plan, false);
            rx.recv().unwrap()
        };
        assert_eq!(failed(&cache).unwrap_err(), Errno::ENOENT);
        assert!(cache.blobs.lock().by_ino.is_empty());
        get(&cache, 7, || blob(3)).unwrap();
        // Cached: not planned, so not failed.
        assert_eq!(failed(&cache).unwrap().len(), 3);
    }

    #[test]
    fn a_read_here_runs_a_queued_load_itself() {
        let cache = ContentCache::untrimmed();
        let pool = crate::spawn::pool().num_threads(1).build().unwrap();
        // The pool's one thread busy: the load below stays queued.
        let (unblock, blocked) = mpsc::channel::<()>();
        pool.spawn(move || blocked.recv().unwrap());
        let queued = Arc::<AtomicUsize>::default();
        let counted = queued.clone();
        let first = start(&cache, 7, Some(&pool), move || {
            counted.fetch_add(1, Ordering::Relaxed);
            blob(10)
        });
        let (tx, rx) = mpsc::channel();
        let plan = || Ok((|| blob(5), None));
        cache.read(7, move |r| tx.send(r.clone()).unwrap(), plan, true);
        // Loaded here, for both reads, and cached.
        assert_eq!(rx.try_recv().unwrap().unwrap().len(), 5);
        assert_eq!(first.try_recv().unwrap().unwrap().len(), 5);
        assert_eq!(cached(&cache), [7]);
        // The queued load then finds it done.
        unblock.send(()).unwrap();
        pool.install(|| ()); // after the jobs before it: one thread, in order
        assert_eq!(queued.load(Ordering::Relaxed), 0);
        assert_eq!(cached(&cache), [7]);
        assert_eq!(cache.blobs.lock().bytes, 5);
    }

    #[test]
    fn a_panicking_plan_fails_the_read_and_is_planned_again() {
        let cache = ContentCache::untrimmed();
        let (tx, rx) = mpsc::channel();
        let plan = || -> Result<(fn() -> Loaded, _), _> { panic!("plan") };
        cache.read(7, move |r| tx.send(r.clone()).unwrap(), plan, false);
        assert_eq!(rx.recv().unwrap().unwrap_err(), Errno::EIO);
        assert_eq!(get(&cache, 7, || blob(3)).unwrap().len(), 3);
    }

    #[test]
    fn a_read_here_that_fails_to_plan_fails_alone_at_once() {
        let (cache, pool) = (ContentCache::untrimmed(), pool());
        let (go, first) = held(&cache, 7, &pool, blob(10));
        let (tx, rx) = mpsc::channel();
        let plan = || Err::<(fn() -> Loaded, _), _>(Errno::ENOENT);
        cache.read(7, move |r| tx.send(r.clone()).unwrap(), plan, true);
        assert_eq!(rx.try_recv().unwrap().unwrap_err(), Errno::ENOENT);
        go.send(()).unwrap();
        assert_eq!(first.recv().unwrap().unwrap().len(), 10);
    }

    #[test]
    fn a_load_finished_while_its_reader_plans_still_replies_to_it() {
        let (cache, pool) = (Arc::new(ContentCache::untrimmed()), pool());
        let pool = &pool;
        let (tx, rx) = mpsc::channel();
        let (here_tx, here_rx) = mpsc::channel();
        let inner = cache.clone();
        // While it plans, a read `here` finds the load and runs it.
        let plan = move || {
            let here = move |r: &Loaded| here_tx.send(r.clone()).unwrap();
            inner.read(7, here, || Ok((|| blob(5), None)), true);
            Ok((|| blob(10), Some(pool)))
        };
        cache.read(7, move |r| tx.send(r.clone()).unwrap(), plan, false);
        assert_eq!(here_rx.recv().unwrap().unwrap().len(), 5);
        assert_eq!(rx.recv().unwrap().unwrap().len(), 5);
    }
}
