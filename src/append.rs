//! An append-only vector read without locks: `AppendVec`.
//!
//! Elements live in buckets that double in size and never move, so a
//! reference stays valid while more is pushed. A push writes its element,
//! then publishes the new length (Release); a read checks the index against
//! the length (Acquire), so it only ever sees whole elements. Pushes take no
//! lock: each takes its index from a counter, writes its element, and
//! publishes the length in index order, waiting for the pushes before it to
//! publish theirs (a few instructions, unless one is preempted). The store's
//! loads push from many threads at once. Unlike a vector with a flag per
//! slot (`boxcar`), elements keep their own size: the store's file records
//! stay 32 bytes, not 40. A long walk reads through a `View`, which loads the
//! length and the buckets once.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Elements in the first bucket (log2); bucket `b` holds `FIRST << b`.
const SHIFT: u32 = 10;
const FIRST: usize = 1 << SHIFT;
/// Enough buckets for any index a `usize` can hold.
const BUCKETS: usize = (usize::BITS - SHIFT) as usize;

pub struct AppendVec<T> {
    buckets: [AtomicPtr<T>; BUCKETS],
    /// Elements written and readable.
    len: Padded<AtomicUsize>,
    /// Indices taken by pushes: those from `len` up to it are reserved, maybe
    /// written, not yet published. On a cache line of its own: every lookup
    /// reads `len`, and pushes keep writing this.
    taken: Padded<AtomicUsize>,
}

/// A value on cache lines of its own (128 bytes: adjacent-line prefetch).
#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);

impl<T> std::ops::Deref for Padded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Padded<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

// Safety: elements are shared between threads by reference (`T: Sync`) and
// dropped by whichever thread drops the vector (`T: Send`).
unsafe impl<T: Send + Sync> Sync for AppendVec<T> {}
unsafe impl<T: Send> Send for AppendVec<T> {}

/// The bucket and the offset in it of element `i`.
fn locate(i: usize) -> (usize, usize) {
    let at = i + FIRST;
    let top = usize::BITS - 1 - at.leading_zeros();
    ((top - SHIFT) as usize, at - (1 << top))
}

fn layout<T>(bucket: usize) -> Layout {
    Layout::array::<T>(FIRST << bucket).expect("bucket size overflows")
}

impl<T> Default for AppendVec<T> {
    fn default() -> Self {
        assert!(size_of::<T>() > 0, "AppendVec of a zero-sized type");
        AppendVec {
            buckets: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
            len: Padded(AtomicUsize::new(0)),
            taken: Padded(AtomicUsize::new(0)),
        }
    }
}

impl<T> AppendVec<T> {
    /// Appends `value`; its index.
    pub fn push(&self, value: T) -> usize {
        let i = self.taken.fetch_add(1, Ordering::Relaxed);
        let (bucket, offset) = locate(i);
        let base = self.bucket(bucket);
        // Safety: `offset` is within the bucket, slot `i` is this push's
        // alone, and past `len`, so no reader looks at it until it is published.
        unsafe { base.add(offset).write(value) };
        // In index order: a reader below `len` sees only whole elements.
        let mut spins = 0..64;
        while self.len.load(Ordering::Acquire) != i {
            match spins.next() {
                Some(_) => std::hint::spin_loop(),
                None => std::thread::yield_now(), // the push before is preempted
            }
        }
        self.len.store(i + 1, Ordering::Release);
        i
    }

    /// Bucket `b`, allocated by whichever push needs it first.
    fn bucket(&self, b: usize) -> *mut T {
        let base = self.buckets[b].load(Ordering::Acquire);
        if !base.is_null() {
            return base;
        }
        let layout = layout::<T>(b);
        // Safety: the layout has a non-zero size (`T` isn't zero-sized).
        let new: *mut T = unsafe { alloc(layout) }.cast();
        if new.is_null() {
            handle_alloc_error(layout);
        }
        match self.buckets[b].compare_exchange(
            std::ptr::null_mut(),
            new,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => new,
            Err(other) => {
                // Safety: `new` was never shared.
                unsafe { dealloc(new.cast(), layout) };
                other
            }
        }
    }

    pub fn get(&self, i: usize) -> Option<&T> {
        if i >= self.len.load(Ordering::Acquire) {
            return None;
        }
        let (bucket, offset) = locate(i);
        let base = self.buckets[bucket].load(Ordering::Relaxed);
        // Safety: `i < len`, whose Release store followed the bucket's
        // allocation and the element's write; elements never move or change.
        Some(unsafe { &*base.add(offset) })
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// The elements pushed so far, read without atomics: for long walks.
    pub fn view(&self) -> View<'_, T> {
        let len = self.len();
        View {
            buckets: std::array::from_fn(|b| self.buckets[b].load(Ordering::Relaxed).cast_const()),
            len,
            _vec: std::marker::PhantomData,
        }
    }
}

