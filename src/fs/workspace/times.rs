//! Times shown for files dropped from upper: when a rebase or the unchanged-file
//! cleanup drops an upper file because the base has the same content (see
//! `rebase`), the file keeps showing the upper file's mtime and ctime, so the
//! stat data git recorded in the index still matches and `git status` stays fast
//! and quiet. An upper directory removed once empty keeps showing its times
//! the same way: it is the base's directory again, but not with the constant
//! time it had before its names changed.
//!
//! Persisted in `times`: one record per path, `path NUL` followed by mtime and
//! ctime as big-endian (i64 seconds, u32 nanoseconds); a later record of a
//! path wins. Stamps only added since the last save are appended (and synced),
//! so dropping files in batches costs what each batch adds; a removal, a torn
//! record a crash left, or as many superseded records as live ones rewrite it
//! whole, atomically.

use crate::fsutil;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    pub mtime: SystemTime,
    pub ctime: SystemTime,
}

const TIME_LEN: usize = 12;

fn encode(t: SystemTime, out: &mut Vec<u8>) {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    out.extend_from_slice(&(d.as_secs() as i64).to_be_bytes());
    out.extend_from_slice(&d.subsec_nanos().to_be_bytes());
}

fn decode(b: &[u8]) -> SystemTime {
    let secs = i64::from_be_bytes(b[..8].try_into().unwrap()).max(0) as u64;
    let nanos = u32::from_be_bytes(b[8..TIME_LEN].try_into().unwrap()).min(999_999_999);
    UNIX_EPOCH + Duration::new(secs, nanos)
}

pub(super) struct Times {
    map: BTreeMap<Vec<u8>, Stamp>,
    path: PathBuf,
    /// Paths set since the last `save`, to append.
    added: Vec<Vec<u8>>,
    /// The file must be rewritten whole at the next `save` (see the module).
    rewrite: bool,
    /// Records in the file, superseded ones included.
    records: usize,
}

impl Times {
    pub(super) fn open(path: &Path) -> io::Result<Times> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut map = BTreeMap::new();
        let mut records = 0;
        let mut rest = &data[..];
        while let Some(nul) = rest.iter().position(|b| *b == 0) {
            let Some(times) = rest.get(nul + 1..nul + 1 + 2 * TIME_LEN) else {
                break;
            };
            let stamp = Stamp {
                mtime: decode(&times[..TIME_LEN]),
                ctime: decode(&times[TIME_LEN..]),
            };
            map.insert(rest[..nul].to_vec(), stamp);
            records += 1;
            rest = &rest[nul + 1 + 2 * TIME_LEN..];
        }
        Ok(Times {
            map,
            path: path.to_path_buf(),
            added: Vec::new(),
            // Appending after a torn record would misalign the ones after it.
            rewrite: !rest.is_empty(),
            records,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub(super) fn get(&self, path: &[u8]) -> Option<Stamp> {
        self.map.get(path).copied()
    }

    pub(super) fn set(&mut self, path: &[u8], stamp: Option<Stamp>) {
        let old = match stamp {
            Some(stamp) => self.map.insert(path.to_vec(), stamp),
            None => self.map.remove(path),
        };
        match stamp {
            _ if old == stamp => {}
            Some(_) => self.added.push(path.to_vec()),
            None => self.rewrite = true,
        }
    }

    /// Writes the stamps out if they changed: appended, or rewritten whole (see
    /// the module).
    pub(super) fn save(&mut self) -> io::Result<()> {
        if !self.rewrite && self.added.is_empty() {
            return Ok(());
        }
        let records = self.records + self.added.len();
        // A missing file is made whole: `write_atomic` makes a new file durable
        // as before (appending to one would need its directory synced).
        let whole = self.rewrite || self.records == 0 || records > 2 * self.map.len();
        let mut data = Vec::new();
        let mut record = |path: &[u8], stamp: &Stamp| {
            data.extend_from_slice(path);
            data.push(0);
            encode(stamp.mtime, &mut data);
            encode(stamp.ctime, &mut data);
        };
        if whole {
            for (path, stamp) in &self.map {
                record(path, stamp);
            }
            fsutil::write_atomic(&self.path, &data)?;
            self.records = self.map.len();
        } else {
            for path in &self.added {
                if let Some(stamp) = self.map.get(path) {
                    record(path, stamp);
                }
            }
            let mut file = fs::OpenOptions::new().append(true).open(&self.path)?;
            io::Write::write_all(&mut file, &data)?;
            file.sync_data()?;
            self.records = records;
        }
        self.added.clear();
        self.rewrite = false;
        Ok(())
    }
}

/// The mtime a lower file with stamp `stamp` shows: the stamp's, else the
/// constant of unchanged files.
pub(super) fn shown_mtime(stamp: Option<Stamp>) -> SystemTime {
    stamp.map_or(crate::inode::file_time(), |s| s.mtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gitfold-times-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("times")
    }

    fn stamp(s: u64) -> Stamp {
        let t = UNIX_EPOCH + Duration::new(s, 7);
        Stamp { mtime: t, ctime: t }
    }

    fn read(path: &Path) -> BTreeMap<Vec<u8>, Stamp> {
        Times::open(path).unwrap().map
    }

    /// Stamps added in batches are appended; each reopening sees them all.
    #[test]
    fn appends_what_is_added() {
        let path = scratch("append");
        let mut times = Times::open(&path).unwrap();
        times.set(b"a", Some(stamp(1)));
        times.save().unwrap();
        let first = fs::metadata(&path).unwrap().len();
        times.set(b"b", Some(stamp(2)));
        times.set(b"a", Some(stamp(3)));
        times.save().unwrap();
        // Two records appended, not the file rewritten.
        assert_eq!(fs::metadata(&path).unwrap().len(), 3 * first);
        assert_eq!(read(&path), times.map);
        assert_eq!(read(&path).get(&b"a"[..]), Some(&stamp(3)));
    }

    /// A removal can't be appended: the file is rewritten.
    #[test]
    fn rewrites_after_a_removal() {
        let path = scratch("remove");
        let mut times = Times::open(&path).unwrap();
        times.set(b"a", Some(stamp(1)));
        times.set(b"b", Some(stamp(2)));
        times.save().unwrap();
        times.set(b"a", None);
        times.save().unwrap();
        assert_eq!(read(&path).keys().collect::<Vec<_>>(), [&b"b".to_vec()]);
    }

    /// A record a crash cut short is not appended after: the next save
    /// rewrites the file, so the records after it stay readable.
    #[test]
    fn rewrites_after_a_torn_record() {
        let path = scratch("torn");
        let mut times = Times::open(&path).unwrap();
        times.set(b"a", Some(stamp(1)));
        times.save().unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        io::Write::write_all(&mut file, b"b\0\0\0").unwrap();
        let mut times = Times::open(&path).unwrap();
        times.set(b"c", Some(stamp(3)));
        times.save().unwrap();
        let read = read(&path);
        assert_eq!(read.len(), 2);
        assert_eq!(read.get(&b"c"[..]), Some(&stamp(3)));
    }

    /// Superseded records don't pile up: past as many as live ones, the file
    /// is rewritten.
    #[test]
    fn compacts() {
        let path = scratch("compact");
        let mut times = Times::open(&path).unwrap();
        for s in 0..100 {
            times.set(b"a", Some(stamp(s)));
            times.save().unwrap();
        }
        let one = 2 + 2 * TIME_LEN as u64;
        assert!(fs::metadata(&path).unwrap().len() <= 2 * one);
        assert_eq!(read(&path).get(&b"a"[..]), Some(&stamp(99)));
    }
}
