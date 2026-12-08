//! `LARP_RECORD_SIDE`: the priority and the processors of the title's
//! recording side (its render thread and recording threads, with the
//! title's submitting thread and the layer's relay and lander), against its
//! job pools and the layer's other frame helpers. A child of `placement`,
//! which creates and binds the threads this sorts.
//!
//! What the layer does without it: the title's `SetThreadPriority` goes to
//! the host as asked (the recording threads at normal, 8; the render thread
//! above normal, 9; the job pools at highest, 10; main and submit time
//! critical, 15); under `LARP_CORES=fast` every title thread and every frame
//! thread of the layer is bound to the same fast processors and the title's
//! masks are not passed on.
//!
//! Values (unset or `0`: nothing of this runs, no behaviour change):
//! - `report`: once the world is up (a recording thread exists and 300
//!   frames have begun), every 5 s after and at exit, one line: each class
//!   of thread with its count, the base priority and the processors each has
//!   now, and the `SetThreadPriority` / affinity calls the title made on it.
//!   Changes nothing.
//! - `verify`: the same, with what `1` would set for each class, and the
//!   must-be-zero counts (unrecognised threads, classes with mixed
//!   priorities). Changes nothing.
//! - `1`: by `LARP_RECORD_SIDE_PARTS` (`priority,reserve`, the default
//!   both): `priority` raises the render thread and the recording threads
//!   to the job pools' level (highest), at their creation and at every
//!   later call of the title on them (a call asking another value is
//!   counted and not let through); `reserve` binds the record side to the
//!   top `LARP_RECORD_SIDE_RESERVE` (10 to 12, default 10) of the fast
//!   processors and the job pools and the layer's other frame helpers to
//!   the fast processors left (pool 3 and the low pool to those and the slow
//!   cores). `reserve` needs `LARP_CORES=fast` on a hybrid host.
//!
//! How a thread is told apart [the exe's code, notes 12 and the decompiles
//! of 0x141ad0fd0, 0x142215ea0, 0x141ad0d60]: every title thread of the
//! frame is made by one function that hands `CreateThread` the same start
//! (a trampoline) and a block of {entry, argument, handle}; the entry names
//! the thread (render, recording, submit, job worker), and a job worker's
//! argument is its record, whose pool (+8) holds the pool's number (+0x10).
//! The main thread is the first that `placement::title_thread` binds; the
//! layer's frame threads are named.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Mutex, OnceLock};

use crate::modules::files::host;

/// What `LARP_RECORD_SIDE` asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    Off,
    Report,
    Verify,
    Live,
}

static EXPLICIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let val = std::env::var("LARP_RECORD_SIDE");
        match val.as_deref().map(str::trim) {
            Err(_) | Ok("") => Mode::Live,
            Ok(v) if v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("no") => {
                Mode::Off
            }
            Ok(v) if v.eq_ignore_ascii_case("report") => {
                EXPLICIT.store(true, Relaxed);
                Mode::Report
            }
            Ok(v) if v.eq_ignore_ascii_case("verify") => {
                EXPLICIT.store(true, Relaxed);
                Mode::Verify
            }
            Ok(v) if v == "1" || v.eq_ignore_ascii_case("live") || v.eq_ignore_ascii_case("on") => {
                EXPLICIT.store(true, Relaxed);
                Mode::Live
            }
            Ok(other) => {
                tracing::warn!("record side: LARP_RECORD_SIDE={other} is none of 0, report, verify and 1; off");
                Mode::Off
            }
        }
    })
}

/// Whether the switch is set at all.
pub(super) fn on() -> bool {
    mode() != Mode::Off
}

fn mode_text() -> &'static str {
    match mode() {
        Mode::Off => "unset",
        Mode::Report => "report",
        Mode::Verify => "verify",
        Mode::Live => "1",
    }
}

/// The halves of `1` (`LARP_RECORD_SIDE_PARTS`, default both).
#[derive(Clone, Copy)]
struct Parts {
    priority: bool,
    reserve: bool,
}

fn parts() -> Parts {
    static PARTS: OnceLock<Parts> = OnceLock::new();
    let _ = mode();
    *PARTS.get_or_init(|| match std::env::var("LARP_RECORD_SIDE_PARTS") {
        Err(_) => Parts {
            priority: true,
            reserve: EXPLICIT.load(Relaxed),
        },
        Ok(text) => {
            let mut parts = Parts { priority: false, reserve: false };
            for word in text.split([',', ' ', '+']).map(str::trim).filter(|w| !w.is_empty()) {
                match word {
                    "priority" => parts.priority = true,
                    "reserve" => parts.reserve = true,
                    other => tracing::warn!("record side: LARP_RECORD_SIDE_PARTS: {other} is neither priority nor reserve; left out"),
                }
            }
            parts
        }
    })
}

fn parts_text() -> String {
    let p = parts();
    match (p.priority, p.reserve) {
        (true, true) => "priority,reserve".into(),
        (true, false) => "priority".into(),
        (false, true) => "reserve".into(),
        (false, false) => "none".into(),
    }
}

/// Whether `1` sets priorities (under the cycle: the arm now has them).
fn live_priority() -> bool {
    match cycle() {
        Some(_) => ARM.load(Relaxed) & ARM_PRIORITY != 0,
        None => mode() == Mode::Live && parts().priority,
    }
}

/// Whether `1` binds by class (under the cycle: the arm now has it).
fn live_reserve() -> bool {
    let wanted = match cycle() {
        Some(_) => ARM.load(Relaxed) & ARM_RESERVE != 0,
        None => mode() == Mode::Live && parts().reserve,
    };
    wanted && split().is_ok()
}

