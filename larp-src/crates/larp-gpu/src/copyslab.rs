//! Host copies of small title buffers cut from standing heaps
//! (`LARP_COPY_SLABS=report|verify|1`), and one maker per new copy
//! (`LARP_ONE_MAKER=report|1`). Both off by default; unset, each hook is one
//! cached load and today's code runs.
//!
//! Why (RESEARCH-SUBMIT-STALL-6DEC.md 0, 4; RESEARCH-CNF-ARCHITECTURE-6DEC.md
//! 2 rule 7, problem 2.3): the 100-420 ms frames are a recording thread
//! blocked off the processor while it makes, at first use, the committed
//! host copy of a small title buffer (`crate::shadow` `mirrored` ->
//! `Host::shared_buffer`); the base author's rule "no kernel allocation on a
//! frame thread" stops short of exactly these copies, because a committed
//! buffer is the only kind the system hands out zeroed.
//!
//! # Slabs
//!
//! Choice: placed buffers in standing heaps, not sub-ranges of large
//! buffers. A copy's `buffer` is bound and viewed at offset 0 everywhere
//! (vertex and index views, root views by GPU address, buffer views with
//! `FirstElement` from the title's own offset in the copy, copies of ranges
//! by offset, `Shadow::host_shape`'s width bounding views): a sub-range would
//! need its base offset added at every one of those places, and a buffer
//! view's `FirstElement` is in elements, so a base offset that is not a
//! multiple of every stride used (structured strides of any size, raw views
//! of 16 bytes) cannot be expressed at all. A placed buffer is its own
//! resource of exactly today's width (the copy's size on 64 KiB), at offset
//! 0, at a 64 KiB-aligned place of a heap (the alignment D3D12 places
//! buffers on), so nothing outside `mirrored` changes. Buffers need no
//! aliasing barrier or initialisation between submissions (see
//! `crate::heaps` `Tiles`).
//!
//! - Size classes: whole 64 KiB steps, 64 KiB to 960 KiB (15 classes; a copy
//!   of 1 MiB or more may go to the card's memory, `shadow::card_for`, and
//!   stays as today). A piece is a placed buffer of its class's exact size,
//!   made once with its heap and mapped once, kept for the run.
//! - Heaps of about 4 MiB per class (at least 4 pieces), made by the worker
//!   thread `larp-copy-slabs`: one per class at start, more when a class's
//!   stock falls under a quarter of a heap, up to `LARP_COPY_SLABS_MB`
//!   (default 256, 16-4096) in all.
//! - Hand-out (`take`): a free piece popped (no runtime call). A piece given
//!   back is zeroed by the worker before it is free again (a committed buffer
//!   starts zeroed, and a copy is read where nothing was written); if a class
//!   has no zeroed piece, the asking thread zeroes a returned one itself
//!   (a memset, no kernel call); with none at all, the copy is committed as
//!   today (counted: under the bound that is a must-be-zero miss of the
//!   stock; over it, said as the bound).
//! - Give back (`give_back`, from `impl Drop for Shadow`): through
//!   `crate::host::retire`, so the piece waits for every submission running
//!   at the drop; then it goes to the dirty list only if its resource has no
//!   other reference (`crate::host::references` = 1: no list, view slot or
//!   staged view keeps it); else it is parked and looked at again by the
//!   worker, and retired once more when free.
//! - Memory type: `LARP_COPY_SLABS_MEM=pc` (default, today's: custom heap,
//!   write-back CPU pages, the PC's memory, shaders read and write) or `card`
//!   (a GPU upload heap: the card's memory, the CPU maps it write-combined;
//!   the copy is then marked `mapped`, as a mapped window is). PC heaps count
//!   in the PC's memory shared with the card, not in the card's budget, and
//!   displace nothing at the card's target; card heaps count in the card's
//!   budget and, at the target, take the place of the kept texture cache
//!   first (`crate::cardmem` order of giving up).
//!
//! `report`: no change; per 5 s and at exit, copies under 1 MiB made by
//! class (count, MB), how many on frame threads, alive now by class and MB,
//! creations a frame today. `verify` = `1` plus a zero check of sampled
//! pieces at hand-out and a sampled compare of a copy's bytes with the
//! title's after its first update. Must be zero: a piece handed to two live
//! copies; a piece given back before the submissions it waited for finished;
//! a piece still referenced at hand-out; bytes differ; a piece not zero at
//! hand-out; a frame-thread kernel create the stock should have served
//! (under the bound).
//!
//! # One maker
//!
//! `crate::shadow` `lookup` makes a new copy with no table lock held and
//! drops it if another thread stored one first. `LARP_ONE_MAKER=1` adds a
//! "being made" state: the first thread to plan a copy for an entry (start,
//! end, buffer object, class) makes it; another thread that plans the same
//! waits until that making ends and asks again (then finds it stored).
//! `report`: no change; makes that began while another thread was making
//! the same copy (what `1` would avoid), and copies lost by reason.
//! Must be zero (`1`): a waiter whose answer does not hold its asked range.
//! A wait longer than 200 ms gives up and makes (counted; should be 0).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

const STEP: u64 = 64 << 10;
/// Classes 1..=15 (64 KiB to 960 KiB), index class - 1.
const CLASSES: usize = 15;
/// About this many bytes a heap.
const HEAP_TARGET: u64 = 4 << 20;

fn class_of(size: u64) -> Option<usize> {
    if size == 0 || !size.is_multiple_of(STEP) {
        return None;
    }
    let c = (size / STEP) as usize;
    (1..=CLASSES).contains(&c).then_some(c - 1)
}

fn class_bytes(i: usize) -> u64 {
    (i as u64 + 1) * STEP
}

fn pieces_per_heap(i: usize) -> u64 {
    (HEAP_TARGET / class_bytes(i)).max(4)
}

// ------------------------------------------------------------ switches

/// `LARP_COPY_SLABS`: 0 off, 1 report, 2 verify, 3 live (`1`).
pub(crate) fn mode() -> u8 {
    static M: OnceLock<u8> = OnceLock::new();
    *M.get_or_init(|| {
        let m = match std::env::var("LARP_COPY_SLABS").as_deref().map(str::trim) {
            Ok("0") | Ok("off") => 0,
            Ok("report") => 1,
            Ok("verify") => 2,
            _ => 3,
        };
        if m != 0 {
            tracing::info!(
                "LARP_COPY_SLABS={}: host copies under 1 MiB {}; memory {} (LARP_COPY_SLABS_MEM); bound {} MB \
                 (LARP_COPY_SLABS_MB)",
                ["", "report", "verify", "1"][m as usize],
                if m == 1 { "counted by size class, PC and card kinds (no change)" } else { "cut from standing heaps by size class, PC copies and card kinds (card heaps under LARP_COPY_SLABS_CARD_MB, default 1024, and the card target)" },
                if mem_card() { "card (GPU upload heap)" } else { "pc (as today)" },
                bound() >> 20
            );
        }
        m
    })
}

fn live() -> bool {
    mode() >= 2
}

/// `LARP_COPY_SLABS_MEM=card`: the slabs in the card's memory the CPU maps.
fn mem_card() -> bool {
    static C: OnceLock<bool> = OnceLock::new();
    *C.get_or_init(|| std::env::var("LARP_COPY_SLABS_MEM").is_ok_and(|v| v.trim() == "card"))
}

