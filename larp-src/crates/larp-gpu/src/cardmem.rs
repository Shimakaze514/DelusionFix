//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's. The memory
/// watch's trim lowers it for a while ([`press`]).
static ASKED: AtomicU64 = AtomicU64::new(0);
/// The launch's own ([`ask`]), which [`press`] goes back to.
static LAUNCH: AtomicU64 = AtomicU64::new(0);

/// The memory watch's trim (`crate::memwatch`): the budget is held at
/// `budget` bytes, or the launch's where lower (0: back to the launch's).
/// The once-a-frame look loads it as it loads the launch's, so what this
/// module does near the target follows with nothing added to the frame: kept
/// mip textures dropped, empty heaps past [`SPARES_TIGHT`] given back, no new
/// heap or card copy past it.
pub(crate) fn press(budget: u64) {
    ASKED.store(held(LAUNCH.load(Relaxed), budget), Relaxed);
}

/// The lower of two budgets, 0 standing for none.
fn held(launch: u64, budget: u64) -> u64 {
    match (launch, budget) {
        (0, b) | (b, 0) => b,
        (l, b) => l.min(b),
    }
}

#[cfg(test)]
#[test]
fn the_trim_holds_the_lower_budget() {
    assert_eq!(held(0, 0), 0);
    assert_eq!(held(0, 9 << 30), 9 << 30);
    assert_eq!(held(8 << 30, 0), 8 << 30);
    assert_eq!(held(8 << 30, 9 << 30), 8 << 30);
    assert_eq!(held(10 << 30, 9 << 30), 9 << 30);
}

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    LAUNCH.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, and the bytes of the streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: 0, at: None, figures: None, heaps: 0 });

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none.
fn look() -> (Option<Figures>, u64) {
    let frame = crate::frame::current();
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return (l.figures, l.heaps);
    }
    let asked = ASKED.load(Relaxed);
    let pascal = crate::hostcaps::pretend_pascal().then_some(crate::hostcaps::PASCAL_BUDGET_MB << 20);
    let cap = match (asked, pascal) {
        (0, p) => p,
        (a, None) => Some(a),
        (a, Some(p)) => Some(a.min(p)),
    };
    l.figures = crate::host::host().and_then(|h| h.video_memory()).map(|[system, used, ..]| Figures {
        budget: cap.map_or(system, |c| system.min(c)),
        system,
        used,
    });
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    PLACED_SINCE.store(0, Relaxed);
    (l.frame, l.at) = (frame, Some(Instant::now()));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
    let result = (l.figures, l.heaps);
    drop(l);
    let spares = match result.0 {
        Some(f) if f.used <= f.target() => 64,
        Some(f) if low_vram_budget(f.budget) && (f.used >= f.budget || f.used > f.target().saturating_add(f.reserve() / 2)) => 0,
        _ => SPARES_TIGHT,
    };
    crate::texheap::keep_spares(spares);
    result
}