/// `LARP_RECORD_SIDE_CYCLE=<seconds>` with `LARP_RECORD_SIDE=1`: once the
/// world is up, the arms in turn, each for that long (off, priority,
/// reserve, both, again); before, the arm is off. `None`: no cycle.
fn cycle() -> Option<u64> {
    static CYCLE: OnceLock<Option<u64>> = OnceLock::new();
    *CYCLE.get_or_init(|| {
        let text = std::env::var("LARP_RECORD_SIDE_CYCLE").ok()?;
        let text = text.trim();
        if text.is_empty() || text == "0" {
            return None;
        }
        match text.parse::<u64>() {
            Ok(s) if mode() == Mode::Live && (5..=3600).contains(&s) => Some(s),
            Ok(_) if mode() != Mode::Live => {
                tracing::warn!("record side: LARP_RECORD_SIDE_CYCLE is only for LARP_RECORD_SIDE=1; no cycle");
                None
            }
            _ => {
                tracing::warn!("record side: LARP_RECORD_SIDE_CYCLE={text} is not 5 to 3600 seconds; no cycle");
                None
            }
        }
    })
}

/// The arm now, as bits: [`ARM_PRIORITY`], [`ARM_RESERVE`]. Without the
/// cycle it is not read.
static ARM: AtomicUsize = AtomicUsize::new(0);
const ARM_PRIORITY: usize = 1;
const ARM_RESERVE: usize = 2;
/// With `reserve`: pools 0 and 1 on the slow processors too (`LARP_RECORD_SIDE_POOLS=wide`).
const ARM_WIDE: usize = 4;
/// The process's wake boost kept on, everything else as the off arm
/// (`LARP_RECORD_SIDE_BOOST=cycle`).
const ARM_BOOST: usize = 8;
/// The arms' count (the bits' range), for the per-arm tables.
const ARMS: usize = 16;

/// The cycle's order: with `LARP_RECORD_SIDE_POOLS=wide` it has the two wide
/// arms at its end, then with `LARP_RECORD_SIDE_BOOST=cycle` the boost arm.
fn arm_order() -> &'static [usize] {
    static ORDER: OnceLock<Vec<usize>> = OnceLock::new();
    ORDER.get_or_init(|| {
        let mut order = vec![0, ARM_PRIORITY, ARM_RESERVE, ARM_PRIORITY | ARM_RESERVE];
        if pools_wide() {
            order.extend([ARM_RESERVE | ARM_WIDE, ARM_PRIORITY | ARM_RESERVE | ARM_WIDE]);
        }
        if boost_cycle() {
            order.push(ARM_BOOST);
        }
        order
    })
}

/// `LARP_RECORD_SIDE_BOOST=cycle` with the cycle: the boost arm is in it, and
/// at each switch the process's wake boost is set (on in the boost arm, as
/// the title's calls left it in the others).
pub(super) fn boost_cycle() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_RECORD_SIDE_BOOST").as_deref().map(str::trim) {
        Err(_) | Ok("") | Ok("0") => false,
        Ok("cycle") => {
            if cycle().is_none() {
                tracing::warn!("record side: LARP_RECORD_SIDE_BOOST=cycle needs LARP_RECORD_SIDE=1 with LARP_RECORD_SIDE_CYCLE; no boost arm");
            }
            cycle().is_some()
        }
        Ok(other) => {
            tracing::warn!("record side: LARP_RECORD_SIDE_BOOST={other} is not cycle; no boost arm");
            false
        }
    })
}

/// The cycle's boost arm is the arm now: the title's disable is not passed on.
pub(super) fn boost_arm_now() -> bool {
    boost_cycle() && ARM.load(Relaxed) & ARM_BOOST != 0
}

/// A title call that would have turned the boost off in the boost arm.
pub(super) fn boost_call_held() {
    count(&WOULD_UNDO, &ARM_WOULD_UNDO);
}

/// Boost sets of the cycle the host refused or that did not take (read back).
static REFUSED_BOOST: AtomicU64 = AtomicU64::new(0);
static ARM_REFUSED_BOOST: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];

/// `LARP_RECORD_SIDE_POOLS=fast|wide` (default `fast`): where `reserve` binds
/// job pools 0 and 1: the fast processors left (`fast`), or those and the
/// slow processors (`wide`).
fn pools_wide() -> bool {
    static WIDE: OnceLock<bool> = OnceLock::new();
    *WIDE.get_or_init(|| match std::env::var("LARP_RECORD_SIDE_POOLS").as_deref().map(str::trim) {
        Err(_) | Ok("") | Ok("fast") => false,
        Ok("wide") => true,
        Ok(other) => {
            tracing::warn!("record side: LARP_RECORD_SIDE_POOLS={other} is neither fast nor wide; fast");
            false
        }
    })
}

fn pools_text() -> &'static str {
    if pools_wide() { "wide" } else { "fast" }
}

/// Whether pools 0 and 1 are bound wide now (under the cycle: the arm now has it).
fn wide_now() -> bool {
    match cycle() {
        Some(_) => ARM.load(Relaxed) & ARM_WIDE != 0,
        None => pools_wide(),
    }
}

fn arm_name(arm: usize) -> &'static str {
    match arm {
        0 => "off",
        ARM_PRIORITY => "priority",
        ARM_RESERVE => "reserve",
        a if a == ARM_RESERVE | ARM_WIDE => "reserve-wide",
        a if a == ARM_PRIORITY | ARM_RESERVE | ARM_WIDE => "both-wide",
        ARM_BOOST => "boost",
        _ => "both",
    }
}

/// Per arm: ms spent in it (ended stretches), and its must-be-zero counts.
static ARM_MS: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];
static ARM_REFUSED_BINDS: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];
static ARM_REFUSED_PRIORITIES: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];
static ARM_WOULD_UNDO: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];
/// Mixed-priority frame classes seen at the end of each of an arm's stretches.
static ARM_MIXED: [AtomicU64; ARMS] = [const { AtomicU64::new(0) }; ARMS];
/// When the arm now began (cycle running only).
static ARM_SINCE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Adds one to a must-be-zero count, and to the arm's under the cycle.
fn count(global: &AtomicU64, per_arm: &[AtomicU64; ARMS]) {
    global.fetch_add(1, Relaxed);
    if cycle().is_some() {
        per_arm[ARM.load(Relaxed)].fetch_add(1, Relaxed);
    }
}

