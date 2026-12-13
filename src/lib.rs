// Copyright (c) 2024-2026 Mikko Tanner. All rights reserved.

#[cfg(not(feature = "xxh128"))]
use custom_xxh3::hash_bytes;
#[cfg(feature = "xxh128")]
use xxhash_rust::xxh3::xxh3_128;
use dashmap::{mapref::entry::Entry, DashMap};
use miniutils::normalize_path;
use parking_lot::Mutex;
#[cfg(feature = "spill")]
use parking_lot::RwLock;
#[cfg(feature = "spill")]
use std::{borrow::Borrow, collections::HashMap};
use std::{
    alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout},
    cmp::Ordering,
    error::Error,
    fmt::{self, Debug, Display, Formatter},
    hash::{BuildHasher, Hash, Hasher},
    hint,
    ops::Deref,
    path::{Path, PathBuf},
    ptr,
    str::{self, Split},
    sync::{
        atomic::{AtomicPtr, AtomicU32, Ordering as AtomicOrdering},
        Arc,
    },
};
//use uuid::Uuid;

#[cfg(feature = "size_of")]
use size_of::{Context, SizeOf};

#[cfg(all(feature = "spill", feature = "xxh128"))]
compile_error!(
    "features `spill` and `xxh128` are mutually exclusive: both answer hash \
     collisions, `spill` by storing colliding strings, `xxh128` by making a \
     collision negligible. Enable one."
);

mod scan;
#[cfg(feature = "structured")]
mod structured;

use scan::scan_tokens;
pub use scan::{tokenize, tokenize_regex, tokenize_with, ScanRules, Token, TokenKind};
#[cfg(feature = "structured")]
pub use structured::{
    BigElement, Character, CompactStr, Hex, HexFormat, Parser, Recognizer, StructuredLine,
    TextElement, WithStore,
};

const EMPTY_STR: &str = "";
const PATH_SEP: &str = "/";
const LATIN1_NUM: u32 = 256;
/// Maximum number of user-inserted strings; see `insert_unchecked`.
const MAX_USER_STRINGS: usize = (u32::MAX - LATIN1_NUM) as usize;
/// Default size in bytes of one [StrArena] chunk; `new_with_capacity` can
/// override it per store. 128 KiB is well above any typical string, so
/// the wasted tail per chunk is negligible, and small enough that a store
/// with a handful of strings does not reserve much.
pub const ARENA_CHUNK_SIZE: usize = 128 * 1024;
/**
Upper bound of the arena chunk size; `new_with_capacity` clamps larger
requests to it. A bigger chunk saves nothing, and one over `isize::MAX`
bytes cannot be allocated at all.
*/
const MAX_ARENA_CHUNK_SIZE: usize = 1 << 30;
/// log2 of the slot count of the first [SlotTable] segment (32 slots)
const SLOT_SEG0_BITS: u32 = 5;
/**
Number of [SlotTable] segments. Segment `k` holds `32 << k` slots, so 27
of them (`2^32 - 32` slots) cover all `MAX_USER_STRINGS` internal indices.
*/
const SLOT_SEGMENTS: usize = 32 - SLOT_SEG0_BITS as usize;
/// Busy-wait rounds before a reader waiting on an in-flight copy blocks on the mutex.
const SLOT_WAIT_SPINS: u32 = 64;

/**
The index key: an xxh3 digest of the string bytes.

64 bits by default, which is the memory-efficient choice: on the insert
path a hash hit is verified against the stored contents (one lock-free
slot read + one compare), so a collision panics instead of corrupting
indices; `contains` and `idx` are pure hash lookups. Two features change
what a collision means, and exclude each other:

- `spill` keeps the 64-bit key and makes every lookup verify. A string
  whose key is already taken by a different string is kept in the
  store's small `spill` table, so a collision costs a second lookup and
  nothing else. For stores fed strings an outsider can choose.
- `xxh128` widens the key to 128 bits, which makes a collision negligible
  enough (~n²/2¹²⁹) that the verification is skipped and no lookup reads
  the stored string, at the cost of doubling the per-entry footprint of
  the index map.

See `doc/design/storage-architecture.md`.
*/
#[cfg(not(feature = "xxh128"))]
type HashKey = u64;
#[cfg(feature = "xxh128")]
type HashKey = u128;

/**
A memory-efficient storage for unique string slices with stable indexing.

[UniqueStrStore] implements a string interning system, which stores only one
copy of each distinct string. This should significantly reduce memory usage
in scenarios where many duplicate strings are used.

## Key Features
- Efficient: each unique string is stored only once.
- Fast lookups: O(1) average complexity for both index and content-based lookups.
- Stable indexing: once a string is stored, its index remains constant.
- Allocations: string bytes live in a chunked bump arena (one allocation
  per chunk, not per string); see `StrArena`.
- the empty string ("") always occupies the first index (0).
- ISO-8859-1 codepoints: contained explicitly, at indices 1-255 (minus '\0').

## Design Considerations
- Uses a lock-free segmented table of fat pointers into arena chunks for
  string storage, which is efficient for random access from any thread.
- Uses a [DashMap] with Xxh3 string hashes as keys for fast lookups: `u64`
  from `custom_xxh3::hash_bytes` (one-shot, custom secret) by default,
  `u128` with the `xxh128` feature. The map uses the keys as they are,
  without hashing them again.
- Thread-safe.
- trait [SizeOf]: provides a way to measure the size of the structure in memory.
- ISO-8859-1: separate non-locking [Vec] for indices 0-255 to avoid locking
  and hashing overhead for common characters.
- First inserted string is always at index 256.

## Performance Characteristics
- Insertion: O(1) average
- Lookup by content: O(1) average
- Lookup by index: O(1)
- Memory overhead: small fixed cost per unique string

## Usage
This structure should work nicely for scenarios where you need to store many
duplicate strings and require fast lookups by both content and stable indices.

## Safety
While most operations are safe, the `get_unchecked` method provides an unsafe,
non-bounds-checking lookup (meant mostly for internal use with known indices).

## Limitations
- Does not support string removal to maintain index stability.
- Does not support string modification after insertion.
- No partial deduplication of strings (e.g. substrings).
- The maximum number of unique strings is limited by the [u32] index.

## Example
```
use stringstore::UniqueStrStore;

let hello: &'static str = "Hello, world!";
let store = UniqueStrStore::new();
assert_eq!(store.len(), 256); // incl. ISO-8859-1 codepoints

let hello_id = store.insert(hello);
assert_eq!(store.len(), 256 + 1);
assert!(store.contains(hello));
assert_eq!(hello_id, 256, "hello string should be stored at index 256");

// try to insert the same string again
let hello_id2 = store.insert(hello);
assert_eq!(hello_id, hello_id2);
assert_eq!(store.get(hello_id).unwrap(), hello);

let foo_id = store.insert("foo");
assert_eq!(store.len(), 256 + 2);
assert_eq!(foo_id, 257, "foo string should be stored at index 257");

// panics if the index is out of bounds
assert_eq!(unsafe { store.borrow_str(foo_id) }, "foo");

// check internal consistency
store.validate_contents().expect("Store validation failed");
*/
#[derive(Clone)]
pub struct UniqueStrStore(Arc<StoreInner>);

/// Prints the public length, the arena's shape and every user string as
/// `public index: "string"`; the ISO-8859-1 table and the raw hash index
/// are left out, since neither is legible or informative.
impl Debug for UniqueStrStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // the mutex freezes `len` while the strings are listed
        let arena = self.0.store.lock();
        f.debug_struct("UniqueStrStore")
            .field("len", &self.len())
            .field("arena", &*arena)
            .field("strings", &StoreStrings(self))
            .finish()
    }
}

/// `Debug` helper: maps every user string from its *public* index
/// without collecting anything. Only used with the store mutex held.
struct StoreStrings<'a>(&'a UniqueStrStore);

impl Debug for StoreStrings<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let store: &UniqueStrStore = self.0;
        let entries = (LATIN1_NUM..store.len() as u32).map(|idx| (idx, store.slot(idx - LATIN1_NUM)));
        f.debug_map().entries(entries).finish()
    }
}

/**
The shared state behind a [UniqueStrStore]. All fields live behind one
`Arc`: a `Clone` is a single refcount increment and every access goes
through one pointer instead of several separately allocated ones.

Reads never lock. `store` is taken only by inserts and by whole-store
walks (`Debug`, `validate_contents`, `SizeOf`); readers go through
`slots`, gated by `len`. One index, `len` itself, can be published a
moment before its string is copied; a reader that meets it waits for the
copy (see `await_copy`).
*/
struct StoreInner {
    /// writer state: the arena chunks
    store: Mutex<StrArena>,
    /// one pointer per user string, readable without the lock
    slots: SlotTable,
    index: DashMap<HashKey, u32, PreHashed>,
    /**
    The strings whose index key was already taken by a different string
    when they arrived (a 64-bit xxh3 collision), by content. Empty in
    practice; consulted only after an `index` hit whose stored string is
    not the one asked for. Written under the `store` mutex. Only with the
    `spill` feature; without it such a string panics the insert.
    */
    #[cfg(feature = "spill")]
    spill: RwLock<HashMap<Spilled, u32>>,
    ascii: Vec<Box<str>>,
    /// public length: strings whose slot is written, incl. the ISO-8859-1 range
    len: AtomicU32,
}

/**
[BuildHasher] for the index map, whose keys are already xxh3 digests of
the string bytes ([HashKey]). Re-hashing them through a full Xxh3 state
(`CustomXxh3Hasher`, 832 bytes, rebuilt on every lookup) cost ~140 ns
per map operation; passing the key straight through costs ~30 ns.
`custom_xxh3::QuickXxh3Builder` would re-hash a `u64` in ~1 ns, but that
is still 1 ns more than passing it through, for no better distribution.

This is sound because xxh3 output is uniformly distributed across all of
its bits, which is what [DashMap]'s shard selection (high bits) and
hashbrown's control bytes / bucket index (top 7 bits, low bits) rely on.
A 128-bit key is xor-folded to 64 bits so every key bit still takes part.
`write` exists only to satisfy the trait; the map never hashes anything
but a [HashKey].
*/
#[derive(Clone, Copy, Default)]
struct PreHashed(u64);

impl Hasher for PreHashed {
    #[inline]
    fn write_u64(&mut self, key: u64) {
        self.0 = key;
    }

    #[inline]
    fn write_u128(&mut self, key: u128) {
        self.0 = (key as u64) ^ ((key >> 64) as u64);
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut b: [u8; 8] = [0; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            self.0 = self.0.rotate_left(5) ^ u64::from_le_bytes(b);
        }
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

impl BuildHasher for PreHashed {
    type Hasher = PreHashed;

    #[inline]
    fn build_hasher(&self) -> PreHashed {
        PreHashed(0)
    }
}

#[cfg(feature = "size_of")]
impl SizeOf for PreHashed {
    fn size_of_children(&self, _context: &mut Context) {}
}

/**
Key of the `spill` table: a string in the arena, hashed and compared by
its contents (so the table is looked up with a plain `&str`). The table
uses std's randomly keyed SipHash: these are the strings somebody may have
crafted to collide under xxh3, and they must not be able to collide here.
*/
#[cfg(feature = "spill")]
struct Spilled(*const str);

#[cfg(feature = "spill")]
impl Spilled {
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: points at arena bytes, which are written before the key
        // is built and freed only with the store that owns this table
        unsafe { &*self.0 }
    }
}

// SAFETY: the pointee is immutable string bytes owned by the same
// `StoreInner`; see `StrArena`'s own impls.
#[cfg(feature = "spill")]
unsafe impl Send for Spilled {}
#[cfg(feature = "spill")]
unsafe impl Sync for Spilled {}

#[cfg(feature = "spill")]
impl Hash for Spilled {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

#[cfg(feature = "spill")]
impl PartialEq for Spilled {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

#[cfg(feature = "spill")]
impl Eq for Spilled {}

#[cfg(feature = "spill")]
impl Borrow<str> for Spilled {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/**
Append-only bump arena holding the bytes of every user-inserted string.

Strings are copied back to back into fixed-size heap chunks that are
never resized, moved or freed until the arena is dropped; a string longer
than a chunk gets a dedicated chunk of exactly its own size. `push`
returns the fat pointer to the copy; the store keeps it in its
[SlotTable].

Compared to one `Box<str>` per string this removes the allocator's
per-allocation overhead (glibc's smallest block is 32 bytes, so a 9-byte
string used to cost 32 bytes of heap plus its 16-byte slot; it now costs
9 plus 16), takes the `malloc` call out of the write-lock critical
section, and makes drop O(chunks) instead of O(strings). Measurements are
in `doc/design/storage-architecture.md`.

The pointer-stability argument in `doc/design/unsafe-pointers.md` keeps
its shape: `chunks` may reallocate as it grows, which moves the chunk
pointers but never the bytes they point at.

A chunk is owned through the raw pointer `Box::into_raw` returns (freed
in `Drop`), never as a `Box<[u8]>`. A `Box`, and any `&mut [u8]` taken
through it, asserts exclusive access to the whole chunk: moving the `Box`
or borrowing the chunk mutably to append a string would invalidate every
`&str` already handed out into it (Miri's Stacked Borrows flags exactly
that). Appends therefore write through a raw pointer, to the unfilled
tail only.
*/
struct StrArena {
    /// bump chunks of `chunk_size` bytes, each from `Box::into_raw` and
    /// freed in `Drop`; the last one is being filled
    chunks: Vec<*mut [u8]>,
    /// exact-size chunks for strings longer than `chunk_size` (same ownership)
    oversized: Vec<*mut [u8]>,
    /// bytes used in the last element of `chunks`
    cursor: usize,
    chunk_size: usize,
}

/*
SAFETY: every chunk pointer is a unique allocation owned by this struct.
String bytes are written once, under `&mut self`, before the pointer to
them is handed out, and are freed only when the whole arena drops.
Sharing a `StrArena` across threads (behind the store's mutex) is
therefore no different from sharing a `Vec<Box<str>>`.
*/
unsafe impl Send for StrArena {}
unsafe impl Sync for StrArena {}

impl StrArena {
    fn new(chunk_size: usize) -> Self {
        Self {
            chunks: Vec::new(),
            oversized: Vec::new(),
            cursor: 0,
            chunk_size: chunk_size.clamp(1, MAX_ARENA_CHUNK_SIZE),
        }
    }