/// Keep only a couple of empty blocks per streamed-texture pool under pressure.
pub(crate) const SPARES_TIGHT: usize = 2;

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        larp_core::i18n::text("status.texture_drop_inactive").to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether the card should use low-VRAM limits (`budget < LOW_VRAM_UNDER`, or
/// overridden with `LARP_LOW_VRAM=1`/`0`). Latched once budget figures exist.
pub(crate) fn low_vram() -> bool {
    LOW_VRAM_ASKED.unwrap_or_else(|| match LOW_VRAM_BY_BUDGET.get() {
        Some(&low) => low,
        None => figures().is_some_and(|f| low_vram_budget(f.budget)),
    })
}

/// [`low_vram`] for a budget the caller already has: it never asks the card
/// again, so it may be called from inside [`look`] without re-entering it.
fn low_vram_budget(budget: u64) -> bool {
    LOW_VRAM_ASKED.unwrap_or_else(|| *LOW_VRAM_BY_BUDGET.get_or_init(|| budget_triggers_low_vram(budget)))
}

static LOW_VRAM_ASKED: std::sync::LazyLock<Option<bool>> =
    std::sync::LazyLock::new(|| match std::env::var("LARP_LOW_VRAM").as_deref() {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        _ => None,
    });
static LOW_VRAM_BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Whether card memory use currently exceeds the layer's target.
pub(crate) fn over_target() -> bool {
    figures().is_some_and(|f| f.used > f.target())
}

fn placeable_cap(budget: u64, low_vram: bool) -> u64 {
    if low_vram { budget / 2 } else { budget / 10 * 8 }
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): with it the use stays
/// under half of the budget on low-VRAM cards (`< 10 GiB`), or four fifths
/// on larger cards. Copies are made as the world loads, before its textures
/// and targets are on the card. With no figures, it may. What was allowed
/// since the frame's look is counted with the use: a load makes many
/// copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let Some(f) = figures() else { return true };
    let cap = placeable_cap(f.budget, low_vram());
    let may = f.used + PLACED_SINCE.load(Relaxed) + bytes <= cap;
    if may {
        PLACED_SINCE.fetch_add(bytes, Relaxed);
    }
    may
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| budget_triggers_share(f.budget))),
    })
}

/// The budget under which low-VRAM caps engage (`low_vram`): keeps 8 GB and
/// ~10 GB cards (`< 10 GiB` DXGI budget) under tighter pools and eviction limits.
const LOW_VRAM_UNDER: u64 = 10 << 30;

/// The budget under which the alias pool's host copies share memory
/// (`share_pool`): a 12 GB card's ~10.7–11.2 GiB Windows budget sits above
/// `10 GiB`, so enabling sharing below `12 GiB` saves ~700–1,170 MiB of
/// alias-pool VRAM on 12 GB GPUs as well while leaving 16 GB+ cards unshared.
const SHARE_UNDER: u64 = 12 << 30;

fn budget_triggers_low_vram(budget: u64) -> bool {
    budget < LOW_VRAM_UNDER
}

fn budget_triggers_share(budget: u64) -> bool {
    budget < SHARE_UNDER
}

/// The bytes [`may_place`] allowed since the last look at the system.
static PLACED_SINCE: AtomicU64 = AtomicU64::new(0);

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all, spare]| {
        format!(
            "; the streamed textures' heaps: {blocks} of {} MB ({spare} empty), {} MB in heaps of one texture",
            mb(crate::texheap::block_now()),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        match (f.budget < f.system, ASKED.load(Relaxed) == LAUNCH.load(Relaxed)) {
            (false, _) => "",
            (true, true) => " (--card-budget)",
            (true, false) => " (held by the memory watch's trim)",
        },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

#[cfg(test)]
mod tests {
    use super::{budget_triggers_low_vram, budget_triggers_share, placeable_cap};

    #[test]
    fn low_vram_placeable_cap_reserves_half_budget() {
        let budget = 8u64 << 30;
        assert_eq!(placeable_cap(budget, true), budget / 2);
        assert_eq!(placeable_cap(budget, false), budget / 10 * 8);
    }

    #[test]
    fn twelve_gb_shares_alias_pool_without_enabling_8gb_mode() {
        // 8 GB GPU (~7.2 GiB budget): both low_vram and alias-pool sharing on.
        let b8 = 7_200u64 << 20;
        assert!(budget_triggers_low_vram(b8));
        assert!(budget_triggers_share(b8));

        // 12 GB GPU (~10.7 GiB budget): alias-pool sharing on, aggressive 8 GB mode off.
        let b12 = (10u64 << 30) + (716u64 << 20);
        assert!(!budget_triggers_low_vram(b12));
        assert!(budget_triggers_share(b12));

        // 16 GB+ GPU (~14.8 GiB budget): both off.
        let b16 = (14u64 << 30) + (800u64 << 20);
        assert!(!budget_triggers_low_vram(b16));
        assert!(!budget_triggers_share(b16));
    }
}