/// Milliseconds since the Unix epoch: the clock of the `unix_ms` the frame
/// CSV's log line names, from which its `elapsed_ms` counts.
fn unix_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// The text of an arm's must-be-zero counts.
fn arm_counts(arm: usize) -> String {
    format!(
        "refused binds {}, refused priority sets {}, title calls that would have undone {}, mixed classes at its ends {}{}",
        ARM_REFUSED_BINDS[arm].load(Relaxed),
        ARM_REFUSED_PRIORITIES[arm].load(Relaxed),
        ARM_WOULD_UNDO[arm].load(Relaxed),
        ARM_MIXED[arm].load(Relaxed),
        if boost_cycle() { format!(", refused boost sets {}", ARM_REFUSED_BOOST[arm].load(Relaxed)) } else { String::new() }
    )
}

/// Ends the arm now (its time and its mixed classes added) and says it.
fn end_arm(label: &str) {
    let arm = ARM.load(Relaxed);
    let Some(since) = *ARM_SINCE.lock().unwrap_or_else(|e| e.into_inner()) else { return };
    let ms = since.elapsed().as_millis() as u64;
    ARM_MS[arm].fetch_add(ms, Relaxed);
    let now = now();
    let mixed = CLASSES.iter().filter(|c| c.frame() && now.get(c).is_some_and(|n| n.priorities.len() > 1)).count() as u64;
    ARM_MIXED[arm].fetch_add(mixed, Relaxed);
    tracing::info!(
        "record side cycle: arm {} ended ({label}) after {:.1} s, frame {}, unix_ms {:.3}; in it, all its stretches: {:.1} s; \
         must be zero: {}, unrecognised (whole run) {}",
        arm_name(arm),
        ms as f64 / 1000.0,
        larp_gpu::frame::current(),
        unix_ms(),
        ARM_MS[arm].load(Relaxed) as f64 / 1000.0,
        arm_counts(arm),
        unrecognised_count()
    );
}

/// Makes `arm` the arm now and applies it to every sorted live thread, and
/// says it: the frame number (`larp_gpu::frame::current`, frames begun) and
/// the `unix_ms` clock.
fn begin_arm(arm: usize) {
    ARM.store(arm, Relaxed);
    *ARM_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    apply_arm();
    tracing::info!(
        "record side cycle: arm {} begins at frame {}, unix_ms {:.3} (the frame CSV's elapsed_ms = unix_ms less the \
         unix_ms of its log line)",
        arm_name(arm),
        larp_gpu::frame::current(),
        unix_ms()
    );
}

/// The arm now on the threads already sorted: the mapped classes' priority
/// (or what the title last asked for each), and the moved classes' binding
/// (or the plain fast set).
fn apply_arm() {
    let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
    let exit_code = host!("kernel32.dll", "GetExitCodeThread": extern "system" fn(*mut c_void, *mut u32) -> i32);
    let threads: Vec<(usize, Class, Option<i32>)> = THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flat_map(|t| t.values())
        .filter(|k| k.handle != 0)
        .map(|k| (k.handle, k.class, k.asked))
        .collect();
    let (priority, reserve) = (live_priority(), live_reserve());
    for (handle, class, asked) in threads {
        let handle = handle as *mut c_void;
        let mut code = 0u32;
        if exit_code(handle, &mut code) == 0 || code != STILL_ACTIVE {
            continue;
        }
        if let Some(mapped) = class.mapped_priority() {
            let to = if priority { Some(mapped) } else { asked };
            if to.is_some_and(|to| set(handle, to) == 0) {
                count(&REFUSED_PRIORITIES, &ARM_REFUSED_PRIORITIES);
            }
        }
        if let Some(mapped) = class.mapped_mask() {
            let layer = matches!(class, Class::Relay | Class::Lander | Class::Helper);
            let (side, mask) = if reserve {
                (super::Side::Record, Some(mapped as usize))
            } else {
                (if layer { super::Side::Layer } else { super::Side::Title }, super::bound_to())
            };
            if mask.is_some_and(|mask| !super::bind_mask(handle, side, mask)) {
                count(&REFUSED_BINDS, &ARM_REFUSED_BINDS);
            }
        }
    }
    if boost_cycle() {
        // On in the boost arm; in the others as the title's calls left it
        // (passed on as asked, or kept on under LARP_PRIORITY_BOOST=keep).
        let disable = ARM.load(Relaxed) & ARM_BOOST == 0 && super::boost_disabled_as_passed();
        if !super::set_boost(i32::from(disable)) {
            count(&REFUSED_BOOST, &ARM_REFUSED_BOOST);
        }
    }
}

/// The per-arm lines at exit.
fn cycle_exit() {
    if cycle().is_none() {
        return;
    }
    end_arm("at exit");
    *ARM_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    for &arm in arm_order() {
        tracing::info!(
            "record side cycle at exit: arm {}: {:.1} s in all; must be zero: {}",
            arm_name(arm),
            ARM_MS[arm].load(Relaxed) as f64 / 1000.0,
            arm_counts(arm)
        );
    }
}

/// The fast processors kept for the record side (`LARP_RECORD_SIDE_RESERVE`).
fn reserve_count() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| match std::env::var("LARP_RECORD_SIDE_RESERVE").as_deref().map(str::trim) {
        Err(_) | Ok("") => 10,
        Ok(text) => match text.parse::<u32>() {
            Ok(n) if (10..=12).contains(&n) => n,
            _ => {
                tracing::warn!("record side: LARP_RECORD_SIDE_RESERVE={text} is not 10 to 12; 10");
                10
            }
        },
    })
}

/// The sets `reserve` binds to: (record side, pools and helpers, pool 3 and
/// the low pool), or why there are none.
#[derive(Clone, Copy)]
struct Sets {
    record: u64,
    rest: u64,
    rest_slow: u64,
}

