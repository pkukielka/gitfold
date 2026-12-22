//! The sizes of objects, kept on disk (`.git/gitfold/.sizes`): a tree load
//! needs the size of every file, and asking the object database costs one
//! read somewhere in a pack per file. With the page cache cold (after a
//! reboot) those reads are most of what a workspace's open reads from the
//! packs: on Chromium (476k files) 1.3 GiB of the 2.2 GiB a cold open read,
//! scattered over a 63 GiB pack (issue #122, `bench/cold-open.sh`).
//!
//! - **Never stale:** an object's size follows from its id. Not used where
//!   that doesn't hold or can't be told: with replace refs, and for ids that
//!   aren't SHA-1.
//! - **A size, not the object:** one whose size is kept may be gone, and a
//!   load must notice (to fetch it, in a partial clone): `git::object_size`
//!   still asks whether it is there.
//! - **Read by every process** that asks for sizes (the mount, and the
//!   commands loading trees without one); written only by the mounted
//!   gitfold (`collect`, `save`; when: `daemon::sizes`), one per repository.
//! - **A damaged file is ignored** (its checksum, its order), and written
//!   anew: a wrong size would show a file cut short or padded.
//! - **Mapped, not held in memory**, and searched in place: a table of
//!   where each two-byte prefix starts, then a binary search in the few
//!   records sharing it. Read through once by each process that uses it, to
//!   check it.
//! - **Capped:** it holds every object ever asked about, up to `CAP`; a
//!   write that would pass it drops what this process didn't ask about, as
//!   many as it takes.
//!
//! The file: `MAGIC`, the number of records (u64, little endian), the
//! records (id, size as u64 little endian) sorted by id, the SHA-1 of all
//! that.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use gix::ObjectId;
use log::{debug, info, warn};
use memmap2::Mmap;
use parking_lot::{Mutex, RwLock};
use sha1::{Digest, Sha1};

use crate::fsutil;

const MAGIC: &[u8; 8] = b"gfsizes1";
const HEADER: usize = MAGIC.len() + 8;
const ID: usize = 20;
const RECORD: usize = ID + 8;
const SUM: usize = 20;

/// Records the file holds at most, unless one process asked about more
/// (280 MB).
const CAP: usize = 10_000_000;

/// Sizes learned but not written: how many are worth a write, which
/// rewrites the whole file (see `worth_writing`).
const WORTH_WRITING: usize = 1024;

type Id = [u8; ID];

/// The file, mapped and checked.
struct Table {
    map: Mmap,
    count: usize,
    /// Where the records whose id starts with each two bytes start; one more
    /// at the end.
    starts: Vec<u32>,
    /// A bit per record: asked about by this process.
    used: Vec<AtomicU64>,
}