fn bound() -> u64 {
    static B: OnceLock<u64> = OnceLock::new();
    *B.get_or_init(|| {
        std::env::var("LARP_COPY_SLABS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
            .clamp(16, 4096)
            << 20
    })
}

/// `LARP_ONE_MAKER`: 0 off, 1 report, 2 live (`1`).
pub(crate) fn one_maker_mode() -> u8 {
    static M: OnceLock<u8> = OnceLock::new();
    *M.get_or_init(|| {
        let m = match std::env::var("LARP_ONE_MAKER").as_deref().map(str::trim) {
            Ok("0") | Ok("off") => 0,
            Ok("report") => 1,
            _ => 2,
        };
        if m != 0 {
            tracing::info!(
                "LARP_ONE_MAKER={}: {}",
                if m == 1 { "report" } else { "1" },
                if m == 1 {
                    "copies made while another thread made the same one counted (no change)"
                } else {
                    "one thread makes a new host copy, others wanting it wait for it"
                }
            );
        }
        m
    })
}

// ------------------------------------------------------------ counters

#[derive(Clone, Copy)]
#[repr(usize)]
enum C {
    // report (and every mode): copies under 1 MiB made (mirrored), on frame threads, their bytes
    Made,
    MadeFrame,
    MadeBytes,
    // live
    Served,
    ServedZeroedHere,
    Committed,
    MissStock,
    OverBound,
    GivenBack,
    Returned,
    Parked,
    Unparked,
    Zeroed,
    HeapsMade,
    HeapBytes,
    // must be zero
    Double,
    BackEarly,
    StillReferenced,
    NotZero,
    Differs,
    // verify's compare
    Compared,
    CompareSkipped,
    TitleMoving,
    ZeroChecked,
    // one maker
    MakesBegun,
    WouldWait,
    Waits,
    WaitNs,
    Avoided,
    MadeAfterWait,
    WaitTimeouts,
    WrongAnswer,
    LostBeaten,
    LostChanged,
    // card kinds, live
    CardServed,
    CardServedFresh,
    CardCommitted,
    CardOverBound,
    CardBudget,
    CardRare,
    CardBurst,
    CardCommittedFrame,
    CardCommittedAhead,
    CardServedFrame,
    CardServedAhead,
    CardHeapsMade,
    CardHeapBytes,
    CardFills,
    CardFillBytes,
    CardReturned,
    CardGivenBack,
    // card kinds, must be zero
    CardMissStock,
    CardFillLost,
}
const CN: usize = C::CardFillLost as usize + 1;

static WIN: [AtomicU64; CN] = [const { AtomicU64::new(0) }; CN];
static RUN: [AtomicU64; CN] = [const { AtomicU64::new(0) }; CN];
static FRAME_MADE: AtomicU64 = AtomicU64::new(0);
static FRAME_MADE_MAX: AtomicU64 = AtomicU64::new(0);
/// Copies under 1 MiB made by class (report), the window's and the run's,
/// and alive now (mirrored, PC memory).
static BY_CLASS: [[AtomicU64; CLASSES]; 2] = [const { [const { AtomicU64::new(0) }; CLASSES] }; 2];
static ALIVE: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static WAIT_LONGEST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[inline]
fn add(c: C, n: u64) {
    WIN[c as usize].fetch_add(n, Relaxed);
    RUN[c as usize].fetch_add(n, Relaxed);
}

fn said_once(c: C, what: &str) {
    if RUN[c as usize].load(Relaxed) == 1 {
        tracing::error!("LARP_COPY_SLABS / LARP_ONE_MAKER: {what} (must be zero; said once)");
    }
}

// ------------------------------------------------------------ pieces

/// A standing piece: a placed buffer of its class, mapped.
struct Piece {
    resource: ID3D12Resource,
    /// The PC slabs' mapping; null for a card piece (not mapped).
    data: *mut u8,
    id: u32,
    /// A card piece never handed out: its heap was made zeroed. A piece
    /// handed out before holds what its last copy left.
    fresh: bool,
}
// SAFETY: D3D12 resources are free-threaded; `data` is a mapping of the
// resource that lives as long as it.
unsafe impl Send for Piece {}

struct Class {
    free: Vec<Piece>,
    dirty: Vec<Piece>,
    parked: Vec<Piece>,
}

struct Slabs {
    classes: Vec<Mutex<Class>>,
    /// Per piece id: handed to a live copy now.
    live: Mutex<Vec<bool>>,
    bytes: AtomicU64,
    next_id: AtomicU64,
    /// Heaps, kept for the run.
    heaps: Mutex<Vec<ID3D12Heap>>,
    wake: Condvar,
    wake_lock: Mutex<bool>,
    /// The worker made its first heap of every class (a stock miss before
    /// that is the start's, not counted as must-be-zero).
    ready: AtomicBool,
    /// The card kinds (`Shadow::uploaded_copy`, `Shadow::owned_copy`): pieces
    /// in DEFAULT-heap card heaps by class, their bytes, per class whether a
    /// copy asked for one (the worker grows only those) and whether its
    /// first heap is made (a miss before is the class's start, not counted
    /// must-be-zero).
    card_classes: Vec<Mutex<Class>>,
    card_bytes: AtomicU64,
    card_wanted: [AtomicBool; CLASSES],
    card_ready: [AtomicBool; CLASSES],
    /// Asks per class (a class other than 64 KiB gets a heap only once
    /// asked [`CARD_RARE_ASKS`] times: F7 spent 13 heaps of 16 MiB on
    /// classes of 1-3 copies and ran the 64 KiB class over the bound).
    card_asks: [AtomicU64; CLASSES],
    /// Per class: since when (ns of [`now_ns`], 0 none) the stock is low
    /// and the worker was asked for another heap and has not answered.
    card_low_since: [AtomicU64; CLASSES],
    /// The worker is making a card heap of this class now.
    card_making: [AtomicBool; CLASSES],
    /// The card's target refused the last heap asked (`cardmem::may_grow`).
    card_refused: AtomicBool,
}
// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Slabs {}
// SAFETY: as above.
unsafe impl Sync for Slabs {}

fn slabs() -> Option<&'static Slabs> {
    static S: OnceLock<Option<Slabs>> = OnceLock::new();
    S.get_or_init(|| {
        if !live() {
            return None;
        }
        if mem_card() && !gpu_upload_supported() {
            tracing::warn!("LARP_COPY_SLABS_MEM=card: the host has no GPU upload heaps; slabs stay off (copies as today)");
            return None;
        }
        let s = Slabs {
            classes: (0..CLASSES).map(|_| Mutex::new(Class { free: Vec::new(), dirty: Vec::new(), parked: Vec::new() })).collect(),
            live: Mutex::new(Vec::new()),
            bytes: AtomicU64::new(0),
            next_id: AtomicU64::new(0),
            heaps: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            wake_lock: Mutex::new(false),
            ready: AtomicBool::new(false),
            card_classes: (0..CLASSES)
                .map(|_| Mutex::new(Class { free: Vec::new(), dirty: Vec::new(), parked: Vec::new() }))
                .collect(),
            card_bytes: AtomicU64::new(0),
            card_wanted: [const { AtomicBool::new(false) }; CLASSES],
            card_ready: [const { AtomicBool::new(false) }; CLASSES],
            card_asks: [const { AtomicU64::new(0) }; CLASSES],
            card_low_since: [const { AtomicU64::new(0) }; CLASSES],
            card_making: [const { AtomicBool::new(false) }; CLASSES],
            card_refused: AtomicBool::new(false),
        };
        let spawned = std::thread::Builder::new().name("larp-copy-slabs".into()).spawn(worker);
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "LARP_COPY_SLABS: no worker thread; slabs stay off");
            return None;
        }
        Some(s)
    })
    .as_ref()
}