fn split() -> Result<Sets, &'static str> {
    static SPLIT: OnceLock<Result<Sets, &'static str>> = OnceLock::new();
    *SPLIT.get_or_init(|| {
        let Some(fast) = super::bound_to() else {
            return Err("nothing is bound: LARP_CORES is not fast, or the host is not hybrid");
        };
        let fast = fast as u64;
        let n = reserve_count();
        if fast.count_ones() < n + 2 {
            return Err("fewer fast processors than the reserve and two");
        }
        // The highest-numbered fast processors: whole cores where a core's
        // two processors are numbered next to each other (Windows) and the
        // count is even.
        let (mut record, mut left) = (0u64, n);
        for bit in (0..64).rev() {
            if left == 0 {
                break;
            }
            if fast >> bit & 1 == 1 {
                record |= 1 << bit;
                left -= 1;
            }
        }
        let rest = fast & !record;
        let slow = super::slow_cores().map_or(0, |s| s as u64);
        Ok(Sets { record, rest, rest_slow: rest | slow })
    })
}

/// A thread's class.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub(super) enum Class {
    Main,
    Render,
    Recorder,
    Submit,
    Pool0,
    Pool1,
    Pool3,
    PoolLow,
    Relay,
    Lander,
    Helper,
    /// A title thread of the trampoline with a known entry that is no frame
    /// thread (audio, watchdog, pollers, streaming, movies...).
    OtherTitle,
    /// A layer thread that runs title code (task queues, callbacks).
    TitleTask,
    /// A thread a title image creates with its own start (the crash
    /// handler, the movie library's).
    Direct,
    /// A trampoline thread whose entry is in no table, or a job worker of a
    /// pool number not known.
    Unknown,
    /// A layer frame thread with a name not known.
    LayerUnknown,
}

const CLASSES: [Class; 16] = [
    Class::Main,
    Class::Render,
    Class::Recorder,
    Class::Submit,
    Class::Pool0,
    Class::Pool1,
    Class::Pool3,
    Class::PoolLow,
    Class::Relay,
    Class::Lander,
    Class::Helper,
    Class::OtherTitle,
    Class::TitleTask,
    Class::Direct,
    Class::Unknown,
    Class::LayerUnknown,
];

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Main => "main",
            Class::Render => "render",
            Class::Recorder => "recording",
            Class::Submit => "submit",
            Class::Pool0 => "pool0",
            Class::Pool1 => "pool1",
            Class::Pool3 => "pool3",
            Class::PoolLow => "low pool",
            Class::Relay => "relay",
            Class::Lander => "lander",
            Class::Helper => "layer helpers",
            Class::OtherTitle => "other title",
            Class::TitleTask => "layer-run title",
            Class::Direct => "title direct",
            Class::Unknown => "unrecognised title",
            Class::LayerUnknown => "unrecognised layer",
        }
    }

    /// The frame classes, always printed and checked for mixed priorities.
    fn frame(self) -> bool {
        (self as usize) <= Class::Helper as usize
    }

    fn unrecognised(self) -> bool {
        matches!(self, Class::Unknown | Class::LayerUnknown)
    }

    /// What `1`'s `priority` sets (relative to the process's class): the
    /// job pools' level, highest.
    fn mapped_priority(self) -> Option<i32> {
        matches!(self, Class::Render | Class::Recorder).then_some(THREAD_PRIORITY_HIGHEST)
    }

    /// What `1`'s `reserve` binds to; `None`: as without the switch.
    fn mapped_mask(self) -> Option<u64> {
        let sets = split().ok()?;
        match self {
            Class::Render | Class::Recorder | Class::Submit | Class::Relay | Class::Lander => Some(sets.record),
            Class::Pool0 | Class::Pool1 if wide_now() => Some(sets.rest_slow),
            Class::Pool0 | Class::Pool1 | Class::Helper => Some(sets.rest),
            Class::Pool3 | Class::PoolLow => Some(sets.rest_slow),
            _ => None,
        }
    }
}

const THREAD_PRIORITY_HIGHEST: i32 = 2;
const THREAD_PRIORITY_ERROR_RETURN: i32 = 0x7fff_ffff;
const STILL_ACTIVE: u32 = 259;
const DUPLICATE_SAME_ACCESS: u32 = 2;

// The title's addresses, as offsets from its image (Ghidra address less
// 0x140000000); checked by the trampoline's first bytes.
/// `Thread_Trampoline`: the start every thread of `Thread_CreateWithPriorityAffinity` gets.
const TRAMPOLINE: usize = 0x2215ea0;
/// Its first bytes: push rsi; sub rsp, 0x20; mov rdx, gs:[0x58]; mov rsi, rcx; mov rax, [rcx + 0x10].
const TRAMPOLINE_BYTES: [u8; 21] = [
    0x56, 0x48, 0x83, 0xec, 0x20, 0x65, 0x48, 0x8b, 0x14, 0x25, 0x58, 0x00, 0x00, 0x00, 0x48, 0x89, 0xce, 0x48, 0x8b, 0x41, 0x10,
];
const RENDER: usize = 0x23cefb0;
const RECORDER: usize = 0x43c4140;
const SUBMIT: usize = 0x2481e90;
const JOB_WORKER: usize = 0x221c1f0;
/// Entries of the title's other threads (note 12's table): watchdog, audio
/// ×3, periodic, resource placement, navigation, movie helper, movie I/O ×2,
/// pollers ×3, yield-retry, async requests, the service pair, and the
/// misc and per-object threads.
const OTHER_TITLE: [usize; 23] = [
    0x2215a60, 0x5b94c00, 0x5c60800, 0x43adc30, 0x25a56f0, 0x2592c40, 0x25785c0, 0x442fa80, 0x3a1a180, 0x3a1a500,
    0x43b1350, 0x41eb4f0, 0x41ec190, 0x5b6bf10, 0x28c70a0, 0x2a8b060, 0x2a8b700, 0x33a45c0, 0x3da3d60, 0x41ea2b0,
    0x41f18b0, 0x2217090, 0x2218c60,
];

/// `n` bytes of this process at `at`, or `None` where they cannot be read.
fn read<const N: usize>(at: usize) -> Option<[u8; N]> {
    if at == 0 {
        return None;
    }
    let rpm = host!("kernel32.dll", "ReadProcessMemory": extern "system" fn(*mut c_void, *const c_void, *mut c_void, usize, *mut usize) -> i32);
    let mut buf = [0u8; N];
    let mut got = 0usize;
    (rpm(process(), at as *const c_void, buf.as_mut_ptr().cast(), N, &mut got) != 0 && got == N).then_some(buf)
}