impl Table {
    /// The table in `path`; `None` if there is none, or it is damaged
    /// (logged).
    fn open(path: &Path) -> Option<Table> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if fsutil::not_found(&e) => return None,
            Err(e) => {
                warn!("sizes kept in {}: {e}", path.display());
                return None;
            }
        };
        // Safety: only replaced by a rename (`write`), never changed in place.
        let map = match unsafe { Mmap::map(&file) } {
            Ok(map) => map,
            Err(e) => {
                warn!("sizes kept in {}: {e}", path.display());
                return None;
            }
        };
        let table = Table::check(map);
        if table.is_none() {
            warn!(
                "sizes kept in {} are damaged: not used (the mounted gitfold writes them anew)",
                path.display()
            );
        }
        table
    }

    fn check(map: Mmap) -> Option<Table> {
        let body = map.len().checked_sub(SUM)?;
        if body < HEADER || &map[..MAGIC.len()] != MAGIC {
            return None;
        }
        let count = u64::from_le_bytes(map[MAGIC.len()..HEADER].try_into().ok()?);
        let count = usize::try_from(count).ok()?;
        if count > u32::MAX as usize || count.checked_mul(RECORD)? != body - HEADER {
            return None;
        }
        if Sha1::digest(&map[..body])[..] != map[body..] {
            return None;
        }
        let mut table = Table {
            map,
            count,
            starts: Vec::with_capacity((1 << 16) + 1),
            used: (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
        };
        // The search counts on the order.
        for i in 0..count {
            if i > 0 && table.id(i - 1) >= table.id(i) {
                return None;
            }
            let prefix = prefix(table.id(i));
            while table.starts.len() <= prefix {
                table.starts.push(i as u32);
            }
        }
        table.starts.resize((1 << 16) + 1, count as u32);
        Some(table)
    }

    fn record(&self, i: usize) -> &[u8] {
        &self.map[HEADER + i * RECORD..][..RECORD]
    }

    fn id(&self, i: usize) -> &Id {
        self.record(i)[..ID].try_into().expect("an id")
    }

    fn size(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.record(i)[ID..].try_into().expect("a size"))
    }

    /// The size kept for `id`, marked as asked about.
    fn get(&self, id: &Id) -> Option<u64> {
        let (mut low, mut high) = (
            self.starts[prefix(id)] as usize,
            self.starts[prefix(id) + 1] as usize,
        );
        while low < high {
            let mid = low + (high - low) / 2;
            match self.id(mid).cmp(id) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    let (word, bit) = (&self.used[mid / 64], 1 << (mid % 64));
                    // Mostly set already: no write to a line the others read.
                    if word.load(Ordering::Relaxed) & bit == 0 {
                        word.fetch_or(bit, Ordering::Relaxed);
                    }
                    return Some(self.size(mid));
                }
            }
        }
        None
    }

    /// The marks as they are now, a bit per record.
    fn marks(&self) -> Vec<u64> {
        let marks = self.used.iter();
        marks.map(|word| word.load(Ordering::Relaxed)).collect()
    }

    #[cfg(test)]
    fn used(&self, i: usize) -> bool {
        self.used[i / 64].load(Ordering::Relaxed) & (1 << (i % 64)) != 0
    }
}

fn prefix(id: &Id) -> usize {
    usize::from(id[0]) << 8 | usize::from(id[1])
}

/// Each record of `old` and of `new` (sorted, each id once), in order,
/// `new`'s for an id in both; with its place in `old`, if it is from there.
fn merged<'a>(
    old: Option<&'a Table>,
    new: &'a [(Id, u64)],
) -> impl Iterator<Item = (&'a Id, u64, Option<usize>)> {
    let old_count = old.map_or(0, |t| t.count);
    let (mut i, mut j) = (0, 0);
    std::iter::from_fn(move || {
        let from_old = old.filter(|_| i < old_count).map(|t| (t.id(i), t.size(i)));
        let from_new = new.get(j);
        if let Some((id, size)) = from_old
            && from_new.is_none_or(|(new_id, _)| id < new_id)
        {
            i += 1;
            return Some((id, size, Some(i - 1)));
        }
        let (new_id, size) = from_new?;
        i += usize::from(from_old.is_some_and(|(id, _)| id == new_id));
        j += 1;
        Some((new_id, *size, None))
    })
}