    /// Whether an `n`-byte string (not an oversized one) needs a fresh chunk.
    #[inline]
    fn needs_chunk(&self, n: usize) -> bool {
        self.chunks.is_empty() || self.cursor + n > self.chunk_size
    }

    /// Start a fresh bump chunk; the unused tail of the previous one is abandoned.
    fn new_chunk(&mut self) {
        let chunk: Box<[u8]> = vec![0u8; self.chunk_size].into_boxed_slice();
        self.chunks.push(Box::into_raw(chunk));
        self.cursor = 0;
    }

    /**
    Make room for one more string of `n` bytes. Every step of an append
    that can fail (`Vec` growth, a new chunk) runs here, so that the `push`
    after it cannot unwind; see `push`. Reserving without pushing is
    harmless: room is only used up by `push`.
    */
    fn reserve(&mut self, n: usize) {
        if n > self.chunk_size {
            self.oversized.reserve(1);
        } else if self.needs_chunk(n) {
            self.new_chunk();
        }
    }

    /**
    Copy `s` into the arena and return the pointer to the copy.

    After `reserve(s.len())` this neither grows a `Vec` nor allocates a
    chunk. The one allocation left is the exact-size chunk of an oversized
    string, which cannot unwind: a `&str` is at most `isize::MAX` bytes,
    so its layout is valid, and a failed allocation aborts. Without the
    reserve it still works, it just may allocate (and so fail) itself.
    */
    fn push(&mut self, s: &str) -> *const str {
        let n: usize = s.len();

        if n > self.chunk_size {
            // does not fit any chunk: give it an allocation of its own,
            // whose bytes are a verbatim copy of a `&str` (valid UTF-8)
            let chunk: *mut [u8] = Box::into_raw(Box::<[u8]>::from(s.as_bytes()));
            self.oversized.push(chunk);
            return chunk.cast_const() as *const str;
        }

        if self.needs_chunk(n) {
            // `reserve` has normally done this already
            self.new_chunk();
        }
        let start: usize = self.cursor;
        let base: *mut u8 = self.chunks.last().expect("a chunk was just ensured").cast::<u8>();
        /*
        SAFETY: `start + n <= chunk_size`, so the destination lies inside
        the chunk, past every string handed out. Only the raw pointer is
        used, so no reference to the chunk exists that could invalidate
        those strings. The copied bytes come from a `&str`: valid UTF-8.
        */
        let ptr: *const str = unsafe {
            let dst: *mut u8 = base.add(start);
            ptr::copy_nonoverlapping(s.as_ptr(), dst, n);
            ptr::slice_from_raw_parts(dst.cast_const(), n) as *const str
        };
        self.cursor = start + n;
        ptr
    }
}

impl Drop for StrArena {
    fn drop(&mut self) {
        for &chunk in self.chunks.iter().chain(&self.oversized) {
            // SAFETY: each chunk came from `Box::into_raw` and is freed only here
            drop(unsafe { Box::from_raw(chunk) });
        }
    }
}

impl Debug for StrArena {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("StrArena")
            .field("chunks", &self.chunks.len())
            .field("oversized", &self.oversized.len())
            .field("chunk_size", &self.chunk_size)
            .field("cursor", &self.cursor)
            .finish()
    }
}

#[cfg(feature = "size_of")]
impl SizeOf for StrArena {
    fn size_of_children(&self, context: &mut Context) {
        // every chunk is one allocation; only the tail of the chunk
        // currently being filled is slack
        for chunk in self.chunks.iter().chain(self.oversized.iter()) {
            context.add(chunk.len()).add_distinct_allocation();
        }
        if let Some(last) = self.chunks.last() {
            context.add_excess(last.len() - self.cursor);
        }
        for (len, cap) in [
            (self.chunks.len(), self.chunks.capacity()),
            (self.oversized.len(), self.oversized.capacity()),
        ] {
            if cap > 0 {
                context
                    .add_vectorlike(len, cap, size_of::<*mut [u8]>())
                    .add_distinct_allocation();
            }
        }
    }
}

/**
One `*const str` per user string, in internal index order, readable
without any lock. Unlike a `Vec` it never moves a slot: it is a fixed
array of segments of doubling size (`32 << k` slots in segment `k`),
each allocated on first use and freed only on drop, so a reader can load
a slot while a writer is adding more.

Synchronization is by publication, not by the slots themselves: the
single writer (holding the store mutex) writes each slot exactly once
and only then Release-stores `len` past it; a reader loads a slot only
after an Acquire load of `len` showed it, or after waiting out the
insert that published it (see `await_copy`).
*/
struct SlotTable {
    segments: [AtomicPtr<*const str>; SLOT_SEGMENTS],
}

impl SlotTable {
    /// A table whose segments already cover the first `capacity` slots.
    fn with_capacity(capacity: usize) -> Self {
        let table: SlotTable = Self {
            segments: [const { AtomicPtr::new(ptr::null_mut()) }; SLOT_SEGMENTS],
        };
        if capacity > 0 {
            let last: u32 = capacity.min(MAX_USER_STRINGS) as u32 - 1;
            for k in 0..=Self::locate(last).0 {
                table.alloc_segment(k);
            }
        }
        table
    }

    /// Segment number and offset within it of slot `i`.
    #[inline]
    fn locate(i: u32) -> (usize, usize) {
        let j: usize = i as usize + (1 << SLOT_SEG0_BITS);
        let top: u32 = usize::BITS - 1 - j.leading_zeros();
        ((top - SLOT_SEG0_BITS) as usize, j - (1 << top))
    }

    /// Slot count of segment `k`.
    #[inline]
    fn segment_len(k: usize) -> usize {
        1 << (k as u32 + SLOT_SEG0_BITS)
    }

    /// Memory layout of segment `k`.
    fn segment_layout(k: usize) -> Layout {
        Layout::array::<*const str>(Self::segment_len(k)).expect("slot segment size overflows isize")
    }

    /// Zeroed, so the pages of a large segment stay untouched until used
    /// (like `Vec::with_capacity`); all-zero is a valid (null) raw pointer.
    fn alloc_segment(&self, k: usize) {
        let layout: Layout = Self::segment_layout(k);
        // SAFETY: the layout is non-zero-sized; zeroed memory is valid `*const str`s
        let seg: *mut *const str = unsafe { alloc_zeroed(layout) }.cast::<*const str>();
        if seg.is_null() {
            handle_alloc_error(layout);
        }
        self.segments[k].store(seg, AtomicOrdering::Release);
    }

    /**
    Make sure slot `i` has a segment. May allocate, so it can fail: call
    it before publishing anything about `i`.

    # Safety
    Only the holder of the store mutex may call `ensure` or `write`.
    */
    unsafe fn ensure(&self, i: u32) {
        let k: usize = Self::locate(i).0;
        if self.segments[k].load(AtomicOrdering::Relaxed).is_null() {
            self.alloc_segment(k);
        }
    }

    /**
    Write slot `i`.

    # Safety
    The store mutex is held, `ensure(i)` ran, and slot `i` has never been
    written (no reader can be looking at it yet).
    */
    #[inline]
    unsafe fn write(&self, i: u32, s: *const str) {
        let (k, off) = Self::locate(i);
        self.segments[k].load(AtomicOrdering::Relaxed).add(off).write(s);
    }

    /**
    Read slot `i`.

    # Safety
    Slot `i` was written, and this thread observed that through an
    Acquire load of `len`, or of the index entry published after it.
    */
    #[inline]
    unsafe fn read(&self, i: u32) -> *const str {
        let (k, off) = Self::locate(i);
        *self.segments[k].load(AtomicOrdering::Acquire).add(off)
    }

    #[cfg(feature = "size_of")]
    fn size_of_children(&self, used: usize, context: &mut Context) {
        let mut allocated: usize = 0;
        for (k, seg) in self.segments.iter().enumerate() {
            if !seg.load(AtomicOrdering::Relaxed).is_null() {
                allocated += Self::segment_len(k);
                context
                    .add(Self::segment_len(k) * size_of::<*const str>())
                    .add_distinct_allocation();
            }
        }
        context.add_excess(allocated.saturating_sub(used) * size_of::<*const str>());
    }
}

impl Drop for SlotTable {
    fn drop(&mut self) {
        for (k, seg) in self.segments.iter_mut().enumerate() {
            let p: *mut *const str = *seg.get_mut();
            if !p.is_null() {
                // SAFETY: allocated by `alloc_segment` with this layout, freed only here
                unsafe { dealloc(p.cast::<u8>(), Self::segment_layout(k)) };
            }
        }
    }
}

/// Outcome of the lock-free first half of an insert (`UniqueStrStore::find_or_hash`).
enum Resolved {
    /// Needs no insert: the public index of the empty string, of a single
    /// ISO-8859-1 character, or of an already interned string.
    Found(u32),
    /// Not interned (yet): the index key to insert the string under.
    Missing(HashKey),
}

// The derived `Default` would bypass `new()` and produce a store with an
// empty `ascii` table and `len == 0`, violating every invariant.
impl Default for UniqueStrStore {
    fn default() -> Self {
        Self::new()
    }
}

impl UniqueStrStore {
    /// Create a new [UniqueStrStore] with a default capacity of 128 and
    /// the default arena chunk size ([ARENA_CHUNK_SIZE]).
    pub fn new() -> Self {
        Self::new_with_capacity(128, ARENA_CHUNK_SIZE)
    }

    /**
    Create a new [UniqueStrStore] sized for `capacity` strings, with string
    bytes stored in arena chunks of `chunk_size` bytes (see [StrArena];
    [ARENA_CHUNK_SIZE] is the default). A string longer than `chunk_size`
    gets an allocation of its own, so any size works; a chunk size below
    the typical string length just degrades to one allocation per string.
    `chunk_size` is clamped to `1..=1 GiB`.
    */
    pub fn new_with_capacity(capacity: usize, chunk_size: usize) -> Self {
        // Make the ISO-8859-1 codepoint Vec. Its first element
        // is always the empty string.
        let mut latin1: Vec<Box<str>> = (0..LATIN1_NUM)
            .map(|i: u32| {
                // this is safe because we stay in a safe range
                unsafe { char::from_u32_unchecked(i) }.to_string().into()
            })
            .collect();
        // replace the null string ('\0') with an empty string
        latin1[0] = EMPTY_STR.into();

        UniqueStrStore(Arc::new(StoreInner {
            store: Mutex::new(StrArena::new(chunk_size)),
            slots: SlotTable::with_capacity(capacity),
            index: DashMap::with_capacity_and_hasher(capacity, PreHashed::default()),
            #[cfg(feature = "spill")]
            spill: RwLock::new(HashMap::new()),
            ascii: latin1,
            len: AtomicU32::new(LATIN1_NUM),
        }))
    }

    /// Put this [UniqueStrStore] into an [Arc].
    pub fn shared(self) -> Arc<Self> {
        self.into()
    }

    /**
    The number of unique string slices. Includes the ISO-8859-1 codepoints.

    Acquire pairs with the Release increment in `insert_unchecked`:
    observing the new length implies the corresponding push is visible.
    */
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len.load(AtomicOrdering::Acquire) as usize
    }

    /// Always false: indices 0-255 (the ISO-8859-1 codepoints) are populated
    /// at construction and nothing is ever removed.
    #[inline]
    pub fn is_empty(&self) -> bool {
        false
    }