fn gpu_upload_supported() -> bool {
    if !crate::hostcaps::cpu_visible_vram_enabled() {
        return false;
    }
    let Some(host) = crate::host::host() else { return false };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe {
        host.device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS16,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    asked.is_ok() && options.GPUUploadHeapSupported.as_bool()
}

fn nudge(s: &Slabs) {
    *s.wake_lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    s.wake.notify_one();
}

/// A heap of class `i` and its pieces, made on the worker. `false` if none
/// could be made (said once).
fn make_heap(s: &Slabs, i: usize) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let piece = class_bytes(i);
    let n = pieces_per_heap(i);
    let size = piece * n;
    if s.bytes.load(Relaxed) + size > bound() {
        return false;
    }
    let card = mem_card();
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: if card {
            D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() }
        } else {
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            }
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(error = ?made.err(), size, "LARP_COPY_SLABS: a standing heap could not be made (said once)"));
        return false;
    };
    crate::host::name(&heap, || format!("copy slabs, class {} KiB", piece >> 10));
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    let mut pieces = Vec::with_capacity(n as usize);
    for k in 0..n {
        let rd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: piece,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: a heap of ours, a piece of it nothing else lies in.
        let placed = unsafe { host.device.CreatePlacedResource(&heap, k * piece, &rd, D3D12_RESOURCE_STATE_COMMON, None, &mut r) };
        let Some(r) = placed.ok().and(r) else { break };
        let mut data = std::ptr::null_mut();
        // SAFETY: a live buffer in memory the CPU maps, mapped whole, for the run.
        if unsafe { r.Map(0, None, Some(&mut data)) }.is_err() {
            break;
        }
        let id = s.next_id.fetch_add(1, Relaxed) as u32;
        pieces.push(Piece { resource: r, data: data.cast(), id, fresh: true });
    }
    if pieces.is_empty() {
        return false;
    }
    {
        let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
        let want = s.next_id.load(Relaxed) as usize;
        if live.len() < want {
            live.resize(want, false);
        }
    }
    s.heaps.lock().unwrap_or_else(|e| e.into_inner()).push(heap);
    s.bytes.fetch_add(size, Relaxed);
    add(C::HeapsMade, 1);
    add(C::HeapBytes, size);
    s.classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.extend(pieces);
    true
}

fn zero(p: &Piece, bytes: u64) {
    // SAFETY: the piece's mapping, `bytes` long; no copy holds the piece.
    unsafe { std::ptr::write_bytes(p.data, 0, bytes as usize) };
}

fn worker() {
    // Below the frame's threads.
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    // The slabs are made by `slabs()` on another thread; wait for them.
    let s = loop {
        if let Some(s) = slabs() {
            break s;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // At start: one heap a class.
    for i in 0..CLASSES {
        make_heap(s, i);
    }
    s.ready.store(true, Relaxed);
    // The card kinds' 64 KiB class (F7: 16,491 of 16,510 card makes) is
    // stocked at start with two heaps, under bound and the card target: its
    // first makes come at the load in bursts.
    s.card_wanted[0].store(true, Relaxed);
    for _ in 0..2 {
        s.card_making[0].store(true, Relaxed);
        let made = make_card_heap(s, 0);
        s.card_making[0].store(false, Relaxed);
        if !made {
            break;
        }
        s.card_ready[0].store(true, Relaxed);
    }
    tracing::info!(
        "LARP_COPY_SLABS: standing heaps made at start: {:.1} MB in {} heaps",
        s.bytes.load(Relaxed) as f64 / 1048576.0,
        s.heaps.lock().unwrap_or_else(|e| e.into_inner()).len()
    );
    loop {
        {
            let mut woken = s.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !*woken {
                woken = s.wake.wait_timeout(woken, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
            }
            *woken = false;
        }
        card_turn(s);
        for i in 0..CLASSES {
            // Zero what was given back.
            let dirty = std::mem::take(&mut s.classes[i].lock().unwrap_or_else(|e| e.into_inner()).dirty);
            if !dirty.is_empty() {
                for p in &dirty {
                    zero(p, class_bytes(i));
                }
                add(C::Zeroed, dirty.len() as u64);
                s.classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.extend(dirty);
            }
            // Parked pieces whose other holders let go: retired once more.
            let free_again: Vec<Piece> = {
                let mut c = s.classes[i].lock().unwrap_or_else(|e| e.into_inner());
                let (go, stay): (Vec<Piece>, Vec<Piece>) =
                    std::mem::take(&mut c.parked).into_iter().partition(|p| crate::host::references(&p.resource) == 1);
                c.parked = stay;
                go
            };
            for p in free_again {
                add(C::Unparked, 1);
                crate::host::retire(Back { piece: Some(p), class: i, started: crate::host::started(), on_card: false });
            }
            // Stock low: another heap.
            let stock = {
                let c = s.classes[i].lock().unwrap_or_else(|e| e.into_inner());
                (c.free.len() + c.dirty.len()) as u64
            };
            if stock < pieces_per_heap(i) / 4 + 1 {
                make_heap(s, i);
            }
        }
        if s.card_low_since.iter().any(|ts| ts.load(Relaxed) != 0) {
            card_turn(s);
        }
    }
}

// ------------------------------------------------------------ card slabs

/// About this many bytes a card heap of the 64 KiB class (nearly all the
/// card makes: F7 16,491 of 16,510): its bursts are served from one heap's
/// stock. Other classes: about [`CARD_HEAP_OTHER`], at least 4 pieces.
const CARD_HEAP_TARGET: u64 = 16 << 20;
const CARD_HEAP_OTHER: u64 = 2 << 20;
/// Asks before a class other than 64 KiB gets a heap.
const CARD_RARE_ASKS: u64 = 16;
/// The worker makes at most this many heaps of a class in one turn.
const CARD_HEAPS_A_TURN: usize = 4;
/// A low stock the worker has not answered in this long, then run dry on a
/// copy: the worker failed (must be zero); sooner, a burst outran it.
const CARD_LATE_NS: u64 = 250_000_000;

fn card_pieces_per_heap(i: usize) -> u64 {
    if i == 0 { CARD_HEAP_TARGET / class_bytes(0) } else { (CARD_HEAP_OTHER / class_bytes(i)).max(4) }
}

fn now_ns() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
}

/// The stock of class `i` is low: the worker is asked (the moment kept).
fn card_low(s: &Slabs, i: usize) {
    let _ = s.card_low_since[i].compare_exchange(0, now_ns(), Relaxed, Relaxed);
    nudge(s);
}

/// `LARP_COPY_SLABS_CARD_MB` (default 1024, 256 on 10-12 GB cards, 128 on <= 8 GiB cards; 16-4096):
/// the card heaps' bytes at most, pieces in use and in stock together.
fn card_bound() -> u64 {
    static B: OnceLock<u64> = OnceLock::new();
    *B.get_or_init(|| {
        let default = if crate::cardmem::figures().is_some_and(|f| f.budget <= (8 << 30)) {
            128
        } else if crate::cardmem::low_vram() {
            256
        } else {
            1024
        };
        std::env::var("LARP_COPY_SLABS_CARD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
            .clamp(16, 4096)
            << 20
    })
}

/// The worker's turn for the card classes: parked pieces whose other
/// holders let go are retired once more; a class a copy asked for whose
/// stock is under half a heap gets another.
fn card_turn(s: &Slabs) {
    for i in 0..CLASSES {
        let free_again: Vec<Piece> = {
            let mut c = s.card_classes[i].lock().unwrap_or_else(|e| e.into_inner());
            if c.parked.is_empty() {
                Vec::new()
            } else {
                let (go, stay): (Vec<Piece>, Vec<Piece>) =
                    std::mem::take(&mut c.parked).into_iter().partition(|p| crate::host::references(&p.resource) == 1);
                c.parked = stay;
                go
            }
        };
        for p in free_again {
            add(C::Unparked, 1);
            crate::host::retire(Back { piece: Some(p), class: i, started: crate::host::started(), on_card: true });
        }
        if !s.card_wanted[i].load(Relaxed) {
            s.card_low_since[i].store(0, Relaxed);
            continue;
        }
        if i != 0 && s.card_asks[i].load(Relaxed) < CARD_RARE_ASKS {
            s.card_low_since[i].store(0, Relaxed);
            continue;
        }
        for _ in 0..CARD_HEAPS_A_TURN {
            let stock = s.card_classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.len() as u64;
            if stock >= card_pieces_per_heap(i) / 2 {
                break;
            }
            s.card_making[i].store(true, Relaxed);
            let made = make_card_heap(s, i);
            s.card_making[i].store(false, Relaxed);
            if !made {
                break;
            }
            s.card_ready[i].store(true, Relaxed);
        }
        // Answered: made, or bound / target said no (counted at the miss).
        s.card_low_since[i].store(0, Relaxed);
    }
}

/// A card heap of class `i` and its pieces (placed buffers that shaders
/// may write, as `Host::uav_buffer`'s), made on the worker: only under the
/// card bound and while the card's use stays under its target with it
/// (`cardmem::may_grow`), so it never pushes the kept textures out; past
/// either, copies are committed as today. A heap made without
/// `CREATE_NOT_ZEROED` starts zeroed: its pieces are fresh.
fn make_card_heap(s: &Slabs, i: usize) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let piece = class_bytes(i);
    let n = card_pieces_per_heap(i);
    let size = piece * n;
    if s.card_bytes.load(Relaxed) + size > card_bound() {
        return false;
    }
    if !crate::cardmem::may_grow(size) {
        s.card_refused.store(true, Relaxed);
        return false;
    }
    s.card_refused.store(false, Relaxed);
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(error = ?made.err(), size, "LARP_COPY_SLABS: a card heap could not be made (said once)"));
        return false;
    };
    crate::host::name(&heap, || format!("copy slabs, card, class {} KiB", piece >> 10));
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    s.heaps.lock().unwrap_or_else(|e| e.into_inner()).push(heap.clone());
    s.card_bytes.fetch_add(size, Relaxed);
    add(C::CardHeapsMade, 1);
    add(C::CardHeapBytes, size);
    // Pieces go to the stock in batches as they are placed (F8: a heap of
    // 256 placed pieces took the worker past 250 ms at the load while the
    // class's stock was dry).
    let mut pieces = Vec::with_capacity(PUBLISH_BATCH);
    let mut any = false;
    let publish = |pieces: &mut Vec<Piece>| {
        if pieces.is_empty() {
            return;
        }
        {
            let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
            let want = s.next_id.load(Relaxed) as usize;
            if live.len() < want {
                live.resize(want, false);
            }
        }
        s.card_classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.append(pieces);
    };
    for k in 0..n {
        let rd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: piece,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: a heap of ours, a piece of it nothing else lies in.
        let placed = unsafe { host.device.CreatePlacedResource(&heap, k * piece, &rd, D3D12_RESOURCE_STATE_COMMON, None, &mut r) };
        let Some(r) = placed.ok().and(r) else { break };
        let id = s.next_id.fetch_add(1, Relaxed) as u32;
        pieces.push(Piece { resource: r, data: std::ptr::null_mut(), id, fresh: true });
        any = true;
        if pieces.len() >= PUBLISH_BATCH {
            publish(&mut pieces);
        }
    }
    publish(&mut pieces);
    any
}