/// Writes `path` anew: what `old` holds and `new` (sorted, each id once).
/// If that is more than `cap` records, what was asked about is kept (all of
/// `new`, and the records of `old` marked so), and of the rest only as many
/// as there is room for. Returns the table written, with those marks.
///
/// `marked`: `old`'s marks (`Table::marks`), read once by the caller.
/// Lookups go on marking `old` meanwhile, and the two passes here must
/// agree on what is kept.
fn write(
    path: &Path,
    old: Option<&Table>,
    marked: &[u64],
    new: &[(Id, u64)],
    cap: usize,
) -> io::Result<Table> {
    let asked = |place: Option<usize>| place.is_none_or(|i| marked[i / 64] & (1 << (i % 64)) != 0);
    let (all, all_asked) = merged(old, new).fold((0, 0), |(all, all_asked), (_, _, place)| {
        (all + 1, all_asked + usize::from(asked(place)))
    });
    let room = cap.saturating_sub(all_asked).min(all - all_asked);
    let count = all_asked + room;
    let mut marks = vec![0u64; count.div_ceil(64)];

    let tmp = tmp_of(path);
    let written = (|| -> io::Result<()> {
        let mut file = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        let mut sum = Sha1::new();
        let mut put = |bytes: &[u8]| {
            sum.update(bytes);
            file.write_all(bytes)
        };
        put(MAGIC)?;
        put(&(count as u64).to_le_bytes())?;
        let (mut at, mut room) = (0, room);
        for (id, size, place) in merged(old, new) {
            let asked = asked(place);
            if !asked {
                if room == 0 {
                    continue;
                }
                room -= 1;
            }
            put(id)?;
            put(&size.to_le_bytes())?;
            if asked {
                marks[at / 64] |= 1 << (at % 64);
            }
            at += 1;
        }
        file.write_all(&sum.finalize())?;
        file.flush()?;
        drop(file);
        // Synced before the rename: a power loss leaves the old file or
        // the new one.
        fsutil::rename_synced(&tmp, path)
    })();
    written.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    let mut table =
        Table::open(path).ok_or_else(|| io::Error::other("not readable once written"))?;
    table.used = marks.into_iter().map(AtomicU64::new).collect();
    Ok(table)
}

/// The sizes of one repository, for this process.
struct Sizes {
    path: PathBuf,
    table: RwLock<Option<Arc<Table>>>,
    /// Learned from the object database, not written yet.
    learned: Mutex<Vec<(Id, u64)>>,
    /// One write at a time.
    writing: Mutex<()>,
}

/// `None`: not used in this repository (see the module).
static SIZES: OnceLock<Option<Sizes>> = OnceLock::new();

fn sizes() -> Option<&'static Sizes> {
    SIZES
        .get_or_init(|| {
            // The replacements the handles apply to every lookup (read when
            // the repository was opened, from where git is told to).
            let (replaced, common) = super::with_repo(|repo| {
                let replaced = repo.objects.store_ref().replacements().next().is_some();
                (replaced, repo.common_dir().to_path_buf())
            });
            if replaced {
                debug!("sizes not kept on disk: the repository has replace refs");
                return None;
            }
            // As `git::init` gives it: not through a linked worktree's
            // directory, which may go.
            let common = common.canonicalize().ok()?;
            Some(Sizes::at(path_in(&common)))
        })
        .as_ref()
}

impl Sizes {
    fn at(path: PathBuf) -> Sizes {
        let table = Table::open(&path).map(Arc::new);
        Sizes {
            path,
            table: RwLock::new(table),
            learned: Mutex::default(),
            writing: Mutex::default(),
        }
    }

    fn get(&self, id: &Id) -> Option<u64> {
        self.table.read().as_ref()?.get(id)
    }

    /// Writes what was learned, if it is worth it (`worth_writing`). Returns
    /// how many sizes it wrote.
    fn save(&self, unmounting: bool) -> io::Result<usize> {
        let _writing = self.writing.lock();
        let old = self.table.read().clone();
        let mut new = {
            let mut learned = self.learned.lock();
            let kept = old.as_ref().map_or(0, |t| t.count);
            if !worth_writing(learned.len(), kept, unmounting) {
                return Ok(0);
            }
            std::mem::take(&mut *learned)
        };
        // Asked twice, a file of two modes, or kept already by an earlier
        // write racing the lookup.
        new.sort_unstable();
        new.dedup_by_key(|(id, _)| *id);
        let marked = old.as_ref().map_or(Vec::new(), |t| t.marks());
        if unmounting {
            info!("sizes: keeping {} more before leaving", new.len());
        }
        // Its directory is the mount's (the control socket's): not made
        // again if it went, with the repository.
        match write(&self.path, old.as_deref(), &marked, &new, CAP) {
            Ok(table) => {
                let table = Arc::new(table);
                // Lookups wait here, then mark the new one.
                *self.table.write() = Some(table.clone());
                // What they marked in the old one while this wrote: asked
                // about still.
                if let Some(old) = &old {
                    for (at, word) in old.marks().into_iter().enumerate() {
                        let mut since = word & !marked[at];
                        while since != 0 {
                            table.get(old.id(at * 64 + since.trailing_zeros() as usize));
                            since &= since - 1;
                        }
                    }
                }
                Ok(new.len())
            }
            Err(e) => {
                // Tried again with the next ones.
                self.learned.lock().append(&mut new);
                Err(e)
            }
        }
    }
}

