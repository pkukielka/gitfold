//! A map from keys to `u32` ids that only grows, read and written without
//! locks: `IdMap`. The store's maps from object ids to tree and file ids:
//! every tree load adds to them from many threads at once.
//!
//! Each slot holds 32 bits of the key's hash and its id plus one, or 0 for
//! none; the key itself is found through the id (the caller's `eq`), asked
//! only when the hash bits match. A key probes at most `PROBES` slots of a
//! level, from a start each level takes from other bits of its hash (so keys
//! alike in some bits don't crowd together in every level); an insert claims
//! the first empty one by compare-and-swap, and moves on to the next level,
//! twice as large, only when all of them hold other keys. Slots only ever
//! fill, so that is true for every thread once it is for one: a key is never
//! in two levels, and a lookup stops at the first level whose probe still has
//! an empty slot. Two threads inserting one key race for one slot; the loser
//! finds the winner's id there. Levels are added, never moved nor dropped.

use std::alloc::{Layout, alloc_zeroed, handle_alloc_error};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// Slots a key may take in a level.
const PROBES: usize = 32;

/// Slots of the first level, at least and at most (log2).
const FIRST_MIN: u32 = 12;
const FIRST_MAX: u32 = 26;

/// Enough levels: each doubles the last.
const LEVELS: usize = 32;

/// What a slot holds for id `id` of a key with `hash`.
fn slot_value(hash: u64, id: u32) -> u64 {
    (hash & 0xffff_ffff_0000_0000) | (u64::from(id) + 1)
}

/// The id in slot value `v` (not 0), if its hash bits are those of `hash`.
fn id_in(v: u64, hash: u64) -> Option<u32> {
    (v >> 32 == hash >> 32).then(|| (v as u32).wrapping_sub(1))
}

struct Level {
    slots: Box<[AtomicU64]>,
    /// Which bits of a hash give a key's start in this level.
    turn: u32,
}

impl Level {
    /// `slots` (a power of two) empty slots: zeroed pages, untouched until
    /// used, so a level made by a thread that loses the race to publish it
    /// costs next to nothing.
    fn new(slots: usize, turn: u32) -> Level {
        let layout = Layout::array::<AtomicU64>(slots).expect("level size overflows");
        // Safety: a non-zero size; all-zero bytes are valid `AtomicU64`s, and
        // the box frees with the same layout.
        let slots = unsafe {
            let p = alloc_zeroed(layout).cast::<AtomicU64>();
            if p.is_null() {
                handle_alloc_error(layout);
            }
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, slots))
        };
        Level { slots, turn }
    }

    fn probe(&self, hash: u64) -> impl Iterator<Item = &AtomicU64> {
        let mask = self.slots.len() - 1;
        let start = hash.rotate_left(self.turn) as usize & mask;
        (0..PROBES).map(move |i| &self.slots[(start + i) & mask])
    }
}

pub struct IdMap {
    levels: [AtomicPtr<Level>; LEVELS],
    /// How many keys to make room for at once: asked when the first level
    /// is made (the first insert), so a map never inserted into costs nothing.
    capacity: fn() -> usize,
}

impl IdMap {
    /// A map whose first level has room for about `capacity()` keys.
    pub fn new(capacity: fn() -> usize) -> IdMap {
        IdMap {
            levels: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
            capacity,
        }
    }

    fn level(&self, i: usize) -> Option<&Level> {
        // Safety: a level, once published, lives as long as the map.
        unsafe { self.levels[i].load(Ordering::Acquire).as_ref() }
    }

    /// Level `i`, made if it isn't yet: the first sized from `capacity` (half
    /// full then, so probes stay short), each later one twice the one before.
    fn level_or_new(&self, i: usize) -> &Level {
        if let Some(level) = self.level(i) {
            return level;
        }
        let slots = match i {
            0 => {
                let wanted = ((self.capacity)().max(1) * 2).next_power_of_two();
                1 << wanted.trailing_zeros().clamp(FIRST_MIN, FIRST_MAX)
            }
            _ => {
                let before = self.level(i - 1).expect("levels are made in order");
                before.slots.len() * 2
            }
        };
        // Odd turns, each level its own: starts from other bits than the last.
        let new = Box::into_raw(Box::new(Level::new(slots, 23 * i as u32 % 64)));
        match self.levels[i].compare_exchange(
            std::ptr::null_mut(),
            new,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            // Safety: just published, never freed before the map.
            Ok(_) => unsafe { &*new },
            Err(other) => {
                // Safety: `new` was never shared; `other` is published.
                drop(unsafe { Box::from_raw(new) });
                unsafe { &*other }
            }
        }
    }

    /// The id of the key with `hash` that `eq` matches.
    pub fn find(&self, hash: u64, eq: impl Fn(u32) -> bool) -> Option<u32> {
        for i in 0..LEVELS {
            let mut full = true;
            for slot in self.level(i)?.probe(hash) {
                match slot.load(Ordering::Acquire) {
                    // Not here, nor in a later level.
                    0 => {
                        full = false;
                        break;
                    }
                    v => {
                        if let Some(id) = id_in(v, hash).filter(|&id| eq(id)) {
                            return Some(id);
                        }
                    }
                }
            }
            if !full {
                return None;
            }
        }
        None
    }