/// Pieces placed before they go to the stock together.
const PUBLISH_BATCH: usize = 32;

/// `crate::shadow` `Shadow::uploaded_copy` / `Shadow::owned_copy` (not a
/// window, not an alias-pool placement), about to make a committed card
/// copy of `size` bytes (on 64 KiB): a card piece if one is in stock
/// (`None`: committed as today, counted). A piece is handed out only with
/// no other reference; one that held another copy must be filled whole by
/// this copy's first upload ([`Slab::needs_fill`]).
pub(crate) fn take_card(size: u64) -> Option<Slab> {
    if !live() {
        return None;
    }
    let i = class_of(size)?;
    let s = slabs()?;
    s.card_wanted[i].store(true, Relaxed);
    s.card_asks[i].fetch_add(1, Relaxed);
    let frame = false;
    let ahead = false;
    let piece = loop {
        let p = s.card_classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.pop();
        let Some(p) = p else { break None };
        if crate::host::references(&p.resource) != 1 {
            add(C::StillReferenced, 1);
            said_once(C::StillReferenced, "a copy slab still referenced when handed out (left out of the stock)");
            std::mem::forget(p);
            continue;
        }
        break Some(p);
    };
    let Some(piece) = piece else {
        // Why it is committed, one reason each.
        add(C::CardCommitted, 1);
        if frame {
            add(C::CardCommittedFrame, 1);
        } else if ahead {
            add(C::CardCommittedAhead, 1);
        }
        let per = class_bytes(i) * card_pieces_per_heap(i);
        let low_since = s.card_low_since[i].load(Relaxed);
        if s.card_bytes.load(Relaxed) + per > card_bound() {
            add(C::CardOverBound, 1);
        } else if s.card_refused.load(Relaxed) {
            add(C::CardBudget, 1);
        } else if i != 0 && s.card_asks[i].load(Relaxed) < CARD_RARE_ASKS {
            add(C::CardRare, 1);
        } else if low_since != 0
            && now_ns().saturating_sub(low_since) > CARD_LATE_NS
            && !s.card_making[i].load(Relaxed)
        {
            add(C::CardMissStock, 1);
            said_once(
                C::CardMissStock,
                "a card copy committed: its class's stock ran dry and the slab worker, not making a heap of it, had \
                 not answered the low stock in 250 ms (under bound and target)",
            );
        } else {
            // The stock ran dry before the worker's next heap (a burst, the
            // class's first heap, or the worker placing a heap's pieces now).
            add(C::CardBurst, 1);
        }
        card_low(s, i);
        return None;
    };
    {
        let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = live.get_mut(piece.id as usize) {
            if *l {
                add(C::Double, 1);
                said_once(C::Double, "a copy slab handed to two live copies");
            }
            *l = true;
        }
    }
    add(C::CardServed, 1);
    if frame {
        add(C::CardServedFrame, 1);
    } else if ahead {
        add(C::CardServedAhead, 1);
    }
    if piece.fresh {
        add(C::CardServedFresh, 1);
    }
    if s.card_classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.len() as u64 <= card_pieces_per_heap(i) / 2 {
        card_low(s, i);
    }
    Some(Slab { piece: Some(piece), class: i, card: false, on_card: true, compare: AtomicBool::new(false) })
}

/// A card piece's whole fill was queued with the copy's first upload
/// (`bytes`), or could not be (no upload memory: must be zero).
pub(crate) fn card_filled(bytes: Option<u64>) {
    match bytes {
        Some(b) => {
            add(C::CardFills, 1);
            add(C::CardFillBytes, b);
        }
        None => {
            add(C::CardFillLost, 1);
            said_once(C::CardFillLost, "a reused card slab got no fill (no upload memory): it holds its last copy's bytes");
        }
    }
}