fn read_usize(at: usize) -> Option<usize> {
    read::<8>(at).map(usize::from_le_bytes)
}

fn read_u32(at: usize) -> Option<u32> {
    read::<4>(at).map(u32::from_le_bytes)
}

fn process() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)()
}

/// Whether the trampoline's bytes in the running image are the exe's: as
/// on disk, or with its `mov rdx, gs:[0x58]` (bytes 5 to 13) rewritten by
/// the loader's static-TLS redirection (`larp_loader` tls.rs: `call thunk;
/// nop4`, `E8 rel32 0F 1F 40 00`), which every title image mapped as a DLL
/// with a TLS index other than 0 gets. Said once; a third form is said
/// with the bytes found, and threads are still sorted by their entry (the
/// start is the trampoline's address and the entry must be one of the
/// table's, so a wrong guess gives "unrecognised", never a wrong class).
fn trampoline_checked(base: usize) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let found = read::<21>(base + TRAMPOLINE);
        let tls_patched = |b: &[u8; 21]| {
            b[..5] == TRAMPOLINE_BYTES[..5] && b[5] == 0xE8 && b[10..14] == [0x0F, 0x1F, 0x40, 0x00] && b[14..] == TRAMPOLINE_BYTES[14..]
        };
        match found {
            Some(b) if b == TRAMPOLINE_BYTES => tracing::info!("record side: the title's thread trampoline at title+{TRAMPOLINE:#x} is as in the exe"),
            Some(b) if tls_patched(&b) => tracing::info!(
                "record side: the title's thread trampoline at title+{TRAMPOLINE:#x} is as in the exe, its TLS load redirected by the loader"
            ),
            other => {
                PROLOGUE_UNKNOWN.store(true, Relaxed);
                tracing::warn!(
                    found = other.map_or("unreadable".to_string(), |b| b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")),
                    expected = TRAMPOLINE_BYTES.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" "),
                    "record side: the title's thread trampoline at title+{TRAMPOLINE:#x} has other bytes than the exe's; its threads \
                     are still sorted by their entry (unknown entries count as unrecognised)"
                );
            }
        }
    });
}

/// The trampoline's bytes were neither form ([`trampoline_checked`]).
static PROLOGUE_UNKNOWN: AtomicBool = AtomicBool::new(false);
/// Lines (from the world up on) at which the render thread or the
/// recording threads had not been sorted: must be zero.
static NOT_CLASSIFIED: AtomicU64 = AtomicU64::new(0);

/// The class of a thread a title image creates with `start` and
/// `parameter`, and a detail (the entry's offset in the title, or the
/// start).
pub(super) fn title_class(start: usize, parameter: usize) -> (Class, usize) {
    let Some(base) = crate::runtime::main_image() else { return (Class::Direct, start) };
    if start != base + TRAMPOLINE {
        return (Class::Direct, start.wrapping_sub(base));
    }
    trampoline_checked(base);
    let Some(entry) = read_usize(parameter) else { return (Class::Unknown, 0) };
    let rva = entry.wrapping_sub(base);
    let class = match rva {
        RENDER => Class::Render,
        RECORDER => Class::Recorder,
        SUBMIT => Class::Submit,
        JOB_WORKER => {
            let pool = read_usize(parameter + 8).and_then(|record| read_usize(record + 8)).and_then(|pool| read_u32(pool + 0x10));
            match pool {
                Some(0) => Class::Pool0,
                Some(1) => Class::Pool1,
                Some(2) => Class::PoolLow,
                Some(3) => Class::Pool3,
                _ => Class::Unknown,
            }
        }
        rva if OTHER_TITLE.contains(&rva) => Class::OtherTitle,
        _ => Class::Unknown,
    };
    (class, rva)
}

/// The class of a thread `placement::title_thread` binds: the first is the
/// title's main thread.
pub(super) fn title_thread_class() -> Class {
    static FIRST: AtomicBool = AtomicBool::new(true);
    if FIRST.swap(false, Relaxed) { Class::Main } else { Class::TitleTask }
}

/// The class of the calling layer frame thread, by its name.
pub(super) fn frame_thread_class() -> Class {
    let current = std::thread::current();
    match current.name() {
        Some("larp-relay") => Class::Relay,
        Some("larp-land") => Class::Lander,
        Some("larp-late-wait" | "larp-value-wait" | "larp-textures" | "larp-frame-pacer") => Class::Helper,
        Some(name) if name.starts_with("larp-wide-") => Class::Helper,
        // (`LARP_URGENT_THREADS=1`: the urgent pipeline threads bind as frame threads.)
        Some(name) if name.starts_with("larp-pipelines-urgent-") => Class::Helper,
        _ => Class::LayerUnknown,
    }
}

/// A thread sorted.
struct Known {
    class: Class,
    /// A handle of ours (duplicated), to read it at report time.
    handle: usize,
    /// The title's call at its creation (`Thread_CreateWithPriorityAffinity`
    /// sets the priority right after `CreateThread`) is yet to come: it does
    /// not count as undoing.
    creation_call: bool,
    /// What the title last asked for it (`SetThreadPriority`), which the
    /// cycle's off arm restores.
    asked: Option<i32>,
}

static THREADS: Mutex<Option<HashMap<u32, Known>>> = Mutex::new(None);

/// Per class: threads seen, the title's priority calls, its affinity calls.
static SEEN: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static PRIORITY_CALLS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static AFFINITY_CALLS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
/// The title's calls on threads not sorted (made before the switch saw them).
static UNSORTED_CALLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Must be zero under `1`.
static REFUSED_BINDS: AtomicU64 = AtomicU64::new(0);
static REFUSED_PRIORITIES: AtomicU64 = AtomicU64::new(0);
static WOULD_UNDO: AtomicU64 = AtomicU64::new(0);
/// The first unrecognised threads, said in the line.
static UNRECOGNISED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The first direct starts (information).
static DIRECT: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn thread_id(thread: *mut c_void) -> u32 {
    host!("kernel32.dll", "GetThreadId": extern "system" fn(*mut c_void) -> u32)(thread)
}