    /**
    Whether we already have this string slice stored.

    NOTE: this is a pure hash lookup (no content comparison, no locking),
    so a never-inserted string whose xxh3 hash collides with a stored one
    yields a false positive. `insert` does verify contents (with 64-bit
    keys; see [HashKey]). With the `spill` feature this lookup verifies
    too (one lock-free slot read and a compare), and the answer is about
    `s` itself. `doc/design/storage-architecture.md` has the collision
    policy.
    */
    #[inline]
    pub fn contains(&self, s: &str) -> bool {
        if s.is_empty() {
            return true; // empty string is always contained
        }

        // ISO-8859-1 codepoints (minus NUL) are implicitly contained. NOTE:
        // codepoints 128-255 are 2 bytes in UTF-8, hence the `<= 2` gate.
        if s.len() <= 2 && return_iso8859_1_cp(s).is_some() {
            return true;
        }

        self.find(s, hash_key(s.as_bytes())).is_some()
    }

    /**
    Get the index of a stored string slice by its content, if it exists.

    NOTE: like `contains`, this is a pure hash lookup — an xxh3 collision
    with a stored string returns that string's index instead of `None`.
    `insert` is the verified path (with 64-bit keys; see [HashKey]). With
    the `spill` feature the hit is verified and the index is that of `s`.
    */
    pub fn idx(&self, s: &str) -> Option<u32> {
        if s.is_empty() {
            return Some(0);
        }

        if s.len() <= 2 {
            if let Some(c) = return_iso8859_1_cp(s) {
                return Some(c);
            }
        }

        self.find(s, hash_key(s.as_bytes())).map(|internal| internal + LATIN1_NUM)
    }

    /**
    The internal index the index holds for `key`, the index key of `s`.
    Without the `spill` feature that is all: the caller decides whether to
    trust the hit (`contains`, `idx`) or to check it (`find_or_hash`).
    With it, the hit is compared against the stored string, read without
    any lock, and a string whose key belongs to a different one is looked
    up in the spill table.

    NOTE: the index is copied out of the DashMap guard before any slot is
    read, so no shard guard is held while `slot` might wait for an
    in-flight copy.
    */
    #[inline]
    fn find(&self, s: &str, key: HashKey) -> Option<u32> {
        let internal: u32 = self.0.index.get(&key).map(|r| *r.value())?;
        #[cfg(feature = "spill")]
        if self.slot(internal) != s {
            return self.find_spilled(s);
        }
        #[cfg(not(feature = "spill"))]
        let _ = s;
        Some(internal)
    }

    /**
    `find` for a string whose index key belongs to a different stored
    string: a 64-bit collision, so `s` is in the spill table or not stored.
    A spilled entry is published after its slot is written, so the index
    found here is always readable.
    */
    #[cfg(feature = "spill")]
    #[cold]
    #[inline(never)]
    fn find_spilled(&self, s: &str) -> Option<u32> {
        self.0.spill.read().get(s).copied()
    }

    /// Get a reference to a stored string slice by its index, if it exists.
    #[inline]
    pub fn get(&self, idx: u32) -> StringStoreResult<&str> {
        match self.resolve(idx) {
            Some(s) => Ok(s),
            // a tail call: keeps the hot path free of register saves
            None => self.get_slow(idx),
        }
    }

    #[cold]
    #[inline(never)]
    fn get_slow(&self, idx: u32) -> StringStoreResult<&str> {
        match self.resolve_past_len(idx) {
            Some(s) => Ok(s),
            None => Err(StringStoreError::oob(idx, self.len() - 1)),
        }
    }

    /**
    Resolve a public index to a pointer at the stored [str], or `None` if
    it is out of bounds. Takes no lock; every bounds-checked read path
    (`get`, `borrow_str`, `reconstruct`) is built on this.
    */
    #[inline]
    fn lookup(&self, idx: u32) -> Option<*const str> {
        self.resolve(idx).or_else(|| self.resolve_past_len(idx)).map(|s| s as *const str)
    }

    /// The fast half of `lookup`: every index below `len`. `None` for the
    /// rest, which `resolve_past_len` settles.
    #[inline]
    fn resolve(&self, idx: u32) -> Option<&str> {
        if idx < LATIN1_NUM {
            return Some(&self.0.ascii[idx as usize]);
        }
        if idx < self.0.len.load(AtomicOrdering::Acquire) {
            // SAFETY: the Acquire load of `len` shows the slot written
            return Some(unsafe { &*self.0.slots.read(idx - LATIN1_NUM) });
        }
        None
    }

    /**
    The slow half of `lookup`, for `idx >= len` as last seen. `idx == len`
    may be published and still being copied: only the mutex holder
    inserts, one string at a time, so no other index can be. Spin only
    while an insert is running; either way the mutex settles it, since any
    published index is copied before the unlock. (A free mutex seen by a
    plain load proves nothing: the insert may have finished after our
    `len` load, without us seeing its store.)
    */
    #[cold]
    #[inline(never)]
    fn resolve_past_len(&self, idx: u32) -> Option<&str> {
        if idx >= LATIN1_NUM && idx == self.0.len.load(AtomicOrdering::Acquire) {
            if self.0.store.is_locked() {
                self.await_copy(idx - LATIN1_NUM);
            } else {
                drop(self.0.store.lock());
            }
        }
        // re-check: `len` may have passed `idx` since the caller looked
        self.resolve(idx)
    }

    /**
    The string at internal index `i`, which must be one the store handed
    out (an index entry) or that a bounds check admitted. Takes no lock,
    and may briefly wait for an in-flight copy (see `await_copy`).

    The wait is a cold tail call, so the inlined fast path (every
    `StoredStr` read goes through here) needs no register saves.
    */
    #[inline]
    fn slot(&self, i: u32) -> &str {
        if i + LATIN1_NUM < self.0.len.load(AtomicOrdering::Acquire) {
            // SAFETY: the Acquire load of `len` shows the slot written
            return unsafe { &*self.0.slots.read(i) };
        }
        self.slot_in_flight(i)
    }

    /// `slot` for an index at or past `len` as last seen: published, so
    /// its copy is in flight and ends before the insert unlocks.
    #[cold]
    #[inline(never)]
    fn slot_in_flight(&self, i: u32) -> &str {
        self.await_copy(i);
        // SAFETY: `await_copy` returned, so the slot is written and observed
        unsafe { &*self.0.slots.read(i) }
    }

    /**
    Wait out an insert that may be copying internal index `i`.
    `insert_unchecked` publishes an index entry a moment before it copies
    the string, all under the store mutex, so a reader that got the index
    early spins briefly on `len`, then waits for the mutex. Returns once
    `len` passes `i` or the insert that held the mutex has finished; the
    caller re-checks `len` when the index may not have been published.
    */
    #[cold]
    #[inline(never)]
    fn await_copy(&self, i: u32) {
        for _ in 0..SLOT_WAIT_SPINS {
            if i + LATIN1_NUM < self.0.len.load(AtomicOrdering::Acquire) {
                return;
            }
            hint::spin_loop();
        }
        // the copy ends before the mutex is released
        drop(self.0.store.lock());
    }

    /**
    Get a raw pointer by index to a string slice in the store.
    Does no bounds checking apart from deciding whether to get the pointer
    from the ISO-8859-1 range Vec, or from the slot table.

    This is safe because we're returning a pointer to string bytes inside an
    arena chunk, which never move and are freed only with the store.
    */
    #[inline]
    unsafe fn get_str_ptr(&self, idx: u32) -> *const str {
        // ISO-8859-1 range
        if idx < LATIN1_NUM {
            self.0.ascii[idx as usize].as_ref() as *const str
        } else {
            self.slot(idx - LATIN1_NUM) as *const str
        }
    }

    /**
    Borrow a raw reference to a stored [str]. For a safe alternative, use `get`.

    # Safety
    Calling this method with an out-of-bounds index will panic. Callers
    must uphold the append-only contract (see
    `doc/design/unsafe-pointers.md`).
    */
    #[inline]
    pub unsafe fn borrow_str(&self, idx: u32) -> &str {
        match self.lookup(idx) {
            Some(ptr) => &*ptr,
            None => panic!("Store index {idx} out of bounds (max: {})", self.len() - 1),
        }
    }

    /**
    Get a pointer to a stored string slice.

    WARNING: THIS IS AN UNSAFE FN AND SHOULD BE USED WITH CAUTION.
    NO BOUNDS CHECKING IS PERFORMED

    # Safety
    `idx` must be in bounds (`idx < self.len()`) — no bounds checking is
    performed. The pointer is only valid as long as the store is alive, but
    this is not enforced; the lifetime is the responsibility of the user.
    */
    pub unsafe fn get_ptr(&self, idx: u32) -> StoredStrPtr {
        StoredStrPtr(self.get_str_ptr(idx))
    }

    /**
    Insert a new string foregoing the first index check before taking the
    store mutex. `key` must be the xxh3 hash of `s` (computed by the caller,
    so the fast path and this slow path hash only once between them).

    We still must check again after acquiring the mutex, as another
    thread might have gone behind our back in the meantime.
    */
    fn insert_unchecked(&self, s: &str, key: HashKey) -> StringStoreResult<u32> {
        let mut arena = self.0.store.lock();
        self.insert_locked(&mut arena, s, key)
    }

    /**
    The body of `insert_unchecked`, run by a caller that already holds the
    store mutex (`arena` is its guarded contents) - so that a batch can
    insert all of its strings under one lock hold. Each call completes a
    whole insert, `len` store included, before it returns: a later string
    of the same batch may be a duplicate of this one, and its recheck then
    reads this slot, which must already be below `len` (a slot at or past
    `len` must never be read under the mutex).
    */
    fn insert_locked(&self, arena: &mut StrArena, s: &str, key: HashKey) -> StringStoreResult<u32> {
        // only the mutex holder moves `len`, so this is stable until we unlock
        let len: usize = (self.0.len.load(AtomicOrdering::Relaxed) - LATIN1_NUM) as usize;

        /*
        Refuse inserts that would overflow the u32 public index space.
        Public index = internal index + LATIN1_NUM, and the public length
        counter `len` is itself a u32, so the store can hold at most
        MAX_USER_STRINGS user-inserted strings: the last one lands at
        public index u32::MAX - 1 and pushes `len` to exactly u32::MAX.
        (Allowing one more would wrap `len` to 0.)
        */
        if len >= MAX_USER_STRINGS {
            return Err(StringStoreError::StoreFull);
        }

        // next free index
        let idx: u32 = len as u32;

        /*
        Do everything that can fail (a new chunk, a new slot segment)
        before the entry is published below. From then on nothing may
        unwind until the slot is written.
        */
        arena.reserve(s.len());
        // SAFETY: we hold the store mutex
        unsafe { self.0.slots.ensure(idx) };

        // atomic recheck: another thread may have interned this hash since
        // the caller's lookup
        match self.0.index.entry(key) {
            Entry::Vacant(vacant) => {
                /*
                Publish first, then copy. A reader that finds the entry
                before `write_slot` releases `len` past it waits in
                `await_copy`, at most until we unlock. (Copying first and
                publishing last needs no waiting, but measured ~25 % slower
                on fresh inserts; see `doc/design/concurrency.md`.)
                */
                vacant.insert(idx);
                self.write_slot(arena, idx, s);
                Ok(idx + LATIN1_NUM)
            }
            Entry::Occupied(hit) => {
                // this hash is interned: by someone else who got here first
                // with the same string, or by a different string (a collision)
                let indexed: u32 = *hit.get();
                drop(hit);
                #[cfg(feature = "spill")]
                if self.slot(indexed) != s {
                    return Ok(self.insert_spilled(arena, idx, s) + LATIN1_NUM);
                }
                #[cfg(not(any(feature = "spill", feature = "xxh128")))]
                verify_hit(self.slot(indexed), indexed, s);
                Ok(indexed + LATIN1_NUM)
            }
        }
    }

    /**
    The insert of a string whose index key belongs to a different stored
    string, by a caller holding the store mutex with slot `idx` reserved
    (`insert_locked`). Returns the internal index of `s`: an earlier
    spilled copy, or `idx`, now written.

    Here the copy comes first and the entry last, so a reader never meets
    a spilled index in flight. The table's room is reserved before the
    slot is written: nothing after `write_slot` can fail, so no string is
    ever stored without a way to find it.
    */
    #[cfg(feature = "spill")]
    #[cold]
    #[inline(never)]
    fn insert_spilled(&self, arena: &mut StrArena, idx: u32, s: &str) -> u32 {
        let mut spill = self.0.spill.write();
        if let Some(&found) = spill.get(s) {
            return found;
        }
        spill.reserve(1);
        let ptr: *const str = self.write_slot(arena, idx, s);
        spill.insert(Spilled(ptr), idx);
        idx
    }