fn id_of(oid: &ObjectId) -> Option<&Id> {
    oid.as_bytes().try_into().ok()
}

/// Whether this process writes the sizes it learns (`collect`).
static COLLECTING: AtomicBool = AtomicBool::new(false);

/// The size kept for object `oid`, if any.
pub fn get(oid: &ObjectId) -> Option<u64> {
    sizes()?.get(id_of(oid)?)
}

/// The object database says `oid` has `size`: kept, once written (`save`),
/// in a process that writes them.
pub fn learned(oid: &ObjectId, size: u64) {
    if COLLECTING.load(Ordering::Relaxed)
        && let (Some(sizes), Some(id)) = (sizes(), id_of(oid))
    {
        sizes.learned.lock().push((*id, size));
    }
}

/// About how many files a full tree load meets, to make room for them at
/// once: the sizes kept, in the mounted gitfold (other processes load little,
/// and the store grows as needed), if it read them already; capped, as the
/// file holds sizes of every revision asked about.
pub fn expected_files() -> usize {
    if !COLLECTING.load(Ordering::Relaxed) {
        return 0;
    }
    let kept = asked().and_then(|s| s.table.read().as_ref().map(|t| t.count));
    kept.unwrap_or(0).min(EXPECTED_MAX)
}

/// The most files `expected_files` makes room for at once.
const EXPECTED_MAX: usize = 4_000_000;

/// From now on this process collects the sizes it learns, to `save` them:
/// the mounted gitfold of the repository with common directory
/// `common_dir`, holding its mount lock. The others only read the file
/// (theirs would be held until they exit, for nothing). What a write cut
/// short left (a kill) goes: no later write may be worth it for long.
pub fn collect(common_dir: &Path) {
    let _ = fs::remove_file(tmp_of(&path_in(common_dir)));
    COLLECTING.store(true, Ordering::Relaxed);
}

/// Where the sizes of the repository with common directory `common_dir`
/// are kept.
fn path_in(common_dir: &Path) -> PathBuf {
    crate::state::state_root(common_dir).join(".sizes")
}

/// Where `path` is written before it is renamed there. One name: the
/// mounted gitfold alone writes.
fn tmp_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// How many sizes were learned and not written yet.
pub fn pending() -> usize {
    asked().map_or(0, |sizes| sizes.learned.lock().len())
}

/// The sizes, if any was asked for: the file isn't read to find there is
/// nothing to write.
fn asked() -> Option<&'static Sizes> {
    SIZES.get()?.as_ref()
}

/// Whether `learned` sizes are worth rewriting a file of `kept` for: a
/// 64th of the file's at least (the ones left unwritten cost the next cold
/// open that share of its reads, at most), and while mounted, when a load
/// may go on, `WORTH_WRITING` of them. The unmount waits for the write, so
/// it writes no sooner for a large file.
fn worth_writing(learned: usize, kept: usize, unmounting: bool) -> bool {
    learned * 64 >= kept && learned >= if unmounting { 1 } else { WORTH_WRITING }
}