fn card_live_line(what: &str, c: &[u64; CN]) {
    let g = |x: C| c[x as usize];
    let Some(s) = slabs() else { return };
    let (mut free, mut parked) = (0usize, 0usize);
    for cl in &s.card_classes {
        let cl = cl.lock().unwrap_or_else(|e| e.into_inner());
        free += cl.free.len();
        parked += cl.parked.len();
    }
    let free_mb: f64 = s
        .card_classes
        .iter()
        .enumerate()
        .map(|(i, cl)| (cl.lock().unwrap_or_else(|e| e.into_inner()).free.len() as u64 * class_bytes(i)) as f64)
        .sum::<f64>()
        / 1048576.0;
    tracing::info!(
        "copy slabs, card kinds (LARP_COPY_SLABS={}) {what}: served from card slabs {} ({:.1} % of the card-kind makes under 1 MiB; on frame threads {}, on the buffer-ahead worker {}; fresh pieces {}), committed as today {} (on frame threads {}, on the buffer-ahead worker {}; why: over the card bound {}, the card's target refused a heap {}, a rare class not asked {CARD_RARE_ASKS} times yet {}, stock ran dry before the worker's next heap {}); fills of reused pieces queued {} ({:.1} MB); copies gone {}, back to the stock {}; card heaps made {} ({:.1} MB); card slabs hold now {:.1} MB of {} MB (in stock {free} pieces, {free_mb:.1} MB: the card memory they hold beyond today's committed copies), parked {parked}; MUST BE ZERO: stock ran dry with the worker 250 ms+ late on its low stock (under bound and target) {}, reused piece with no fill {}",
        if mode() == 2 { "verify" } else { "1" },
        g(C::CardServed),
        g(C::CardServed) as f64 * 100.0 / (g(C::CardServed) + g(C::CardCommitted)).max(1) as f64,
        g(C::CardServedFrame),
        g(C::CardServedAhead),
        g(C::CardServedFresh),
        g(C::CardCommitted),
        g(C::CardCommittedFrame),
        g(C::CardCommittedAhead),
        g(C::CardOverBound),
        g(C::CardBudget),
        g(C::CardRare),
        g(C::CardBurst),
        g(C::CardFills),
        g(C::CardFillBytes) as f64 / 1048576.0,
        g(C::CardReturned),
        g(C::CardGivenBack),
        g(C::CardHeapsMade),
        g(C::CardHeapBytes) as f64 / 1048576.0,
        s.card_bytes.load(Relaxed) as f64 / 1048576.0,
        card_bound() >> 20,
        g(C::CardMissStock),
        g(C::CardFillLost),
    );
}

/// A piece on its way back: dropped by `crate::host::retire` once the
/// submissions running at the copy's drop have finished.
struct Back {
    piece: Option<Piece>,
    class: usize,
    started: u64,
    /// A card piece: back to the card stock, not to be zeroed (its next
    /// copy's first upload fills it whole).
    on_card: bool,
}

impl Drop for Back {
    fn drop(&mut self) {
        let Some(mut p) = self.piece.take() else { return };
        let Some(s) = slabs() else { return };
        if crate::host::finished() < self.started {
            add(C::BackEarly, 1);
            said_once(C::BackEarly, "a copy slab came back before the submissions it waited for finished");
        }
        let classes = if self.on_card { &s.card_classes } else { &s.classes };
        let mut c = classes[self.class].lock().unwrap_or_else(|e| e.into_inner());
        if crate::host::references(&p.resource) != 1 {
            add(C::Parked, 1);
            c.parked.push(p);
            return;
        }
        {
            let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
            match live.get_mut(p.id as usize) {
                Some(l) if *l => *l = false,
                _ => {
                    add(C::Double, 1);
                    said_once(C::Double, "a copy slab given back that was not handed out");
                }
            }
        }
        if self.on_card {
            add(C::CardGivenBack, 1);
            p.fresh = false;
            c.free.push(p);
        } else {
            add(C::GivenBack, 1);
            c.dirty.push(p);
        }
    }
}

/// A slab a copy holds (`crate::shadow::Shadow::slab`).
pub(crate) struct Slab {
    piece: Option<Piece>,
    class: usize,
    card: bool,
    /// A card-kind piece (DEFAULT heap, not mapped).
    on_card: bool,
    /// verify: this copy's bytes are compared after its first update.
    #[allow(dead_code)]
    compare: AtomicBool,
}

impl Slab {
    pub(crate) fn resource(&self) -> &ID3D12Resource {
        &self.piece.as_ref().expect("a slab holds its piece until given back").resource
    }
    pub(crate) fn data(&self) -> *mut u8 {
        self.piece.as_ref().map_or(std::ptr::null_mut(), |p| p.data)
    }
    /// In the card's memory (`LARP_COPY_SLABS_MEM=card`).
    pub(crate) fn card(&self) -> bool {
        self.card
    }
    /// A card-kind piece that holds what its last copy left: the copy's
    /// first upload must fill it whole ([`Slab::bytes`]).
    pub(crate) fn needs_fill(&self) -> bool {
        self.on_card && self.piece.as_ref().is_some_and(|p| !p.fresh)
    }
    /// The piece's width.
    pub(crate) fn bytes(&self) -> u64 {
        class_bytes(self.class)
    }
}

fn frame_thread() -> bool {
    false
}

/// `crate::shadow` `mirrored`, for a copy of `size` bytes (on 64 KiB) about
/// to be made in the PC's memory: counted (`report`), and with the slabs
/// live a piece if one is in stock (`None`: made as today).
pub(crate) fn take(size: u64) -> Option<Slab> {
    let m = mode();
    if m == 0 {
        return None;
    }
    let i = class_of(size)?;
    add(C::Made, 1);
    add(C::MadeBytes, size);
    let frame = frame_thread();
    if frame {
        add(C::MadeFrame, 1);
    }
    FRAME_MADE.fetch_add(1, Relaxed);
    BY_CLASS[0][i].fetch_add(1, Relaxed);
    BY_CLASS[1][i].fetch_add(1, Relaxed);
    if m == 1 {
        return None;
    }
    let s = slabs()?;
    let bytes = class_bytes(i);
    let piece = loop {
        let (p, here) = {
            let mut c = s.classes[i].lock().unwrap_or_else(|e| e.into_inner());
            match c.free.pop() {
                Some(p) => (Some(p), false),
                None => (c.dirty.pop(), true),
            }
        };
        let Some(p) = p else { break None };
        if here {
            // A returned piece not zeroed yet: zeroed here (no kernel call).
            zero(&p, bytes);
            add(C::ServedZeroedHere, 1);
        }
        if crate::host::references(&p.resource) != 1 {
            add(C::StillReferenced, 1);
            said_once(C::StillReferenced, "a copy slab still referenced when handed out (left out of the stock)");
            // Left out: whoever holds it lets it go in time; the piece is lost to the stock.
            std::mem::forget(p);
            continue;
        }
        break Some(p);
    };
    let Some(piece) = piece else {
        add(C::Committed, 1);
        if s.bytes.load(Relaxed) + bytes * pieces_per_heap(i) > bound() {
            add(C::OverBound, 1);
        } else if frame && s.ready.load(Relaxed) {
            add(C::MissStock, 1);
        }
        nudge(s);
        return None;
    };
    {
        let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = live.get_mut(piece.id as usize) {
            if *l {
                add(C::Double, 1);
                said_once(C::Double, "a copy slab handed to two live copies");
            }
            *l = true;
        }
    }
    // verify: sampled zero check (1 in 8; 1 in 64 in write-combined memory).
    let n = RUN[C::Served as usize].load(Relaxed);
    let card = mem_card();
    if m == 2 && n % if card { 64 } else { 8 } == 0 {
        add(C::ZeroChecked, 1);
        // SAFETY: the piece's mapping, `bytes` long, held by no copy.
        let all = unsafe { std::slice::from_raw_parts(piece.data, bytes as usize) };
        if all.iter().any(|&b| b != 0) {
            add(C::NotZero, 1);
            said_once(C::NotZero, "a copy slab not zero at hand-out");
        }
    }
    add(C::Served, 1);
    // Stock under a quarter of a heap: the worker makes more.
    if s.classes[i].lock().unwrap_or_else(|e| e.into_inner()).free.len() as u64 <= pieces_per_heap(i) / 4 {
        nudge(s);
    }
    Some(Slab { piece: Some(piece), class: i, card, on_card: false, compare: AtomicBool::new(m == 2 && n % 16 == 0) })
}