    /// Copy `s` into the arena, write slot `idx`, and release `len` past
    /// it. Returns the pointer to the copy.
    #[inline]
    fn write_slot(&self, arena: &mut StrArena, idx: u32, s: &str) -> *const str {
        let ptr: *const str = arena.push(s);
        // SAFETY: mutex held by our caller, `ensure(idx)` ran, slot is fresh
        unsafe { self.0.slots.write(idx, ptr) };
        self.0.len.store(idx + LATIN1_NUM + 1, AtomicOrdering::Release);
        ptr
    }

    /// Core insert logic shared by `insert` and `try_insert`. Borrows only —
    /// the already-interned case (the hot path) allocates nothing.
    fn insert_internal(&self, s: &str) -> StringStoreResult<u32> {
        match self.find_or_hash(s) {
            Resolved::Found(idx) => Ok(idx),
            Resolved::Missing(key) => self.insert_unchecked(s, key),
        }
    }

    /**
    The lock-free first half of every insert: resolve `s` if it needs no
    insert, or else hash it for the locked second half (which rechecks the
    index, see `insert_locked`), so each string is hashed only once.
    */
    #[inline]
    fn find_or_hash(&self, s: &str) -> Resolved {
        if s.is_empty() {
            return Resolved::Found(0);
        }

        if s.len() <= 2 {
            if let Some(c) = return_iso8859_1_cp(s) {
                return Resolved::Found(c); // ISO-8859-1 code point
            }
        }

        // for non-ASCII or multi-character strings
        let key: HashKey = hash_key(s.as_bytes());
        match self.find(s, key) {
            Some(internal) => {
                /*
                Plain 64-bit keys: verify the hit against the stored
                string, read without any lock. `spill`: `find` has
                verified it. `xxh128`: the hash is trusted and the slot is
                not read at all.
                */
                #[cfg(not(any(feature = "spill", feature = "xxh128")))]
                verify_hit(self.slot(internal), internal, s);
                Resolved::Found(internal + LATIN1_NUM)
            }
            None => Resolved::Missing(key),
        }
    }

    /**
    Insert a new string (slice), if it doesn't already exist.
    Returns the index in either case.

    On a hash hit the existing string's contents are compared against `s`;
    a mismatch means a genuine xxh3 collision, which the hash-keyed index
    cannot represent, and results in a panic. With the `spill` feature `s`
    is instead stored like any other string, findable through a side
    table. With the `xxh128` feature the key is 128 bits wide and the
    comparison is skipped; see [HashKey] and
    `doc/design/storage-architecture.md` for the collision policy.

    Panics when the store is full (the u32 index space is exhausted) —
    use `try_insert` for a `Result`-returning alternative.
    */
    pub fn insert<T>(&self, s: T) -> u32
    where
        T: AsRef<str>,
    {
        match self.insert_internal(s.as_ref()) {
            Ok(idx) => idx,
            Err(e) => panic!("UniqueStrStore::insert failed: {e}"),
        }
    }

    /**
    Like `insert`, but returns [StringStoreError::StoreFull] instead of
    panicking when the u32 index space is exhausted.

    NOTE: a genuine hash collision (64-bit keys) still panics — it signals
    that the store cannot represent the string at all, which no caller can
    meaningfully recover from. Not so with the `spill` feature, where a
    collision is not an error at all. See
    `doc/design/storage-architecture.md`.
    */
    pub fn try_insert<T>(&self, s: T) -> StringStoreResult<u32>
    where
        T: AsRef<str>,
    {
        self.insert_internal(s.as_ref())
    }

    /**
    Insert a batch of strings; returns their indices in input order.

    Same result as calling `insert` on each string in turn (duplicates
    within the batch get one index, the first occurrence inserting it),
    but the store mutex is taken **at most once** for the whole batch
    instead of once per new string. Strings that need no insert (already
    interned, empty, single ISO-8859-1 characters) are resolved lock-free
    first, as in `insert`; a batch of those only never takes the lock.

    Meant for bulk producers with many new strings, e.g. a parallel
    directory walker interning file names: with every worker taking the
    mutex per string, the handoffs dominate once the per-string work is
    small. The cost is a longer hold: a reader that has to wait out an
    in-flight index (see `doc/design/concurrency.md`) may wait for the
    rest of the batch, and so may other writers. Keep batches moderate
    (tens to a few hundred strings).

    Panics when the store is full, and on a genuine hash collision (64-bit
    keys without the `spill` feature), like `insert`. See
    `try_insert_many` for a non-panicking alternative to the former.
    */
    pub fn insert_many<T>(&self, strs: &[T]) -> Vec<u32>
    where
        T: AsRef<str>,
    {
        match self.try_insert_many(strs) {
            Ok(indices) => indices,
            Err(e) => panic!("UniqueStrStore::insert_many failed: {e}"),
        }
    }

    /**
    Like `insert_many`, but returns [StringStoreError::StoreFull] instead of
    panicking when the u32 index space runs out. The strings of the batch
    inserted before the one that did not fit stay inserted.
    */
    pub fn try_insert_many<T>(&self, strs: &[T]) -> StringStoreResult<Vec<u32>>
    where
        T: AsRef<str>,
    {
        let mut indices: Vec<u32> = Vec::with_capacity(strs.len());
        // (position in `strs`, index key) of the strings that need an insert
        let mut missing: Vec<(usize, HashKey)> = Vec::new();
        for (pos, s) in strs.iter().enumerate() {
            match self.find_or_hash(s.as_ref()) {
                Resolved::Found(idx) => indices.push(idx),
                Resolved::Missing(key) => {
                    indices.push(0); // placeholder, filled in below
                    missing.push((pos, key));
                }
            }
        }
        if !missing.is_empty() {
            let mut arena = self.0.store.lock();
            for (pos, key) in missing {
                indices[pos] = self.insert_locked(&mut arena, strs[pos].as_ref(), key)?;
            }
        }
        Ok(indices)
    }

    /// The [StoredStr] reference of a stored string slice, if it exists.
    #[inline]
    pub fn get_ref(&'_ self, s: &str) -> Option<StoredStr<'_>> {
        self.idx(s).map(|idx: u32| StoredStr(idx, self))
    }

    /**
    Insert a new string (slice) and return its [StoredStr] reference.

    If the string (slice) already exists, return its reference instead.
    */
    pub fn insert_or_get<T>(&'_ self, s: T) -> StoredStr<'_>
    where
        T: AsRef<str>,
    {
        /*
        Delegating to `insert` gets us the content check for free and
        avoids the previous contains() -> insert_unchecked() -> get_ref()
        dance (which cloned the string and skipped verification when the
        hash was already present).
        */
        StoredStr(self.insert(s), self)
    }

    /// Store the parts and return their indices.
    fn store_parts(&self, s: &str, delim: &str) -> Vec<u32> {
        let mut result: Vec<u32> = Vec::new();
        let parts: Split<&str> = s.split(delim);
        for part in parts {
            if part.is_empty() {
                // empty string here means one of the following:
                // - 2 contiguous delimiters
                // - delimiter at the start or end of the string
                result.push(0);
            } else {
                result.push(self.insert(part));
            }
        }
        result
    }

    /**
    Splits a string by a delimiter, stores each part and the delimiter,
    and returns a [Vec] of part indices in the same order, plus the delimiter
    index separately.

    The index 0 (empty string) in the returned Vec means:
    - at start/end: delimiter found at start/end of the string
    - elsewhere: 2 contiguous delimiters (or more with subsequent zero indices)
    */
    pub fn split_and_store(&self, s: &str, delim: &str) -> (Vec<u32>, u32) {
        if s.is_empty() {
            // special case: empty string
            return (vec![0], self.insert(delim));
        }

        // Store the delimiter first
        let delim_idx: u32 = match delim.is_empty() {
            true => 0,
            false => self.insert(delim),
        };

        (self.store_parts(s, delim), delim_idx)
    }

    /**
    Splits a given string into multiple parts based on multiple delimiters
    and stores each part, returning their indices in the storage, along with
    the storage indices of the provided delimiters.

    First, the delimiters provided in `delims` are stored, then the string
    `s` is split based on these delimiters by the byte-class scanner (see
    `doc/design/tokenization.md`) and each part is stored and its index
    returned. The parts are interned straight from slices of `s`, and a
    delimiter token reuses the index its delimiter got above; no
    intermediate [Token]s are allocated.

    ## Arguments
    * `s` - a string slice to be atomized
    * `delims` - string slices, based on which `s` shall be split
    * `force_regex` - **ignored.** It used to select between a linear and a
      regex-based tokenizer; there is one scanner now and it outperforms
      both at every input size measured. The parameter is retained so the
      signature stays stable.

    ## Returns
    A tuple of two [Vec]s:
    - first one contains the indices of the parts of `s` (including delims!)
    - second one contains the indices of the delimiters themselves

    ## Special Cases
    - If `s` is empty, index `0` is returned, along with the delimiter indices.
    - If `delims` is empty, the function returns a Vec of the index of `s`
      itself (assuming `s` is not empty), and an empty Vec for delimiters.

    Matching is leftmost-first with the earliest delimiter in `delims`
    winning at a given position, exactly like `tokenize`.
    */
    pub fn split_and_store_multi(
        &self,
        s: &str,
        delims: &[&str],
        force_regex: Option<bool>,
    ) -> (Vec<u32>, Vec<u32>) {
        let _ = force_regex; // see the doc comment: no-op since unification
        let mut result: Vec<u32> = vec![];
        let mut delim_indices: Vec<u32> = vec![];

        if !delims.is_empty() {
            // store the delimiters first
            for delim in delims {
                if delim.is_empty() {
                    delim_indices.push(0);
                } else {
                    delim_indices.push(self.insert(*delim));
                }
            }
        }

        if s.is_empty() {
            // special case: empty string
            return (vec![0], delim_indices);
        } else if delims.is_empty() {
            // special case: no delimiters
            return (vec![self.insert(s)], vec![]);
        }

        // a delimiter token is exactly `delims[d]`, already interned above
        scan_tokens(s, delims, |token: &str, delim: Option<usize>| {
            result.push(match delim {
                Some(d) => delim_indices[d],
                None => self.insert(token),
            })
        });

        (result, delim_indices)
    }

    /**
    Insert a new string (which can be coerced into a [Path]) and return
    a [Vec] of parts' indices. The delimiter is assumed to be a '/'.

    NOTE: the path will be normalized before storing, hence the result may
    not be the same as the input if it contains relative paths, escape
    sequences or control characters.

    NOTE: non-unicode sequences will be replaced with the replacement
    character [`U+FFFD REPLACEMENT CHARACTER`][U+FFFD].

    NOTE: if `index[0] == 0` && `index.len() > 1`, it means that the path is
    absolute and starts with "delimiter", in this case the forward slash.
    Especially, for the root path ('/'), the resultant Vec is `[0, 0]`.

    [U+FFFD]: core::char::REPLACEMENT_CHARACTER
    */
    pub fn store_path<P>(&self, s: P) -> Vec<u32>
    where
        P: AsRef<Path>,
    {
        let s: PathBuf = normalize_path(s, false);
        if s.as_os_str().is_empty() {
            return [0].into();
        }
        // we can unwrap safely, as the path is guaranteed to be valid
        self.store_parts(s.to_str().unwrap(), PATH_SEP)
    }

    /**
    Reconstruct a string from stored parts' and delimiter indices.
    Returns an error if any index is out of bounds.

    The same effect can be achieved by something like:
    ```ignore
    let built: String = indices
        .iter()
        .map(|&idx| store.get(idx).unwrap())
        .collect::<Vec<&str>>()
        .join(store.get(delim).unwrap());
    */
    pub fn reconstruct(&self, indices: &[u32], delim: u32) -> StringStoreResult<String> {
        let parts_num: usize = indices.len();
        // special case: empty string
        if parts_num == 0 || (parts_num == 1 && indices[0] == 0) {
            return Ok(EMPTY_STR.to_string());
        } else if parts_num > u32::MAX as usize {
            return Err(StringStoreError::ReconstructionTooLarge {
                requested: parts_num,
                max: u32::MAX as usize,
            });
        }

        // delimiter check
        let Some(delim_ptr) = self.lookup(delim) else {
            return Err(StringStoreError::IndexOutOfBounds {
                idx: delim,
                max: self.len() - 1,
            });
        };
        // SAFETY: `lookup` only returns pointers to stored strings
        let delim_str: &str = unsafe { &*delim_ptr };

        /*
        Validate every index and size the output in one pass, so the
        build pass below never reallocates. No lock: the store only grows,
        so an index valid here is still valid below. Index 0 is the empty
        string, so it needs no special casing here or below.
        */
        let mut total: usize = delim_str.len() * (parts_num - 1);
        for (i, &idx) in indices.iter().enumerate() {
            match self.lookup(idx) {
                Some(part) => total += unsafe { &*part }.len(),
                // `max` is the highest valid index, like `IndexOutOfBounds`
                None => return Err(StringStoreError::reconstruction(idx, i, self.len() as u32 - 1)),
            }
        }

        // construct the string
        let mut result: String = String::with_capacity(total);
        for (i, &idx) in indices.iter().enumerate() {
            let part: *const str = self.lookup(idx).expect("validated above");
            result.push_str(unsafe { &*part });
            if i < parts_num - 1 {
                // no delimiter after the last part
                result.push_str(delim_str);
            }
        }

        Ok(result)
    }

    /**
    Validate the contents of the store and index.

    ### Release mode
    Returns a list of errors if any are found.

    ### Debug mode
    Panics with the error list if any are found.
    */
    pub fn validate_contents(&self) -> Result<(), Vec<String>> {
        // the mutex keeps inserts out, so `len` and the index hold still
        let _arena = self.0.store.lock();
        let len: usize = self.len();
        let l_store: usize = len - LATIN1_NUM as usize;
        let mut errs: Vec<String> = Vec::new();

        // every stored string is in the index or, its key taken, in the spill
        #[cfg(feature = "spill")]
        let spill = self.0.spill.read();
        #[cfg(feature = "spill")]
        let l_spill: usize = spill.len();
        #[cfg(not(feature = "spill"))]
        let l_spill: usize = 0;
        let l_index: usize = self.0.index.len();
        if l_store != l_index + l_spill {
            errs.push(format!(
                "stored strings ({l_store}) != index.len() ({l_index}) + spilled ({l_spill})"
            ));
        };

        // a slot by internal index, or None past the stored length
        // SAFETY: every slot below `len` is written; the mutex orders us after it
        let stored = |sid: usize| -> Option<&str> {
            (sid < l_store).then(|| unsafe { &*self.0.slots.read(sid as u32) })
        };

        // Check that each store entry has a corresponding index.
        for sid in 0..l_store {
            let s: &str = stored(sid).expect("below the stored length");
            let key: HashKey = hash_key(s.as_bytes());
            match self.0.index.get(&key).map(|r| *r.value()) {
                None => errs.push(format!("missing hash: 0x{key:x} (str_id: {sid}, str: '{s}')")),
                // the key belongs to a different string: this one was spilled
                #[cfg(feature = "spill")]
                Some(found)
                    if found != sid as u32
                        && stored(found as usize).is_some_and(|other| other != s)
                        && spill.get(s) == Some(&(sid as u32)) => {}
                Some(found) if found != sid as u32 => {
                    // a corrupt index value may also be out of bounds; this
                    // must be reported, not panic the validation itself
                    let other: &str = stored(found as usize).unwrap_or("<out of bounds>");
                    errs.push(format!(
                        "index mismatch for str_id {sid} ('{s}'): hash 0x{key:x} -> {found} ('{other}')"
                    ));
                }
                Some(_) => {}
            }
        }

        // Check that each index is valid wrt. the store.
        for itm in self.0.index.iter() {
            let (key, sid) = itm.pair();
            let s: &str = match stored(*sid as usize) {
                Some(s) => s,
                None => {
                    errs.push(format!("index out of bounds: {sid} >= {l_store} (hash: 0x{key:x})"));
                    continue;
                }
            };
            let csum: HashKey = hash_key(s.as_bytes());
            if csum != *key {
                errs.push(format!(
                    "hash mismatch for '{s}' (stored: 0x{key:x}, calculated: 0x{csum:x})"
                ));
            }
        }

        // Check that each spilled string is the one in its slot.
        #[cfg(feature = "spill")]
        for (key, sid) in spill.iter() {
            match stored(*sid as usize) {
                Some(s) if ptr::eq(s, key.0) => {}
                Some(s) => errs.push(format!(
                    "spilled '{}' -> {sid}, which holds '{s}'",
                    key.as_str()
                )),
                None => errs.push(format!("spilled index out of bounds: {sid} >= {l_store}")),
            }
        }

        #[cfg(debug_assertions)]
        if !errs.is_empty() {
            panic!("UniqueStrStore validation failed:\n{}", errs.join("\n"));
        }

        if !errs.is_empty() {
            return Err(errs);
        }
        Ok(())
    }
}

// We have to implement our own since `size_of::SizeOf` does not support
// `Mutex` nor `DashMap`.
#[cfg(feature = "size_of")]
impl SizeOf for UniqueStrStore {
    fn size_of_children(&self, context: &mut Context) {
        self.0.store.lock().size_of_children(context);
        self.0.slots.size_of_children(self.len() - LATIN1_NUM as usize, context);
        self.0.ascii.size_of_children(context);

        if self.0.index.capacity() > 0 {
            // key + value + RwLock
            let entry: usize = size_of::<HashKey>() + size_of::<u32>() + 8;
            let used: usize = entry * self.0.index.len();
            let total: usize = entry * self.0.index.capacity();
            context
                .add(used)
                .add_excess(total - used)
                .add_distinct_allocation();

            self.0.index.iter().for_each(|itm| {
                itm.key().size_of_children(context);
                itm.value().size_of_children(context);
            });
        };

        self.0.index.hasher().size_of_children(context);

        #[cfg(feature = "spill")]
        {
            let spill = self.0.spill.read();
            if spill.capacity() > 0 {
                // fat pointer + value, padded, + hashbrown's control byte
                let entry: usize = size_of::<(Spilled, u32)>() + 1;
                let used: usize = entry * spill.len();
                context
                    .add(used)
                    .add_excess(entry * spill.capacity() - used)
                    .add_distinct_allocation();
            }
        }
    }
}

/* ######################################################################### */

/**
Pointer to a string slice living in a [UniqueStrStore]. This is the return
type of [StoredStr::as_ptr].

NOTE: this pointer is only valid as long as the store is alive. The lifetime
is not enforced, as the store is expected to outlive any references to its
contents. This is the responsibility of the user of this struct to enforce.
*/
#[derive(Clone, Eq)]
pub struct StoredStrPtr(*const str);

impl StoredStrPtr {
    #[inline]
    pub fn as_str(&self) -> &str {
        unsafe { &*self.0 }
    }
}

/* --------------------------------- */

impl AsRef<str> for StoredStrPtr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Deref for StoredStrPtr {
    type Target = *const str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/* --------------------------------- */

/**
Equality is by *content*, consistent with `Ord` and `Hash` (the previously
derived impl compared pointer address + length, which disagreed with
`cmp() == Equal` for equal strings living in two different stores).
Within one store interning guarantees equal content <=> equal pointer,
so the pointer comparison is a cheap fast path, not a semantic.
*/
impl PartialEq for StoredStrPtr {
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self.0, other.0) || self.as_str() == other.as_str()
    }
}

impl PartialOrd for StoredStrPtr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StoredStrPtr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for StoredStrPtr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

/* --------------------------------- */

impl Debug for StoredStrPtr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "StoredStrPtr({:?} -> {:?})", self.0, self.as_str())
    }
}