    /// The id of the key with `hash` that `eq` matches; if there is none,
    /// `new()` makes one (its key must be readable through `eq` before it
    /// returns) and it is the key's. `new` may run though another thread's
    /// id wins: what it made is then never returned.
    pub fn find_or_insert(
        &self,
        hash: u64,
        eq: impl Fn(u32) -> bool,
        new: impl FnOnce() -> u32,
    ) -> u32 {
        let mut new = Some(new);
        let mut made = None;
        for i in 0..LEVELS {
            for slot in self.level_or_new(i).probe(hash) {
                let mut seen = slot.load(Ordering::Acquire);
                if seen == 0 {
                    let id = *made.get_or_insert_with(|| new.take().expect("made once")());
                    // A slot, once taken, is never emptied: a lost race leaves
                    // the winner's id to look at.
                    let value = slot_value(hash, id);
                    match slot.compare_exchange(0, value, Ordering::Release, Ordering::Acquire) {
                        Ok(_) => return id,
                        Err(now) => seen = now,
                    }
                }
                if let Some(id) = id_in(seen, hash).filter(|&id| eq(id)) {
                    return id;
                }
            }
        }
        panic!("id map: {LEVELS} levels full");
    }
}

impl Drop for IdMap {
    fn drop(&mut self) {
        for level in &mut self.levels {
            let p = *level.get_mut();
            if !p.is_null() {
                // Safety: published by `level_or_new`, freed once, here.
                drop(unsafe { Box::from_raw(p) });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::append::AppendVec;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn hash(key: u64) -> u64 {
        key.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    fn insert(map: &IdMap, keys: &AppendVec<u64>, k: u64) -> u32 {
        map.find_or_insert(hash(k), |id| keys[id as usize] == k, || keys.push(k) as u32)
    }

    fn find(map: &IdMap, keys: &AppendVec<u64>, k: u64) -> Option<u32> {
        map.find(hash(k), |id| keys[id as usize] == k)
    }

    #[test]
    fn finds_what_it_inserted_across_levels() {
        let keys = AppendVec::<u64>::default();
        let map = IdMap::new(|| 1); // forces many levels
        for k in 0..200_000u64 {
            assert_eq!(keys[insert(&map, &keys, k) as usize], k);
        }
        for k in 0..200_000u64 {
            assert_eq!(keys[find(&map, &keys, k).expect("inserted") as usize], k);
        }
        assert_eq!(find(&map, &keys, 1 << 40), None);
        assert!(map.level(1).is_some(), "the test spans levels");
    }

    /// Keys whose hashes agree in their low 32 bits: in one level they would
    /// all want one window; the levels' other starts spread them out.
    #[test]
    fn keys_alike_in_low_bits_take_few_levels() {
        let keys = AppendVec::<u64>::default();
        let map = IdMap::new(|| 1);
        let alike = |k: u64| k << 32;
        for k in 1..=200u64 {
            let id = map.find_or_insert(
                alike(k),
                |id| keys[id as usize] == k,
                || keys.push(k) as u32,
            );
            assert_eq!(keys[id as usize], k);
        }
        let levels = (0..LEVELS).filter(|&i| map.level(i).is_some()).count();
        assert!(levels <= 8, "200 alike keys took {levels} levels");
    }

    /// Threads insert the same keys while others look them up, across level
    /// overflow: each key gets one id, that id is the key's, and a key found
    /// once is found ever after.
    #[test]
    fn one_id_per_key_under_races() {
        let keys = Arc::new(AppendVec::<u64>::default());
        let map = Arc::new(IdMap::new(|| 16));
        let n = 50_000u64;
        let done = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|r| {
                let (keys, map, done) = (keys.clone(), map.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut found = vec![None; n as usize];
                    while !done.load(Ordering::Relaxed) {
                        for k in (r..n).step_by(7) {
                            if let Some(id) = find(&map, &keys, k) {
                                assert_eq!(keys[id as usize], k);
                                let before = found[k as usize].replace(id);
                                assert!(before.is_none_or(|b| b == id), "a key kept its id");
                            } else {
                                assert!(found[k as usize].is_none(), "a key found stays found");
                            }
                        }
                    }
                })
            })
            .collect();
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let (keys, map) = (keys.clone(), map.clone());
                std::thread::spawn(move || {
                    (0..n).map(|k| insert(&map, &keys, k)).collect::<Vec<_>>()
                })
            })
            .collect();
        let ids: Vec<Vec<u32>> = writers.into_iter().map(|t| t.join().unwrap()).collect();
        done.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
        for t in &ids[1..] {
            assert_eq!(t, &ids[0], "every thread got the same id for each key");
        }
        for (k, &id) in ids[0].iter().enumerate() {
            assert_eq!(keys[id as usize], k as u64, "the id is the key's");
        }
        assert!(map.level(1).is_some(), "the test spans levels");
    }
}
