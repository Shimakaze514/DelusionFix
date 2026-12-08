//! Host buffers cut from heaps of ours, for the buffers a frame makes and
//! lets go.
//!
//! A committed buffer is an allocation of the graphics kernel's on
//! Microsoft's runtime (`crate::made`): made and freed every frame by the
//! hundred, they keep the card at paging work. A placed buffer is a piece of
//! a heap that stays: making one maps nothing, and letting it go gives its
//! piece back for the next. vkd3d-proton cuts its buffers so by itself.
//!
//! A piece is whole multiples of 64 KiB, the alignment D3D12 places a
//! buffer on; it is given back when the host destroys the buffer, by a
//! private-data object of the buffer's that the host releases then (as
//! `crate::host`'s `Gone`). The layer lets a buffer go only once the
//! submissions that name it have finished (`crate::host::retire`, a list's
//! reset), so a piece is never taken again while the card may use it.
//!
//! What a piece holds when it is taken again is what the buffer before it
//! held: a committed buffer starts zeroed, a placed one does not. So only
//! buffers whose taker writes every byte it reads later are cut here: upload
//! memory the CPU fills, read-back buffers a copy fills, ray tracing's
//! structures, scratch, decoded inputs, instance arrays and compacted sizes
//! (zeroed by their maker), and a list's indirect arguments. Host copies of
//! title memory, which are read where nothing was written, stay committed
//! (the fed graphics heap's is placed over a heap of its own, new and
//! zeroed: `Host::uav_buffer_in_heap`).
//!
//! A piece may also be taken with no buffer in it ([`Tiles`]): the memory
//! that tiles of a reserved buffer are mapped to, ray tracing's structure
//! memory and positions' pool (`crate::sparse`), whose takers write every
//! byte before it is read too.
//!
//! **Heaps go back.** A piece is taken from the fullest heap that has room
//! for it, so that pieces gather in few heaps and the others empty. A heap
//! with every piece free is released, but for one spare of each kind kept
//! empty for the next buffers: made and let go every frame, they would
//! otherwise make and release a heap at the boundary, also while the card's
//! use is past the layer's target, where it stays on a small card. So
//! memory the reserved buffers give back is the card's again, but for one
//! heap. A heap's number stays its own while it lives (pieces name it); a released
//! one's number is taken by the next heap made. Releasing is safe once every
//! piece is free: a buffer's piece is given back when the host destroys the
//! buffer, and a [`Tiles`] only once no tile is mapped to it and no
//! submission may use it.
//!
//! **The lock.** `POOLS` protects the table of heaps and their free pieces.
//! The driver call that makes a heap is made with no lock held; the heap is
//! installed under the lock afterwards, its number looked for again there
//! ([`take`]). A heap is released after the lock is let go ([`put_back`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's size, and the largest buffer cut from one (larger ones are
/// committed, as before).
const HEAP: u64 = 128 << 20;
const MOST: u64 = 32 << 20;
/// What a buffer is placed on (`D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`).
const STEP: u64 = 64 << 10;

/// Where a buffer's memory is and how it is reached.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Kind {
    /// The card's memory; shaders may write it.
    Card = 0,
    /// Upload memory, mapped for writing.
    Upload = 1,
    /// Read-back memory.
    ReadBack = 2,
    /// System memory the CPU maps (write-back) and shaders read and write
    /// (`Host::shared_buffer`'s).
    Shared = 3,
}

impl Kind {
    /// Where its heaps lie, for `crate::hostmem`.
    fn place(self) -> crate::hostmem::Place {
        if self == Kind::Card { crate::hostmem::Place::Card } else { crate::hostmem::Place::Pc }
    }
}

struct Heap {
    heap: ID3D12Heap,
    /// Free pieces: offset to length, none touching another.
    free: BTreeMap<u64, u64>,
    /// Their bytes.
    free_bytes: u64,
}

impl Heap {
    fn empty(&self) -> bool {
        self.free_bytes == HEAP
    }
}

#[derive(Default)]
struct Pool {
    /// By number; `None`: released, the number free for the next heap made.
    heaps: Vec<Option<Heap>>,
    /// Said once: no more heaps of this kind can be made.
    refused: bool,
}
// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Pool {}

static POOLS: Mutex<[Pool; 4]> = Mutex::new([
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
]);

/// Buffers placed, buffers given back, pieces lost (a buffer that took no
/// private data), heaps released.
static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn pools() -> std::sync::MutexGuard<'static, [Pool; 4]> {
    POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A piece of `len` bytes of a heap of `kind`: the heap, its number and the