impl Display for StoredStrPtr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/* --------------------------------- */

impl PartialEq<StoredStrPtr> for &str {
    fn eq(&self, other: &StoredStrPtr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<&str> for StoredStrPtr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/* --------------------------------- */

/**
Convert a [StoredStrPtr] into a plain string slice.

<b style="color:red">WARNING: the target lifetime `'a` is completely
unconstrained.</b> Safe code can use this impl to conjure a `&'static str`
(or any other lifetime) with no compile-time tie to the originating
[UniqueStrStore]. This is intentional: the store is meant to live for the
remainder of the program (effectively `'static`), so the pointer is assumed
to never dangle. If your store is **not** program-lifetime, do not use this
conversion — the resulting reference can outlive the storage, and using it
after the store is dropped is undefined behavior.
*/
impl<'a> From<StoredStrPtr> for &'a str {
    fn from(v: StoredStrPtr) -> &'a str {
        unsafe { &*v.0 }
    }
}

/* ######################################################################### */

/**
A reference (index) to a stored string slice in a [UniqueStrStore].

This is a self-contained version which has a reference back to the store,
which allows it to be used in place of a "normal" string slice.
*/
#[derive(Clone)]
pub struct StoredStr<'a>(u32, &'a UniqueStrStore);

impl<'a> StoredStr<'a> {
    /**
    Safe to call without a bounds check: a [StoredStr] can only be built
    from an index the store handed out (`get_ref` / `insert_or_get`), and
    the store is append-only, so the slot exists for as long as `'a`.
    Skipping the check saves a redundant length compare on every deref.
    */
    #[inline]
    fn reference(&self) -> &str {
        unsafe { &*self.1.get_str_ptr(self.0) }
    }

    #[inline]
    pub fn as_ptr(&self) -> StoredStrPtr {
        StoredStrPtr(unsafe { (*self.1).get_str_ptr(self.0) })
    }

    /// Get the index of the stored string slice.
    #[inline]
    pub fn idx(&self) -> u32 {
        self.0
    }

    /// Get the reference to the [UniqueStrStore] that contains this string.
    pub fn store(&self) -> &UniqueStrStore {
        self.1
    }

    pub fn cloned(&self) -> String {
        self.reference().to_string()
    }
}

/* --------------------------------- */

impl<'a> AsRef<str> for StoredStr<'a> {
    #[inline]
    fn as_ref(&self) -> &str {
        self.reference()
    }
}

impl<'a> Deref for StoredStr<'a> {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.reference()
    }
}

/* --------------------------------- */

impl<'a> Eq for StoredStr<'a> {}

impl<'a> PartialEq for StoredStr<'a> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        /*
        Same underlying store: interning guarantees equal content <=>
        equal index, so the indices decide without touching the lock.
        Two clones of one store share the `Arc`, hence `Arc::ptr_eq`
        rather than comparing the `&UniqueStrStore` addresses.
        */
        if Arc::ptr_eq(&self.1 .0, &other.1 .0) {
            return self.0 == other.0;
        }
        self.reference() == other.reference()
    }
}

impl<'a> PartialOrd for StoredStr<'a> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a> Ord for StoredStr<'a> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.reference().cmp(other.reference())
    }
}

impl<'a> Hash for StoredStr<'a> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.reference().hash(state)
    }
}

/* --------------------------------- */

impl<'a> Debug for StoredStr<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "StoredStr({}: {:?})", self.0, self.reference())
    }
}

impl<'a> Display for StoredStr<'a> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reference())
    }
}

/* --------------------------------- */

impl<'a> PartialEq<StoredStr<'a>> for &str {
    #[inline]
    fn eq(&self, other: &StoredStr) -> bool {
        *self == other.reference()
    }
}

impl<'a> PartialEq<&str> for StoredStr<'a> {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.reference() == *other
    }
}

/* --------------------------------- */

// Implement `From` for converting `StoredStr` into `u32`.
impl<'a> From<StoredStr<'a>> for u32 {
    #[inline]
    fn from(v: StoredStr) -> u32 {
        v.0
    }
}

impl<'a> From<StoredStr<'a>> for &'a str {
    #[inline]
    fn from(v: StoredStr<'a>) -> &'a str {
        // see `reference` for why the unchecked lookup is sound
        unsafe { &*v.1.get_str_ptr(v.0) }
    }
}

/* ########################## UTILITY FUNCTIONS ############################ */

/// Hash string bytes into the index key; see [HashKey].
#[cfg(not(feature = "xxh128"))]
#[inline]
fn hash_key(bytes: &[u8]) -> HashKey {
    hash_bytes(bytes)
}

/// Hash string bytes into the index key; see [HashKey].
#[cfg(feature = "xxh128")]
#[inline]
fn hash_key(bytes: &[u8]) -> HashKey {
    xxh3_128(bytes)
}

/**
Confirm that the store slot a hash lookup returned really holds `s`.
With 64-bit keys a hit may be a genuine collision, which the hash-keyed
index cannot represent, so a mismatch panics. Not compiled with the
`xxh128` feature: there the hash is trusted, which is exactly what makes
the duplicate-insert path lock-free. Nor with `spill`, where `find` does
the compare and a mismatch is a string to store.
*/
#[cfg(not(any(feature = "spill", feature = "xxh128")))]
#[inline]
fn verify_hit(stored: &str, internal: u32, s: &str) {
    if stored != s {
        collision_panic(stored, s, internal);
    }
}

/**
A genuine xxh3 collision between two distinct strings. The index is keyed
by hash alone, so the store cannot represent both — and silently returning
the other string's index would corrupt every downstream user.
*/
#[cfg(not(any(feature = "spill", feature = "xxh128")))]
#[cold]
#[inline(never)]
fn collision_panic(stored: &str, new: &str, internal: u32) -> ! {
    panic!(
        "xxh3 hash collision: new string '{new}' hashes identically to stored \
         string '{stored}' (internal index {internal}); UniqueStrStore cannot \
         represent both"
    );
}