/// Sorts `thread` (a handle, the pseudo-handle of the calling thread
/// included) into `class`: a handle of ours kept to read it.
pub(super) fn register(thread: *mut c_void, class: Class, detail: usize, creation_call: bool) {
    let id = thread_id(thread);
    if id == 0 {
        return;
    }
    let duplicate = host!("kernel32.dll", "DuplicateHandle": extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void, u32, i32, u32) -> i32);
    let mut handle: *mut c_void = std::ptr::null_mut();
    if duplicate(process(), thread, process(), &mut handle, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
        handle = std::ptr::null_mut();
    }
    SEEN[class as usize].fetch_add(1, Relaxed);
    if class.unrecognised() {
        let mut list = UNRECOGNISED.lock().unwrap_or_else(|e| e.into_inner());
        if list.len() < 8 {
            list.push(match class {
                Class::LayerUnknown => format!("layer '{}'", std::thread::current().name().unwrap_or("unnamed")),
                _ => format!("title+{detail:#x}"),
            });
        }
    }
    if class == Class::Direct {
        let mut list = DIRECT.lock().unwrap_or_else(|e| e.into_inner());
        if list.len() < 8 && !list.contains(&detail) {
            list.push(detail);
        }
    }
    let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    let map = threads.get_or_insert_with(HashMap::new);
    // A thread that ends leaves the duplicated handle kept to read it, so a
    // long session would gather one per title thread; drop them now and then
    // (one `WaitForSingleObject` each, off the frame's critical path).
    static PRUNE: AtomicU64 = AtomicU64::new(0);
    if PRUNE.fetch_add(1, Relaxed) % 64 == 0 && !map.is_empty() {
        prune_ended(map);
    }
    let old = map.insert(id, Known { class, handle: handle as usize, creation_call, asked: None });
    if let Some(old) = old.filter(|old| old.handle != 0) {
        host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32)(old.handle as *mut c_void);
    }
}

/// Drops the entries of threads that have ended, closing the handle kept for
/// each: their ids are never asked about again.
fn prune_ended(threads: &mut HashMap<u32, Known>) {
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    let wait = host!("kernel32.dll", "WaitForSingleObject": extern "system" fn(*mut c_void, u32) -> u32);
    let close = host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32);
    threads.retain(|_, known| {
        if known.handle == 0 {
            return false;
        }
        let alive = wait(known.handle as *mut c_void, 0) == WAIT_TIMEOUT;
        if !alive {
            close(known.handle as *mut c_void);
        }
        alive
    });
}

/// The mask `1` binds a thread of `class` to, if `reserve` is live and
/// moves it.
pub(super) fn live_mask(class: Class) -> Option<usize> {
    if !live_reserve() {
        return None;
    }
    class.mapped_mask().map(|m| m as usize)
}

/// Counts a refused bind of `1`.
pub(super) fn bind_refused() {
    count(&REFUSED_BINDS, &ARM_REFUSED_BINDS);
}

/// Threads sorted as unrecognised so far.
fn unrecognised_count() -> u64 {
    CLASSES.iter().filter(|c| c.unrecognised()).map(|&c| SEEN[c as usize].load(Relaxed)).sum()
}

/// At a title thread's creation under `1`: its mapped priority, before it
/// runs.
pub(super) fn created(thread: *mut c_void, class: Class) {
    if !live_priority() {
        return;
    }
    if let Some(p) = class.mapped_priority() {
        let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
        if set(thread, p) == 0 {
            count(&REFUSED_PRIORITIES, &ARM_REFUSED_PRIORITIES);
        }
    }
}

/// The class of the thread a handle names, and whether this is its
/// creation call (cleared by a priority call, which `asked` is: kept as
/// the title's last asked level).
fn lookup(thread: *mut c_void, priority_call: bool, asked: Option<i32>) -> Option<(Class, bool)> {
    let id = thread_id(thread);
    let mut threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    let known = threads.as_mut()?.get_mut(&id)?;
    let creation = known.creation_call;
    if priority_call {
        known.creation_call = false;
        if asked.is_some() {
            known.asked = asked;
        }
    }
    Some((known.class, creation))
}

/// The title's `SetThreadPriority` (placement's export): counted by class;
/// under `1`'s `priority`, a mapped class gets its mapped value whatever was
/// asked.
pub(super) fn title_priority(thread: *mut c_void, asked: i32) -> i32 {
    let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
    // (Background mode begin/end is no level: as asked, and not kept.)
    let level = !matches!(asked, 0x10000 | 0x20000);
    match lookup(thread, true, level.then_some(asked)) {
        None => {
            UNSORTED_CALLS[0].fetch_add(1, Relaxed);
            set(thread, asked)
        }
        Some((class, creation)) => {
            PRIORITY_CALLS[class as usize].fetch_add(1, Relaxed);
            match class.mapped_priority().filter(|_| live_priority() && level) {
                Some(p) => {
                    if asked != p && !creation {
                        count(&WOULD_UNDO, &ARM_WOULD_UNDO);
                    }
                    let done = set(thread, p);
                    if done == 0 {
                        count(&REFUSED_PRIORITIES, &ARM_REFUSED_PRIORITIES);
                    }
                    done
                }
                None => set(thread, asked),
            }
        }
    }
}

/// The title's affinity calls (`SetThreadGroupAffinity`,
/// `SetThreadAffinityMask`), counted by class.
pub(super) fn title_affinity(thread: *mut c_void) {
    match lookup(thread, false, None) {
        Some((class, _)) => AFFINITY_CALLS[class as usize].fetch_add(1, Relaxed),
        None => UNSORTED_CALLS[1].fetch_add(1, Relaxed),
    };
}

/// The process's base priority (its class), and a thread's base priority
/// from its relative one.
fn class_base() -> i32 {
    let get = host!("kernel32.dll", "GetPriorityClass": extern "system" fn(*mut c_void) -> u32);
    match get(process()) {
        0x40 => 4,
        0x4000 => 6,
        0x8000 => 10,
        0x80 => 13,
        0x100 => 24,
        _ => 8,
    }
}