/// `impl Drop for Shadow` of a copy that holds `slab`: back to the stock once
/// nothing else holds it and the submissions running then have finished.
///
/// The copy's own reference (its `buffer`) goes only after this, so the
/// piece is parked here: the worker retires it (`crate::host::retire`, with
/// the submission count of that later moment, a superset of the one at the
/// drop) once its resource has no reference but the piece's, and the
/// retirement's end puts it with the pieces to zero (`Back`).
pub(crate) fn give_back(mut slab: Slab) {
    let Some(piece) = slab.piece.take() else { return };
    let Some(s) = slabs() else { return };
    if slab.on_card {
        s.card_classes[slab.class].lock().unwrap_or_else(|e| e.into_inner()).parked.push(piece);
        add(C::CardReturned, 1);
        return;
    }
    s.classes[slab.class].lock().unwrap_or_else(|e| e.into_inner()).parked.push(piece);
    add(C::Returned, 1);
}

/// A small mirrored copy alive (`report`): `size` on 64 KiB.
pub(crate) fn alive(size: u64, up: bool) {
    if mode() == 0 {
        return;
    }
    if let Some(i) = class_of(size) {
        if up {
            ALIVE[i].fetch_add(1, Relaxed);
        } else {
            ALIVE[i].fetch_sub(1, Relaxed);
        }
    }
}

/// verify: whether this copy's first update is to be compared (once).
#[allow(dead_code)]
pub(crate) fn wants_compare(slab: &Slab) -> bool {
    slab.compare.load(Relaxed) && slab.compare.swap(false, Relaxed)
}

/// verify's compare: `copy` (the copy's bytes) against two reads of the
/// title's (`first`, `again`); `busy`: shaders may be writing the range.
#[allow(dead_code)]
pub(crate) fn compared(copy: &[u8], first: Option<&[u8]>, again: Option<&[u8]>, busy: bool) {
    if busy {
        add(C::CompareSkipped, 1);
        return;
    }
    let (Some(first), Some(again)) = (first, again) else {
        add(C::CompareSkipped, 1);
        return;
    };
    if first != again {
        add(C::TitleMoving, 1);
        return;
    }
    add(C::Compared, 1);
    if copy != first {
        add(C::Differs, 1);
        said_once(C::Differs, "a slab copy's bytes differ from the title's after its first update");
    }
}

// ------------------------------------------------------------ card kinds

/// The host copies made in the card's memory, committed, at first use
/// (`crate::shadow` `Shadow::uploaded_copy`, `Shadow::owned_copy`): the
/// small makes the F1 flight found blocking the recorders (15.1k a lap,
/// 2.6 a frame, 64 KiB class in the longest list).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum CardKind {
    /// A buffer object's copy (first upload of its bytes).
    Uploaded = 0,
    /// Memory the GPU owns (made zeroed, nothing goes up).
    Owned = 1,
    /// A taken buffer's (memory the GPU owns, first upload when the CPU wrote it).
    Taken = 2,
}
const CARD_KINDS: [&str; 3] = ["buffer objects", "owned", "taken"];
/// Size classes as [`class_of`]'s, and one more: 1 MiB or more.
const CARD_CLASSES: usize = CLASSES + 1;

/// Per window / run: makes by kind and class, their ns, on frame threads
/// (count, ns), placed in the alias pool's heap instead (not made, not
/// served), window copies (not served).
struct CardCounts {
    by: [[[AtomicU64; CARD_CLASSES]; 3]; 2],
    ns: [[AtomicU64; 3]; 2],
    frame: [[AtomicU64; 2]; 2],
    pooled: [AtomicU64; 2],
    window: [AtomicU64; 2],
    longest: [AtomicU64; 2],
}
static CARD: CardCounts = CardCounts {
    by: [const { [const { [const { AtomicU64::new(0) }; CARD_CLASSES] }; 3] }; 2],
    ns: [const { [const { AtomicU64::new(0) }; 3] }; 2],
    frame: [const { [const { AtomicU64::new(0) }; 2] }; 2],
    pooled: [const { AtomicU64::new(0) }; 2],
    window: [const { AtomicU64::new(0) }; 2],
    longest: [const { AtomicU64::new(0) }; 2],
};
/// Small card copies (under 1 MiB, the kinds above, not pooled, not
/// windows) alive now by class, and the most alive at once (by class and,
/// in bytes, in all): what a standing stock must hold.
static CARD_ALIVE: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static CARD_ALIVE_PEAK: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static CARD_ALIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static CARD_ALIVE_BYTES_PEAK: AtomicU64 = AtomicU64::new(0);
/// Small card makes this frame, the most in a frame (window, run).
static CARD_FRAME_MADE: AtomicU64 = AtomicU64::new(0);
static CARD_FRAME_MADE_MAX: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether the card kinds are counted (`LARP_COPY_SLABS` set at all).
pub(crate) fn card_counting() -> bool {
    mode() != 0
}

/// `crate::shadow`: a committed card copy of `kind`, `size` bytes (on
/// 64 KiB), was made in `ns`. Returns whether it is one a card slab would
/// serve (and is so counted alive until [`card_gone`]).
pub(crate) fn card_made(kind: CardKind, size: u64, ns: u64) -> bool {
    if mode() == 0 {
        return false;
    }
    let class = class_of(size);
    let c = class.unwrap_or(CLASSES);
    let frame = false;
    for w in 0..2 {
        CARD.by[w][kind as usize][c].fetch_add(1, Relaxed);
        CARD.ns[w][kind as usize].fetch_add(ns, Relaxed);
        if frame {
            CARD.frame[w][0].fetch_add(1, Relaxed);
            CARD.frame[w][1].fetch_add(ns, Relaxed);
        }
        CARD.longest[w].fetch_max(ns, Relaxed);
    }
    let Some(i) = class else { return false };
    CARD_FRAME_MADE.fetch_add(1, Relaxed);
    let n = CARD_ALIVE[i].fetch_add(1, Relaxed) + 1;
    CARD_ALIVE_PEAK[i].fetch_max(n, Relaxed);
    let b = CARD_ALIVE_BYTES.fetch_add(size, Relaxed) + size;
    CARD_ALIVE_BYTES_PEAK.fetch_max(b, Relaxed);
    true
}

/// A copy [`card_made`] said a slab would serve goes.
pub(crate) fn card_gone(size: u64) {
    if let Some(i) = class_of(size) {
        CARD_ALIVE[i].fetch_sub(1, Relaxed);
        CARD_ALIVE_BYTES.fetch_sub(size, Relaxed);
    }
}