/// Writes the sizes learned, if they are worth it (`worth_writing`); logged
/// if it did, or failed. Whether it didn't fail.
pub fn save(unmounting: bool) -> bool {
    let Some(sizes) = asked() else { return true };
    match sizes.save(unmounting) {
        Ok(0) => {}
        Ok(n) => {
            let kept = sizes.table.read().as_ref().map_or(0, |t| t.count);
            info!(
                "sizes: {n} more kept in {} ({kept} in all)",
                sizes.path.display()
            );
        }
        Err(e) => {
            warn!("sizes: keeping them in {}: {e}", sizes.path.display());
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `write`, with `old`'s marks as they are.
    fn rewrite(
        path: &Path,
        old: Option<&Table>,
        new: &[(Id, u64)],
        cap: usize,
    ) -> io::Result<Table> {
        write(path, old, &old.map_or(Vec::new(), Table::marks), new, cap)
    }

    fn id(n: u32) -> Id {
        // Spread over the prefixes, as real ids are.
        let mut id = [0; ID];
        id[..4].copy_from_slice(&n.wrapping_mul(2654435761).to_be_bytes());
        id[4..8].copy_from_slice(&n.to_be_bytes());
        id
    }

    fn sorted(ids: impl IntoIterator<Item = u32>) -> Vec<(Id, u64)> {
        let mut new: Vec<_> = ids.into_iter().map(|n| (id(n), u64::from(n) + 7)).collect();
        new.sort_unstable();
        new
    }

    /// A directory of a test's own, removed with it.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("gitfold-sizes-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn written_sizes_are_found_again() {
        let scratch = dir("found");
        let path = scratch.0.join(".sizes");
        assert!(Table::open(&path).is_none());
        rewrite(&path, None, &sorted(0..5000), CAP).unwrap();
        let table = Table::open(&path).unwrap();
        assert_eq!(table.count, 5000);
        for n in 0..5000 {
            assert_eq!(table.get(&id(n)), Some(u64::from(n) + 7));
        }
        assert_eq!(table.get(&id(5000)), None);
        // The first prefix and the last, of ids not kept.
        assert_eq!(
            table.get(&[0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        assert_eq!(table.get(&[255; ID]), None);
    }

    #[test]
    fn a_write_adds_to_what_was_kept() {
        let scratch = dir("adds");
        let path = scratch.0.join(".sizes");
        let old = rewrite(&path, None, &sorted(0..100), CAP).unwrap();
        // One kept already comes again, with the new ones.
        let table = rewrite(&path, Some(&old), &sorted(50..300), CAP).unwrap();
        assert_eq!(table.count, 300);
        let table = Table::open(&path).unwrap();
        assert!((0..300).all(|n| table.get(&id(n)) == Some(u64::from(n) + 7)));
    }

    #[test]
    fn an_empty_file_is_a_table() {
        let scratch = dir("empty");
        let path = scratch.0.join(".sizes");
        let table = rewrite(&path, None, &[], CAP).unwrap();
        assert_eq!(table.count, 0);
        assert_eq!(table.get(&id(1)), None);
    }

    #[test]
    fn a_damaged_file_is_not_used() {
        let scratch = dir("damaged");
        let path = scratch.0.join(".sizes");
        rewrite(&path, None, &sorted(0..100), CAP).unwrap();
        let good = fs::read(&path).unwrap();
        let damaged = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut data = good.clone();
            change(&mut data);
            fs::write(&path, data).unwrap();
            Table::open(&path).is_none()
        };
        assert!(damaged(&|d| d[HEADER + 3 * RECORD + ID] ^= 1)); // a size
        assert!(damaged(&|d| d.truncate(d.len() - RECORD))); // cut short
        assert!(damaged(&|d| d.truncate(10)));
        assert!(damaged(&|d| d.clear()));
        assert!(damaged(&|d| d[0] = b'x'));
        // Out of order, its checksum right.
        assert!(damaged(&|d| {
            let (a, b) = (HEADER, HEADER + RECORD);
            let first: Vec<u8> = d[a..b].to_vec();
            d.copy_within(b..b + RECORD, a);
            d[b..b + RECORD].copy_from_slice(&first);
            let body = d.len() - SUM;
            let sum = Sha1::digest(&d[..body]);
            d[body..].copy_from_slice(&sum);
        }));
        assert!(!damaged(&|_| {}));
    }

    #[test]
    fn past_the_cap_what_was_not_asked_about_goes_first() {
        let scratch = dir("cap");
        let path = scratch.0.join(".sizes");
        let old = rewrite(&path, None, &sorted(0..100), 150).unwrap();
        // All of a write's own are asked about; a table opened later starts
        // unmarked.
        assert!((0..100).all(|i| old.used(i)));
        let old = Table::open(&path).unwrap();
        for n in 0..10 {
            old.get(&id(n));
        }
        // Under the cap: all kept, the marks too.
        let table = rewrite(&path, Some(&old), &sorted(100..140), 150).unwrap();
        assert_eq!(table.count, 140);
        let marked = (0..140).filter(|&i| table.used(i)).count();
        assert_eq!(marked, 50);
        // Past it by ten: the ten asked about, the forty and the twenty new
        // stay, and of the ninety others the eighty there is room for.
        let table = rewrite(&path, Some(&table), &sorted(140..160), 150).unwrap();
        assert_eq!(table.count, 150);
        let table = Table::open(&path).unwrap();
        assert!((0..10).chain(100..160).all(|n| table.get(&id(n)).is_some()));
        let others = (10..100).filter(|&n| table.get(&id(n)).is_some()).count();
        assert_eq!(others, 80);
        // More asked about than the cap: all of them stay, nothing else.
        let old = Table::open(&path).unwrap();
        let table = rewrite(&path, Some(&old), &sorted(200..400), 150).unwrap();
        assert_eq!(table.count, 200);
        assert!((200..400).all(|n| table.get(&id(n)).is_some()));
    }

    #[test]
    fn records_marked_during_a_write_do_not_damage_it() {
        // The marks are read once: a lookup between the two passes changes
        // neither what is counted nor what is written.
        let scratch = dir("racing");
        let path = scratch.0.join(".sizes");
        rewrite(&path, None, &sorted(0..1000), CAP).unwrap();
        let old = Arc::new(Table::open(&path).unwrap());
        let marking = {
            let old = old.clone();
            std::thread::spawn(move || (0..1000).for_each(|n| _ = old.get(&id(n))))
        };
        for round in 0..50 {
            let new = sorted(1000 + round..1001 + round);
            let table = rewrite(&path, Some(&old), &new, 500).unwrap();
            assert!(table.count >= 500, "the cap's worth, or all asked about");
            assert!(Table::open(&path).is_some());
        }
        marking.join().unwrap();
    }

    #[test]
    fn sizes_learned_are_written_when_worth_it() {
        let scratch = dir("learned");
        let sizes = Sizes::at(scratch.0.join(".sizes"));
        assert_eq!(sizes.get(&id(1)), None);
        sizes.learned.lock().extend(sorted([3, 1, 2, 1]));
        // Too few while mounted; at unmount, any for a file this small.
        assert_eq!(sizes.save(false).unwrap(), 0);
        assert_eq!(sizes.get(&id(1)), None);
        assert_eq!(sizes.save(true).unwrap(), 3);
        assert_eq!(sizes.get(&id(1)), Some(8));
        assert!(sizes.learned.lock().is_empty());
        assert_eq!(sizes.save(true).unwrap(), 0);
        // Another process reads them.
        assert_eq!(Sizes::at(sizes.path.clone()).get(&id(3)), Some(10));
        let mounted = |learned, kept| worth_writing(learned, kept, false);
        assert!(mounted(1024, 0) && !mounted(1023, 0));
        assert!(mounted(2000, 128_000) && !mounted(1999, 128_000));
        let unmounting = |learned, kept| worth_writing(learned, kept, true);
        assert!(unmounting(1, 0) && unmounting(1, 64) && !unmounting(1, 65));
        assert!(unmounting(156_250, 10_000_000) && !unmounting(156_249, 10_000_000));
        assert!(!unmounting(0, 0));
    }
}