fn base_priority(class_base: i32, relative: i32) -> i32 {
    let realtime = class_base >= 16;
    match relative {
        15 => {
            if realtime {
                31
            } else {
                15
            }
        }
        -15 => {
            if realtime {
                16
            } else {
                1
            }
        }
        r => class_base + r,
    }
}

/// A class's threads as they are now.
#[derive(Default)]
struct Now {
    live: u32,
    /// base priority -> threads
    priorities: BTreeMap<i32, u32>,
    /// processors -> threads
    masks: BTreeMap<u64, u32>,
}

#[repr(C)]
#[derive(Default)]
struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

fn now() -> BTreeMap<Class, Now> {
    let exit_code = host!("kernel32.dll", "GetExitCodeThread": extern "system" fn(*mut c_void, *mut u32) -> i32);
    let priority = host!("kernel32.dll", "GetThreadPriority": extern "system" fn(*mut c_void) -> i32);
    let affinity = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
    let base = class_base();
    let mut out: BTreeMap<Class, Now> = BTreeMap::new();
    let threads = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    for known in threads.iter().flat_map(|t| t.values()) {
        let handle = known.handle as *mut c_void;
        if handle.is_null() {
            continue;
        }
        let mut code = 0u32;
        if exit_code(handle, &mut code) == 0 || code != STILL_ACTIVE {
            continue;
        }
        let entry = out.entry(known.class).or_default();
        entry.live += 1;
        let p = priority(handle);
        if p != THREAD_PRIORITY_ERROR_RETURN {
            *entry.priorities.entry(base_priority(base, p)).or_default() += 1;
        }
        let mut ga = GroupAffinity::default();
        if affinity(handle, &mut ga) != 0 {
            *entry.masks.entry(ga.mask as u64).or_default() += 1;
        }
    }
    out
}

fn counted<K: std::fmt::Display>(map: &BTreeMap<K, u32>) -> String {
    if map.is_empty() {
        return "-".into();
    }
    map.iter().map(|(k, n)| format!("{k}x{n}")).collect::<Vec<_>>().join(" ")
}

/// The line: `label` says when.
fn line(label: &str) -> String {
    let now = now();
    let base = class_base();
    let mut text = format!(
        "record side (LARP_RECORD_SIDE={}, parts {}, pools {}, {label}): prio = base priority (process class base {base}), cpus = \
         processors bound; calls = the title's SetThreadPriority/affinity calls on the class since start",
        mode_text(),
        match cycle() {
            Some(s) => format!("cycle {s} s, arm now {}", arm_name(ARM.load(Relaxed))),
            None => parts_text(),
        },
        pools_text()
    );
    let mut mixed: Vec<&str> = Vec::new();
    for class in CLASSES {
        let i = class as usize;
        let seen = SEEN[i].load(Relaxed);
        let (p, a) = (PRIORITY_CALLS[i].load(Relaxed), AFFINITY_CALLS[i].load(Relaxed));
        if !class.frame() && seen == 0 && p == 0 && a == 0 {
            continue;
        }
        let empty = Now::default();
        let n = now.get(&class).unwrap_or(&empty);
        if class.frame() && n.priorities.len() > 1 {
            mixed.push(class.name());
        }
        let cpus: BTreeMap<String, u32> = n.masks.iter().map(|(m, c)| (super::listed(*m), *c)).collect();
        let cpus = if cpus.is_empty() { "-".into() } else { cpus.iter().map(|(m, c)| format!("[{m}]x{c}")).collect::<Vec<_>>().join(" ") };
        text.push_str(&format!("; {} {}/{seen}: prio {} cpus {} calls {p}/{a}", class.name(), n.live, counted(&n.priorities), cpus));
        if matches!(mode(), Mode::Verify | Mode::Live) {
            let verb = if mode() == Mode::Verify { "would set" } else { "set" };
            let (with_priority, with_reserve) = match cycle() {
                Some(_) => (live_priority(), live_reserve()),
                None => (parts().priority, parts().reserve),
            };
            let prio = class.mapped_priority().filter(|_| with_priority).map(|r| base_priority(base, r).to_string());
            let mask = class.mapped_mask().filter(|_| with_reserve).map(super::listed);
            if prio.is_some() || mask.is_some() {
                text.push_str(&format!(
                    " ({verb} prio {} cpus {})",
                    prio.as_deref().unwrap_or("as is"),
                    mask.map_or("as is".into(), |m| format!("[{m}]"))
                ));
            }
        }
    }
    let unsorted = [UNSORTED_CALLS[0].load(Relaxed), UNSORTED_CALLS[1].load(Relaxed)];
    if unsorted != [0, 0] {
        text.push_str(&format!("; calls on unsorted threads {}/{}", unsorted[0], unsorted[1]));
    }
    let direct = DIRECT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !direct.is_empty() {
        text.push_str(&format!(
            "; direct starts {}",
            direct.iter().map(|d| format!("{d:#x}")).collect::<Vec<_>>().join(" ")
        ));
    }
    if parts().reserve && mode() != Mode::Report {
        match split() {
            Ok(s) => text.push_str(&format!(
                "; reserve {}, pools {}: record side [{}], pools and helpers [{}] (pools 0 and 1 now [{}]), pool 3 and low pool [{}]",
                reserve_count(),
                pools_text(),
                super::listed(s.record),
                super::listed(s.rest),
                super::listed(if wide_now() { s.rest_slow } else { s.rest }),
                super::listed(s.rest_slow)
            )),
            Err(why) => text.push_str(&format!("; reserve off ({why})")),
        }
    }
    let unclassified = format!("{}", NOT_CLASSIFIED.load(Relaxed));
    let unrecognised = unrecognised_count();
    let names = UNRECOGNISED.lock().unwrap_or_else(|e| e.into_inner()).join(", ");
    let unrecognised = if unrecognised == 0 { "0".into() } else { format!("{unrecognised} ({names})") };
    let mixed = if mixed.is_empty() { "0".into() } else { format!("{} ({})", mixed.len(), mixed.join(", ")) };
    match mode() {
        Mode::Off => {}
        Mode::Report => text.push_str(&format!("; unrecognised {unrecognised}, frame side not sorted {unclassified}")),
        Mode::Verify => text.push_str(&format!(
            "; must be zero: unrecognised {unrecognised}, frame side not sorted {unclassified}, mixed {mixed}"
        )),
        Mode::Live => text.push_str(&format!(
            "; must be zero: unrecognised {unrecognised}, frame side not sorted {unclassified}, refused binds {}, refused \
             priority sets {}, title calls that would have undone {}, mixed {mixed}",
            REFUSED_BINDS.load(Relaxed),
            REFUSED_PRIORITIES.load(Relaxed),
            WOULD_UNDO.load(Relaxed)
        )),
    }
    if boost_cycle() {
        text.push_str(&format!(
            ", refused boost sets {}; process wake boost now {}",
            REFUSED_BOOST.load(Relaxed),
            super::boost_now_text()
        ));
    }
    text
}