/// A copy of memory the GPU owns placed in the alias pool's heap
/// (`crate::poolheap`), or a window's: no committed make, not served.
pub(crate) fn card_not_served(window: bool) {
    if mode() == 0 {
        return;
    }
    let c = if window { &CARD.window } else { &CARD.pooled };
    for w in c {
        w.fetch_add(1, Relaxed);
    }
}

fn card_line(what: &str, w: usize, frames: u64, made_max: u64) {
    let take = |a: &AtomicU64| if w == 0 { a.swap(0, Relaxed) } else { a.load(Relaxed) };
    let by: [[u64; CARD_CLASSES]; 3] = std::array::from_fn(|k| std::array::from_fn(|c| take(&CARD.by[w][k][c])));
    let ns: [u64; 3] = std::array::from_fn(|k| take(&CARD.ns[w][k]));
    let frame = [take(&CARD.frame[w][0]), take(&CARD.frame[w][1])];
    let (pooled, window, longest) = (take(&CARD.pooled[w]), take(&CARD.window[w]), take(&CARD.longest[w]));
    let all: u64 = by.iter().flatten().sum();
    let small: u64 = by.iter().map(|k| k[..CLASSES].iter().sum::<u64>()).sum();
    let small_bytes: u64 = by.iter().map(|k| (0..CLASSES).map(|i| k[i] * class_bytes(i)).sum::<u64>()).sum();
    let kinds: Vec<String> = (0..3)
        .map(|k| {
            let n: u64 = by[k].iter().sum();
            let classes: Vec<String> = (0..CARD_CLASSES)
                .filter(|&c| by[k][c] > 0)
                .map(|c| {
                    if c == CLASSES { format!("1 MiB+ {}", by[k][c]) } else { format!("{}K {}", class_bytes(c) >> 10, by[k][c]) }
                })
                .collect();
            format!(
                "{} {n} ({:.1} ms; {})",
                CARD_KINDS[k],
                ns[k] as f64 / 1e6,
                if classes.is_empty() { "none".into() } else { classes.join(" ") }
            )
        })
        .collect();
    let alive: Vec<String> = (0..CLASSES)
        .filter(|&i| CARD_ALIVE_PEAK[i].load(Relaxed) > 0)
        .map(|i| {
            format!(
                "{}K {} (most {})",
                class_bytes(i) >> 10,
                CARD_ALIVE[i].load(Relaxed),
                CARD_ALIVE_PEAK[i].load(Relaxed)
            )
        })
        .collect();
    let mb = |b: u64| b as f64 / 1048576.0;
    tracing::info!(
        "copy slabs, card kinds (LARP_COPY_SLABS) {what}: committed card copies made {all} ({:.1} ms, longest {:.3} ms; {:.2} a frame over {frames} frames, most in one frame {made_max}); of them under 1 MiB (a card slab would serve) {small} ({:.1} MB); on frame threads {} ({:.1} ms); by kind: {}; not made (alias pool placement) {pooled}, windows (not served) {window}; small card copies alive now {:.1} MB, most at once {:.1} MB; alive by class: {}",
        ns.iter().sum::<u64>() as f64 / 1e6,
        longest as f64 / 1e6,
        all as f64 / frames.max(1) as f64,
        mb(small_bytes),
        frame[0],
        frame[1] as f64 / 1e6,
        kinds.join("; "),
        mb(CARD_ALIVE_BYTES.load(Relaxed)),
        mb(CARD_ALIVE_BYTES_PEAK.load(Relaxed)),
        if alive.is_empty() { "none".into() } else { alive.join(", ") },
    );
}

// ------------------------------------------------------------ one maker

type MakeKey = (u64, u64, usize, bool);

struct Making {
    keys: Mutex<HashMap<MakeKey, u32>>,
    done: Condvar,
}

fn making() -> &'static Making {
    static M: OnceLock<Making> = OnceLock::new();
    M.get_or_init(|| Making { keys: Mutex::new(HashMap::new()), done: Condvar::new() })
}

thread_local! {
    /// Keys this thread is making (a nested ask of its own never waits).
    static MINE: RefCell<Vec<MakeKey>> = const { RefCell::new(Vec::new()) };
}

/// A making registered; ended when dropped.
pub(crate) struct MakerGuard {
    key: MakeKey,
}

impl Drop for MakerGuard {
    fn drop(&mut self) {
        let m = making();
        {
            let mut keys = m.keys.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = keys.get_mut(&self.key) {
                *n -= 1;
                if *n == 0 {
                    keys.remove(&self.key);
                }
            }
        }
        MINE.with(|v| {
            let mut v = v.borrow_mut();
            if let Some(at) = v.iter().rposition(|k| *k == self.key) {
                v.remove(at);
            }
        });
        if one_maker_mode() == 2 {
            m.done.notify_all();
        }
    }
}

/// What `lookup` does before it makes a copy.
pub(crate) enum Turn {
    /// Make it (holding the guard, if any, until the copy is stored or lost).
    Make(Option<MakerGuard>),
    /// Another thread made it meanwhile (or tried): ask again.
    Waited,
}

/// `crate::shadow` `lookup`, about to make a copy of `[start, end)` (buffer
/// object `object`, 0 none; `in_class`).
pub(crate) fn turn(start: u64, end: u64, object: usize, in_class: bool) -> Turn {
    let mode = one_maker_mode();
    if mode == 0 {
        return Turn::Make(None);
    }
    let key = (start, end, object, in_class);
    if MINE.with(|v| v.borrow().contains(&key)) {
        return Turn::Make(None);
    }
    add(C::MakesBegun, 1);
    let m = making();
    let mut keys = m.keys.lock().unwrap_or_else(|e| e.into_inner());
    if keys.contains_key(&key) {
        if mode == 1 {
            add(C::WouldWait, 1);
        } else {
            // Wait for that making to end, then ask again.
            let began = Instant::now();
            let most = Duration::from_millis(200);
            while keys.contains_key(&key) {
                let left = most.saturating_sub(began.elapsed());
                if left.is_zero() {
                    break;
                }
                keys = m.done.wait_timeout(keys, left).unwrap_or_else(|e| e.into_inner()).0;
            }
            let ns = began.elapsed().as_nanos() as u64;
            add(C::Waits, 1);
            add(C::WaitNs, ns);
            for w in &WAIT_LONGEST {
                w.fetch_max(ns, Relaxed);
            }
            if !keys.contains_key(&key) {
                return Turn::Waited;
            }
            add(C::WaitTimeouts, 1);
        }
    }
    *keys.entry(key).or_insert(0) += 1;
    drop(keys);
    MINE.with(|v| v.borrow_mut().push(key));
    Turn::Make(Some(MakerGuard { key }))
}

/// `lookup` returns a copy after a wait (`made`: this thread made it after
/// all); `holds`: the copy holds the asked range.
pub(crate) fn after_wait(made: bool, holds: bool) {
    add(if made { C::MadeAfterWait } else { C::Avoided }, 1);
    if !holds {
        add(C::WrongAnswer, 1);
        said_once(C::WrongAnswer, "LARP_ONE_MAKER: a waiter got a copy that does not hold its asked range");
    }
}

/// `crate::shadow` `lost`: a copy made and dropped (`beaten`: another
/// thread stored one first; else the entry changed).
pub(crate) fn copy_lost(beaten: bool) {
    if one_maker_mode() != 0 || mode() != 0 {
        add(if beaten { C::LostBeaten } else { C::LostChanged }, 1);
    }
}

// ------------------------------------------------------------ lines

