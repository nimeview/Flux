//! The memory allocator of the `flux` program.
//!
//! A Flux program makes and drops small blocks all the time: strings, arrays,
//! structs, enum payloads. Here a dropped block goes on a list of blocks of
//! its size and the next value of that size takes it from there, a few
//! instructions each way. Blocks over [`LARGEST`] bytes are the system's.
//!
//! Only the thread that runs the program ([`keep_lists_here`]) has lists of
//! its own. Other threads take and return blocks one at a time through the
//! [`Shared`] store, and the program's thread hands its surplus there, so
//! blocks made on one thread and dropped on another are used again.
//!
//! Small blocks are never given back to the system: a program holds what its
//! small values needed at their most, for each size.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, UnsafeCell};
use std::ptr::{self, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

/// Sizes go up in steps of this many bytes, which is also every block's
/// alignment.
const STEP: usize = 16;
/// The largest size kept in lists, in bytes.
const LARGEST: usize = 512;
/// One list per size; the first, for no bytes, stays empty.
const SIZES: usize = LARGEST / STEP + 1;
/// How many blocks a list of the program's thread holds before it is full.
const FULL: usize = 256;
/// How much is asked of the system at a time.
const CHUNK: usize = 64 * 1024;

/// What a free block holds. It fits the smallest size.
struct Free {
    /// The next block of the same list.
    next: *mut Free,
    /// In the first block of a list in [`Store::full`]: the next list.
    next_list: *mut Free,
}

const _: () = assert!(size_of::<Free>() <= STEP && align_of::<Free>() <= STEP);

/// Memory from the system not yet cut into blocks.
struct Uncut {
    at: *mut u8,
    left: usize,
}

impl Uncut {
    /// Cuts a block of size number `size`; null when the system has no more.
    /// What is left of the old chunk is given to `rest` as a block.
    fn cut(&mut self, size: usize, rest: impl FnOnce(*mut Free, usize)) -> *mut u8 {
        let bytes = size * STEP;
        if self.left < bytes {
            let Ok(layout) = Layout::from_size_align(CHUNK, STEP) else {
                return null_mut();
            };
            // SAFETY: the layout is not empty.
            let chunk = unsafe { System.alloc(layout) };
            if chunk.is_null() {
                return chunk;
            }
            if self.left > 0 {
                // Less than `bytes`, and a multiple of `STEP`: a block of some size.
                rest(self.at.cast(), self.left / STEP);
            }
            *self = Uncut {
                at: chunk,
                left: CHUNK,
            };
        }
        let block = self.at;
        // SAFETY: `left` bytes from `at` on are of one chunk.
        self.at = unsafe { block.add(bytes) };
        self.left -= bytes;
        block
    }
}

/// The program thread's own lists.
struct Lists {
    /// Whether this thread has lists; without them all below stays as it began.
    kept: Cell<bool>,
    /// The list blocks are taken from and returned to.
    open: [Cell<*mut Free>; SIZES],
    /// How many more blocks `open` takes. None on a thread without lists, so
    /// that returning a block has nothing more to check.
    room: [Cell<usize>; SIZES],
    /// One full list, so that going back and forth over the edge of `open`
    /// stays on this thread.
    spare: [Cell<*mut Free>; SIZES],
    uncut: UnsafeCell<Uncut>,
}

thread_local! {
    // Made in place and never dropped, so it can be used at any time.
    static LISTS: Lists = const {
        Lists {
            kept: Cell::new(false),
            open: [const { Cell::new(null_mut()) }; SIZES],
            room: [const { Cell::new(0) }; SIZES],
            spare: [const { Cell::new(null_mut()) }; SIZES],
            uncut: UnsafeCell::new(Uncut { at: null_mut(), left: 0 }),
        }
    };
}

/// Gives this thread its own lists. Only for a thread that lasts as long as
/// the process: the blocks in its lists are lost with it.
pub fn keep_lists_here() {
    LISTS.with(|lists| {
        if !lists.kept.replace(true) {
            lists.room.iter().for_each(|room| room.set(FULL));
        }
    });
}

impl Lists {
    #[inline]
    fn take(&self, size: usize) -> *mut u8 {
        let block = self.open[size].get();
        if block.is_null() {
            return self.take_more(size);
        }
        // SAFETY: a block on a list is free and holds a `Free`.
        self.open[size].set(unsafe { (*block).next });
        self.room[size].set(self.room[size].get() + 1);
        block.cast()
    }

    /// # Safety
    /// `block` is of size number `size`, and nothing uses it any more.
    #[inline]
    unsafe fn give(&self, block: *mut Free, size: usize) {
        let room = self.room[size].get();
        if room == 0 {
            return self.give_more(block, size);
        }
        self.room[size].set(room - 1);
        (*block).next = self.open[size].get();
        self.open[size].set(block);
    }

    /// `take` with `open` empty.
    #[cold]
    #[inline(never)]
    fn take_more(&self, size: usize) -> *mut u8 {
        if !self.kept.get() {
            return SHARED.with(|store| store.take_one(size));
        }
        let mut list = self.spare[size].replace(null_mut());
        if list.is_null() {
            list = SHARED.with(|store| store.take_list(size));
        }
        if list.is_null() {
            self.room[size].set(FULL);
            // SAFETY: only this thread has the cell, and `give` on the rest
            // does not come back here.
            let uncut = unsafe { &mut *self.uncut.get() };
            return uncut.cut(size, |rest, size| unsafe { self.give(rest, size) });
        }
        self.room[size].set(0);
        self.open[size].set(list);
        self.take(size)
    }

    /// `give` with no room in `open`.
    ///
    /// # Safety
    /// As for `give`.
    #[cold]
    #[inline(never)]
    unsafe fn give_more(&self, block: *mut Free, size: usize) {
        if !self.kept.get() {
            return SHARED.with(|store| store.give_one(block, size));
        }
        let full = self.spare[size].replace(self.open[size].get());
        if !full.is_null() {
            SHARED.with(|store| store.give_list(full, size));
        }
        (*block).next = null_mut();
        self.open[size].set(block);
        self.room[size].set(FULL - 1);
    }
}

/// What the threads share.
struct Store {
    /// Full lists from the program's thread.
    full: [*mut Free; SIZES],
    /// Blocks for, and from, the threads without lists.
    loose: [*mut Free; SIZES],
    uncut: Uncut,
}

impl Store {
    /// A full list, or else all loose blocks; null when there are none.
    fn take_list(&mut self, size: usize) -> *mut Free {
        let list = self.full[size];
        if list.is_null() {
            return std::mem::replace(&mut self.loose[size], null_mut());
        }
        // SAFETY: the first block of a full list holds the next list.
        self.full[size] = unsafe { (*list).next_list };
        list
    }

    /// # Safety
    /// `list` is a list of free blocks of size number `size`.
    unsafe fn give_list(&mut self, list: *mut Free, size: usize) {
        (*list).next_list = self.full[size];
        self.full[size] = list;
    }

    fn take_one(&mut self, size: usize) -> *mut u8 {
        if self.loose[size].is_null() {
            self.loose[size] = self.take_list(size);
        }
        let block = self.loose[size];
        if block.is_null() {
            let loose = &mut self.loose;
            return self.uncut.cut(size, |rest, size| {
                // SAFETY: the rest of a chunk is nobody's.
                unsafe { (*rest).next = loose[size] };
                loose[size] = rest;
            });
        }
        // SAFETY: a block on a list is free and holds a `Free`.
        self.loose[size] = unsafe { (*block).next };
        block.cast()
    }

    /// # Safety
    /// `block` is of size number `size`, and nothing uses it any more.
    unsafe fn give_one(&mut self, block: *mut Free, size: usize) {
        (*block).next = self.loose[size];
        self.loose[size] = block;
    }
}

/// The store behind a lock of its own: `std`'s may itself allocate.
struct Shared {
    taken: AtomicBool,
    store: UnsafeCell<Store>,
}

// SAFETY: the store is reached only through `with`, by one thread at a time,
// and free blocks belong to no thread.
unsafe impl Sync for Shared {}

static SHARED: Shared = Shared {
    taken: AtomicBool::new(false),
    store: UnsafeCell::new(Store {
        full: [null_mut(); SIZES],
        loose: [null_mut(); SIZES],
        uncut: Uncut {
            at: null_mut(),
            left: 0,
        },
    }),
};

impl Shared {
    /// `work` takes a few instructions, does not panic, and does not come
    /// back here.
    fn with<T>(&self, work: impl FnOnce(&mut Store) -> T) -> T {
        while self.taken.swap(true, Ordering::Acquire) {
            std::thread::yield_now();
        }
        // SAFETY: `taken` was false, so no other thread is in here.
        let result = work(unsafe { &mut *self.store.get() });
        self.taken.store(false, Ordering::Release);
        result
    }
}

pub struct Blocks;

/// The size number of a block for `layout`, or `None` when it is the system's.
#[inline]
fn size_number(layout: Layout) -> Option<usize> {
    (layout.size() <= LARGEST && layout.align() <= STEP).then(|| layout.size().div_ceil(STEP))
}

// SAFETY: a block is on one list or in use, never both, and is as large and
// as aligned as its layout asks. The same layout leads `alloc` and `dealloc`
// to the same size or to the system.
unsafe impl GlobalAlloc for Blocks {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match size_number(layout) {
            Some(size) => LISTS.with(|lists| lists.take(size)),
            None => System.alloc(layout),
        }
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        match size_number(layout) {
            Some(size) => LISTS.with(|lists| lists.give(block.cast(), size)),
            None => System.dealloc(block, layout),
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if size_number(layout).is_none() {
            // Fresh pages are zero already; the system knows which are.
            return System.alloc_zeroed(layout);
        }
        let block = self.alloc(layout);
        if !block.is_null() {
            ptr::write_bytes(block, 0, layout.size());
        }
        block
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        // SAFETY: the caller promises a size that makes a layout.
        let new = Layout::from_size_align_unchecked(bytes, layout.align());
        match (size_number(layout), size_number(new)) {
            (None, None) => return System.realloc(block, layout, bytes),
            (old, new) if old == new => return block,
            _ => {}
        }
        let moved = self.alloc(new);
        if !moved.is_null() {
            ptr::copy_nonoverlapping(block, moved, layout.size().min(bytes));
            self.dealloc(block, layout);
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::thread;

    /// A block that knows what was written in it.
    struct Written {
        block: *mut u8,
        layout: Layout,
        mark: u8,
    }

    // SAFETY: a block may be used and freed on any thread.
    unsafe impl Send for Written {}

    impl Written {
        fn new(bytes: usize, align: usize, mark: u8) -> Written {
            let layout = Layout::from_size_align(bytes, align).unwrap();
            let block = unsafe { Blocks.alloc(layout) };
            assert!(!block.is_null());
            assert_eq!(block as usize % align, 0);
            unsafe { ptr::write_bytes(block, mark, bytes) };
            Written {
                block,
                layout,
                mark,
            }
        }

        fn check(&self, bytes: usize) {
            let held = unsafe { std::slice::from_raw_parts(self.block, bytes) };
            assert!(held.iter().all(|byte| *byte == self.mark));
        }

        fn resize(&mut self, bytes: usize) {
            self.block = unsafe { Blocks.realloc(self.block, self.layout, bytes) };
            assert!(!self.block.is_null());
            self.check(bytes.min(self.layout.size()));
            self.layout = Layout::from_size_align(bytes, self.layout.align()).unwrap();
            unsafe { ptr::write_bytes(self.block, self.mark, bytes) };
        }
    }

    impl Drop for Written {
        fn drop(&mut self) {
            self.check(self.layout.size());
            unsafe { Blocks.dealloc(self.block, self.layout) };
        }
    }

    /// Makes, resizes, and drops blocks in a random order, with up to 2000 at
    /// a time in use.
    fn churn(mut seed: u64) {
        let mut next = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let mut held = Vec::new();
        for turn in 0..60_000 {
            let most = if next(8) == 0 { 2000 } else { 100 };
            let bytes = 1 + next(most);
            match next(5) {
                0 | 1 if !held.is_empty() => drop(held.swap_remove(next(held.len()))),
                2 if !held.is_empty() => {
                    let at = next(held.len());
                    let block: &mut Written = &mut held[at];
                    block.resize(bytes);
                }
                _ => held.push(Written::new(bytes, 1 << next(7), turn as u8)),
            }
            if held.len() == 2000 {
                held.truncate(next(2000));
            }
        }
    }

    #[test]
    fn blocks_in_use_never_overlap() {
        let threads: Vec<_> = (1..=4u64)
            .map(|seed| {
                thread::spawn(move || {
                    if seed % 2 == 0 {
                        keep_lists_here();
                    }
                    churn(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }

    #[test]
    fn zeroed_blocks_are_zero_after_use() {
        for bytes in [1, 40, LARGEST, LARGEST + 1, 100_000] {
            drop(Written::new(bytes, 8, 0xFF));
            let layout = Layout::from_size_align(bytes, 8).unwrap();
            unsafe {
                let block = Blocks.alloc_zeroed(layout);
                let held = std::slice::from_raw_parts(block, bytes);
                assert!(held.iter().all(|byte| *byte == 0));
                Blocks.dealloc(block, layout);
            }
        }
    }

    /// The blocks one thread makes and another drops must come back to the
    /// first: over 200,000 blocks, only so many different places are used.
    fn places_used(maker_keeps: bool, dropper_keeps: bool, bytes: usize) -> usize {
        let (send, receive) = sync_channel::<Written>(100);
        let dropper = thread::spawn(move || {
            if dropper_keeps {
                keep_lists_here();
            }
            receive.into_iter().for_each(drop);
        });
        let maker = thread::spawn(move || {
            if maker_keeps {
                keep_lists_here();
            }
            let mut places = std::collections::HashSet::new();
            for turn in 0..200_000 {
                let block = Written::new(bytes, 8, turn as u8);
                places.insert(block.block as usize);
                send.send(block).unwrap();
            }
            places.len()
        });
        let places = maker.join().unwrap();
        dropper.join().unwrap();
        places
    }

    #[test]
    fn blocks_dropped_on_another_thread_are_used_again() {
        // Sizes nothing else in these tests takes in numbers.
        for (maker, dropper, bytes) in [(false, true, 400), (true, false, 432), (false, false, 464)]
        {
            let places = places_used(maker, dropper, bytes);
            assert!(places < 5000, "{maker} {dropper}: {places} places");
        }
    }
}