/// offset. Taken from the fullest heap with a free piece that long (module
/// comment, "Heaps go back"), first fit within it; a heap is made when none
/// has room.
///
/// `POOLS` protects the table only: the heap is made with no lock held, so
/// that a creation (a driver call of 128 MiB) never holds up the buffers the
/// host gives back ([`put_back`]) or another take that finds room. The made
/// heap is then installed under the lock, in a free number looked for again
/// (one may have been released meanwhile), with its first piece cut from it.
/// A heap is in `POOLS` only once installed, so nothing cuts from it or
/// releases it before. Two takes short of room at once make a heap each; one
/// that empties goes by the rule for empty heaps, as any other.
#[track_caller]
fn take(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    if ahead_mode() == 2 {
        ahead_start();
    }
    {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let fullest = pool
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let h = h.as_ref()?;
                let (&at, &n) = h.free.iter().find(|&(_, &n)| n >= len)?;
                Some((h.free_bytes, i, at, n))
            })
            .min_by_key(|&(free, ..)| free);
        if let Some((_, i, at, n)) = fullest
            && let Some(h) = pool.heaps[i].as_mut()
        {
            h.free.remove(&at);
            if n > len {
                h.free.insert(at + len, n - len);
            }
            h.free_bytes -= len;
            let got = (h.heap.clone(), i, at);
            // `LARP_HEAP_AHEAD=1`: room under the kind's line and fewer
            // empty heaps than its spares: the next heap is made ahead, on
            // the worker.
            let low = ahead_mode() == 2 && {
                CUT[kind as usize].fetch_add(len, Ordering::Relaxed);
                short_of_room(pool, kind)
            };
            drop(pools);
            if low {
                ahead_want(kind);
            }
            return Some(got);
        }
        if pool.refused {
            return None;
        }
    }
    // `LARP_HEAP_AHEAD=1`: one making of a kind's heap at a time.
    let _making = if ahead_mode() == 2 {
        match making_turn(kind) {
            Some(guard) => Some(guard),
            None => return take(device, kind, len),
        }
    } else {
        None
    };
    if ahead_mode() == 2 {
        CUT[kind as usize].fetch_add(len, Ordering::Relaxed);
        note_grown(kind);
    }
    let desc = heap_desc(kind);
    let mut heap: Option<ID3D12Heap> = None;
    let began = (ahead_mode() != 0).then(|| (std::time::Instant::now(), crate::frame::current()));
    // SAFETY: plain creation.
    let made = unsafe { device.CreateHeap(&desc, &mut heap) };
    if let Some((began, frame)) = began {
        ahead_made_on_demand(kind, began.elapsed().as_nanos() as u64);
        make_span(kind, frame);
    }
    let Some(heap) = made.ok().and(heap) else {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        if !pool.refused {
            pool.refused = true;
            tracing::warn!(kind = kind as usize, "no heap for placed buffers: buffers of this kind are committed from now on");
        }
        return None;
    };
    crate::made::at("heap of placed buffers", HEAP);
    crate::hostmem::heap_of_pieces(kind.place(), HEAP);
    if kind == Kind::Card {
        crate::residency::set_heap(device, &heap, crate::residency::Priority::Critical);
    }
    crate::host::name(&heap, || "a heap of placed buffers".into());
    let mut free = BTreeMap::new();
    if HEAP > len {
        free.insert(len, HEAP - len);
    }
    let made = Heap { heap: heap.clone(), free, free_bytes: HEAP - len };
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    let number = match pool.heaps.iter().position(Option::is_none) {
        Some(i) => {
            pool.heaps[i] = Some(made);
            i
        }
        None => {
            pool.heaps.push(Some(made));
            pool.heaps.len() - 1
        }
    };
    note_held(pool, kind);
    Some((heap, number, 0))
}

/// The description of a heap of `kind` (all [`HEAP`] long).
fn heap_desc(kind: Kind) -> D3D12_HEAP_DESC {
    D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: match kind {
            Kind::Card => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Kind::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            Kind::ReadBack => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            Kind::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    }
}