/**
Check whether a string consists of exactly one ISO-8859-1 codepoint,
and if so, return it. Otherwise (incl. empty string), return None.
Note: codepoints 128-255 are *two* bytes in UTF-8, so callers must not
pre-filter on byte length == 1.

NUL (`'\0'`, codepoint 0) is deliberately excluded: index 0 holds the
empty string, not NUL, so a NUL string must go through the regular
hash-indexed path like any other content.
*/
#[inline]
fn return_iso8859_1_cp(s: &str) -> Option<u32> {
    let mut chars = s.chars();
    let c: u32 = chars.next()? as u32;
    if c != 0 && c < LATIN1_NUM && chars.next().is_none() {
        return Some(c);
    }
    None
}

/* ############################# ERROR HANDLING ############################ */

/// Error type for string store operations.
#[derive(Debug, Clone, PartialEq)]
pub enum StringStoreError {
    /// Index out of bounds error. Contains the invalid index and max index.
    IndexOutOfBounds { idx: u32, max: usize },
    /// Error when the store has reached its maximum capacity (u32::MAX).
    StoreFull,
    /// Error when attempting to reconstruct a string with invalid parts.
    /// Contains the offending index, its position in the input slice,
    /// and the highest valid index.
    InvalidReconstruction { idx: u32, pos: usize, max: u32 },
    /// Error when string reconstruction would exceed the maximum allowed size.
    ReconstructionTooLarge { requested: usize, max: usize },
    /// Error when a string contains invalid UTF-8 sequences.
    InvalidUtf8(String),
    /// Error when path contains invalid characters or sequences.
    InvalidPath(String),
    /// Error when delimiter is invalid (e.g., empty when not allowed).
    InvalidDelimiter(String),
    /// Internal error, used when invariants are violated. Should never happen normally.
    InternalError(String),
}

impl Error for StringStoreError {}

impl Display for StringStoreError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::IndexOutOfBounds { idx, max } => {
                write!(f, "index {idx} out of bounds (max: {max})")
            }
            Self::StoreFull => write!(f, "string store has reached maximum capacity"),
            Self::InvalidReconstruction { idx, pos, max } => {
                write!(f, "invalid index {idx} at position {pos} (max: {max})")
            }
            Self::ReconstructionTooLarge { requested, max } => {
                write!(f, "too many indexes to reconstruct (requested: {requested}, max: {max})")
            }
            Self::InvalidUtf8(info) => write!(f, "invalid UTF-8 sequence: {info}"),
            Self::InvalidPath(info) => write!(f, "invalid path: {info}"),
            Self::InvalidDelimiter(info) => write!(f, "invalid delimiter: {info}"),
            Self::InternalError(info) => write!(f, "internal error: {info}"),
        }
    }
}

/// Type alias for Result with StringStoreError.
pub type StringStoreResult<T> = Result<T, StringStoreError>;

// Helper methods for creating errors
impl StringStoreError {
    /// Create a new IndexOutOfBounds error.
    pub fn oob(idx: u32, max: usize) -> Self {
        Self::IndexOutOfBounds { idx, max }
    }

    /// Create a new InvalidReconstruction error.
    pub fn reconstruction(idx: u32, pos: usize, max: u32) -> Self {
        Self::InvalidReconstruction { idx, pos, max }
    }

    /// Create a new InvalidPath error with details.
    pub fn path<S: Into<String>>(info: S) -> Self {
        Self::InvalidPath(info.into())
    }

    /// Create a new InvalidDelimiter error with details.
    pub fn delimiter<S: Into<String>>(info: S) -> Self {
        Self::InvalidDelimiter(info.into())
    }

    /// Create a new InternalError with details.
    pub fn internal_error<S: Into<String>>(info: S) -> Self {
        Self::InternalError(info.into())
    }
}