impl<T> std::ops::Index<usize> for AppendVec<T> {
    type Output = T;

    fn index(&self, i: usize) -> &T {
        self.get(i)
            .unwrap_or_else(|| panic!("index {i} past the end of an AppendVec"))
    }
}

/// The first `len` elements of an `AppendVec`, as they were when taken.
pub struct View<'a, T> {
    buckets: [*const T; BUCKETS],
    len: usize,
    _vec: std::marker::PhantomData<&'a AppendVec<T>>,
}

impl<T> View<'_, T> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len).map(|i| &self[i])
    }
}

impl<T> std::ops::Index<usize> for View<'_, T> {
    type Output = T;

    fn index(&self, i: usize) -> &T {
        assert!(i < self.len, "index {i} past the end of a View");
        let (bucket, offset) = locate(i);
        // Safety: `len` was loaded (Acquire) before the buckets, so elements
        // below it are written; the vector outlives the view.
        unsafe { &*self.buckets[bucket].add(offset) }
    }
}

impl<T> Drop for AppendVec<T> {
    fn drop(&mut self) {
        let len = *self.len.get_mut();
        for (bucket, base) in self.buckets.iter_mut().enumerate() {
            let base = *base.get_mut();
            if base.is_null() {
                continue;
            }
            let size = FIRST << bucket;
            let start = (FIRST << bucket) - FIRST; // index of the bucket's first element
            let used = len.saturating_sub(start).min(size);
            // Safety: the first `used` slots of the bucket were written by
            // `push`, and nothing borrows them past `&mut self`.
            unsafe {
                std::ptr::slice_from_raw_parts_mut(base, used).drop_in_place();
                dealloc(base.cast(), layout::<T>(bucket));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn indices_cross_buckets() {
        assert_eq!(locate(0), (0, 0));
        assert_eq!(locate(FIRST - 1), (0, FIRST - 1));
        assert_eq!(locate(FIRST), (1, 0));
        assert_eq!(locate(3 * FIRST - 1), (1, 2 * FIRST - 1));
        assert_eq!(locate(3 * FIRST), (2, 0));
        let v = AppendVec::default();
        let n = 10 * FIRST;
        for i in 0..n {
            assert_eq!(v.push(i), i);
        }
        assert_eq!(v.len(), n);
        assert!((0..n).all(|i| v[i] == i));
        assert!(v.get(n).is_none());
        assert!(v.view().iter().enumerate().all(|(i, &x)| i == x));
    }

    /// Readers only ever see whole elements, while a writer pushes.
    #[test]
    fn reads_race_pushes() {
        let v: AppendVec<Box<u64>> = AppendVec::default();
        let n = 50 * FIRST;
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while v.len() < n {
                        let len = v.len();
                        for i in (0..len).step_by(97) {
                            assert_eq!(*v[i], i as u64 * 3);
                        }
                    }
                });
            }
            for i in 0..n {
                v.push(Box::new(i as u64 * 3));
            }
        });
    }

    /// Pushes from many threads at once: each index once, each element whole,
    /// readers never past what is written.
    #[test]
    fn pushes_race_pushes() {
        let v: AppendVec<Box<(usize, u64)>> = AppendVec::default();
        let (threads, each) = (8, 20 * FIRST);
        std::thread::scope(|s| {
            s.spawn(|| {
                while v.len() < threads * each {
                    let view = v.view();
                    for i in (0..view.len()).step_by(89) {
                        let (t, k) = *view[i];
                        assert!(t < threads && k < each as u64);
                    }
                }
            });
            for t in 0..threads {
                let v = &v;
                s.spawn(move || {
                    for k in 0..each {
                        let i = v.push(Box::new((t, k as u64)));
                        assert_eq!(*v[i], (t, k as u64));
                    }
                });
            }
        });
        let mut seen: Vec<(usize, u64)> = v.view().iter().map(|b| **b).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), threads * each, "every push kept, once");
    }

    /// Every element pushed is dropped once, with the vector.
    #[test]
    fn drops_each_element() {
        let token = Arc::new(());
        let v = AppendVec::default();
        for _ in 0..3 * FIRST + 5 {
            v.push(token.clone());
        }
        assert_eq!(Arc::strong_count(&token), 3 * FIRST + 6);
        drop(v);
        assert_eq!(Arc::strong_count(&token), 1);
    }
}