/// At each line from the world up on: if the render thread or the
/// recording threads were never sorted, one WARN and the must-be-zero count.
fn unsorted_warning() {
    let (render, recording) = (SEEN[Class::Render as usize].load(Relaxed), SEEN[Class::Recorder as usize].load(Relaxed));
    if render > 0 && recording > 0 {
        return;
    }
    NOT_CLASSIFIED.fetch_add(1, Relaxed);
    tracing::warn!(
        "record side: NOT WORKING: the title's frame side is not sorted (render threads {render}, recording threads \
         {recording}; title direct {}, unrecognised {}{}): nothing of LARP_RECORD_SIDE={} applies to them",
        SEEN[Class::Direct as usize].load(Relaxed),
        unrecognised_count(),
        if PROLOGUE_UNKNOWN.load(Relaxed) { "; the trampoline's bytes were not the exe's" } else { "" },
        mode_text()
    );
}

/// Says the mode and starts the lines. Called once from `placement::start`,
/// before title code runs.
pub(super) fn start() {
    let m = mode();
    if m == Mode::Off {
        return;
    }
    let p = parts();
    if !EXPLICIT.load(Relaxed) {
        tracing::info!("record side: render and recording threads held at highest priority (LARP_RECORD_SIDE=0 turns it off)");
        return;
    }
    tracing::info!(
        "record side (LARP_RECORD_SIDE={}, parts {}, pools {}): {}; a line once the world is up, every 5 s and at exit",
        mode_text(),
        parts_text(),
        pools_text(),
        match mode() {
            Mode::Report => "the title's frame threads are sorted and counted; nothing is changed".to_string(),
            Mode::Verify => "as report, with what 1 would set; nothing is changed".to_string(),
            _ => format!(
                "{}{}",
                if p.priority { "render and recording threads at the job pools' level (highest), held there; " } else { "" },
                if !p.reserve {
                    "no reserve".to_string()
                } else {
                    match split() {
                        Ok(s) => format!(
                            "record side bound to [{}], job pools and layer helpers to [{}] (pools 0 and 1 to [{}] under pools {}), pool 3 and the low pool to [{}]",
                            super::listed(s.record),
                            super::listed(s.rest),
                            super::listed(if pools_wide() { s.rest_slow } else { s.rest }),
                            pools_text(),
                            super::listed(s.rest_slow)
                        ),
                        Err(why) => format!("reserve off: {why}"),
                    }
                }
            ),
        }
    );
    if let (Mode::Live, true, Err(why)) = (mode(), p.reserve, split()) {
        tracing::warn!("record side: LARP_RECORD_SIDE_PARTS has reserve, but {why}; the reserve is not live");
    }
    if let Some(seconds) = cycle() {
        tracing::info!(
            "record side cycle (LARP_RECORD_SIDE_CYCLE={seconds}): the arm is off until the world is up, then off, \
             priority, reserve, both{}, {seconds} s each, again and again (LARP_RECORD_SIDE_PARTS is not read); a line at \
             each switch with the frame begun (larp_gpu::frame::current) and unix_ms{}",
            format!(
                "{}{}",
                if pools_wide() { ", reserve-wide, both-wide (LARP_RECORD_SIDE_POOLS=wide)" } else { "" },
                if boost_cycle() {
                    ", boost (LARP_RECORD_SIDE_BOOST=cycle: the process's wake boost on, else as off; set with \
                     SetProcessPriorityBoost on the layer's own process at each switch)"
                } else {
                    ""
                }
            ),
            if split().is_err() { "; the reserve cannot be live here, so reserve = off and both = priority" } else { "" }
        );
    }
    let _ = std::thread::Builder::new().name("larp-record-side".into()).spawn(|| {
        let mut said = false;
        let mut last = std::time::Instant::now();
        let (mut step, mut arm_began) = (0usize, std::time::Instant::now());
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if !said {
                // (Or, with nothing sorted as recording, 900 frames: the
                // lines then say loudly that the frame side is not sorted.)
                let frames = larp_gpu::frame::current();
                if (SEEN[Class::Recorder as usize].load(Relaxed) > 0 && frames >= 300) || frames >= 900 {
                    said = true;
                    last = std::time::Instant::now();
                    unsorted_warning();
                    tracing::info!("{}", line("world up"));
                    if cycle().is_some() {
                        step = 0;
                        begin_arm(arm_order()[0]);
                        arm_began = std::time::Instant::now();
                    }
                }
                continue;
            }
            if let Some(seconds) = cycle()
                && arm_began.elapsed() >= std::time::Duration::from_secs(seconds)
            {
                end_arm("its time is up");
                step = (step + 1) % arm_order().len();
                begin_arm(arm_order()[step]);
                arm_began = std::time::Instant::now();
            }
            if last.elapsed() >= std::time::Duration::from_secs(5) {
                last = std::time::Instant::now();
                unsorted_warning();
                tracing::info!("{}", line("5 s"));
            }
        }
    });
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }
    extern "C" fn at_crt_exit() {
        let _ = std::panic::catch_unwind(|| {
            tracing::info!("{}", line("at exit"));
            cycle_exit();
        });
    }
    // SAFETY: registers a function of ours with the C runtime.
    unsafe { atexit(at_crt_exit) };
}
