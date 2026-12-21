//! Writing the sizes of objects the mount learns (`git::sizes`) while it is
//! mounted, and when it leaves.
//!
//! - **Once a load is over:** no more learned for `CHECK_EVERY`, if they are
//!   worth a write (`git::sizes::save`). Not left for the unmount alone:
//!   after a reboot without one, the sizes are what a cold open misses most.
//! - **`AT_MOST` after the first was learned**, if loads never pause that
//!   long (branches moving all the time).
//! - **A write that failed** (a full disk) is tried again after `RETRY`,
//!   doubled each time up to `RETRY_AT_MOST`: each try writes the whole file.
//! - **At unmount** (`leave`).

use std::thread;
use std::time::{Duration, Instant};

use log::warn;

use crate::git::sizes;

/// How often it looks whether there is something to write.
const CHECK_EVERY: Duration = Duration::from_secs(5);

/// How long sizes learned wait for the loads to pause, at most.
const AT_MOST: Duration = Duration::from_secs(300);

/// How long after a write failed the next is tried, at first and at most.
const RETRY: Duration = Duration::from_secs(60);
const RETRY_AT_MOST: Duration = Duration::from_secs(3600);

/// Starts the thread writing the sizes the mount collects
/// (`git::sizes::collect`).
pub fn spawn() {
    let spawned = thread::Builder::new().name("sizes".into()).spawn(|| {
        let mut before = 0;
        // How many were pending when a save last left them: written (none),
        // or too few to be worth it. Nothing to do until more are learned.
        let mut left = 0;
        // When the first of the ones pending since was seen.
        let mut since = None;
        let (mut not_before, mut retry) = (Instant::now(), RETRY);
        loop {
            thread::sleep(CHECK_EVERY);
            let now = sizes::pending();
            if now == left {
                (before, since) = (now, None);
                continue;
            }
            let waited = since.get_or_insert_with(Instant::now).elapsed();
            let due = now == before || waited >= AT_MOST;
            before = now;
            if !due || Instant::now() < not_before {
                continue;
            }
            if sizes::save(false) {
                // The wait starts anew with the next ones.
                (left, since, retry) = (sizes::pending(), None, RETRY);
            } else {
                not_before = Instant::now() + retry;
                retry = (retry * 2).min(RETRY_AT_MOST);
            }
            before = sizes::pending();
        }
    });
    if let Err(e) = spawned {
        warn!("sizes: can't start the thread writing them (written at unmount): {e}");
    }
}

/// Writes what was learned since, at unmount: nothing loads from here on.
pub fn leave() {
    sizes::save(true);
}