/// At each present.
pub(crate) fn frame() {
    if mode() == 0 && one_maker_mode() == 0 {
        return;
    }
    static AT_EXIT: std::sync::Once = std::sync::Once::new();
    AT_EXIT.call_once(|| {
        // The slabs and their worker start at the first present (heaps made
        // off the frame threads, before the world).
        let _ = slabs();
    });
    let n = FRAME_MADE.swap(0, Relaxed);
    FRAME_MADE_MAX.fetch_max(n, Relaxed);
    let n = CARD_FRAME_MADE.swap(0, Relaxed);
    for m in &CARD_FRAME_MADE_MAX {
        m.fetch_max(n, Relaxed);
    }
    FRAMES.fetch_add(1, Relaxed);
}
static FRAMES: AtomicU64 = AtomicU64::new(0);
static FRAMES_RUN: AtomicU64 = AtomicU64::new(0);

fn line(what: &str, c: &[u64; CN], frames: u64, by_class: &[u64; CLASSES], wait_longest: u64, made_max: u64) {
    let g = |x: C| c[x as usize];
    let ms = |ns: u64| ns as f64 / 1e6;
    let m = mode();
    if m != 0 {
        let classes: Vec<String> = (0..CLASSES)
            .filter(|&i| by_class[i] > 0 || ALIVE[i].load(Relaxed) > 0)
            .map(|i| {
                let alive = ALIVE[i].load(Relaxed);
                format!(
                    "{} KiB: made {} ({:.1} MB), alive {} ({:.1} MB)",
                    class_bytes(i) >> 10,
                    by_class[i],
                    (by_class[i] * class_bytes(i)) as f64 / 1048576.0,
                    alive,
                    (alive * class_bytes(i)) as f64 / 1048576.0
                )
            })
            .collect();
        let alive_mb: f64 = (0..CLASSES).map(|i| (ALIVE[i].load(Relaxed) * class_bytes(i)) as f64).sum::<f64>() / 1048576.0;
        tracing::info!(
            "copy slabs (LARP_COPY_SLABS={}) {what}: host copies under 1 MiB made {} ({:.1} MB; {:.2} a frame over {frames} \
             frames, most in one frame {made_max}), of them on frame threads {}; alive now (PC memory, mirrored) {:.1} MB; \
             by class: {}",
            ["", "report", "verify", "1"][m as usize],
            g(C::Made),
            g(C::MadeBytes) as f64 / 1048576.0,
            g(C::Made) as f64 / frames.max(1) as f64,
            g(C::MadeFrame),
            alive_mb,
            if classes.is_empty() { "none".to_string() } else { classes.join(", ") },
        );
        if m >= 2 {
            let (held, heaps, free, dirty, parked) = match slabs() {
                Some(s) => {
                    let (mut f, mut d, mut p) = (0, 0, 0);
                    for cl in &s.classes {
                        let cl = cl.lock().unwrap_or_else(|e| e.into_inner());
                        f += cl.free.len();
                        d += cl.dirty.len();
                        p += cl.parked.len();
                    }
                    (s.bytes.load(Relaxed), s.heaps.lock().unwrap_or_else(|e| e.into_inner()).len(), f, d, p)
                }
                None => (0, 0, 0, 0, 0),
            };
            tracing::info!(
                "copy slabs (LARP_COPY_SLABS) {what}: served from slabs {} (zeroed on the asking thread {}), committed as \
                 today {} (stock empty on a frame thread under the bound {} (must be zero), over the bound {}); copies \
                 gone {}, retired by the worker {}, back to the stock {}, still held at the retirement's end (parked \
                 again) {}, zeroed by the worker {}; heaps made {} ({:.1} MB); \
                 standing now {:.1} MB of {} MB in {heaps} heaps, pieces free {free}, to zero {dirty}, parked {parked}; \
                 MUST BE ZERO: handed to two live copies {}, back before its submissions finished {}, still referenced \
                 at hand-out {}, not zero at hand-out {} (of {} checked), bytes differ {} (compared {}, skipped {}, title \
                 changing meanwhile {})",
                g(C::Served),
                g(C::ServedZeroedHere),
                g(C::Committed),
                g(C::MissStock),
                g(C::OverBound),
                g(C::Returned),
                g(C::Unparked),
                g(C::GivenBack),
                g(C::Parked),
                g(C::Zeroed),
                g(C::HeapsMade),
                g(C::HeapBytes) as f64 / 1048576.0,
                held as f64 / 1048576.0,
                bound() >> 20,
                g(C::Double),
                g(C::BackEarly),
                g(C::StillReferenced),
                g(C::NotZero),
                g(C::ZeroChecked),
                g(C::Differs),
                g(C::Compared),
                g(C::CompareSkipped),
                g(C::TitleMoving),
            );
            card_live_line(what, c);
        }
    }
    let om = one_maker_mode();
    if om != 0 {
        tracing::info!(
            "one maker (LARP_ONE_MAKER={}) {what}: makes begun {}; {}; copies made and lost: another thread stored one \
             first {}, the entry changed {}",
            if om == 1 { "report" } else { "1" },
            g(C::MakesBegun),
            if om == 1 {
                format!("begun while another thread made the same copy (=1 would wait instead) {}", g(C::WouldWait))
            } else {
                format!(
                    "waits {} taking {:.3} ms, longest {:.3} ms; then found it made (duplicate makes avoided) {}, made it \
                     after all {}; waits given up after 200 ms {} (should be 0); MUST BE ZERO: a waiter's copy not \
                     holding its range {}",
                    g(C::Waits),
                    ms(g(C::WaitNs)),
                    ms(wait_longest),
                    g(C::Avoided),
                    g(C::MadeAfterWait),
                    g(C::WaitTimeouts),
                    g(C::WrongAnswer)
                )
            },
            g(C::LostBeaten),
            g(C::LostChanged),
        );
    }
}

/// Every 5 s with the frame-rate line.
pub(crate) fn report() {
    if mode() == 0 && one_maker_mode() == 0 {
        return;
    }
    let c: [u64; CN] = std::array::from_fn(|i| WIN[i].swap(0, Relaxed));
    let frames = FRAMES.swap(0, Relaxed);
    FRAMES_RUN.fetch_add(frames, Relaxed);
    let by: [u64; CLASSES] = std::array::from_fn(|i| BY_CLASS[0][i].swap(0, Relaxed));
    let wl = WAIT_LONGEST[0].swap(0, Relaxed);
    let mm = FRAME_MADE_MAX.swap(0, Relaxed);
    RUN_MADE_MAX.fetch_max(mm, Relaxed);
    line("the last 5 s", &c, frames, &by, wl, mm);
    if mode() != 0 {
        card_line("the last 5 s", 0, frames, CARD_FRAME_MADE_MAX[0].swap(0, Relaxed));
    }
}
static RUN_MADE_MAX: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
fn at_exit() {
    let c: [u64; CN] = std::array::from_fn(|i| RUN[i].load(Relaxed));
    let by: [u64; CLASSES] = std::array::from_fn(|i| BY_CLASS[1][i].load(Relaxed));
    let frames = FRAMES_RUN.load(Relaxed) + FRAMES.load(Relaxed);
    let mm = RUN_MADE_MAX.load(Relaxed).max(FRAME_MADE_MAX.load(Relaxed));
    line("summary at exit, the whole run", &c, frames, &by, WAIT_LONGEST[1].load(Relaxed), mm);
    if mode() != 0 {
        card_line("summary at exit, the whole run", 1, frames, CARD_FRAME_MADE_MAX[1].load(Relaxed));
    }
}