/// Gives a placed buffer's piece back ([`put_back`]), counted.
fn give(kind: usize, heap: usize, at: u64, len: u64) {
    put_back(kind, heap, at, len);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// Releases any completely empty card heaps immediately when card memory is
/// above the layer's target.
pub(crate) fn trim_empty_card_heaps() {
    if !crate::cardmem::over_target() {
        return;
    }
    let released: Vec<Heap> = {
        let mut pools = pools();
        let pool = &mut pools[Kind::Card as usize];
        let mut out = Vec::new();
        for slot in &mut pool.heaps {
            if slot.as_ref().is_some_and(Heap::empty)
                && let Some(h) = slot.take()
            {
                out.push(h);
            }
        }
        if !out.is_empty() {
            note_held(pool, Kind::Card);
        }
        out
    };
    if !released.is_empty() {
        let count = released.len() as u64;
        crate::hostmem::heap_of_pieces_gone(crate::hostmem::Place::Card, HEAP * count);
        COUNT[3].fetch_add(count, Ordering::Relaxed);
        drop(released);
    }
}

/// A piece free again: joined with the free pieces beside it. A heap it
/// leaves empty is released unless it is its kind's spare (module comment,
/// "Heaps go back").
fn put_back(kind: usize, heap: usize, mut at: u64, mut len: u64) {
    // Read before the table's lock: `over_target()` asks the card for its
    // figures and may trim the streamed textures' heaps, neither of which
    // may happen under `POOLS` (module comment, "Heaps go back").
    let card_over_target = kind == Kind::Card as usize && crate::cardmem::over_target();
    let released = {
        let mut pools = pools();
        let pool = &mut pools[kind];
        let Some(Some(h)) = pool.heaps.get_mut(heap) else { return };
        h.free_bytes += len;
        if let Some((&before, &n)) = h.free.range(..at).next_back()
            && before + n == at
        {
            h.free.remove(&before);
            at = before;
            len += n;
        }
        if let Some(&n) = h.free.get(&(at + len)) {
            h.free.remove(&(at + len));
            len += n;
        }
        h.free.insert(at, len);
        let keep = if card_over_target {
            0
        } else if ahead_mode() == 2 {
            spares(kind)
        } else {
            1
        };
        let keep = if ahead_mode() == 2 && kind == Kind::Upload as usize && held_bytes(pool) <= upload_bound() {
            usize::MAX
        } else {
            keep
        };
        let other_empty =
            || pool.heaps.iter().enumerate().filter(|&(i, h)| i != heap && h.as_ref().is_some_and(Heap::empty)).count() >= keep;
        if pool.heaps[heap].as_ref().is_some_and(Heap::empty) && other_empty() {
            pool.heaps[heap].take()
        } else {
            None
        }
    };
    // Dropped outside the lock: the host's release of the heap.
    if let Some(h) = released {
        let place = if kind == Kind::Card as usize { crate::hostmem::Place::Card } else { crate::hostmem::Place::Pc };
        crate::hostmem::heap_of_pieces_gone(place, HEAP);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        drop(h);
    }
}

/// The piece a placed buffer lies in, given back when the host destroys the
/// buffer: private data of the buffer, a minimal COM object (its first
/// field the table of `IUnknown`'s three methods). Its bytes are counted in
/// `pool` (`crate::hostmem`) while it is taken.
#[repr(C)]
struct Piece {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: crate::hostmem::Pool,
    kind: Kind,
    heap: usize,
    at: u64,
    len: u64,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Piece::query, add_ref: Piece::add_ref, release: Piece::release };

/// The key of a [`Piece`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x8f3a_2c51_6d0b_4e7a_9c14_5b2e_71d8_a6f3);

impl Piece {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Piece`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Piece::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        unsafe { &*this.cast::<Piece>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        let left = unsafe { &*this.cast::<Piece>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let piece = unsafe { Box::from_raw(this.cast::<Piece>()) };
            crate::hostmem::piece_back(piece.pool, piece.kind.place(), piece.len);
            give(piece.kind as usize, piece.heap, piece.at, piece.len);
        }
        left
    }
}

/// A buffer of `size` bytes of `kind` for `pool`, placed in a heap of ours,
/// starting in `state` with `flags`; `None` where it is too large for one
/// or no heap can be made (the caller makes a committed one, as before).
/// Its bytes are not zeroed.
#[track_caller]
pub(crate) fn buffer(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let len = size.max(1).next_multiple_of(STEP);
    if len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a heap of ours and a piece of it nothing else lies in.
    let placed = unsafe { device.CreatePlacedResource(&heap, at, &desc, state, None, &mut made) };
    let Some(buffer) = placed.as_ref().ok().and(made) else {
        give(kind as usize, number, at, len);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = ?placed.err(),
                size,
                kind = kind as usize,
                "a buffer could not be placed in a heap of ours: committed instead (said once)"
            );
        });
        return None;
    };
    let piece = Box::into_raw(Box::new(Piece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        kind,
        heap: number,
        at,
        len,
    }));
    // SAFETY: a COM object of ours, its first field its method table; the
    // `IUnknown` made here owns the reference it was made with.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: a plain call on a live buffer; the host takes a reference of
    // its own, and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // The piece is given back when `unknown` goes, right here: keep it
        // out of the heap instead, so that nothing else is placed in it
        // while this buffer lives.
        std::mem::forget(unknown);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    // Counted while taken; a lost piece stays counted, as it stays taken.
    crate::hostmem::piece(pool, kind.place(), len);
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// A piece of a heap of ours with no buffer placed in it: memory that tiles of a reserved
/// resource are mapped to (`crate::sparse`). Counted in its pool (`crate::hostmem`) while it is
/// held, and given back when it is dropped: its holder drops it only once no tile is mapped to
/// it and no submission that may use it is running, so a piece is never another buffer's while
/// the card may reach it through a mapping.
/// A piece that was one buffer's is another's only in a later submission: D3D12 needs no
/// aliasing barrier there ("the synchronization definition of ExecuteCommandLists is equivalent
/// to an aliasing barrier", `CreatePlacedResource`), and a buffer needs no initialization.
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    kind: Kind,
    pool: crate::hostmem::Pool,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on 64 KiB, a tile's size).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        put_back(self.kind as usize, self.number, self.at, self.len);
    }
}

/// A piece of `len` bytes (whole 64 KiB tiles, at most the largest piece a buffer is cut from)
/// of a heap of `kind` for `pool`, with no buffer in it; `None` where it is larger or no heap
/// has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(STEP) || len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    crate::hostmem::piece(pool, kind.place(), len);
    Some(Tiles { heap, number, at, len, kind, pool })
}

/// For the line of `crate::made`: buffers placed and given back since the
/// start, pieces lost, heaps held, heaps released since the start.
pub(crate) fn counts() -> [u64; 5] {
    let heaps = pools().iter().map(|p| p.heaps.iter().flatten().count() as u64).sum();
    [
        COUNT[0].load(Ordering::Relaxed),
        COUNT[1].load(Ordering::Relaxed),
        COUNT[2].load(Ordering::Relaxed),
        heaps,
        COUNT[3].load(Ordering::Relaxed),
    ]
}
// ------------------------------------------------------------ heap ahead

// `LARP_HEAP_AHEAD=report|1` (off by default; unset, one cached load at a
// heap's making and at a cut that finds room).
//
// F1-stall-bus-alias: 35 of the 56 host calls of 20 ms+ were makes of a
// 128 MiB heap here (`take`'s slow path), 33 of them on the title's
// storage-read worker threads (24.9-367 ms each, 0.4 % on the processor),
// at the moment a pool ran out of room. `report`: every make on demand
// counted by kind and by the thread it fell on (frame threads, unnamed
// title threads, the layer's named threads), with its time. `1`: as
// report, and when a cut leaves a kind's heaps with under [`AHEAD_LOW`]
// free in all and no empty heap, the worker `larp-heap-ahead` (below
// normal priority) makes the next heap and installs it empty, so the take
// that would have made it finds room. A card heap is made ahead only while
// the card's use stays under its target with it (`crate::cardmem::may_grow`:
// it displaces no kept texture; refused, counted, the take makes it on
// demand as today). Empty heaps go by the module's rule (one spare a kind).
// Should be near 0 with `1`: makes on demand on title threads.

/// Free bytes of a kind's heaps under which the next is made ahead, at
/// least: the line is the kind's recent use over [`LEAD_MS`] (its peak rate,
/// decaying), between this and two heaps.
const AHEAD_LOW: u64 = 48 << 20;
/// How far ahead of its use a kind's room is kept: a heap's making took up
/// to 342 ms in F8 under the load's storage burst.
const LEAD_MS: u64 = 1_000;
/// A kind that grew twice within this long keeps two empty heaps.
const GREW_TWICE_MS: u64 = 60_000;

/// `LARP_HEAP_AHEAD_UPLOAD_MB` (default 1024, 256-8192): the upload heaps
/// are never released while they hold no more than this (`1`).
fn upload_bound() -> u64 {
    static B: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        std::env::var("LARP_HEAP_AHEAD_UPLOAD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1024)
            .clamp(256, 8192)
            << 20
    })
}

/// `LARP_HEAP_AHEAD_UPLOAD_HEAPS` (default 4, 0-64): upload heaps made at
/// start by the worker, before the world (`1`), within the bound.
fn upload_stock() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("LARP_HEAP_AHEAD_UPLOAD_HEAPS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4).min(64)
    })
}

/// A make counts "in play" after this long since the first heap of any
/// kind (start-up, world load and warp come before).
const WARM_MS: u64 = 150_000;

/// Per kind: heaps held now, the most held at once (the high-water), the
/// most held after warm; bytes free in its heaps (idle) now and most.
static HELD: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static HELD_MAX: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static HELD_MAX_PLAY: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static IDLE_MAX: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Per kind, window and run: makes after warm, frames a make overlapped
/// (the frames from its start to its end), makes overlapping 2+ frames.
static PLAY: [[[AtomicU64; 3]; 4]; 2] = [const { [const { [const { AtomicU64::new(0) }; 3] }; 4] }; 2];

fn held_bytes(pool: &Pool) -> u64 {
    pool.heaps.iter().flatten().count() as u64 * HEAP
}

fn warm() -> bool {
    ms_now() > WARM_MS
}

/// Under the lock, after a heap of `kind` is installed.
fn note_held(pool: &Pool, kind: Kind) {
    if ahead_mode() == 0 {
        return;
    }
    let n = pool.heaps.iter().flatten().count() as u64;
    let k = kind as usize;
    HELD[k].store(n, Ordering::Relaxed);
    HELD_MAX[k].fetch_max(n, Ordering::Relaxed);
    if warm() {
        HELD_MAX_PLAY[k].fetch_max(n, Ordering::Relaxed);
    }
}

/// A heap of `kind` was made, begun in frame `from` (now ended).
fn make_span(kind: Kind, from: u64) {
    let frames = crate::frame::current().saturating_sub(from) + 1;
    for w in &PLAY {
        let k = &w[kind as usize];
        if warm() {
            k[0].fetch_add(1, Ordering::Relaxed);
        }
        k[1].fetch_add(frames, Ordering::Relaxed);
        if frames >= 2 {
            k[2].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Bytes cut per kind since the start (`1` only), its rate (bytes/s, the
/// peak decaying a tenth a tick), the worker's last look.
static CUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static RATE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static RATE_PEAK: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Per kind: when (ms) its last two heaps were made.
static GREW: Mutex<[[u64; 2]; 4]> = Mutex::new([[0; 2]; 4]);

/// The kind's line ([`AHEAD_LOW`]).
fn line(kind: Kind) -> u64 {
    let rate = RATE[kind as usize].load(Ordering::Relaxed);
    (rate * LEAD_MS / 1000).clamp(AHEAD_LOW, 2 * HEAP)
}

/// Empty heaps a kind keeps: two if it grew twice in [`GREW_TWICE_MS`] or
/// its line is past one heap, else one.
fn spares(kind: usize) -> usize {
    if kind == Kind::Card as usize && crate::cardmem::over_target() {
        return 0;
    }
    let [a, b] = GREW.lock().unwrap_or_else(|e| e.into_inner())[kind];
    let now = ms_now();
    let twice = a != 0 && b != 0 && now.saturating_sub(a.min(b)) < GREW_TWICE_MS;
    let s = if twice || RATE[kind].load(Ordering::Relaxed) * LEAD_MS / 1000 > HEAP { 2 } else { 1 };
    if kind == Kind::Card as usize && crate::cardmem::low_vram() { s.min(1) } else { s }
}

/// A heap of `kind` is being made (on demand or ahead): kept for [`spares`].
fn note_grown(kind: Kind) {
    let mut g = GREW.lock().unwrap_or_else(|e| e.into_inner());
    let k = &mut g[kind as usize];
    *k = [k[1], ms_now().max(1)];
}

/// Under the lock: whether `pool` of `kind` is short of room ahead.
fn short_of_room(pool: &Pool, kind: Kind) -> bool {
    let (free, empty) =
        pool.heaps.iter().flatten().fold((0u64, 0usize), |(f, e), h| (f + h.free_bytes, e + usize::from(h.empty())));
    free < line(kind) && empty < spares(kind as usize)
}

/// One making of a kind's heap at a time (`1`).
static MAKING: Mutex<[bool; 4]> = Mutex::new([false; 4]);
static MADE_CV: std::sync::Condvar = std::sync::Condvar::new();

/// Held while making a heap of its kind.
struct MakingGuard(usize);
impl Drop for MakingGuard {
    fn drop(&mut self) {
        if self.0 < 4 {
            MAKING.lock().unwrap_or_else(|e| e.into_inner())[self.0] = false;
            MADE_CV.notify_all();
        }
    }
}

/// `Some`: make it (no other making of `kind`). `None`: another making of
/// `kind` ended while this waited (at most a second): take again.
fn making_turn(kind: Kind) -> Option<MakingGuard> {
    let k = kind as usize;
    let mut m = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if !m[k] {
        m[k] = true;
        return Some(MakingGuard(k));
    }
    let began = std::time::Instant::now();
    while m[k] && began.elapsed() < std::time::Duration::from_secs(1) {
        m = MADE_CV.wait_timeout(m, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
    let ns = began.elapsed().as_nanos() as u64;
    if !AHEAD_WORKER.get() {
        ahead_add(kind, A_JOINED, 1);
        ahead_add(kind, A_JOINED + 1, ns);
    }
    if m[k] {
        // Still making after a second: this one makes its own (counted).
        ahead_add(kind, A_JOIN_GAVE_UP, 1);
        return Some(MakingGuard(usize::MAX));
    }
    None
}

fn ahead_mode() -> u8 {
    static M: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *M.get_or_init(|| {
        let m = match std::env::var("LARP_HEAP_AHEAD").as_deref().map(str::trim) {
            Ok("report") => 1,
            Ok("0") | Ok("off") => 0,
            _ => 2,
        };
        if m != 0 {
            let _ = ms_now(); // the clock of "after warm" starts here
            tracing::info!(
                "LARP_HEAP_AHEAD={}: makes of {} MiB heaps of placed buffers counted by kind and thread{}",
                if m == 1 { "report" } else { "1" },
                HEAP >> 20,
                if m == 2 {
                    format!(
                        "; the next heap made ahead on a worker when a kind's free room falls under its line (its use over {LEAD_MS} ms, {} MB to two heaps) with fewer empty heaps than its spares (two for a kind that grew twice in a minute); one making of a kind at a time (card heaps under the card target)",
                        AHEAD_LOW >> 20
                    )
                } else {
                    String::new()
                }
            );
        }
        m
    })
}

/// The worker, started at the first take with `1` (it stocks the upload
/// kind at once).
fn ahead_start() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("larp-heap-ahead".into()).spawn(ahead_worker) {
            tracing::warn!(error = %e, "LARP_HEAP_AHEAD: no worker thread; heaps are made on demand as today");
        }
    });
}

/// Per kind: on demand on frame threads, unnamed title threads, named layer
/// threads (count, ns each), made ahead (count, ns), refused by the card's
/// target, wanted. Window [0] and run [1].
const A_FRAME: usize = 0;
const A_TITLE: usize = 2;
const A_LAYER: usize = 4;
const A_AHEAD: usize = 6;
const A_REFUSED: usize = 8;
const A_WANTED: usize = 9;
/// A heap made ahead released again while empty within [`FIGHT_S`] (by
/// `crate::memman`'s release of empty spares under RAM pressure): the two
/// would make and release heaps in turn, so heaps of that kind are not
/// made ahead for [`HOLD_S`]; and asks skipped while so held.
const A_FOUGHT: usize = 10;
const A_HELD: usize = 11;
/// Takes short of room that waited for another making of the kind (count,
/// ns), and those that gave up after a second and made their own.
const A_JOINED: usize = 12;
const A_JOIN_GAVE_UP: usize = 14;
const A_N: usize = 15;
const FIGHT_S: u64 = 10;
const HOLD_S: u64 = 30;
/// Per kind: the last heap made ahead (its raw pointer, 0 none) and when
/// (ms since the first), and the end of a hold (ms; 0 none).
static LAST_AHEAD: Mutex<[(usize, u64, u64); 4]> = Mutex::new([(0, 0, 0); 4]);

fn ms_now() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}
static AHEAD_COUNTS: [[[AtomicU64; A_N]; 4]; 2] = [const { [const { [const { AtomicU64::new(0) }; A_N] }; 4] }; 2];
static AHEAD_LONGEST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn ahead_add(kind: Kind, at: usize, n: u64) {
    for w in &AHEAD_COUNTS {
        w[kind as usize][at].fetch_add(n, Ordering::Relaxed);
    }
}

thread_local! {
    static AHEAD_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `take` made a heap of `kind` in `ns` (any thread; the worker's own are
/// counted by it).
fn ahead_made_on_demand(kind: Kind, ns: u64) {
    if AHEAD_WORKER.get() {
        return;
    }
    let at = if false {
        A_FRAME
    } else if std::thread::current().name().is_none() {
        A_TITLE
    } else {
        A_LAYER
    };
    ahead_add(kind, at, 1);
    ahead_add(kind, at + 1, ns);
    for l in &AHEAD_LONGEST {
        l.fetch_max(ns, Ordering::Relaxed);
    }
}

static WANT: [std::sync::atomic::AtomicBool; 4] = [const { std::sync::atomic::AtomicBool::new(false) }; 4];
static WAKE_LOCK: Mutex<bool> = Mutex::new(false);
static WAKE: std::sync::Condvar = std::sync::Condvar::new();

fn ahead_want(kind: Kind) {
    if WANT[kind as usize].swap(true, Ordering::Relaxed) {
        return;
    }
    ahead_add(kind, A_WANTED, 1);
    ahead_start();
    *WAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = true;
    WAKE.notify_one();
}

fn ahead_worker() {
    AHEAD_WORKER.set(true);
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    upload_prestock();
    let mut last = std::time::Instant::now();
    let mut last_cut = [0u64; 4];
    loop {
        {
            // Woken by a take short of room, else a look every 100 ms.
            let mut woken = WAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if !*woken {
                woken = WAKE.wait_timeout(woken, std::time::Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
            }
            *woken = false;
        }
        // Each kind's use rate: the peak, decaying a tenth a look.
        let dt = last.elapsed().as_secs_f64().max(0.01);
        last = std::time::Instant::now();
        for k in 0..4 {
            let cut = CUT[k].load(Ordering::Relaxed);
            let now_rate = (cut.saturating_sub(last_cut[k]) as f64 / dt) as u64;
            last_cut[k] = cut;
            let r = RATE[k].load(Ordering::Relaxed);
            let r = now_rate.max(r - r / 10);
            RATE[k].store(r, Ordering::Relaxed);
            RATE_PEAK[k].fetch_max(r, Ordering::Relaxed);
        }
        for kind in [Kind::Card, Kind::Upload, Kind::ReadBack, Kind::Shared] {
            // A kind in use is looked at whether asked or not (the line
            // moves with the rate); at most two heaps of it a look.
            let asked = WANT[kind as usize].swap(false, Ordering::Relaxed);
            let used = CUT[kind as usize].load(Ordering::Relaxed) != 0;
            if asked || used {
                for _ in 0..2 {
                    if !ahead_make(kind) {
                        break;
                    }
                }
            }
        }
    }
}

/// The worker: the next heap of `kind`, if its heaps are still short of
/// room; whether one was made.
fn ahead_make(kind: Kind) -> bool {
    let now = ms_now();
    let last = LAST_AHEAD.lock().unwrap_or_else(|e| e.into_inner())[kind as usize];
    if last.2 > now {
        ahead_add(kind, A_HELD, 1);
        return false;
    }
    {
        let pools = pools();
        let pool = &pools[kind as usize];
        if pool.refused {
            return false;
        }
        // The last heap made ahead gone again soon after: released while
        // empty (a heap given back by its pieces is released only when
        // another stands empty, which is then not this ask): hold off.
        if last.0 != 0
            && now.saturating_sub(last.1) < FIGHT_S * 1000
            && !pool.heaps.iter().flatten().any(|h| h.heap.as_raw() as usize == last.0)
        {
            drop(pools);
            ahead_add(kind, A_FOUGHT, 1);
            let mut l = LAST_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            l[kind as usize] = (0, now, now + HOLD_S * 1000);
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::info!(
                    "LARP_HEAP_AHEAD: a heap made ahead was released again while empty within {FIGHT_S} s (RAM release of spares); that kind is not made ahead for {HOLD_S} s at a time (said once)"
                );
            });
            return false;
        }
        if !short_of_room(pool, kind) {
            return false;
        }
    }
    if kind == Kind::Card && !crate::cardmem::may_grow(HEAP) {
        ahead_add(kind, A_REFUSED, 1);
        return false;
    }
    if kind == Kind::Upload && HELD[Kind::Upload as usize].load(Ordering::Relaxed) * HEAP + HEAP > upload_bound() {
        return false;
    }
    // A take of this kind making one now: that one serves.
    let _making = {
        let mut m = MAKING.lock().unwrap_or_else(|e| e.into_inner());
        if m[kind as usize] {
            return false;
        }
        m[kind as usize] = true;
        MakingGuard(kind as usize)
    };
    note_grown(kind);
    let Some(host) = crate::host::host() else { return false };
    let desc = heap_desc(kind);
    let mut heap: Option<ID3D12Heap> = None;
    let began = std::time::Instant::now();
    let from = crate::frame::current();
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    make_span(kind, from);
    let Some(heap) = made.ok().and(heap) else { return false };
    ahead_add(kind, A_AHEAD, 1);
    ahead_add(kind, A_AHEAD + 1, began.elapsed().as_nanos() as u64);
    crate::made::at("heap of placed buffers", HEAP);
    crate::hostmem::heap_of_pieces(kind.place(), HEAP);
    if kind == Kind::Card {
        crate::residency::set_heap(&host.device, &heap, crate::residency::Priority::Critical);
    }
    crate::host::name(&heap, || "a heap of placed buffers (made ahead)".into());
    let mut free = BTreeMap::new();
    free.insert(0, HEAP);
    LAST_AHEAD.lock().unwrap_or_else(|e| e.into_inner())[kind as usize] = (heap.as_raw() as usize, now, 0);
    let made = Heap { heap, free, free_bytes: HEAP };
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    match pool.heaps.iter().position(Option::is_none) {
        Some(i) => pool.heaps[i] = Some(made),
        None => pool.heaps.push(Some(made)),
    }
    note_held(pool, kind);
    true
}

/// The worker's start (`1`): the upload kind stocked with
/// [`upload_stock`] empty heaps, within its bound, before the world loads.
/// Made with the kind's making held, one at a time.
fn upload_prestock() {
    let want = upload_stock() as u64;
    let Some(host) = crate::host::host() else { return };
    for _ in 0..want {
        let held = {
            let pools = pools();
            held_bytes(&pools[Kind::Upload as usize])
        };
        if held / HEAP >= want || held + HEAP > upload_bound() {
            break;
        }
        let _making = {
            let mut m = MAKING.lock().unwrap_or_else(|e| e.into_inner());
            if m[Kind::Upload as usize] {
                break;
            }
            m[Kind::Upload as usize] = true;
            MakingGuard(Kind::Upload as usize)
        };
        let desc = heap_desc(Kind::Upload);
        let mut heap: Option<ID3D12Heap> = None;
        let began = std::time::Instant::now();
        // SAFETY: plain creation.
        let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
        let Some(heap) = made.ok().and(heap) else { break };
        PRESTOCK.fetch_add(1, Ordering::Relaxed);
        PRESTOCK_NS.fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        crate::made::at("heap of placed buffers", HEAP);
        crate::hostmem::heap_of_pieces(Kind::Upload.place(), HEAP);
        crate::host::name(&heap, || "a heap of placed buffers (upload, stocked at start)".into());
        let mut free = BTreeMap::new();
        free.insert(0, HEAP);
        let made = Heap { heap, free, free_bytes: HEAP };
        let mut pools = pools();
        let pool = &mut pools[Kind::Upload as usize];
        match pool.heaps.iter().position(Option::is_none) {
            Some(i) => pool.heaps[i] = Some(made),
            None => pool.heaps.push(Some(made)),
        }
        note_held(pool, Kind::Upload);
    }
}
static PRESTOCK: AtomicU64 = AtomicU64::new(0);
static PRESTOCK_NS: AtomicU64 = AtomicU64::new(0);

/// Every 5 s (`crate::host`'s report) and at exit.
pub(crate) fn ahead_report() {
    if ahead_mode() != 0 {
        ahead_line(false);
    }
}

fn ahead_line(exit: bool) {
    let w = usize::from(exit);
    let get = |a: &AtomicU64| if exit { a.load(Ordering::Relaxed) } else { a.swap(0, Ordering::Relaxed) };
    const NAMES: [&str; 4] = ["card", "upload", "read-back", "shared"];
    let kinds = [Kind::Card, Kind::Upload, Kind::ReadBack, Kind::Shared];
    // Free bytes in each kind's heaps (held idle), now.
    let idle_now: [u64; 4] = {
        let pools = pools();
        std::array::from_fn(|k| pools[k].heaps.iter().flatten().map(|h| h.free_bytes).sum())
    };
    for (k, i) in idle_now.iter().enumerate() {
        IDLE_MAX[k].fetch_max(*i, Ordering::Relaxed);
    }
    let mut parts = Vec::new();
    for (k, name) in NAMES.iter().enumerate() {
        let c: [u64; A_N] = std::array::from_fn(|i| get(&AHEAD_COUNTS[w][k][i]));
        if c.iter().all(|&x| x == 0) {
            continue;
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        parts.push(format!(
            "{name}: on demand on frame threads {} ({:.1} ms), title threads {} ({:.1} ms), layer threads {} ({:.1} ms); \
             made ahead {} ({:.1} ms), refused by the card target {}, asked ahead {}, released again while empty within {FIGHT_S} s (then held {HOLD_S} s) {}, asks skipped while held {}; takes that waited for another making of the kind {} ({:.1} ms; gave up after 1 s and made their own {}); use rate now {:.0} MB/s (peak {:.0}), line {} MB, spares kept {}; heaps held now {} (high-water {}, after warm {}), \
             idle in them now {:.0} MB (most {:.0} MB); made after warm {} (aim 0 for upload), frames a make overlapped {}, \
             makes over 2+ frames {}",
            c[A_FRAME],
            ms(c[A_FRAME + 1]),
            c[A_TITLE],
            ms(c[A_TITLE + 1]),
            c[A_LAYER],
            ms(c[A_LAYER + 1]),
            c[A_AHEAD],
            ms(c[A_AHEAD + 1]),
            c[A_REFUSED],
            c[A_WANTED],
            c[A_FOUGHT],
            c[A_HELD],
            c[A_JOINED],
            ms(c[A_JOINED + 1]),
            c[A_JOIN_GAVE_UP],
            RATE[k].load(Ordering::Relaxed) as f64 / 1048576.0,
            RATE_PEAK[k].load(Ordering::Relaxed) as f64 / 1048576.0,
            line(kinds[k]) >> 20,
            spares(k),
            HELD[k].load(Ordering::Relaxed),
            HELD_MAX[k].load(Ordering::Relaxed),
            HELD_MAX_PLAY[k].load(Ordering::Relaxed),
            idle_now[k] as f64 / 1048576.0,
            IDLE_MAX[k].load(Ordering::Relaxed) as f64 / 1048576.0,
            get(&PLAY[w][k][0]),
            get(&PLAY[w][k][1]),
            get(&PLAY[w][k][2]),
        ));
    }
    let longest = get(&AHEAD_LONGEST[w]);
    tracing::info!(
        "heap ahead (LARP_HEAP_AHEAD={}) {}: heaps of {} MiB {}; longest on demand {:.3} ms; upload heaps stocked at start {} ({:.1} ms), kept while held is at most {} MB",
        if ahead_mode() == 2 { "1" } else { "report" },
        if exit { "at exit, the whole run" } else { "the last 5 s" },
        HEAP >> 20,
        if parts.is_empty() { "none made".to_string() } else { parts.join("; ") },
        longest as f64 / 1e6,
        PRESTOCK.load(Ordering::Relaxed),
        PRESTOCK_NS.load(Ordering::Relaxed) as f64 / 1e6,
        upload_bound() >> 20
    );
}
