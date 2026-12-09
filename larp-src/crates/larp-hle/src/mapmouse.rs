//! The mouse on the title's world map (build 1.0.2.1; RVAs from the
//! preferred base `0x140000000`), with mouse and keyboard on (not
//! `LARP_CONTROLS=pad`; `LARP_MAP_MOUSE=0` turns this part off).
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook.rs` and
//! `modules/gameinput.rs`, GPL-3.0, TrustNo1, git.gtahub.st/trustno1/Darner,
//! release v2026.12.04.01): the map hooks and the map's share of its UI mouse
//! state.
//!
//! While the map is open the mouse is let go (`gameinput::mouse` releases
//! its capture and takes it back when the map closes) and:
//! - the map's own cursor follows the Windows cursor;
//! - a left click (no drag) presses A: a waypoint where the cursor is, or
//!   the blip under it;
//! - left or middle drag pans the map 1:1 under the cursor
//!   (`LARP_MAP_DRAG_SENS`, default 2.5; `LARP_MAP_DRAG_INVERT=1`);
//! - the wheel zooms around the cursor (`LARP_MAP_WHEEL_INVERT=1` turns
//!   it around); in an interior, wheel down leaves the interior view;
//! - a middle click presses X, a right click B (back), the side buttons LB
//!   and RB.
//!
//! Hooks: `MapInputHandler` update / bind / unbind / destructor (which
//! handler is live), the call that fetches the handler's `MapCam` (where the
//! cursor, drag and zoom are applied, on the title's own map thread), and
//! the call that centres the map's cursor (kept where the mouse is). Every
//! hook and helper waits for its prologue to match that build's bytes.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use larp_loader::callhook::{self, Regs};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

/// What the map's clicks press on the pad in one poll (`gameinput::mouse` turns it into pad bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MapPad {
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub left_shoulder: bool,
    pub right_shoulder: bool,
    pub left_trigger: bool,
    pub right_trigger: bool,
}

const PREFERRED: usize = 0x1_4000_0000;

const MAP_MGR: usize = 0x074f_c260;
const MAP_INPUT_HANDLER_VTABLE: usize = 0x061b_ae50;
const MAP_UPDATE_ENTRY: usize = 0x0232_2ea0;
const MAP_UPDATE_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const MAP_BIND_INPUT: usize = 0x0232_3df0;
const MAP_BIND_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40];
const MAP_UNBIND_INPUT: usize = 0x0232_2a20;
const MAP_UNBIND_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const MAP_UNBIND_CHECK: [u8; 10] = [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x83, 0x79, 0x48, 0x00];
const MAP_DTOR_ENTRY: usize = 0x0232_2dc0;
const MAP_DTOR_PROLOGUE: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28];
const MAP_GET_CAM_SITE: usize = 0x0232_2ec3;
const MAP_GET_CAM_TARGET: usize = 0x0232_4020;
const MAP_CENTER_CURSOR_SITE: usize = 0x0232_3392;
const MAP_ADD_TARGET_DELTA: usize = 0x022d_aac0;
const MAP_ADD_TARGET_DELTA_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x60];
const MAP_ZOOM_STEP_PIVOT: usize = 0x022d_af20;
const MAP_ZOOM_STEP_PIVOT_PROLOGUE: [u8; 12] = [0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xb9, 0xc0, 0x01, 0x00, 0x00, 0x00];
const MAP_SCREEN_NORM_TO_WORLD: usize = 0x022d_a8c0;
const MAP_SCREEN_NORM_TO_WORLD_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce];
const MAP_SET_INTERIOR_MODE: usize = 0x022d_a980;
const MAP_SET_INTERIOR_MODE_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48];
const MAP_ON_DRAG_POST: usize = 0x022c_9be0;
const MAP_ON_DRAG_POST_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x40, 0xc4, 0xe2, 0x79];
const MAP_SET_CURSOR_NORM: usize = 0x0232_46d0;
const MAP_SET_CURSOR_NORM_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x50, 0xc5];
const MAP_INIT_CURSOR: usize = 0x0232_4060;
const MAP_INIT_CURSOR_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0x48, 0x89];
const MAP_SET_CURSOR_ACTIVE: usize = 0x0232_40c0;
const MAP_SET_CURSOR_ACTIVE_PROLOGUE: [u8; 8] = [0x48, 0x81, 0xc1, 0x59, 0x01, 0x00, 0x00, 0x45];
const MAP_MARK_PANNED: usize = 0x0232_4120;
const MAP_MARK_PANNED_PROLOGUE: [u8; 8] = [0x38, 0x91, 0x5b, 0x01, 0x00, 0x00, 0x75, 0x01];
const MAP_MGR_RESET_IDLE: usize = 0x022d_dfc0;
const MAP_MGR_RESET_IDLE_PROLOGUE: [u8; 8] = [0xc7, 0x81, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x00];
/// The map counts as open while its handler updated this recently.
const MAP_UPDATE_STALE_US: u64 = 250_000;
/// The map cursor in the UI's canvas (virtual HUD). `set_cursor_norm` keeps
/// the cursor in stage units at handler +0x140 (x) and +0x144 (y), and
/// stores x through the change-watched float setter it calls here.
const MAP_SET_CURSOR_X_SITE: usize = 0x0232_470f;
const MAP_SET_CURSOR_FLOAT: usize = 0x0232_47b0;
const MAP_SET_CURSOR_NORM_TO_X: [u8; 0x44] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x50, 0xc5, 0xfb, 0x10, 0x02, 0x4c, 0x8d, 0x44, 0x24, 0x30,
    0x48, 0x89, 0xcf, 0x48, 0x8d, 0x5c, 0x24, 0x38, 0x48, 0x89, 0xda, 0xc5, 0xfb, 0x11, 0x81, 0xa8,
    0x00, 0x00, 0x00, 0xc4, 0xc1, 0x7b, 0x11, 0x00, 0x48, 0x8b, 0x49, 0x30, 0xe8, 0x6f, 0x00, 0x00,
    0x00, 0xc5, 0xfa, 0x10, 0x0b, 0x48, 0x8d, 0xb7, 0x40, 0x01, 0x00, 0x00, 0x48, 0x89, 0xf1, 0xe8,
    0x9c, 0x00, 0x00, 0x00,
];
/// The UI's data binding copies that cursor into the map UI when it changes:
/// its float case, called here for every float bound into the UI, reads the
/// source (`rcx`) at +0xa2dee9 when the type (`r8b`) is 7. The UI places the
/// idle reticle at it in the authored 3840x2160 canvas, centred in a wider
/// stage: 660 stage units right of the cursor at 5160x2160. A reticle on a
/// hovered blip takes the blip's place.
const UI_BIND_FLOAT_SITE: usize = 0x0059_2e7e;
const UI_BIND_FLOAT: usize = 0x00a2_deb0;
const UI_BIND_FLOAT_TO_READ: [u8; 0x3d] = [
    0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0xc5, 0xf8, 0x29, 0x74, 0x24, 0x30, 0xc4, 0xc1, 0x7a, 0x10,
    0x31, 0x48, 0x8b, 0xbc, 0x24, 0x80, 0x00, 0x00, 0x00, 0x4c, 0x89, 0xce, 0x41, 0x80, 0xf8, 0x07,
    0x0f, 0x85, 0x8c, 0x00, 0x00, 0x00, 0x48, 0x85, 0xc9, 0x0f, 0x84, 0xaa, 0x00, 0x00, 0x00, 0x83,
    0x7f, 0x10, 0x02, 0x0f, 0x84, 0xa9, 0x00, 0x00, 0x00, 0xc5, 0xfa, 0x10, 0x01,
];
const UI_BIND_TYPE_FLOAT: u64 = 7;

const DEFAULT_MAP_DRAG_SENS: f32 = 2.5;
const MIN_MAP_DRAG_SENS: f32 = 0.05;
const MAX_MAP_DRAG_SENS: f32 = 50.0;
/// A press moves this far (squared, client pixels) before it is a drag.
const MAP_DRAG_THRESHOLD_SQ: i32 = 16;
/// A pulsed button is held at least this long and for this many polls of the pad.
const PULSE_MIN_US: u64 = 60_000;
const PULSE_MIN_POLLS: u32 = 2;
const PULSE_MAX_US: u64 = 150_000;

fn var_is(name: &str, value: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim() == value)
}

static ON: LazyLock<bool> =
    LazyLock::new(|| crate::modules::gameinput::mouse::mnk_enabled() && !var_is("LARP_MAP_MOUSE", "0"));
static WHEEL_INVERT: LazyLock<bool> = LazyLock::new(|| var_is("LARP_MAP_WHEEL_INVERT", "1"));
static DRAG_INVERT: LazyLock<bool> = LazyLock::new(|| var_is("LARP_MAP_DRAG_INVERT", "1"));
static DRAG_SENS: LazyLock<f32> = LazyLock::new(|| {
    std::env::var("LARP_MAP_DRAG_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MAP_DRAG_SENS)
        .clamp(MIN_MAP_DRAG_SENS, MAX_MAP_DRAG_SENS)
});

/// The image, once the map hooks are in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
/// Where `set_cursor_norm` keeps the cursor's x in the map handler.
const MAP_CURSOR_X: u64 = 0x140;
/// The map handler's cursor x, from its last `set_cursor_norm`; 0 once the
/// handler is unbound or destroyed.
static MAP_CURSOR_AT: AtomicU64 = AtomicU64::new(0);
/// The map handler's vtable in the mapped image, once the reticle hook is in.
static MAP_HANDLER_VTABLE: AtomicU64 = AtomicU64::new(0);
/// The cursor in the canvas, handed to the UI's binding instead (x, y).
static MAP_CURSOR_CANVAS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static LOGGED_CANVAS_CURSOR: AtomicBool = AtomicBool::new(false);
static MAP_CAM_AFTER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_HANDLER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_CAM: AtomicUsize = AtomicUsize::new(0);
static LAST_MAP_UPDATE_US: AtomicU64 = AtomicU64::new(0);
static ZOOM_OK: AtomicBool = AtomicBool::new(false);
static HELPERS_OK: AtomicBool = AtomicBool::new(false);
static RAYCAST_OK: AtomicBool = AtomicBool::new(false);
static LOGGED_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOGGED_DRAG: AtomicBool = AtomicBool::new(false);
static LOGGED_ZOOM: AtomicBool = AtomicBool::new(false);

/// The Windows cursor mapped to the map camera's viewport (used by camera
/// raycast drag and wheel zoom pivot).
static CURSOR_NX: AtomicU32 = AtomicU32::new(0x3f00_0000);
static CURSOR_NY: AtomicU32 = AtomicU32::new(0x3f00_0000);
/// The Windows cursor mapped to the title's interface (used by
/// `MAP_SET_CURSOR_NORM`, where the title draws its map cursor).
static CURSOR_UI_NX: AtomicU32 = AtomicU32::new(0x3f00_0000);
static CURSOR_UI_NY: AtomicU32 = AtomicU32::new(0x3f00_0000);
/// The mouse has moved on the open map: the map's cursor follows it.
static CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);
static DRAG_STEP: Mutex<Option<DragStep>> = Mutex::new(None);
static UI: Mutex<Ui> = Mutex::new(Ui::new());

thread_local! {
    /// Calls of the `MapCam` getter under way on this thread: their real return.
    static MAP_CAM_CALLS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_us() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_micros() as u64
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn virtual_hud_enabled() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("LARP_EXPERIMENTAL_VIRTUAL_HUD").as_deref() == Ok("1"));
    *ON
}

/// A stage point in the UI's authored 3840x2160 canvas, which is centred in a
/// wider stage.
fn map_stage_to_canvas(point: [f32; 2], stage: (u32, u32)) -> [f32; 2] {
    let (sw, sh) = (stage.0 as f32, stage.1 as f32);
    let scale = sw.min(sh * 16.0 / 9.0) / 3840.0;
    let ox = ((sw - sh * 16.0 / 9.0) * 0.5).max(0.0);
    let oy = ((sh - sw * 9.0 / 16.0) * 0.5).max(0.0);
    [(point[0] - ox) / scale, (point[1] - oy) / scale]
}

unsafe extern "C" fn map_set_cursor_x_before(regs: *mut Regs) {
    // `rcx` is where `set_cursor_norm` stores the cursor's x.
    let at = unsafe { (*regs).rcx };
    if ptr_ok(at) {
        MAP_CURSOR_AT.store(at, Ordering::Relaxed);
    }
}

/// The axis (x 0, y 1) if `source` is the cursor of a live map handler: the
/// address `set_cursor_norm` last stored to (`at`), still inside an object
/// with the map handler's vtable (`vtable_of` reads it). A remembered address
/// alone could by then hold another UI float.
fn cursor_axis(source: u64, at: u64, map_vtable: u64, vtable_of: impl FnOnce(u64) -> u64) -> Option<usize> {
    if at < MAP_CURSOR_X || (source != at && source != at + 4) || vtable_of(at - MAP_CURSOR_X) != map_vtable {
        return None;
    }
    Some(usize::from(source != at))
}

/// Drops the remembered cursor if it is `handler`'s.
fn forget_cursor_of(handler: u64) {
    let _ = MAP_CURSOR_AT.compare_exchange(handler + MAP_CURSOR_X, 0, Ordering::Relaxed, Ordering::Relaxed);
}

unsafe extern "C" fn ui_bind_float_before(regs: *mut Regs) {
    // The thunk restores the registers from `regs`, so the binding reads
    // the source this leaves in `rcx`; the handler's cursor stays as it is
    // for the hover, the map's picks, dragging and the map renderer.
    let regs = unsafe { &mut *regs };
    let at = MAP_CURSOR_AT.load(Ordering::Relaxed);
    let source = regs.rcx;
    if regs.r8 & 0xff != UI_BIND_TYPE_FLOAT {
        return;
    }
    let map_vtable = MAP_HANDLER_VTABLE.load(Ordering::Relaxed);
    // SAFETY: called only for a source at the remembered cursor, which the
    // binding is about to read; the handler starts 0x140 before it.
    let vtable_of = |handler: u64| unsafe { (handler as *const u64).read_unaligned() };
    let Some(axis) = cursor_axis(source, at, map_vtable, vtable_of) else { return };
    let Some(stage) = larp_gpu::hud_layout::active_virtual_size() else { return };
    if stage.0 < 16 || stage.1 < 16 {
        return;
    }
    let value = unsafe { (source as *const f32).read() };
    let canvas = map_stage_to_canvas([value; 2], stage)[axis];
    if !canvas.is_finite() || (canvas - value).abs() < 0.01 {
        return;
    }
    if !LOGGED_CANVAS_CURSOR.swap(true, Ordering::Relaxed) {
        tracing::info!(axis, value, canvas, ?stage, "virtual HUD: map reticle placed in the UI's canvas");
    }
    MAP_CURSOR_CANVAS[axis].store(canvas.to_bits(), Ordering::Relaxed);
    regs.rcx = MAP_CURSOR_CANVAS[axis].as_ptr() as u64;
}

/// The idle map reticle in the virtual HUD's canvas, with or without the mouse.
///
/// # Safety
/// As [`install`].
unsafe fn install_virtual_hud_reticle(base: usize) -> bool {
    if !virtual_hud_enabled() || larp_core::NATIVE_OUTPUT.get().is_none() {
        return false;
    }
    if !bytes_match(base, MAP_SET_CURSOR_NORM, &MAP_SET_CURSOR_NORM_TO_X)
        || !bytes_match(base, UI_BIND_FLOAT, &UI_BIND_FLOAT_TO_READ)
    {
        tracing::warn!("virtual HUD: not build 1.0.2.1's map cursor: map reticle hook not placed");
        return false;
    }
    MAP_HANDLER_VTABLE.store((base + MAP_INPUT_HANDLER_VTABLE) as u64, Ordering::Relaxed);
    // SAFETY: the caller's promise; `redirect_call` checks each call's target.
    let placed = unsafe {
        callhook::redirect_call(base + MAP_SET_CURSOR_X_SITE, base + MAP_SET_CURSOR_FLOAT, map_set_cursor_x_before)
            .and_then(|()| callhook::redirect_call(base + UI_BIND_FLOAT_SITE, base + UI_BIND_FLOAT, ui_bind_float_before))
    };
    match placed {
        Ok(()) => {
            tracing::info!("virtual HUD: map reticle hook installed");
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "virtual HUD: map reticle hook not placed");
            false
        }
    }
}

fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image keeps its headers.
    unsafe {
        let nt = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((nt + 0x50) as *const u32).read_unaligned() as usize
    }
}

fn bytes_match(base: usize, rva: usize, expected: &[u8]) -> bool {
    if rva.saturating_add(expected.len()) > image_size(base) {
        return false;
    }
    // SAFETY: inside the mapped image, whose headers gave its size.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, expected.len()) == expected }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DragStep {
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
    dx_px: i32,
    dy_px: i32,
}

fn cursor_norm() -> [f32; 2] {
    [
        f32::from_bits(CURSOR_NX.load(Ordering::Relaxed)),
        f32::from_bits(CURSOR_NY.load(Ordering::Relaxed)),
    ]
}

fn cursor_ui_norm() -> [f32; 2] {
    [
        f32::from_bits(CURSOR_UI_NX.load(Ordering::Relaxed)),
        f32::from_bits(CURSOR_UI_NY.load(Ordering::Relaxed)),
    ]
}

/// `[left, top, width, height]` shares of the window's client area.
type Area = [f32; 4];

/// Where the map's camera and its interface show in a window of this client
/// size. With a native output (and the title's interface `stage`) the camera
/// spans the picture and the interface its stage: the centred 16:9, or all of
/// it with the HUD on screen edges. Otherwise both are the 16:9 picture.
fn map_areas(client: [u32; 2], native: Option<((u32, u32), (u32, u32))>) -> (Area, Area) {
    match native {
        Some((output, stage)) => (
            larp_gpu::planes::picture_area(client, output),
            larp_gpu::planes::interface_area(client, output, stage),
        ),
        None => {
            let area = larp_gpu::planes::picture_area(client, (3840, 2160));
            (area, area)
        }
    }
}

/// A client pixel as a share of `area`; outside 0..1 beside it.
fn area_norm(x: i32, y: i32, client: [u32; 2], area: Area) -> [f32; 2] {
    [
        (x as f32 / client[0] as f32 - area[0]) / area[2],
        (y as f32 / client[1] as f32 - area[1]) / area[3],
    ]
}

fn unit(norm: [f32; 2]) -> [f32; 2] {
    norm.map(|v| v.clamp(0.0, 1.0))
}

// ---------------------------------------------------------------------------
// The title's map.
// ---------------------------------------------------------------------------

unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
    if !ptr_ok(holder) {
        return None;
    }
    // SAFETY: a validated widget holder (`0x14530dc70` reads `+0x10`).
    let w = unsafe { ((holder + 0x10) as *const u64).read_unaligned() };
    ptr_ok(w).then_some(w)
}

unsafe fn is_widget_visible(w: u64) -> bool {
    if !ptr_ok(w) {
        return false;
    }
    // SAFETY: a validated `fwuiWidget*`: vtable pointer and visibility bytes
    // as `0x14530e200` and `0x142a2b0b9..0x142a2b0c9` read them.
    unsafe {
        let vtbl = (w as *const u64).read_unaligned();
        if !ptr_ok(vtbl) {
            return false;
        }
        let flags = ((w + 0x148) as *const u32).read_unaligned();
        (flags & 0x400) == 0 && ((w + 0x153) as *const u8).read() == 1 && ((w + 0x155) as *const u8).read() == 1
    }
}

/// `handler` is the map's input handler, active and bound to input.
unsafe fn is_map_handler_bound(base: usize, handler: u64) -> bool {
    if base == 0 || !ptr_ok(handler) {
        return false;
    }
    // SAFETY: pointer-validated; vtable `0x1461bae50`, the root behaviour's
    // active byte (`+0x3c`) and the live input binding (`+0x48`).
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64 {
            return false;
        }
        if ((handler + 0x3c) as *const u8).read() == 0 {
            return false;
        }
        ptr_ok(((handler + 0x48) as *const u64).read_unaligned())
    }
}

unsafe fn is_map_active_at(base: usize, handler: u64, map_cam_override: u64, recent_update: bool) -> bool {
    // SAFETY: the caller's base; pointers validated before each read.
    if !recent_update || !unsafe { is_map_handler_bound(base, handler) } {
        return false;
    }
    // SAFETY: `handler` was validated above, the `MapCam` is checked as a
    // visible widget with a viewport context at `+0x1c0`.
    unsafe {
        let map_cam = if ptr_ok(map_cam_override) && (map_cam_override & 0x0f) == 0 {
            map_cam_override
        } else {
            match widget_from_holder(((handler + 0x30) as *const u64).read_unaligned()) {
                Some(cam) => cam,
                None => return false,
            }
        };
        is_widget_visible(map_cam) && ptr_ok(((map_cam + 0x1c0) as *const u64).read_unaligned())
    }
}

/// Whether the title's interactive world map is open and updating (and the
/// F10 menu is closed).
pub fn is_map_active() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || crate::settings::is_open() {
        return false;
    }
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    let map_cam = LIVE_MAP_CAM.load(Ordering::Acquire) as u64;
    let last = LAST_MAP_UPDATE_US.load(Ordering::Acquire);
    let recent = last != 0 && now_us().saturating_sub(last) <= MAP_UPDATE_STALE_US;
    // SAFETY: `BASE` is set only for the matching build.
    unsafe { is_map_active_at(base, handler, map_cam, recent) }
}

fn forget_map() {
    LIVE_MAP_HANDLER.store(0, Ordering::Release);
    LIVE_MAP_CAM.store(0, Ordering::Release);
    LAST_MAP_UPDATE_US.store(0, Ordering::Release);
    CURSOR_ACTIVE.store(false, Ordering::Relaxed);
    MAP_CURSOR_AT.store(0, Ordering::Relaxed);
}

unsafe extern "C" fn map_update_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(handler) {
        return;
    }
    // SAFETY: pointer-validated; vtable checked before the binding.
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64 {
            return;
        }
        if is_map_handler_bound(base, handler) {
            LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
            LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
        } else if LIVE_MAP_HANDLER.load(Ordering::Relaxed) == handler as usize {
            forget_map();
        }
    }
}

unsafe extern "C" fn map_bind_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(handler) {
        return;
    }
    // SAFETY: pointer-validated; vtable and live binding checked.
    unsafe {
        if (handler as *const u64).read_unaligned() != (base + MAP_INPUT_HANDLER_VTABLE) as u64
            || !is_map_handler_bound(base, handler)
        {
            return;
        }
        LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
        LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
        if let Some(cam) = widget_from_holder(((handler + 0x30) as *const u64).read_unaligned())
            && (cam & 0x0f) == 0
        {
            LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
        }
    }
}

unsafe extern "C" fn map_unbind_or_dtor_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx as usize };
    if handler != 0 {
        forget_cursor_of(handler as u64);
        if LIVE_MAP_HANDLER.load(Ordering::Acquire) == handler {
            forget_map();
        }
    }
}

/// Before the title centres the map's cursor: put it where the mouse is.
unsafe extern "C" fn map_center_cursor_before(regs: *mut Regs) {
    if crate::settings::is_open() || !CURSOR_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `callhook`'s saved volatile registers at `call MAP_SET_CURSOR_NORM`.
    let regs = unsafe { &*regs };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(regs.rcx) || !ptr_ok(regs.rdx) {
        return;
    }
    let norm = cursor_ui_norm();
    // SAFETY: `rdx` points to the call's `[f32; 4]` cursor buffer on the stack.
    unsafe {
        (regs.rdx as *mut [f32; 2]).write_unaligned(norm);
        if HELPERS_OK.load(Ordering::Relaxed) && ((regs.rcx + 0x159) as *const u8).read() == 0 {
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            set_active(regs.rcx, 1);
        }
    }
}

unsafe extern "C" fn map_get_cam_before(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let after = MAP_CAM_AFTER.load(Ordering::Relaxed);
    if after == 0 {
        return;
    }
    MAP_CAM_CALLS.with(|c| c.borrow_mut().push(regs.ret));
    regs.ret = after as u64;
}

/// Client-pixel drag to a world delta for `MapCam::AddTargetDelta`, turned
/// by the map's heading and scaled by its zoom (`[MapCam + 0x314]`).
fn map_drag_world_delta(dx_px: i32, dy_px: i32, heading_deg: f32, zoom: f32, sens: f32, invert: bool) -> [f32; 2] {
    if dx_px == 0 && dy_px == 0 {
        return [0.0, 0.0];
    }
    let sign = if invert { -1.0 } else { 1.0 };
    let u = -(dx_px as f32) * sign;
    let v = (dy_px as f32) * sign;
    let safe_zoom = if zoom.is_finite() && zoom > 0.05 { zoom } else { 1.0 };
    let scale = sens / safe_zoom;
    let rad = if heading_deg.is_finite() { heading_deg.to_radians() } else { 0.0 };
    let (sin_h, cos_h) = rad.sin_cos();
    [(u * cos_h + v * sin_h) * scale, (v * cos_h - u * sin_h) * scale]
}

fn clamp_drag_ray_pair(prev_norm: [f32; 2], cur_norm: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let in_safe_viewport = |p: [f32; 2]| (0.02..=0.98).contains(&p[0]) && (0.12..=0.98).contains(&p[1]);
    if in_safe_viewport(prev_norm) && in_safe_viewport(cur_norm) {
        return (prev_norm, cur_norm);
    }
    let dnx = (cur_norm[0] - prev_norm[0]).clamp(-0.8, 0.8);
    let dny = (cur_norm[1] - prev_norm[1]).clamp(-0.7, 0.7);
    ([0.5 - 0.5 * dnx, 0.5 - 0.5 * dny], [0.5 + 0.5 * dnx, 0.5 + 0.5 * dny])
}

/// The world points under the drag's two cursor positions, through the
/// map's own screen-to-world call: the map moves exactly with the mouse.
unsafe fn raycast_map_drag_world_delta(
    base: usize,
    map_cam: u64,
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
    sens: f32,
    invert: bool,
) -> Option<[f32; 2]> {
    if !RAYCAST_OK.load(Ordering::Relaxed)
        || prev_norm == cur_norm
        || !prev_norm.iter().chain(cur_norm.iter()).all(|v| v.is_finite())
    {
        return None;
    }
    // SAFETY: `map_cam` is a live `MapCam*`; the call's prologue matched at install.
    unsafe {
        let vp_ctx = ((map_cam + 0x1c0) as *const u64).read_unaligned();
        if !ptr_ok(vp_ctx) {
            return None;
        }
        let z_plane = ((map_cam + 0x308) as *const f32).read_unaligned();
        if !z_plane.is_finite() {
            return None;
        }
        type NormToWorldFn = unsafe extern "C" fn(u64, *const [f32; 4], f32, *mut [f32; 4]) -> u8;
        let to_world: NormToWorldFn = std::mem::transmute(base + MAP_SCREEN_NORM_TO_WORLD);
        let (safe_prev, safe_cur) = clamp_drag_ray_pair(prev_norm, cur_norm);
        let a = AlignedVec4([safe_prev[0], safe_prev[1], 0.0, 0.0]);
        let b = AlignedVec4([safe_cur[0], safe_cur[1], 0.0, 0.0]);
        let mut wa = AlignedVec4([f32::NAN; 4]);
        let mut wb = AlignedVec4([f32::NAN; 4]);
        if to_world(vp_ctx, &a.0, z_plane, &mut wa.0) == 0 || to_world(vp_ctx, &b.0, z_plane, &mut wb.0) == 0 {
            return None;
        }
        let sign = if invert { -1.0 } else { 1.0 };
        let user_mul = (sens / DEFAULT_MAP_DRAG_SENS) * sign;
        let dx = (wa.0[0] - wb.0[0]) * user_mul;
        let dy = (wa.0[1] - wb.0[1]) * user_mul;
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) || dx.hypot(dy) > 8_000.0 {
            return None;
        }
        Some([dx, dy])
    }
}

/// Turns the map's cursor on if it is off, as `MapInputHandler::OnInputEvent` does.
unsafe fn ensure_map_cursor_ready(base: usize, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: a live handler on the map's thread; prologues matched at install.
    unsafe {
        if ((handler + 0x159) as *const u8).read() == 0 {
            type InitCursorFn = unsafe extern "C" fn(u64);
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let init_cursor: InitCursorFn = std::mem::transmute(base + MAP_INIT_CURSOR);
            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            init_cursor(handler);
            set_active(handler, 1);
        }
    }
}

/// Stops a pan the title is easing toward, so the drag wins.
unsafe fn cancel_map_pan_lerp(map_cam: u64) {
    // SAFETY: a live `MapCam*` on the map's thread.
    unsafe {
        if ((map_cam + 0x350) as *const u32).read_unaligned() != 0 {
            ((map_cam + 0x350) as *mut u32).write_unaligned(0);
            ((map_cam + 0x478) as *mut u32).write_unaligned(0);
        }
    }
}

/// Tells the map it was panned or zoomed (its idle timer, the "panned" flag).
unsafe fn notify_map_pan_or_zoom(base: usize, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: pointers validated before each call; prologues matched at install.
    unsafe {
        let map_mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
        if ptr_ok(map_mgr) {
            type ResetIdleFn = unsafe extern "C" fn(u64);
            let reset_idle: ResetIdleFn = std::mem::transmute(base + MAP_MGR_RESET_IDLE);
            reset_idle(map_mgr);
        }
        type MarkPannedFn = unsafe extern "C" fn(u64, u8);
        let mark_panned: MarkPannedFn = std::mem::transmute(base + MAP_MARK_PANNED);
        mark_panned(handler, 1);
    }
}

unsafe fn after_pan_or_zoom(base: usize, map_cam: u64, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: the caller's live `MapCam*` and handler; prologues matched at install.
    unsafe {
        ((map_cam + 0x48b) as *mut u8).write(2);
        type OnDragPostFn = unsafe extern "C" fn(u64);
        let on_drag_post: OnDragPostFn = std::mem::transmute(base + MAP_ON_DRAG_POST);
        on_drag_post(map_cam);
        notify_map_pan_or_zoom(base, handler);
    }
}

fn take_map_inputs() -> (Option<DragStep>, i32) {
    (lock(&DRAG_STEP).take(), WHEEL_DELTA.swap(0, Ordering::AcqRel))
}

/// The map's `MapCam` getter returned (on the title's map thread): put the
/// map's cursor where the mouse is, and apply the drag and the wheel.
unsafe extern "C" fn map_cam_returned(rax: u64, slot: *mut u64) {
    let Some(ret) = MAP_CAM_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(rax) || (rax & 0x0f) != 0 {
        let _ = take_map_inputs();
        return;
    }
    LIVE_MAP_CAM.store(rax as usize, Ordering::Release);
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    // SAFETY: both pointer-validated before the map's state is read.
    if !unsafe { is_map_active_at(base, handler, rax, true) } {
        let _ = take_map_inputs();
        return;
    }
    LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
    if !LOGGED_ACTIVE.swap(true, Ordering::Relaxed) {
        tracing::info!("mouse and keyboard: the world map is open (mouse cursor, click, drag and wheel on it)");
    }
    // While the map is still opening, keep what was queued.
    // SAFETY: `rax` is a validated live `MapCam*`.
    if unsafe { ((rax + 0x450) as *const u32).read_unaligned() } != 0 {
        return;
    }
    let (drag_step, wheel_delta) = take_map_inputs();
    let mouse_cursor = CURSOR_ACTIVE.load(Ordering::Relaxed);
    if !mouse_cursor && drag_step.is_none() && wheel_delta == 0 {
        return;
    }

    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `handler` and `rax` are validated this frame, and every
        // helper's prologue matched at install.
        unsafe {
            if HELPERS_OK.load(Ordering::Relaxed) && mouse_cursor {
                ensure_map_cursor_ready(base, handler);
                // Keeps the cursor from locking onto a blip or pulling the map toward it.
                ((rax + 0x48b) as *mut u8).write(2);
                let norm = cursor_ui_norm();
                type SetCursorNormFn = unsafe extern "C" fn(u64, *const [f32; 2]);
                type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                let set_norm: SetCursorNormFn = std::mem::transmute(base + MAP_SET_CURSOR_NORM);
                let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                set_norm(handler, &norm);
                set_active(handler, 1);
            }

            if let Some(drag) = drag_step {
                ensure_map_cursor_ready(base, handler);
                cancel_map_pan_lerp(rax);
                let (sens, invert) = (*DRAG_SENS, *DRAG_INVERT);
                let world = raycast_map_drag_world_delta(base, rax, drag.prev_norm, drag.cur_norm, sens, invert)
                    .unwrap_or_else(|| {
                        let heading = ((rax + 0x238) as *const f32).read_unaligned();
                        let zoom = ((rax + 0x314) as *const f32).read_unaligned();
                        map_drag_world_delta(drag.dx_px, drag.dy_px, heading, zoom, sens, invert)
                    });
                if world[0].is_finite() && world[1].is_finite() && (world[0] != 0.0 || world[1] != 0.0) {
                    let delta = AlignedVec4([world[0], world[1], 0.0, 0.0]);
                    type AddTargetDeltaFn = unsafe extern "C" fn(u64, *const [f32; 4]) -> u8;
                    let add_delta: AddTargetDeltaFn = std::mem::transmute(base + MAP_ADD_TARGET_DELTA);
                    let _ = add_delta(rax, &delta.0);
                    after_pan_or_zoom(base, rax, handler);
                    if !LOGGED_DRAG.swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            dx_px = drag.dx_px,
                            dy_px = drag.dy_px,
                            world_dx = world[0],
                            world_dy = world[1],
                            "mouse and keyboard: map dragged"
                        );
                    }
                }
            }

            if wheel_delta != 0 && ZOOM_OK.load(Ordering::Relaxed) {
                ensure_map_cursor_ready(base, handler);
                cancel_map_pan_lerp(rax);
                let in_interior = ((rax + 0x3cc) as *const u8).read() != 0;
                if in_interior {
                    // Wheel down in an interior's view: back to the world map.
                    if wheel_delta < 0 && HELPERS_OK.load(Ordering::Relaxed) {
                        let map_mgr = ((base + MAP_MGR) as *const u64).read_unaligned();
                        let locked = ptr_ok(map_mgr) && ((map_mgr + 0x486) as *const u8).read() != 0;
                        if !locked {
                            type SetInteriorFn = unsafe extern "C" fn(u64, u8, u8);
                            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                            let set_interior: SetInteriorFn = std::mem::transmute(base + MAP_SET_INTERIOR_MODE);
                            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                            set_interior(rax, 0, 1);
                            set_active(handler, 1);
                            notify_map_pan_or_zoom(base, handler);
                        }
                    }
                } else {
                    let steps = (wheel_delta as f32 / 120.0).clamp(-12.0, 12.0);
                    let factor = 1.24_f32.powf(steps);
                    if factor.is_finite() && factor > 0.0 {
                        let [nx, ny] = cursor_norm();
                        let pivot = AlignedVec4([nx, ny, 0.0, 0.0]);
                        type ZoomStepPivotFn = unsafe extern "C" fn(u64, f32, *const [f32; 4]) -> u8;
                        let zoom_step: ZoomStepPivotFn = std::mem::transmute(base + MAP_ZOOM_STEP_PIVOT);
                        let _ = zoom_step(rax, factor, &pivot.0);
                        after_pan_or_zoom(base, rax, handler);
                        if !LOGGED_ZOOM.swap(true, Ordering::Relaxed) {
                            tracing::info!(wheel_delta, factor, nx, ny, "mouse and keyboard: map zoomed at the cursor");
                        }
                    }
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// The mouse on the map (the window's thread, and the pad's poll).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    A,
    B,
    X,
    LeftShoulder,
    RightShoulder,
    LeftTrigger,
    RightTrigger,
}

#[derive(Clone, Copy, Debug)]
struct Pulse {
    press: Press,
    start_us: u64,
    polls: u32,
}

/// One mouse button held on the map: where it went down and was last seen.
#[derive(Clone, Copy, Debug)]
struct Held {
    origin: (i32, i32),
    last: (i32, i32),
    last_norm: [f32; 2],
    dragged: bool,
}

#[derive(Debug)]
struct Ui {
    /// The map was open at the last look.
    on_map: bool,
    lmb: Option<Held>,
    mmb: Option<Held>,
    /// Buttons held when the map opened: theirs until let go.
    swallow_lmb: bool,
    swallow_mmb: bool,
    swallow_rmb: bool,
    pulses: Vec<Pulse>,
}

impl Ui {
    const fn new() -> Self {
        Self {
            on_map: false,
            lmb: None,
            mmb: None,
            swallow_lmb: false,
            swallow_mmb: false,
            swallow_rmb: false,
            pulses: Vec::new(),
        }
    }

    fn push(&mut self, press: Press, now: u64) {
        self.pulses.retain(|p| p.press != press);
        self.pulses.push(Pulse {
            press,
            start_us: now,
            polls: 0,
        });
    }

    /// Follows the map opening and closing; true while it is open.
    fn sync(&mut self, on_map: bool) -> bool {
        if on_map != self.on_map {
            *self = Self::new();
            self.on_map = on_map;
            if on_map {
                // SAFETY: plain key state queries.
                let down = |vk: u16| unsafe {
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk)) < 0
                };
                self.swallow_lmb = down(0x01);
                self.swallow_rmb = down(0x02);
                self.swallow_mmb = down(0x04);
            }
        }
        on_map
    }

    /// A move to `(x, y)`: the drag it makes, if any, from `prev_norm`.
    fn moved(&mut self, x: i32, y: i32, norm: [f32; 2]) -> Option<(i32, i32, [f32; 2])> {
        let mut out = None;
        for held in [self.lmb.as_mut(), self.mmb.as_mut()].into_iter().flatten() {
            let step = if held.dragged {
                Some((x - held.last.0, y - held.last.1, held.last_norm))
            } else {
                let (dx, dy) = (x - held.origin.0, y - held.origin.1);
                (dx * dx + dy * dy >= MAP_DRAG_THRESHOLD_SQ).then(|| {
                    held.dragged = true;
                    (dx, dy, held.last_norm)
                })
            };
            if held.dragged {
                held.last = (x, y);
                held.last_norm = norm;
            }
            // Both buttons dragging: one of them moves the map.
            if out.is_none() {
                out = step;
            }
        }
        out
    }
}

/// The client size and [`map_areas`] of the window as it is.
fn window_areas(hwnd: HWND) -> Option<([u32; 2], Area, Area)> {
    let mut rect = RECT::default();
    // SAFETY: a plain query on a live window.
    if unsafe { wm::GetClientRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    let client = [w as u32, h as u32];
    let native = larp_core::NATIVE_OUTPUT.get().map(|&output| {
        let virtual_stage = virtual_hud_enabled()
            .then(|| {
                larp_gpu::hud_layout::active_virtual_size()
                    .or_else(|| larp_gpu::hud_layout::selected_virtual_size(output))
            })
            .flatten();
        (output, virtual_stage.unwrap_or((3840, 2160)))
    });
    let (camera, ui) = map_areas(client, native);
    Some((client, camera, ui))
}

/// `(camera_norm, ui_cursor_norm)` of a client pixel.
fn client_norms(hwnd: HWND, x: i32, y: i32) -> Option<([f32; 2], [f32; 2])> {
    let (client, camera, ui) = window_areas(hwnd)?;
    Some((unit(area_norm(x, y, client, camera)), unit(area_norm(x, y, client, ui))))
}

/// Whether the Windows pointer is over the map's interface, where the map's
/// own cursor ring follows it and stands for it. Beside it the ring waits at
/// the edge, and the pointer is still wanted.
pub(crate) fn pointer_on_map(hwnd: HWND) -> bool {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: plain queries on a live window.
    if unsafe { wm::GetCursorPos(&mut at) == 0 || ScreenToClient(hwnd, &mut at) == 0 } {
        return false;
    }
    window_areas(hwnd).is_some_and(|(client, _, ui)| {
        let norm = area_norm(at.x, at.y, client, ui);
        unit(norm) == norm
    })
}

fn queue_drag(dx: i32, dy: i32, prev_norm: [f32; 2], cur_norm: [f32; 2]) {
    let mut step = lock(&DRAG_STEP);
    match step.as_mut() {
        Some(s) => {
            s.cur_norm = cur_norm;
            s.dx_px = s.dx_px.saturating_add(dx);
            s.dy_px = s.dy_px.saturating_add(dy);
        }
        None => {
            *step = Some(DragStep {
                prev_norm,
                cur_norm,
                dx_px: dx,
                dy_px: dy,
            })
        }
    }
}

/// The window's mouse messages (its thread). The title still gets them.
pub(crate) fn on_message(hwnd: HWND, message: u32, wparam: usize, lparam: isize) {
    if BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut ui = lock(&UI);
    if !ui.sync(is_map_active()) {
        return;
    }
    let (x, y) = ((lparam & 0xffff) as i16 as i32, ((lparam >> 16) & 0xffff) as i16 as i32);
    let now = now_us();
    match message {
        wm::WM_MOUSEMOVE => {
            let Some((norm, ui_norm)) = client_norms(hwnd, x, y) else {
                return;
            };
            CURSOR_NX.store(norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_NY.store(norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_UI_NX.store(ui_norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_UI_NY.store(ui_norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            if let Some((dx, dy, prev_norm)) = ui.moved(x, y, norm)
                && (dx != 0 || dy != 0)
            {
                queue_drag(dx, dy, prev_norm, norm);
            }
        }
        wm::WM_LBUTTONDOWN | wm::WM_MBUTTONDOWN => {
            let (norm, ui_norm) = client_norms(hwnd, x, y).unwrap_or_else(|| (cursor_norm(), cursor_ui_norm()));
            CURSOR_NX.store(norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_NY.store(norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_UI_NX.store(ui_norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_UI_NY.store(ui_norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            let held = Some(Held {
                origin: (x, y),
                last: (x, y),
                last_norm: norm,
                dragged: false,
            });
            if message == wm::WM_LBUTTONDOWN {
                if !ui.swallow_lmb {
                    ui.lmb = held;
                }
            } else if !ui.swallow_mmb {
                ui.mmb = held;
            }
        }
        wm::WM_LBUTTONUP => {
            ui.swallow_lmb = false;
            if let Some(held) = ui.lmb.take()
                && !held.dragged
            {
                ui.push(Press::A, now);
            }
        }
        wm::WM_MBUTTONUP => {
            ui.swallow_mmb = false;
            if let Some(held) = ui.mmb.take()
                && !held.dragged
            {
                ui.push(Press::X, now);
            }
        }
        wm::WM_RBUTTONDOWN => {
            if !ui.swallow_rmb {
                ui.push(Press::B, now);
            }
        }
        wm::WM_RBUTTONUP => ui.swallow_rmb = false,
        wm::WM_XBUTTONDOWN => match (wparam >> 16) & 0xffff {
            1 => ui.push(Press::LeftShoulder, now),
            2 => ui.push(Press::RightShoulder, now),
            _ => {}
        },
        wm::WM_MOUSEWHEEL => {
            let delta = i32::from(((wparam >> 16) & 0xffff) as i16);
            let delta = if *WHEEL_INVERT { -delta } else { delta };
            CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            if ZOOM_OK.load(Ordering::Relaxed) {
                WHEEL_DELTA.fetch_add(delta, Ordering::Relaxed);
            } else if delta != 0 {
                // No zoom call: the triggers zoom, one notch a press.
                ui.push(if delta > 0 { Press::RightTrigger } else { Press::LeftTrigger }, now);
            }
        }
        _ => {}
    }
}

/// The window lost the focus: no button-up messages are coming.
pub(crate) fn on_focus_lost() {
    let mut ui = lock(&UI);
    let on_map = ui.on_map;
    *ui = Ui::new();
    ui.on_map = on_map;
    *lock(&DRAG_STEP) = None;
    WHEEL_DELTA.store(0, Ordering::Relaxed);
}

/// The map's share of one poll of the pad: the clicks' pulses.
pub(crate) fn pad() -> MapPad {
    let mut pad = MapPad::default();
    if BASE.load(Ordering::Relaxed) == 0 {
        return pad;
    }
    let mut ui = lock(&UI);
    if !ui.sync(is_map_active()) {
        return pad;
    }
    let now = now_us();
    ui.pulses.retain(|p| {
        let age = now.saturating_sub(p.start_us);
        age < PULSE_MAX_US && (age < PULSE_MIN_US || p.polls < PULSE_MIN_POLLS)
    });
    for p in &mut ui.pulses {
        p.polls += 1;
        match p.press {
            Press::A => pad.a = true,
            Press::B => pad.b = true,
            Press::X => pad.x = true,
            Press::LeftShoulder => pad.left_shoulder = true,
            Press::RightShoulder => pad.right_shoulder = true,
            Press::LeftTrigger => pad.left_trigger = true,
            Press::RightTrigger => pad.right_trigger = true,
        }
    }
    pad
}

/// Places the map hooks when the image is build 1.0.2.1.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet. Every
/// hook's prologue is checked inside the image first, so another build
/// gets no hook.
pub unsafe fn install(base: usize) {
    // SAFETY: the caller's promise.
    let reticle = unsafe { install_virtual_hud_reticle(base) };
    if !*ON {
        // The reticle works without the mouse, and still has to hear that
        // its handler is gone.
        if reticle && bytes_match(base, MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE) {
            // SAFETY: the caller's promise; `hook_entry` checks the prologue.
            if let Err(e) = unsafe { callhook::hook_entry(base + MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE, map_unbind_or_dtor_entered) } {
                tracing::warn!(error = %e, "virtual HUD: map destructor hook not placed");
            }
        }
        return;
    }
    if !bytes_match(base, MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE)
        || !bytes_match(base, MAP_BIND_INPUT, &MAP_BIND_PROLOGUE)
        || !bytes_match(base, MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE)
    {
        tracing::info!("mouse and keyboard: not build 1.0.2.1's map: no mouse on the map");
        return;
    }
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the prologue.
    if let Err(e) = unsafe { callhook::hook_entry(base + MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE, map_update_entered) } {
        BASE.store(0, Ordering::Release);
        tracing::warn!(error = %e, "mouse and keyboard: no mouse on the map (its update differs)");
        return;
    }
    // SAFETY: as above, each checked.
    unsafe {
        if let Err(e) = callhook::hook_entry(base + MAP_BIND_INPUT, &MAP_BIND_PROLOGUE, map_bind_entered) {
            tracing::warn!(error = %e, "mouse and keyboard: map bind hook not placed");
        }
        if bytes_match(base, MAP_UNBIND_INPUT, &MAP_UNBIND_CHECK)
            && let Err(e) = callhook::hook_entry(base + MAP_UNBIND_INPUT, &MAP_UNBIND_PROLOGUE, map_unbind_or_dtor_entered)
        {
            tracing::warn!(error = %e, "mouse and keyboard: map unbind hook not placed");
        }
        if let Err(e) = callhook::hook_entry(base + MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE, map_unbind_or_dtor_entered) {
            tracing::warn!(error = %e, "mouse and keyboard: map destructor hook not placed");
        }
    }
    if !bytes_match(base, MAP_ADD_TARGET_DELTA, &MAP_ADD_TARGET_DELTA_PROLOGUE) {
        tracing::warn!("mouse and keyboard: the map's pan call differs: clicks only, no cursor, drag or wheel zoom");
        return;
    }
    let stub = match callhook::after_stub(map_cam_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "mouse and keyboard: map cursor, drag and zoom off (after_stub failed)");
            return;
        }
    };
    MAP_CAM_AFTER.store(stub, Ordering::Relaxed);
    // SAFETY: the caller's promise; `redirect_call` checks the call's target.
    if let Err(e) = unsafe { callhook::redirect_call(base + MAP_GET_CAM_SITE, base + MAP_GET_CAM_TARGET, map_get_cam_before) } {
        tracing::warn!(error = %e, "mouse and keyboard: map cursor, drag and zoom off (call site differs)");
        return;
    }
    let zoom_ok = bytes_match(base, MAP_ZOOM_STEP_PIVOT, &MAP_ZOOM_STEP_PIVOT_PROLOGUE);
    ZOOM_OK.store(zoom_ok, Ordering::Release);
    let raycast_ok = bytes_match(base, MAP_SCREEN_NORM_TO_WORLD, &MAP_SCREEN_NORM_TO_WORLD_PROLOGUE);
    RAYCAST_OK.store(raycast_ok, Ordering::Release);
    let helpers_ok = bytes_match(base, MAP_SET_INTERIOR_MODE, &MAP_SET_INTERIOR_MODE_PROLOGUE)
        && bytes_match(base, MAP_ON_DRAG_POST, &MAP_ON_DRAG_POST_PROLOGUE)
        && bytes_match(base, MAP_SET_CURSOR_NORM, &MAP_SET_CURSOR_NORM_PROLOGUE)
        && bytes_match(base, MAP_INIT_CURSOR, &MAP_INIT_CURSOR_PROLOGUE)
        && bytes_match(base, MAP_SET_CURSOR_ACTIVE, &MAP_SET_CURSOR_ACTIVE_PROLOGUE)
        && bytes_match(base, MAP_MARK_PANNED, &MAP_MARK_PANNED_PROLOGUE)
        && bytes_match(base, MAP_MGR_RESET_IDLE, &MAP_MGR_RESET_IDLE_PROLOGUE);
    HELPERS_OK.store(helpers_ok, Ordering::Release);
    let cursor_kept = helpers_ok
        // SAFETY: the caller's promise; `redirect_call` checks the call's target.
        && match unsafe {
            callhook::redirect_call(base + MAP_CENTER_CURSOR_SITE, base + MAP_SET_CURSOR_NORM, map_center_cursor_before)
        } {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, "mouse and keyboard: map cursor centring hook not placed");
                false
            }
        };
    tracing::info!(
        at = format_args!("{:#x}", PREFERRED + MAP_GET_CAM_SITE),
        zoom_ok,
        raycast_ok,
        helpers_ok,
        cursor_kept,
        drag_sens = *DRAG_SENS,
        "mouse and keyboard: map mouse hooks installed (click = A, drag pans, wheel zooms, right click = B)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_hud_map_reticle_uses_canvas_coordinates() {
        // 3440x1440, screen edges: the stage's centre is the canvas's (2580 -> 1920).
        assert_eq!(map_stage_to_canvas([2580.0, 1080.0], (5160, 2160)), [1920.0, 1080.0]);
        assert_eq!(map_stage_to_canvas([0.0, 0.0], (5160, 2160)), [-660.0, 0.0]);
        assert_eq!(map_stage_to_canvas([3840.0, 1080.0], (7680, 2160)), [1920.0, 1080.0]);
        // A 16:9 stage is the canvas.
        assert_eq!(map_stage_to_canvas([1920.0, 1080.0], (3840, 2160)), [1920.0, 1080.0]);
    }

    /// Where the ring shows for a pointer at client pixel `(x, y)`: the
    /// cursor is norm * stage, and the ring is drawn there, in the interface.
    fn ring(x: i32, y: i32, output: (u32, u32), stage: (u32, u32)) -> [f32; 2] {
        let client = [output.0, output.1];
        let (_, ui) = map_areas(client, Some((output, stage)));
        let cursor = unit(area_norm(x, y, client, ui));
        let cursor = [cursor[0] * stage.0 as f32, cursor[1] * stage.1 as f32];
        let canvas = map_stage_to_canvas(cursor, stage);
        let in_stage = [
            canvas[0] + (stage.0 as f32 - 3840.0) * 0.5,
            canvas[1] + (stage.1 as f32 - 2160.0) * 0.5,
        ];
        [
            (ui[0] + in_stage[0] / stage.0 as f32 * ui[2]) * output.0 as f32,
            (ui[1] + in_stage[1] / stage.1 as f32 * ui[3]) * output.1 as f32,
        ]
    }

    #[test]
    fn only_a_live_map_handlers_cursor_is_moved() {
        let (at, map) = (0x2_0000_0140, 0x1_4000_1000);
        let live = |handler| if handler == at - MAP_CURSOR_X { map } else { 0 };
        assert_eq!(cursor_axis(at, at, map, live), Some(0));
        assert_eq!(cursor_axis(at + 4, at, map, live), Some(1));
        assert_eq!(cursor_axis(at + 8, at, map, live), None);
        // The memory holds something else now.
        assert_eq!(cursor_axis(at, at, map, |_| 0x1_4000_2000), None);
        // Forgotten: nothing matches, and nothing is read.
        assert_eq!(cursor_axis(4, 0, map, |_| panic!("read")), None);
        MAP_CURSOR_AT.store(at, Ordering::Relaxed);
        forget_cursor_of(at);
        assert_eq!(MAP_CURSOR_AT.load(Ordering::Relaxed), at, "another handler");
        forget_cursor_of(at - MAP_CURSOR_X);
        assert_eq!(MAP_CURSOR_AT.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_ring_is_under_the_pointer() {
        for (output, stage, points) in [
            // Centred: anywhere over the middle 16:9.
            ((5120, 1440), (3840, 2160), [(1280, 0), (1920, 360), (3840, 1440)]),
            ((3440, 1440), (3840, 2160), [(440, 0), (1000, 900), (3000, 1440)]),
            // Screen edges: anywhere at all.
            ((5120, 1440), (7680, 2160), [(0, 0), (1280, 990), (5120, 1440)]),
            ((3440, 1440), (5160, 2160), [(0, 0), (440, 720), (3440, 1440)]),
            // 16:10: between the bars above and below.
            ((1920, 1200), (3840, 2160), [(0, 60), (960, 600), (1920, 1140)]),
        ] {
            for (x, y) in points {
                let at = ring(x, y, output, stage);
                assert!(
                    (at[0] - x as f32).abs() < 0.5 && (at[1] - y as f32).abs() < 0.5,
                    "{output:?} {stage:?}: pointer ({x}, {y}), ring {at:?}"
                );
            }
        }
        // Centred, beside the map: the ring waits at its edge.
        assert!((ring(0, 720, (5120, 1440), (3840, 2160))[0] - 1280.0).abs() < 0.5);
        assert!((ring(5120, 720, (5120, 1440), (3840, 2160))[0] - 3840.0).abs() < 0.5);
    }

    #[test]
    fn the_camera_spans_the_picture_and_the_interface_its_stage() {
        let (camera, ui) = map_areas([5120, 1440], Some(((5120, 1440), (3840, 2160))));
        assert_eq!(area_norm(1280, 720, [5120, 1440], camera), [0.25, 0.5]);
        assert_eq!(area_norm(1280, 720, [5120, 1440], ui), [0.0, 0.5]);
        // No native output: both are the 16:9 picture in the window.
        let (camera, ui) = map_areas([3440, 1440], None);
        assert_eq!(camera, ui);
        assert!((area_norm(440, 720, [3440, 1440], ui)[0]).abs() < 1e-5);
    }

    #[test]
    fn a_short_press_is_no_drag() {
        let mut ui = Ui::new();
        ui.lmb = Some(Held {
            origin: (100, 100),
            last: (100, 100),
            last_norm: [0.5, 0.5],
            dragged: false,
        });
        assert_eq!(ui.moved(102, 102, [0.5, 0.5]), None);
        assert!(!ui.lmb.unwrap().dragged);
    }

    #[test]
    fn a_long_move_drags_from_the_origin_then_steps() {
        let mut ui = Ui::new();
        ui.lmb = Some(Held {
            origin: (100, 100),
            last: (100, 100),
            last_norm: [0.1, 0.1],
            dragged: false,
        });
        assert_eq!(ui.moved(105, 100, [0.2, 0.1]), Some((5, 0, [0.1, 0.1])));
        assert_eq!(ui.moved(107, 103, [0.3, 0.2]), Some((2, 3, [0.2, 0.1])));
    }

    #[test]
    fn the_drag_turns_with_the_map() {
        let d = map_drag_world_delta(10, 0, 0.0, 1.0, 1.0, false);
        assert!((d[0] + 10.0).abs() < 1e-4 && d[1].abs() < 1e-4);
        let d = map_drag_world_delta(10, 0, 90.0, 1.0, 1.0, false);
        assert!(d[0].abs() < 1e-3 && (d[1] - 10.0).abs() < 1e-3);
    }
}