/* ################################ TESTS ################################## */

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        hint,
        panic::{catch_unwind, AssertUnwindSafe},
        thread,
    };

    const HELLO: &str = "Hello, world!";
    const CONC_S_NUM: usize = 100_000;
    const CONC_T_NUM: usize = 10;
    /// Two strings with the same `custom_xxh3::hash_bytes` digest
    /// (0xbcb713231ec2795e), from a birthday search over 16-digit hex names.
    #[cfg(not(feature = "xxh128"))]
    const COLLIDING: [&str; 2] = ["3403b6f9a0b482d8", "b4ddc43c1fea5cee"];

    #[test]
    fn test_latin1_two_byte_chars() {
        /*
        Codepoints 128-255 are 2 bytes in UTF-8. They used to bypass the
        ISO-8859-1 fast path (gated on byte length == 1) and get interned
        a second time at an index >= LATIN1_NUM.
        */
        let store: UniqueStrStore = UniqueStrStore::new();

        for cp in 1..LATIN1_NUM {
            let s: String = char::from_u32(cp).unwrap().to_string();
            assert!(store.contains(&s), "contains('{s}') should be true (cp {cp})");
            assert_eq!(store.idx(&s), Some(cp), "idx('{s}') should be {cp}");
            assert_eq!(store.insert(&s), cp, "insert('{s}') should return {cp}");
        }
        assert_eq!(store.len(), LATIN1_NUM as usize, "no duplicates should be stored");

        // 2-char strings (same byte length as a 2-byte char) still intern normally.
        let idx: u32 = store.insert("ab");
        assert_eq!(idx, LATIN1_NUM);
        assert_eq!(store.get(idx).unwrap(), "ab");

        // Single chars beyond Latin-1 also intern normally.
        let idx: u32 = store.insert("€");
        assert_eq!(store.get(idx).unwrap(), "€");
    }

    #[test]
    fn test_arena_chunk_boundaries_and_oversized() {
        /*
        Tiny chunks so strings straddle many chunk boundaries, plus strings
        longer than a chunk, which get a dedicated allocation. Pointers
        handed out before the arena grew must stay valid and identical.
        Under Miri this also checks that appending to a chunk does not
        invalidate the strings already in it.
        */
        let store: UniqueStrStore = UniqueStrStore::new_with_capacity(8, 16);
        let strs: Vec<String> = (0..500).map(|i| format!("s{i}-{}", "x".repeat(i % 40))).collect();
        let ids: Vec<u32> = strs.iter().map(|s| store.insert(s)).collect();
        let early: StoredStrPtr = unsafe { store.get_ptr(ids[0]) };
        let early_ref: &str = store.get(ids[0]).unwrap();

        for (s, &id) in strs.iter().zip(&ids) {
            assert_eq!(store.get(id).unwrap(), s);
            assert_eq!(store.insert(s), id, "re-insert must dedup");
        }
        assert_eq!(store.len(), LATIN1_NUM as usize + strs.len());
        assert_eq!(early.as_str(), strs[0]);
        assert!(ptr::eq(early.as_str(), store.get(ids[0]).unwrap()), "pointer moved");
        assert!(ptr::eq(early_ref, store.get(ids[0]).unwrap()), "reference moved");

        // a string longer than any chunk, followed by more small ones
        let big: String = "y".repeat(10_000);
        let big_id: u32 = store.insert(&big);
        let after: u32 = store.insert("after-the-big-one");
        assert_eq!(store.get(big_id).unwrap(), big);
        assert_eq!(store.get(after).unwrap(), "after-the-big-one");
        assert_eq!(store.insert(&big), big_id);
        store.validate_contents().ok();
    }

    #[test]
    fn test_failed_append_publishes_nothing() {
        /*
        The index entry is published before the push, and the chunk used
        to be allocated inside the push. A panic there (here a chunk that
        cannot be sized) left an entry pointing at a missing slot, and a
        safe `get_ref` then read out of bounds. The chunk size is set past
        the constructor's clamp to force the panic.
        */
        let store: UniqueStrStore = UniqueStrStore::new();
        store.0.store.lock().chunk_size = usize::MAX;
        let res = catch_unwind(AssertUnwindSafe(|| store.insert(HELLO)));
        assert!(res.is_err(), "the chunk allocation should have panicked");

        assert_eq!(store.len(), LATIN1_NUM as usize);
        assert_eq!(store.idx(HELLO), None, "no entry may outlive a failed push");
        assert!(store.get_ref(HELLO).is_none());
        store.validate_contents().ok();

        // the store stays usable
        store.0.store.lock().chunk_size = ARENA_CHUNK_SIZE;
        assert_eq!(store.insert(HELLO), LATIN1_NUM);
        assert_eq!(store.get_ref(HELLO).unwrap(), HELLO);
        store.validate_contents().ok();
    }

    #[test]
    fn test_reserve_front_loads_allocation() {
        // after `reserve`, `push` must not grow a Vec or start a chunk:
        // it runs while the index entry is already published
        let mut arena: StrArena = StrArena::new(16);
        let strs: [&str; 5] = ["abc", "defghijklmno", "pqrs", "an oversized string", "t"];
        let mut ptrs: Vec<*const str> = Vec::new();
        for s in strs {
            arena.reserve(s.len());
            let before = (arena.chunks.len(), arena.oversized.capacity());
            ptrs.push(arena.push(s));
            let after = (arena.chunks.len(), arena.oversized.capacity());
            assert_eq!(before, after, "push of {s:?} allocated after reserve");
        }
        let got: Vec<&str> = ptrs.iter().map(|&p| unsafe { &*p }).collect();
        assert_eq!(got, strs);
        assert_eq!(arena.oversized.len(), 1);
    }

    #[test]
    fn test_slot_table_layout() {
        // segment k holds 32 << k slots, back to back in index order
        assert_eq!(SlotTable::locate(0), (0, 0));
        assert_eq!(SlotTable::locate(31), (0, 31));
        assert_eq!(SlotTable::locate(32), (1, 0));
        assert_eq!(SlotTable::locate(95), (1, 63));
        assert_eq!(SlotTable::locate(96), (2, 0));
        let (k, off) = SlotTable::locate(MAX_USER_STRINGS as u32 - 1);
        assert_eq!(k, SLOT_SEGMENTS - 1, "the last index must need exactly the last segment");
        assert!(off < SlotTable::segment_len(k));

        // round trip across segment boundaries
        let table: SlotTable = SlotTable::with_capacity(0);
        let strs: Vec<String> = (0..200).map(|i| format!("s{i}")).collect();
        for (i, s) in strs.iter().enumerate() {
            unsafe {
                table.ensure(i as u32);
                table.write(i as u32, s.as_str());
            }
        }
        for (i, s) in strs.iter().enumerate() {
            assert_eq!(unsafe { &*table.read(i as u32) }, s);
        }
    }

    #[test]
    fn test_reader_follows_writer() {
        readers_follow_writer(1);
    }

    #[test]
    fn test_reader_follows_batch_writer() {
        // a batch holds the mutex across many inserts; waiting readers must cope
        readers_follow_writer(50);
    }

    /**
    Readers chase a writer: each spins on `idx` until the next string
    appears, then reads it back through every read path. Inserts publish
    the entry before the copy lands; the reads must wait for it, not fail
    or read an unwritten slot. The writer inserts one string at a time
    (`batch == 1`) or `batch` strings per `insert_many`.
    */
    fn readers_follow_writer(batch: usize) {
        // Miri interprets every spin; a few hundred rounds still interleave
        const N: usize = if cfg!(miri) { 300 } else { 20_000 };
        let store: UniqueStrStore = UniqueStrStore::new();
        let writer = {
            let store = store.clone();
            thread::spawn(move || {
                let all: Vec<String> = (0..N).map(|i| format!("follow-{i}")).collect();
                match batch {
                    1 => all.iter().for_each(|s| _ = store.insert(s)),
                    _ => all.chunks(batch).for_each(|c| _ = store.insert_many(c)),
                }
            })
        };
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let store = store.clone();
                thread::spawn(move || {
                    for i in 0..N {
                        let s: String = format!("follow-{i}");
                        let idx: u32 = loop {
                            match store.idx(&s) {
                                Some(idx) => break idx,
                                None => hint::spin_loop(),
                            }
                        };
                        assert_eq!(store.get(idx).unwrap(), s);
                        assert_eq!(store.get_ref(&s).unwrap(), s.as_str());
                        assert_eq!(store.insert(&s), idx);
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }
        store.validate_contents().ok();
    }

    #[test]
    fn test_chunk_size_is_clamped() {
        // an unallocatable chunk size used to panic on the first insert
        let chunk = |size: usize| UniqueStrStore::new_with_capacity(1, size).0.store.lock().chunk_size;
        assert_eq!(chunk(0), 1);
        assert_eq!(chunk(ARENA_CHUNK_SIZE), ARENA_CHUNK_SIZE);
        assert_eq!(chunk(usize::MAX), MAX_ARENA_CHUNK_SIZE);
    }

    #[test]
    fn test_hash_key_width() {
        // the `xxh128` feature is the only thing that changes the key type
        let expected: usize = if cfg!(feature = "xxh128") { 16 } else { 8 };
        assert_eq!(size_of::<HashKey>(), expected);
    }

    #[test]
    fn test_nul_is_not_the_empty_string() {
        /*
        Index 0 holds the empty string, not '\0'. The Latin-1 fast path
        used to accept codepoint 0, so a NUL string mapped to index 0
        and read back as "".
        */
        let store: UniqueStrStore = UniqueStrStore::new();
        assert!(!store.contains("\0"), "NUL must not be implicitly contained");
        assert_eq!(store.idx("\0"), None);

        let idx: u32 = store.insert("\0");
        assert!(idx >= LATIN1_NUM, "NUL must be interned as regular content, got {idx}");
        assert_eq!(store.get(idx).unwrap(), "\0");
        assert_eq!(store.get(0).unwrap(), "");
        assert!(store.contains("\0"));
        assert_eq!(store.idx("\0"), Some(idx));
        assert_eq!(store.insert("\0"), idx, "second insert must dedup");
        store.validate_contents().ok();
    }

    #[test]
    fn test_default_store() {
        // The derived `Default` used to produce a store with an empty ascii
        // table and len == 0, panicking on basic operations.
        let store: UniqueStrStore = UniqueStrStore::default();
        assert_eq!(store.len(), LATIN1_NUM as usize);

        let idx: u32 = store.insert("a");
        assert_eq!(idx, 'a' as u32);
        assert_eq!(store.get(idx).unwrap(), "a");

        let idx: u32 = store.insert(HELLO);
        assert_eq!(idx, LATIN1_NUM);
        assert_eq!(store.get(idx).unwrap(), HELLO);
    }

    #[test]
    fn test_unique_store_basic() {
        let store: UniqueStrStore = UniqueStrStore::new_with_capacity(10, ARENA_CHUNK_SIZE);
        assert_eq!(store.len(), LATIN1_NUM as usize, "Store length should be {LATIN1_NUM}");

        let test = ["", " ", "a", "Z", "1", "2", "3", "/", ",", ")"];
        for s in test {
            assert!(store.contains(s), "store should contains('{s}')");
        }

        let i: u32 = store.insert(HELLO);
        let num: usize = LATIN1_NUM as usize + 1;

        assert_eq!(store.len(), num, "Store length should be {num}");
        assert!(store.contains(HELLO), "Store does not contain '{HELLO}': {store:?}");
        assert_eq!(store.get(i).unwrap(), HELLO, "get({i}) should == '{HELLO}'");
        assert_eq!(unsafe { store.borrow_str(i) }, HELLO, "get_unchecked({i}) should == '{HELLO}'");

        // Test the pointer structs.
        let stored: StoredStr = store.get_ref(HELLO).expect("StoredStr should be returned");
        assert_eq!(stored.idx(), i, "StoredStr index should be {i}");
        let ptr: StoredStrPtr = stored.as_ptr();
        assert!(!ptr.is_null(), "StoredStrPtr should not be null: {ptr:?}");
        assert_eq!(ptr.as_str(), HELLO, "Pointer string should be '{HELLO}': {ptr:?}");
    }

    #[test]
    #[should_panic(expected = "out of bounds")]
    fn test_borrow_str_oob_at_latin1_boundary() {
        /*
        idx == LATIN1_NUM (256) with an empty user-string store used to be
        undefined behavior because the bounds check used `>` instead of `>=`.
        Must now panic.
        */
        let store: UniqueStrStore = UniqueStrStore::new();
        unsafe {
            let _ = store.borrow_str(LATIN1_NUM);
        }
    }

    #[test]
    fn test_unique_store_shared() {
        let foo_s: &'static str = "foo";
        let store: Arc<UniqueStrStore> = UniqueStrStore::new_with_capacity(10, ARENA_CHUNK_SIZE).shared();
        let stored: StoredStr = store.insert_or_get(HELLO);
        let start: u32 = LATIN1_NUM;

        assert_eq!(store.len(), start as usize + 1, "Store length should be {}", start + 1);
        assert!(store.contains(HELLO), "Store does not contain '{HELLO}': {store:?}");

        let again: StoredStr = store.insert_or_get(HELLO);
        let foo: StoredStr = store.insert_or_get(foo_s);
        assert_eq!(store.len(), start as usize + 2, "Store length should be {}", start + 2);

        assert_eq!(stored.idx(), start, "'{HELLO}' idx should be {start}: {stored:?}");
        assert_eq!(again.idx(), start, "Second '{HELLO}!' idx should be again {start}: {again:?}");
        assert_eq!(foo.idx(), start + 1, "'{foo_s}' idx should be {}: {foo:?}", start + 1);

        assert_eq!(stored.as_ref(), HELLO, "as_ref() should == '{HELLO}': {stored:?}");
        assert_eq!(stored, again, "StoredStr instances should be equal: {stored:?} != {again:?}");
        assert_eq!(store.get(start).unwrap(), HELLO, "get({start}) should == '{HELLO}'");
        assert_eq!(
            unsafe { store.borrow_str(start + 1) },
            foo_s,
            "get_unchecked({}) should == '{foo_s}'",
            start + 1
        );
    }

    #[test]
    fn test_stored_str_ptr_eq_by_content() {
        // `==`, `cmp` and `Hash` must agree; equal strings in two stores are equal.
        let a: UniqueStrStore = UniqueStrStore::new();
        let b: UniqueStrStore = UniqueStrStore::new();
        let pa: StoredStrPtr = a.insert_or_get(HELLO).as_ptr();
        let pa2: StoredStrPtr = a.insert_or_get(HELLO).as_ptr();
        let pb: StoredStrPtr = b.insert_or_get(HELLO).as_ptr();
        let other: StoredStrPtr = b.insert_or_get("other").as_ptr();

        assert!(ptr::eq(pa.0, pa2.0), "same store must intern to the same pointer");
        assert!(!ptr::eq(pa.0, pb.0), "different stores allocate separately");
        assert_eq!(pa, pa2);
        assert_eq!(pa, pb);
        assert_eq!(pa.cmp(&pb), Ordering::Equal);
        assert_ne!(pa, other);
        assert_ne!(pa.cmp(&other), Ordering::Equal);
    }

    #[test]
    fn test_concurrent_inserts() {
        use std::thread;

        let exp_len: usize = CONC_S_NUM + LATIN1_NUM as usize;
        let store: UniqueStrStore = UniqueStrStore::new_with_capacity(exp_len, ARENA_CHUNK_SIZE);

        let threads: Vec<_> = (0..CONC_T_NUM)
            .map(|t: usize| {
                let store = store.clone();
                thread::spawn(move || {
                    (0..CONC_S_NUM / CONC_T_NUM).for_each(|i: usize| {
                        let s: String = format!("{HELLO} t: {t}, i: {i}");
                        let stored: StoredStr = store.insert_or_get(&s);
                        assert_eq!(stored.as_ref(), s, "Stored string should be '{s}': {stored:?}");
                    })
                })
            })
            .collect();

        for t in threads {
            t.join().unwrap();
        }

        store.validate_contents().ok(); // will panic on failure in debug mode
        assert_eq!(store.len(), exp_len, "Stored num should be {}", exp_len);
    }

    #[test]
    fn test_competing_inserts() {
        use std::thread;

        let per_thread: usize = CONC_S_NUM / CONC_T_NUM;
        let exp_len: usize = per_thread + LATIN1_NUM as usize;
        let store: UniqueStrStore = UniqueStrStore::new_with_capacity(exp_len, ARENA_CHUNK_SIZE);

        let threads: Vec<_> = (0..CONC_T_NUM)
            .map(|_t| {
                let store = store.clone();
                thread::spawn(move || {
                    (0..per_thread).for_each(|i: usize| {
                        let s: String = format!("{HELLO} i: {i}");
                        let stored: StoredStr = store.insert_or_get(&s);
                        assert_eq!(stored.as_ref(), s, "Stored string should be '{s}': {stored:?}");
                    })
                })
            })
            .collect();

        for t in threads {
            t.join().unwrap();
        }

        store.validate_contents().ok(); // will panic on failure in debug mode
        assert_eq!(store.len(), exp_len, "Stored num should be {}", exp_len);
    }

    #[rustfmt::skip]
    #[test]
    fn test_split_and_store() {
        let store: UniqueStrStore = UniqueStrStore::new();
        let input: &str = ",apple,banana,cherry,cake,,cake,,,";
        let exp_v: Vec<&str> = vec!["", "apple", "banana", "cherry", "cake", "", "cake", "", "", ""];
        let delim: &str = ",";
        // 4 uniq parts (delim + empty string already should exist)
        let mut exp_store_len: usize = (LATIN1_NUM + 4) as usize;

        let (indices, d) = store.split_and_store(input, delim);
        assert_eq!(indices.len(), exp_v.len(), "{indices:?}");
        assert_eq!(store.len(), exp_store_len);

        // Check that the delimiter is stored
        assert!(store.contains(delim), "Store should contain the delim: '{delim}'");
        assert_eq!(store.get(d).unwrap(), delim);

        // Check that the parts are stored correctly
        for (i, &idx) in indices.iter().enumerate() {
            let exp: &str = exp_v[i];
            assert_eq!(store.get(idx).unwrap(), exp, "index {i}: '{exp}'");
        }

        // Check that the original string can be reconstructed
        let built: String = indices
            .iter()
            .map(|&idx| unsafe { store.borrow_str(idx) })
            .collect::<Vec<&str>>()
            .join(delim);

        assert_eq!(input, built, "Reconstructed string should be '{input}'");
        assert_eq!(
            input,
            store.reconstruct(&indices, d).unwrap(),
            "input <-> reconstruct() mismatch"
        );

        /* --------------------------------- */

        // Check for incorrect delimiter handling
        let delim: &str = ";";
        let (indices, d) = store.split_and_store(input, delim);
        exp_store_len += 1; // +1 new part
        assert_eq!(indices.len(), 1, "{indices:?}");
        assert_eq!(store.len(), exp_store_len);
        assert_eq!(store.get(d).unwrap(), delim, "Store should have the next delim: '{delim}'");
        assert!(store.contains(input), "Store should contain '{input}' (not split)");

        assert_eq!(
            input,
            store.reconstruct(&indices, d).unwrap(),
            "input <-> reconstruct() mismatch (not split)"
        );

        store.validate_contents().ok();
    }

    #[rustfmt::skip]
    #[test]
    fn test_split_and_store_multi() {
        /*
        Delimiter tokens reuse the index their delimiter was interned at,
        for multi-character, single-character and duplicated delimiters;
        an empty delimiter maps to 0. The parts concatenate to the input.
        */
        let store: UniqueStrStore = UniqueStrStore::new();
        let input: &str = "key = value :: next=1 :: end";
        let delims: [&str; 5] = [" :: ", " = ", "", "=", " :: "];
        let (parts, delim_idx) = store.split_and_store_multi(input, &delims, None);

        let exp: [&str; 9] = ["key", " = ", "value", " :: ", "next", "=", "1", " :: ", "end"];
        let got: Vec<&str> = parts.iter().map(|&i| store.get(i).unwrap()).collect();
        assert_eq!(got, exp);
        assert_eq!(got.concat(), input);

        assert_eq!(delim_idx.len(), delims.len());
        for (d, &i) in delims.iter().zip(&delim_idx) {
            assert_eq!(store.get(i).unwrap(), *d);
        }
        assert_eq!(delim_idx[2], 0, "an empty delimiter maps to index 0");
        assert_eq!(delim_idx[0], delim_idx[4], "a duplicated delimiter interns once");
        assert_eq!([parts[1], parts[3], parts[5], parts[7]],
                   [delim_idx[1], delim_idx[0], delim_idx[3], delim_idx[0]]);
        store.validate_contents().ok();
    }

    #[test]
    fn test_reconstruct_oob_reports_max_index() {
        // Both error variants report the highest *valid* index as `max`.
        let store: UniqueStrStore = UniqueStrStore::new();
        let last: u32 = store.insert("last");
        let bad: u32 = last + 1;

        assert_eq!(
            store.reconstruct(&[last], bad),
            Err(StringStoreError::oob(bad, last as usize))
        );
        assert_eq!(
            store.reconstruct(&[last, bad], last),
            Err(StringStoreError::reconstruction(bad, 1, last))
        );
    }

    #[rustfmt::skip]
    #[test]
    fn test_store_path() {
        let store: UniqueStrStore = UniqueStrStore::new();
        let path1: &str = "/home/user/foo/bar/garbage.txt";
        let exp_1: Vec<&str> = vec!["", "home", "user", "foo", "bar", "garbage.txt"];
        let parts1: Vec<u32> = store.store_path(path1);

        // 5 uniq parts (delim + empty string already should exist)
        let mut exp_store_len: usize = (LATIN1_NUM + 5) as usize;

        // 6 returned indices expected, not 5, since it includes the
        // empty string at the 1st index, as this is an absolute path
        assert_eq!(parts1.len(), exp_1.len(), "{parts1:?}");
        assert_eq!(store.len(), exp_store_len);

        // Check that the delimiter is stored
        assert!(store.contains(PATH_SEP), "Store should contain the delim: '{PATH_SEP}'");

        // Check that the parts are stored correctly
        for (i, &idx) in parts1.iter().enumerate() {
            let exp: &str = exp_1[i];
            assert_eq!(store.get(idx).unwrap(), exp, "parts1 {i}: '{exp}'");
        }

        // Check that the original string can be reconstructed
        let built: String = parts1
            .iter()
            .map(|&idx| unsafe { store.borrow_str(idx) })
            .collect::<Vec<&str>>()
            .join(PATH_SEP);

        assert_eq!(path1, built, "Reconstructed path should be '{path1}'");
        assert_eq!(
            path1,
            store.reconstruct(&parts1, store.idx(PATH_SEP).unwrap()).unwrap(),
            "input <-> reconstruct() mismatch (path1)"
        );

        /* --------------------------------- */

        // Check for canonicalized path handling
        let path2: &str = "/home/user/./..../foo/../bar/garbage2.txt";
        let exp_2: Vec<&str> = vec!["", "home", "user", "bar", "garbage2.txt"];
        let parts2: Vec<u32> = store.store_path(path2);

        exp_store_len += 1; // 1 new part, as the "dots" should be normalized away
        assert_eq!(parts2.len(), exp_2.len(), "{parts2:?}");
        assert_eq!(store.len(), exp_store_len);

        for (i, &idx) in parts2.iter().enumerate() {
            let exp: &str = exp_2[i];
            assert_eq!(store.get(idx).unwrap(), exp, "parts2 {i}: '{exp}'");
        }

        assert_eq!(
            exp_2.join(PATH_SEP),
            store.reconstruct(&parts2, store.idx(PATH_SEP).unwrap()).unwrap(),
            "input <-> reconstruct() mismatch (path2)"
        );

        /* --------------------------------- */

        // Check for relative path handling
        let path3: &str = "veri/sekrit/.///hidn/../lokas\0juun/garbage.1";
        let exp_3: Vec<&str> = vec!["veri", "sekrit", "lokasjuun", "garbage.1"];
        let parts3: Vec<u32> = store.store_path(path3);

        exp_store_len += exp_3.len();
        assert_eq!(parts3.len(), exp_3.len(), "{parts3:?}");
        assert_eq!(store.len(), exp_store_len);

        for (i, &idx) in parts3.iter().enumerate() {
            let exp: &str = exp_3[i];
            assert_eq!(store.get(idx).unwrap(), exp, "parts3 {i}: '{exp}'");
        }

        assert_eq!(
            exp_3.join(PATH_SEP),
            store.reconstruct(&parts3, store.idx(PATH_SEP).unwrap()).unwrap(),
            "input <-> reconstruct() mismatch (path3)"
        );
    }

    #[test]
    fn test_try_insert() {
        let store: UniqueStrStore = UniqueStrStore::new();
        assert_eq!(store.try_insert(""), Ok(0));
        assert_eq!(store.try_insert("a"), Ok('a' as u32));

        let idx: u32 = store.try_insert(HELLO).unwrap();
        assert_eq!(idx, LATIN1_NUM);
        assert_eq!(store.try_insert(HELLO), Ok(idx), "duplicate should return same index");
        assert_eq!(store.insert(HELLO), idx, "insert/try_insert must agree");
        assert_eq!(store.len(), LATIN1_NUM as usize + 1);
    }

    #[test]
    fn test_insert_many_matches_insert() {
        let batched: UniqueStrStore = UniqueStrStore::new();
        let single: UniqueStrStore = UniqueStrStore::new();
        // one string interned before the batch, taking the lock-free hit path
        assert_eq!(batched.insert("pre"), single.insert("pre"));

        // new, empty, 1- and 2-byte ISO-8859-1, pre-interned, in-batch duplicates
        let input: [&str; 9] = ["alpha", "", "a", "é", "pre", "beta", "alpha", "€", "beta"];
        let indices: Vec<u32> = batched.insert_many(&input);
        let expected: Vec<u32> = input.iter().map(|s: &&str| single.insert(s)).collect();
        assert_eq!(indices, expected, "insert_many must agree with sequential inserts");
        assert_eq!(indices[0], indices[6], "in-batch duplicates share one index");
        assert_eq!(indices[5], indices[8], "in-batch duplicates share one index");
        assert_eq!(indices[1], 0, "the empty string is index 0");
        assert_eq!(indices[3], 'é' as u32, "a 2-byte ISO-8859-1 char is its codepoint");
        for (idx, s) in indices.iter().zip(input) {
            assert_eq!(batched.get(*idx).unwrap(), s);
        }
        assert_eq!(batched.len(), single.len());
        batched.validate_contents().ok();

        // all known: resolved without an insert, the store does not grow
        let len: usize = batched.len();
        assert_eq!(batched.insert_many(&input), indices);
        assert_eq!(batched.len(), len);
        // owned strings work too, and so does an empty batch
        let owned: Vec<String> = vec!["gamma".to_string(), "alpha".to_string()];
        assert_eq!(batched.insert_many(&owned), vec![batched.insert("gamma"), indices[0]]);
        assert!(batched.insert_many::<&str>(&[]).is_empty());
    }

    #[test]
    fn test_try_insert_many() {
        let store: UniqueStrStore = UniqueStrStore::new();
        let indices: Vec<u32> = store.try_insert_many(&[HELLO, "", HELLO]).unwrap();
        assert_eq!(indices, vec![LATIN1_NUM, 0, LATIN1_NUM]);
        assert_eq!(store.try_insert(HELLO), Ok(LATIN1_NUM), "try_insert/try_insert_many must agree");
        assert_eq!(store.len(), LATIN1_NUM as usize + 1);
    }

    #[test]
    fn test_competing_insert_many() {
        /*
        All threads intern the same strings, in batches that start at
        different offsets so the batches overlap only partly; every other
        thread uses plain inserts. Batched and single inserts must agree on
        every index, and each string must be stored exactly once.
        */
        const BATCH: usize = 64;
        // Miri: a few batches per thread still overlap and compete
        let per_thread: usize = if cfg!(miri) { 4 * BATCH } else { CONC_S_NUM / CONC_T_NUM };
        let exp_len: usize = per_thread + LATIN1_NUM as usize;
        let store: UniqueStrStore = UniqueStrStore::new();
        let all: Arc<Vec<String>> =
            Arc::new((0..per_thread).map(|i| format!("{HELLO} i: {i}")).collect());

        let threads: Vec<_> = (0..CONC_T_NUM)
            .map(|t: usize| {
                let store = store.clone();
                let all = all.clone();
                thread::spawn(move || {
                    let mut indices: Vec<u32> = Vec::with_capacity(all.len());
                    if t % 2 == 1 {
                        all.iter().for_each(|s| indices.push(store.insert(s)));
                        return indices;
                    }
                    // an odd head batch shifts this thread's batch boundaries
                    let (head, rest) = all.split_at((t * 7) % BATCH);
                    indices.extend(store.insert_many(head));
                    rest.chunks(BATCH).for_each(|c| indices.extend(store.insert_many(c)));
                    indices
                })
            })
            .collect();

        let results: Vec<Vec<u32>> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        for r in &results[1..] {
            assert_eq!(r, &results[0], "threads disagree on indices");
        }
        for (idx, s) in results[0].iter().zip(all.iter()) {
            assert_eq!(store.get(*idx).unwrap(), s);
        }
        store.validate_contents().ok(); // will panic on failure in debug mode
        assert_eq!(store.len(), exp_len, "Stored num should be {}", exp_len);
    }

    #[test]
    fn test_store_debug_is_legible() {
        let store: UniqueStrStore = UniqueStrStore::new();
        let idx: u32 = store.insert("foo");
        let dbg: String = format!("{store:?}");
        assert!(dbg.contains(&format!("{idx}: \"foo\"")), "{dbg}");
        assert!(dbg.contains("len: 257"), "{dbg}");
        assert!(!dbg.contains("\"A\""), "ISO-8859-1 table must not be dumped: {dbg}");
    }

    #[test]
    fn test_error_display() {
        let err = StringStoreError::oob(42, 10);
        assert_eq!(err.to_string(), "index 42 out of bounds (max: 10)");

        let err = StringStoreError::reconstruction(5, 2, 4);
        assert_eq!(err.to_string(), "invalid index 5 at position 2 (max: 4)");

        let err = StringStoreError::InvalidPath("contains null byte".to_string());
        assert_eq!(err.to_string(), "invalid path: contains null byte");
    }

    #[test]
    fn test_error_debug() {
        let err = StringStoreError::StoreFull;
        assert_eq!(format!("{err:?}"), "StoreFull");

        let err = StringStoreError::delimiter("Empty delimiter");
        assert_eq!(format!("{err:?}"), r#"InvalidDelimiter("Empty delimiter")"#);
    }

    /**
    Two distinct strings with one 64-bit index key are two strings: both
    are stored, each lookup answers for the string it was given, and the
    one that came second is found again on a repeated insert.
    */
    #[cfg(feature = "spill")]
    #[test]
    fn test_colliding_strings_are_both_stored() {
        let [a, b] = COLLIDING;
        assert_eq!(hash_key(a.as_bytes()), hash_key(b.as_bytes()), "the pair no longer collides");

        for (first, second) in [(a, b), (b, a)] {
            let store: UniqueStrStore = UniqueStrStore::new();
            let i_first: u32 = store.insert(first);
            assert!(!store.contains(second), "'{second}' was never inserted");
            assert_eq!(store.idx(second), None);
            assert!(store.get_ref(second).is_none());

            let i_second: u32 = store.try_insert(second).expect("a collision is not an error");
            assert_ne!(i_first, i_second);
            assert_eq!(store.len(), LATIN1_NUM as usize + 2);
            for (s, idx) in [(first, i_first), (second, i_second)] {
                assert_eq!(store.get(idx).unwrap(), s);
                assert_eq!(store.idx(s), Some(idx));
                assert!(store.contains(s));
                assert_eq!(store.insert(s), idx, "a repeated insert finds '{s}'");
                assert_eq!(store.get_ref(s).unwrap().as_ref(), s);
            }
            assert_eq!(store.insert_many(&[second, first, second]), [i_second, i_first, i_second]);
            assert_eq!(store.len(), LATIN1_NUM as usize + 2);
            store.validate_contents().expect("a spilled string is consistent");
        }

        // one batch, both new: the second spills under the same lock hold
        let store: UniqueStrStore = UniqueStrStore::new();
        let got: Vec<u32> = store.insert_many(&[a, b, "other", b, a]);
        assert_eq!(got, [LATIN1_NUM, LATIN1_NUM + 1, LATIN1_NUM + 2, LATIN1_NUM + 1, LATIN1_NUM]);
        assert_eq!(store.reconstruct(&got[..2], store.idx("/").unwrap()).unwrap(), format!("{a}/{b}"));
        store.validate_contents().expect("a spilled string is consistent");
    }

    /// Plain 64-bit keys: the second string of a colliding pair panics the
    /// insert, and the unverified lookups take it for the first.
    #[cfg(not(any(feature = "spill", feature = "xxh128")))]
    #[test]
    fn test_colliding_strings_panic_without_spill() {
        let [a, b] = COLLIDING;
        assert_eq!(hash_key(a.as_bytes()), hash_key(b.as_bytes()), "the pair no longer collides");
        let store: UniqueStrStore = UniqueStrStore::new();
        let i_a: u32 = store.insert(a);
        assert_eq!(store.idx(b), Some(i_a), "idx is a pure hash lookup");
        assert!(store.contains(b));
        let caught = catch_unwind(AssertUnwindSafe(|| store.insert(b)));
        assert!(caught.is_err(), "insert verifies and panics");
        assert_eq!(store.len(), LATIN1_NUM as usize + 1);
    }

    /// Threads racing to intern a colliding pair agree on two indices.
    #[cfg(feature = "spill")]
    #[test]
    fn test_colliding_strings_under_contention() {
        let rounds: usize = if cfg!(miri) { 4 } else { 200 };
        for _ in 0..rounds {
            let store: UniqueStrStore = UniqueStrStore::new();
            let threads: Vec<_> = (0..8)
                .map(|t: usize| {
                    let store = store.clone();
                    thread::spawn(move || {
                        let mine: [&str; 2] = if t.is_multiple_of(2) { COLLIDING } else { [COLLIDING[1], COLLIDING[0]] };
                        let got: Vec<u32> = mine.iter().map(|s| store.insert(s)).collect();
                        for (s, idx) in mine.iter().zip(&got) {
                            assert_eq!(store.get(*idx).unwrap(), *s);
                            assert_eq!(store.idx(s), Some(*idx));
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            assert_eq!(store.len(), LATIN1_NUM as usize + 2);
            store.validate_contents().expect("a spilled string is consistent");
        }
    }
}
