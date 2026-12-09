//! Frame generation between the title's presented frames, by one of two
//! generators: NVIDIA's DLSS frame generation, or AMD's FSR frame
//! generation ([`crate::fsrfg`]). How many frames are generated to each of
//! the title's (none, or one, two or three: 2x to 4x) and by which
//! generator are asked for at any time ([`ask`], [`ask_generator`], from the
//! layer's settings: at the start and from its menu), within what the
//! generator offers ([`offered`]: DLSS up to three, FSR one); off until
//! asked. Unless one is named, DLSS generates where NGX offers frame
//! generation, else FSR where AMD's runtime does. Either generator works
//! with either of the layer's upscalers: both answer the title's upscaler
//! dispatch, which gives frame generation its inputs.
//!
//! DittoSR's generator ([`Generator::Ditto`]) is the FSR path
//! ([`crate::fsrfg`]) on DittoSR's runtime ([`crate::ffx::Library::Ditto`]),
//! one frame to each of the title's. It is named, never the default.
//!
//! DLSS's feature is NGX's frame generation, made and evaluated through the
//! same core the upscaler uses ([`crate::dlss`]); nothing of NVIDIA's is
//! linked. FSR's context is made and driven through AMD's runtime
//! ([`crate::ffx`]). Both write into the same pictures of ours, and need
//! the same three things of each of the title's frames:
//!
//! - its depth and motion vectors, which the title names in its upscaler
//!   dispatch and may write again before its present: [`dispatched`] copies
//!   them, in the title's list where the dispatch stands, into textures of
//!   ours;
//! - its camera, read from the title's viewport record at the same point
//!   (through what `apps/larp` set with [`set_camera_source`]);
//! - its final picture, which is what the title presents: [`present`].
//!
//! The title records a frame's dispatch, submits its lists and presents on
//! different threads, and it records the next frame while this one is still
//! to be presented; so what [`dispatched`] gathers waits by title list until
//! that list is submitted ([`submitted`], on the thread that also presents).
//!
//! At a present the frames between the last picture and this one are
//! generated on a list of ours and the first is shown at once; the others
//! and the title's own picture, kept in a texture of ours, are shown at
//! even steps of the title's frame time by a thread of ours ([`pacer`]).
//! The title's present call never waits for any of it.
//!
//! Where the title presents more planes than its picture (`crate::planes`:
//! its interface, of another size), frames are generated from the picture
//! alone, at its own size. The other planes are copied into textures of
//! ours at the present, since the title draws into its own again before
//! the last of the frame's pictures is shown, and every picture shown is
//! drawn over the window with those copies blended over it: the generated
//! ones carry the interface of the frame they lead up to, and no interface
//! goes through the generation.
//!
//! A count asked for is taken at the title's next present ([`switch`]),
//! the one point where nothing of ours is between two of its frames but
//! what still waits to be shown of the last, which every present catches
//! up with:
//!
//! - on: the presenting side ([`Presenting`]) is made there and the pacer
//!   started; inputs gathered before are let go, so the first frame
//!   generated to is one whose dispatch was copied after; the feature is
//!   made at the first frame with inputs;
//! - off: what waits of the last frame is caught up with, our lists are
//!   waited for, and the presenting side, the feature, our pictures and
//!   input copies are released; the title's presents go the plain way, as
//!   in a run that never had frame generation;
//! - from one count to another: the feature stays, since the count is
//!   given to it with each evaluation (`DLSSG.MultiFrameCount`), not at its
//!   making; our pictures are made again for the new count and its next
//!   evaluation starts anew;
//! - from one generator to the other: the other's feature is made at the
//!   next frame with inputs, and the one before goes once the lists that
//!   named it have run; the generation starts anew.
//!
//! A generator given up after failures ([`give_up`]) goes off at the next
//! present and stays off: a count asked of it later is not taken, and
//! [`offered`] says why; unless one is named, the other generates if it
//! can. A feature a generator refuses to make is not asked of it again
//! for the same picture, render size and flags; it steps aside meanwhile,
//! and the other does not take over.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATES, ID3D12CommandAllocator, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::core::Interface;

use crate::dlss::{Map, Params, succeeded};
use crate::host::{Host, HostList, transition};
use crate::object::This;

/// `NVSDK_NGX_Feature_FrameGeneration`.
const NGX_FEATURE_FRAME_GENERATION: i32 = 11;

fn color_buffers_hdr(format: i32, hdr_active: bool) -> bool {
    format == DXGI_FORMAT_R16G16B16A16_FLOAT.0
        || (format == DXGI_FORMAT_R10G10B10A2_UNORM.0 && hdr_active)
}

#[cfg(test)]
mod hdr_tests {
    use super::*;

    #[test]
    fn color_buffers_hdr_tracks_scrgb_and_active_hdr10_pq() {
        assert!(color_buffers_hdr(DXGI_FORMAT_R16G16B16A16_FLOAT.0, false));
        assert!(color_buffers_hdr(DXGI_FORMAT_R16G16B16A16_FLOAT.0, true));
        assert!(color_buffers_hdr(DXGI_FORMAT_R10G10B10A2_UNORM.0, true));
        assert!(!color_buffers_hdr(DXGI_FORMAT_R10G10B10A2_UNORM.0, false));
        assert!(!color_buffers_hdr(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM.0, true));
    }
}

/// The most frames generated to one of the title's (a 4x rate).
const MOST_GENERATED: u32 = 3;

/// The state our input copies are in between the lists that use them.
const INPUT_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// The state our pictures (the kept frame and the generated ones) are in
/// between the lists that use them: the two they are shown from, a copy
/// where a picture has the window's size and nothing lies over it, a draw
/// where not.
const PICTURE_REST: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_COPY_SOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

/// The state our copies of the planes over the picture are in between the
/// lists that use them: the one they are drawn from.
const OVER_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

/// Evaluations that fail in a row before a generator is given up for the
/// run.
const FAILURES_TO_GIVE_UP: u32 = 8;

/// The frames FSR generates to one of the title's: the one between two of
/// them (`frame-interpolation.md`).
const FSR_MOST: u32 = 1;

/// What generates the frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generator {
    /// NVIDIA's, through NGX.
    Dlss,
    /// AMD's, through its FidelityFX runtime ([`crate::fsrfg`]).
    Fsr,
    /// The layer's own, from the title's motion vectors ([`crate::mvfg`]).
    Mvfg,
    /// DittoSR's, through its runtime, on the same path as AMD's.
    Ditto,
    /// Skodar: NVIDIA's, through Streamline as the larp-framegen build
    /// drives it ([`crate::skodar`]), whose swap chain shows and paces the
    /// frames itself. Chosen at the start (Streamline goes in before the
    /// host device); only where it was asked for, never the default.
    Skodar,
}

/// How many generators there are ([`Generator::ALL`]).
const GENERATORS: usize = 5;

impl Generator {
    const ALL: [Generator; GENERATORS] =
        [Generator::Dlss, Generator::Fsr, Generator::Mvfg, Generator::Ditto, Generator::Skodar];

    fn index(self) -> usize {
        self as usize
    }

    pub fn name(self) -> &'static str {
        match self {
            Generator::Dlss => "DLSS",
            Generator::Fsr => "FSR",
            Generator::Mvfg => "MVFG",
            Generator::Ditto => "DittoSR",
            Generator::Skodar => "Skodar",
        }
    }

    /// The FidelityFX runtime of a generator on the FSR path.
    fn library(self) -> crate::ffx::Library {
        match self {
            Generator::Ditto => crate::ffx::Library::Ditto,
            _ => crate::ffx::Library::Amd,
        }
    }
}

/// The count last given to [`ask`].
static ASKED: AtomicU32 = AtomicU32::new(0);

/// The generator last given to [`ask_generator`]: 1 DLSS, 2 FSR, 3 MVFG,
/// 4 DittoSR, 0 the default.
static ASKED_GENERATOR: AtomicU32 = AtomicU32::new(0);

/// [`prepare`]'s findings by generator: the most frames it generates to one
/// of the title's, or why it is not there.
static OFFERED: [OnceLock<Result<u32, String>>; GENERATORS] = [const { OnceLock::new() }; GENERATORS];

/// The versions of FSR frame generation AMD's runtime offers on the card,
/// newest first; and the one it runs for the last context made.
static FSR_VERSIONS: OnceLock<Vec<String>> = OnceLock::new();
static FSR_RUNS: Mutex<Option<String>> = Mutex::new(None);

/// Why a generator was given up for the run, once it was.
static GAVE_UP: [OnceLock<String>; GENERATORS] = [const { OnceLock::new() }; GENERATORS];

/// Frame generation does without [`prepare`] only where the layer does not
/// answer the title's upscaler.
const NO_UPSCALER: &str =
    "the layer does not answer the title's upscaler, and the frame's depth and motion vectors come from its dispatch";

const NO_CAMERA_HOOK: &str = "no hook for this build (the title's viewport records): no camera";

/// What [`prepare`] found for `generator`; Skodar's asked anew where it
/// found it (the driver says its most once the swap chain is made, and the
/// swap chain's proxy may fail after).
fn found(generator: Generator) -> Option<Result<u32, String>> {
    let found = OFFERED[generator.index()].get().cloned();
    match found {
        Some(Ok(_)) if generator == Generator::Skodar => Some(available_skodar()),
        found => found,
    }
}

/// `generator` can generate in this run.
fn can(generator: Generator) -> bool {
    GAVE_UP[generator.index()].get().is_none()
        && matches!(OFFERED[generator.index()].get(), Some(Ok(_)))
        && (generator != Generator::Skodar || available_skodar().is_ok())
}

/// The most frames `generator` can generate to one of the title's, or why
/// it cannot in this run.
fn offered_by(generator: Generator) -> Result<u32, String> {
    if let Some(why) = GAVE_UP[generator.index()].get() {
        return Err(format!("given up for the rest of the run: {why}"));
    }
    found(generator).unwrap_or_else(|| Err(NO_UPSCALER.to_owned()))
}

/// The generator [`ask_generator`] named; unless it named one, DLSS where it
/// can generate, else FSR where it can.
fn chosen() -> Generator {
    match ASKED_GENERATOR.load(Relaxed) {
        1 => Generator::Dlss,
        2 => Generator::Fsr,
        3 => Generator::Mvfg,
        4 => Generator::Ditto,
        5 => Generator::Skodar,
        _ if !can(Generator::Dlss) && can(Generator::Fsr) => Generator::Fsr,
        _ => Generator::Dlss,
    }
}

/// The generator that generates when frames are asked for, and the most
/// frames it can generate to one of the title's (DLSS 1 to 3, FSR 1); or
/// why there is no frame generation in this run (no upscaler of the
/// layer's, no camera hook, an old driver, no AMD runtime, given up after
/// failures, ...).
pub fn offered() -> Result<(Generator, u32), String> {
    let generator = chosen();
    offered_by(generator).map(|most| (generator, most)).map_err(|why| {
        if ASKED_GENERATOR.load(Relaxed) == 0 {
            let fsr = offered_by(Generator::Fsr).err().unwrap_or_default();
            format!("DLSS: {why}; FSR: {fsr}")
        } else {
            format!("{}: {why}", generator.name())
        }
    })
}

/// Asks for `count` frames generated to each of the title's (0: off), from
/// any thread at any time; taken at the title's next present. What will be
/// generated: `count` within what [`offered`] says, 0 where it offers none.
pub fn ask(count: u32) -> u32 {
    ASKED.store(count.min(MOST_GENERATED), Relaxed);
    wanted().1
}

/// Asks for a generator (1 DLSS, 2 FSR, 3 MVFG, 4 DittoSR, 5 Skodar;
/// `None`: the default, DLSS where it can generate, else FSR), from any
/// thread at any time; taken at the title's next present. Skodar only
/// generates where it was asked for when the host device was made.
pub fn ask_generator(which: Option<u32>) {
    let requested = which.filter(|n| (1..=5).contains(n)).unwrap_or(0);
    if SKODAR_AT_START.get().is_some_and(|&active| active != (requested == 5)) {
        tracing::info!("frame generation: switching to or from Skodar takes effect at the next start");
        return;
    }
    ASKED_GENERATOR.store(requested, Relaxed);
}

static SKODAR_AT_START: OnceLock<bool> = OnceLock::new();

/// Freeze the Streamline integration before the device and swap chain are made.
pub(crate) fn select_skodar_at_start() -> bool {
    *SKODAR_AT_START.get_or_init(skodar_asked)
}

/// No generator was chosen ("Automatic"), and frames are to be generated:
/// where [`crate::skodar::init`] may choose Skodar by itself.
pub(crate) fn automatic_with_frames() -> bool {
    ASKED_GENERATOR.load(Relaxed) == 0 && asked() > 0
}

/// Skodar is the generator asked for. Its selection is frozen when the
/// host starts, when the other Streamline backend stays off.
pub(crate) fn skodar_asked() -> bool {
    ASKED_GENERATOR.load(Relaxed) == 5
}

/// The swap chain's back buffers: three with Skodar where Streamline is in,
/// as the larp-framegen build gave Streamline's swap chain (its two and one
/// more); else `plain`, the host's own.
pub(crate) fn swap_chain_buffers(plain: u32) -> u32 {
    if skodar_asked() && crate::skodar::reflex_ready() { plain + 1 } else { plain }
}

/// For the settings menu: how frame generation stands against what was
/// asked for, and which generator generates; empty while none is asked for.
pub fn status() -> String {
    let asked = asked();
    if asked == 0 {
        return String::new();
    }
    if let Some(said) = crate::slfg::status() {
        return said;
    }
    let (generator, most) = match offered() {
        Ok(found) => found,
        Err(why) => return larp_core::i18n::format("status.not_there", &[&why]),
    };
    // The layer's upscaler, whose dispatch gives the inputs: as the title
    // was last told, without fixing what it is told first.
    if !crate::dlss::on() {
        return larp_core::i18n::text("status.fg_needs_upscaler").to_owned();
    }
    let count = asked.min(most);
    let mut said = if (running(), generated_each()) != (Some(generator), count) {
        larp_core::i18n::format("status.fg_next_present", &[&generator.name()])
    } else {
        match generator {
            Generator::Dlss => larp_core::i18n::format("status.fg_dlss_active", &[&count, &(count + 1)]),
            Generator::Fsr => larp_core::i18n::format("status.fg_fsr_active", &[&count, &(count + 1), &fsr_version()]),
            Generator::Mvfg => larp_core::i18n::format("status.fg_mvfg_active", &[&count, &(count + 1)]),
            Generator::Ditto => larp_core::i18n::format("status.fg_ditto_active", &[&count, &(count + 1)]),
            Generator::Skodar => {
                let each = count.min(crate::skodar::generating().max(1));
                format!(
                    "Skodar (DLSS through Streamline) generates {each} to each frame ({}x); the driver showed {} for the last.",
                    each + 1,
                    crate::skodar::shown_each()
                )
            }
        }
    };
    if asked > most {
        said.push(' ');
        said.push_str(&larp_core::i18n::format("status.fg_most", &[&(most + 1)]));
    }
    said
}

/// The version of FSR frame generation that runs: the one AMD's runtime
/// named for the last context made, else the newest it offers, which it
/// makes unless told otherwise.
fn fsr_version() -> String {
    held(&FSR_RUNS).clone().unwrap_or_else(|| {
        FSR_VERSIONS.get().and_then(|v| v.first()).map_or_else(|| "?".to_owned(), |v| format!("{v} (offered)"))
    })
}

/// What was asked for.
fn asked() -> u32 {
    ASKED.load(Relaxed)
}

/// The generator asked for, and the count asked for within what it offers.
fn wanted() -> (Generator, u32) {
    let generator = chosen();
    let most = match OFFERED[generator.index()].get() {
        Some(Ok(_)) if generator == Generator::Skodar => available_skodar().unwrap_or(0),
        Some(Ok(most)) => *most,
        _ => 0,
    };
    let count = if GAVE_UP[generator.index()].get().is_none() { asked().min(most) } else { 0 };
    (generator, count)
}

/// The frames generated to each of the title's as of its last present (0:
/// off), and the generator (its index and one; 0: off); changed only by
/// [`switch`], under the lock of [`PRESENTING`], which holds a presenting
/// side exactly while they are not 0.
static GENERATED_EACH: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicU32 = AtomicU32::new(0);

/// The frames generated to each of the title's now (0: off).
pub fn generated_each() -> u32 {
    GENERATED_EACH.load(Relaxed)
}

/// The generator that generates now.
pub fn running() -> Option<Generator> {
    Generator::ALL.into_iter().find(|g| g.index() as u32 + 1 == RUNNING.load(Relaxed))
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's camera for the frame it is drawing: its camera matrix (rows
/// right, up, back and position in the world; a point of the camera's
/// space times the matrix is the point in the world) and its projection's
/// near and far distance, vertical field of view in degrees and aspect.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub matrix: [[f32; 4]; 4],
    pub near: f32,
    pub far: f32,
    pub fov_degrees: f32,
    pub aspect: f32,
}

static CAMERA_SOURCE: OnceLock<fn() -> Option<Camera>> = OnceLock::new();

/// Sets what reads the title's camera on the thread that records its
/// upscaler dispatch. Without one no frame is generated.
pub fn set_camera_source(source: fn() -> Option<Camera>) {
    let _ = CAMERA_SOURCE.set(source);
}

/// Asks each generator whether it is there, and keeps the answers for
/// [`offered`]: NGX, once [`crate::dlss::prepare`] made it ready, and AMD's
/// runtime, once [`crate::ffx::prepare`] loaded it. The lines to print:
/// each generator's answer, and what frame generation starts with.
pub fn prepare() -> Vec<String> {
    let mut lines = Vec::new();
    for generator in Generator::ALL {
        let found = OFFERED[generator.index()]
            .get_or_init(|| match generator {
                Generator::Dlss => available_dlss(),
                Generator::Fsr => available_fsr(),
                Generator::Mvfg => available_mvfg(),
                Generator::Ditto => available_ditto(),
                Generator::Skodar => available_skodar(),
            })
            .clone();
        let name = generator.name();
        lines.push(match found {
            Ok(most) => format!(
                "frame generation by {name} available: at most {most} generated to each frame of the title ({}x){}",
                most + 1,
                match generator {
                    Generator::Dlss | Generator::Mvfg | Generator::Ditto => String::new(),
                    Generator::Fsr => format!("; versions {}", FSR_VERSIONS.get().map_or(String::new(), |v| v.join(", "))),
                    Generator::Skodar => "; frames shown by Streamline's swap chain".to_owned(),
                }
            ),
            Err(why) => format!("frame generation by {name} not there: {why}"),
        });
    }
    let ((generator, start), asked) = (wanted(), asked());
    let name = generator.name();
    lines.push(format!(
        "frame generation {}; changed in the layer's menu, made at the first present it is on for",
        match start {
            0 => "off at the start".to_owned(),
            n if n < asked => format!("by {name} at the start, {n} generated to each frame ({}x; asked {}x)", n + 1, asked + 1),
            n => format!("by {name} at the start, {n} generated to each frame ({}x)", n + 1),
        },
    ));
    lines
}

/// The most frames NGX's feature generates to one of the title's, or why
/// it is not there.
fn available_dlss() -> Result<u32, String> {
    let ngx = crate::dlss::ngx().ok_or("NGX is not ready (DLSS's line says why)")?;
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    let _held = crate::dlss::lock();
    let mut caps = std::ptr::null_mut();
    // SAFETY: the core's export; it writes the map's pointer.
    let result = unsafe { (ngx.capability)(&mut caps) };
    if !succeeded(result) || caps.is_null() {
        return Err(format!("NGX gave no capability parameters ({result:#x})"));
    }
    let map = Map { params: caps, layout: ngx.layout };
    let available = map.get_i32(c"FrameGeneration.Available");
    let old_driver = map.get_i32(c"FrameGeneration.NeedsUpdatedDriver");
    let init_result = map.get_i32(c"FrameGeneration.FeatureInitResult");
    let driver = (map.get_u32(c"FrameGeneration.MinDriverVersionMajor"), map.get_u32(c"FrameGeneration.MinDriverVersionMinor"));
    let most = map.get_u32(c"DLSSG.MultiFrameCountMax");
    // SAFETY: a map from the capability call, which the caller destroys.
    unsafe { (ngx.destroy)(caps) };
    if old_driver.is_some_and(|v| v != 0) {
        return Err(format!("frame generation needs a newer driver (at least {:?}.{:?})", driver.0, driver.1));
    }
    if available != Some(1) {
        return Err(format!(
            "frame generation is not available (FrameGeneration.Available {available:?}, FeatureInitResult \
             {init_result:?}; the model nvngx_dlssg.dll is looked for in the model folder LARP_DLSS_PATH)"
        ));
    }
    Ok(most.unwrap_or(1).clamp(1, MOST_GENERATED))
}

/// The most frames FSR generates to one of the title's, or why it is not
/// there: AMD's runtime, and a version of its frame generation for the card.
/// The layer's own generator needs only the frame's inputs, which come with the title's upscaler dispatch.
fn available_mvfg() -> Result<u32, String> {
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    Ok(crate::mvfg::MOST)
}

fn available_fsr() -> Result<u32, String> {
    let amd = crate::ffx::Library::Amd;
    crate::ffx::prepare(amd).map_err(|why| format!("AMD's FidelityFX runtime is not there: {why}"))?;
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    let versions: Vec<String> =
        crate::ffx::versions(amd, crate::ffx::CREATE_FRAMEGENERATION).into_iter().map(|(_, name)| name).collect();
    if versions.is_empty() {
        return Err("AMD's FidelityFX runtime offers no frame generation on this card".to_owned());
    }
    let _ = FSR_VERSIONS.set(versions);
    Ok(FSR_MOST)
}

/// The most frames DittoSR generates to one of the title's, or why it is
/// not there: its runtime. It lists no frame generation versions; whether
/// it makes a context (its ini's `frame_gen=1`) is found when one is made.
fn available_ditto() -> Result<u32, String> {
    crate::ffx::prepare(crate::ffx::Library::Ditto).map_err(|why| format!("DittoSR is not there: {why}"))?;
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    Ok(FSR_MOST)
}

/// The most frames Skodar's frame generation makes to one of the title's,
/// or why it is not there. Needs no camera of the title's: its constants
/// come from the upscaler dispatch alone.
fn available_skodar() -> Result<u32, String> {
    crate::skodar::offered().map(|most| most.clamp(1, MOST_GENERATED))
}

/// What the layer's answer to the title's upscaler dispatch (DLSS's or
/// FSR's) knows of the frame.
pub(crate) struct Dispatched {
    /// The title's depth and motion vector textures.
    pub depth: This,
    pub vectors: This,
    pub render: [u32; 2],
    pub upscale: [u32; 2],
    pub vectors_scale: [f32; 2],
    /// As passed to the upscaler, in render pixels.
    pub jitter: [f32; 2],
    pub reset: bool,
    /// The two plane distances of the description (the title swaps them
    /// when its depth is inverted) and its vertical field of view, radians.
    pub planes: [f32; 2],
    pub fov: f32,
    pub depth_inverted: bool,
    pub vectors_jittered: bool,
    pub vectors_at_output: bool,
}

/// Our copies of a frame's depth and motion vectors. Whoever names them in
/// a list holds a share until the list has run.
struct InputCopies {
    depth: ID3D12Resource,
    vectors: ID3D12Resource,
    /// Width, height and format of the title's two textures.
    made_for: [(u64, u32, i32); 2],
}

/// A frame's inputs, from its dispatch to its present.
struct Inputs {
    copies: Arc<InputCopies>,
    render: [u32; 2],
    /// The part of the motion vector texture the frame uses.
    vectors_size: [u32; 2],
    vectors_scale: [f32; 2],
    jitter: [f32; 2],
    reset: bool,
    planes: [f32; 2],
    fov: f32,
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    camera: Option<Camera>,
}

/// Pairs of copies taken in turn, one a frame ([`input_copies`]).
const COPY_SETS: usize = 4;

/// Our copies, all made for the same two textures of the title, and the
/// next to write. A frame's copies are written while the work of an
/// earlier frame may still read its own: Streamline's frame generation
/// can read tags on a separate queue after Present. A pair may only be
/// written again once no recording or Streamline present retains it.
struct CopySets {
    sets: Vec<Arc<InputCopies>>,
    next: usize,
}

static COPIES: Mutex<CopySets> = Mutex::new(CopySets { sets: Vec::new(), next: 0 });

/// Streamline may read the tagged textures on its own queue after Present.
/// Keep them out of the copy pool until its input-completion fence passes.
struct TaggedInputs {
    _inputs: SkodarFrameInputs,
    completion: Option<crate::skodar::InputCompletion>,
    present: u64,
}

struct SkodarFrameInputs {
    _copies: Arc<InputCopies>,
    _hudless: Option<Arc<ID3D12Resource>>,
}

struct SkodarInputs {
    pending: Option<SkodarFrameInputs>,
    tagged: Vec<TaggedInputs>,
    present: u64,
    earlier: Option<View>,
}

static SKODAR_INPUTS: Mutex<SkodarInputs> = Mutex::new(SkodarInputs {
    pending: None,
    tagged: Vec::new(),
    present: 0,
    earlier: None,
});

/// Inputs by the title list their dispatch was recorded into, until that
/// list is submitted; and whether there are any.
static PENDING: Mutex<Vec<(usize, Inputs)>> = Mutex::new(Vec::new());
static PENDING_ANY: AtomicBool = AtomicBool::new(false);

/// The inputs of the dispatch last submitted, until a present takes them.
static SUBMITTED: Mutex<Option<Inputs>> = Mutex::new(None);

// Since the last report.
/// By generator ([`Generator::index`]).
static GENERATED: [AtomicU64; GENERATORS] = [const { AtomicU64::new(0) }; GENERATORS];
static PRESENTED: AtomicU64 = AtomicU64::new(0);
static TITLE_FRAMES: AtomicU64 = AtomicU64::new(0);
/// By generator.
static FAILED: [AtomicU64; GENERATORS] = [const { AtomicU64::new(0) }; GENERATORS];
static NO_INPUTS: AtomicU64 = AtomicU64::new(0);
static NO_CAMERA: AtomicU64 = AtomicU64::new(0);
static STEPPED_ASIDE: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static UNSUBMITTED: AtomicU64 = AtomicU64::new(0);
/// Since the start; by generator.
static FEATURES: [AtomicU64; GENERATORS] = [const { AtomicU64::new(0) }; GENERATORS];
static COPIES_MADE: AtomicU64 = AtomicU64::new(0);

fn describe(texture: &ID3D12Resource) -> (D3D12_RESOURCE_DESC, (u64, u32, i32)) {
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    (desc, (desc.Width, desc.Height, desc.Format.0))
}

/// A texture of ours like `desc`, in `state`.
pub(crate) fn texture(desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture.
    match unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) } {
        Ok(()) => made.inspect(|t| {
            crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, t);
            crate::residency::set_resource(&host.device, t, crate::residency::Priority::Critical);
        }),
        Err(e) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    error = %e,
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    "frame generation: a texture of ours could not be made (said once)"
                );
            }
            None
        }
    }
}

/// Our copies for a depth and a motion vector texture of the title: the
/// ones there are if they fit, else new ones.
fn input_copies(depth: &ID3D12Resource, vectors: &ID3D12Resource) -> Option<Arc<InputCopies>> {
    let (depth_desc, depth_key) = describe(depth);
    let (vectors_desc, vectors_key) = describe(vectors);
    let mut slot = held(&COPIES);
    if slot.sets.first().is_some_and(|c| c.made_for != [depth_key, vectors_key]) {
        // The old layout is still retained by any recording or Streamline
        // present that uses it.
        slot.sets.clear();
        slot.next = 0;
    }
    let skodar = skodar_asked();
    let count = if skodar { COPY_SETS } else { 1 };
    for offset in 0..slot.sets.len() {
        let at = (slot.next + offset) % slot.sets.len();
        if !skodar || Arc::strong_count(&slot.sets[at]) == 1 {
            slot.next = (at + 1) % count;
            return Some(slot.sets[at].clone());
        }
    }
    if slot.sets.len() == count {
        // All pairs still belong to a recording or a previous present.
        // This frame can present without interpolation.
        return None;
    }
    // As the title's, less what only its own use needs: a copy is written
    // by copies and read by the feature.
    let like = |mut desc: D3D12_RESOURCE_DESC| {
        desc.Alignment = 0;
        desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
        desc
    };
    let made = Arc::new(InputCopies {
        depth: texture(&like(depth_desc), INPUT_REST)?,
        vectors: texture(&like(vectors_desc), INPUT_REST)?,
        made_for: [depth_key, vectors_key],
    });
    COPIES_MADE.fetch_add(1, Relaxed);
    tracing::debug!(
        depth = format_args!("{}x{} format {}", depth_key.0, depth_key.1, depth_key.2),
        motion_vectors = format_args!("{}x{} format {}", vectors_key.0, vectors_key.1, vectors_key.2),
        "frame generation: copies of the frame's depth and motion vectors made"
    );
    slot.sets.push(made.clone());
    slot.next = slot.sets.len() % count;
    Some(made)
}

/// What the card's time in [`dispatched`]'s copies goes under
/// (`crate::cardzones`).
pub(crate) const CARD_INPUTS: &str = "layer: frame generation's copies of depth and motion vectors";

/// The title's upscaler dispatch was answered on `list`, the host side of
/// `title_list`: the frame's depth and motion vectors are copied where the
/// dispatch stands, and its camera is read.
pub(crate) fn dispatched(list: &HostList, title_list: This, d: &Dispatched) {
    // Streamline's frame generation (`crate::slfg`) tags the same copies.
    let streamline = crate::slfg::live() || (skodar_asked() && crate::skodar::ready());
    if generated_each() == 0 && !(streamline && asked() != 0) {
        return;
    }
    let _zone = larp_tracy::zone!("frame generation: copy the frame's inputs");
    let (Some(depth), Some(vectors)) = (crate::resource::host_resource(d.depth), crate::resource::host_resource(d.vectors)) else {
        return;
    };
    let Some(copies) = input_copies(depth, vectors) else { return };
    const COPY_SOURCE: u32 = 0x800;
    crate::list::uses(list, d.depth, COPY_SOURCE);
    crate::list::uses(list, d.vectors, COPY_SOURCE);
    crate::cardzones::own(list, CARD_INPUTS);
    // SAFETY: an open host list; the title's two textures in the layouts
    // it hands them to its upscaler in, which shaders read and so a copy
    // may (`crate::barriers`); our two, which every list leaves in their
    // state of rest.
    unsafe {
        list.list.ResourceBarrier(&[
            transition(&copies.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
            transition(&copies.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.list.CopyResource(&copies.depth, depth);
        list.list.CopyResource(&copies.vectors, vectors);
        list.list.ResourceBarrier(&[
            transition(&copies.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
            transition(&copies.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
        ]);
    }
    list.hold(Box::new(copies.clone()));
    COPIED.fetch_add(1, Relaxed);
    let inputs = Inputs {
        copies,
        render: d.render,
        vectors_size: if d.vectors_at_output { d.upscale } else { d.render },
        vectors_scale: d.vectors_scale,
        jitter: d.jitter,
        reset: d.reset,
        planes: d.planes,
        fov: d.fov,
        depth_inverted: d.depth_inverted,
        vectors_jittered: d.vectors_jittered,
        vectors_at_output: d.vectors_at_output,
        camera: CAMERA_SOURCE.get().and_then(|read| read()),
    };
    let key = title_list as usize;
    let mut pending = held(&PENDING);
    // A list recorded again without having been submitted, and lists the
    // title threw away.
    pending.retain(|(k, _)| *k != key);
    if pending.len() >= 8 {
        pending.remove(0);
        UNSUBMITTED.fetch_add(1, Relaxed);
    }
    pending.push((key, inputs));
    PENDING_ANY.store(true, Relaxed);
}

fn take_pending<T>(pending: &mut Vec<(usize, T)>, list: usize) -> Option<T> {
    let index = pending.iter().position(|(key, _)| *key == list)?;
    Some(pending.remove(index).1)
}

/// The title discards this recording on list reset or destruction. Inputs
/// already moved to SUBMITTED still belong to the upcoming present.
pub(crate) fn discard_recording(list: This) {
    if !PENDING_ANY.load(Relaxed) {
        return;
    }
    let mut pending = held(&PENDING);
    let _ = take_pending(&mut pending, list as usize);
    PENDING_ANY.store(!pending.is_empty(), Relaxed);
}

/// The title submits `lists`, in this order, on the thread that presents:
/// on the card's queue now, or held by their queue and run by the next
/// present at the latest (`crate::queue::release_held`).
pub(crate) fn submitted(lists: &[This]) {
    if !PENDING_ANY.load(Relaxed) {
        return;
    }
    let mut pending = held(&PENDING);
    for &list in lists {
        if let Some(mut inputs) = take_pending(&mut pending, list as usize) {
            let mut submitted = held(&SUBMITTED);
            // A dispatch no present took: its reset still counts.
            inputs.reset |= submitted.as_ref().is_some_and(|earlier| earlier.reset);
            *submitted = Some(inputs);
        }
    }
    PENDING_ANY.store(!pending.is_empty(), Relaxed);
}

#[cfg(test)]
#[test]
fn a_discarded_recording_has_no_inputs_when_its_list_is_reused() {
    let mut pending = vec![(1, "discarded recording"), (2, "another list")];
    assert_eq!(take_pending(&mut pending, 1), Some("discarded recording"));
    assert_eq!(take_pending(&mut pending, 1), None);
    assert_eq!(take_pending(&mut pending, 2), Some("another list"));
}

/// The title's camera as DLSS Ray Reconstruction takes it (`crate::dlss`),
/// read now, on the thread that records the upscaler dispatch: world to view
/// and view to clip (unjittered), row-major, row vectors (NVIDIA's DLSS-RR
/// guide: "row major order and use left multiplication"). `None` without a
/// camera hook or a camera that fits the dispatch's planes and field of view.
pub(crate) fn camera_matrices(planes: [f32; 2], fov: f32, depth_inverted: bool) -> Option<[[[f32; 4]; 4]; 2]> {
    let camera = CAMERA_SOURCE.get().and_then(|read| read())?;
    let view = View::of_parts(&camera, planes, fov, depth_inverted)?;
    Some([single(&view.from_world), single(&view.to_clip)])
}

type M4 = [[f64; 4]; 4];

fn mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn single(m: &M4) -> [[f32; 4]; 4] {
    m.map(|row| row.map(|v| v as f32))
}

/// A camera as the feature wants it. Vectors are rows and a matrix stands
/// to their right, as in the title: translation in the fourth row.
#[derive(Clone, Copy)]
struct View {
    /// Camera space to the world, and back.
    to_world: M4,
    from_world: M4,
    /// Camera space to clip space without jitter, and back.
    to_clip: M4,
    from_clip: M4,
    near: f32,
    far: f32,
    /// Radians.
    fov: f32,
    aspect: f32,
}

impl View {
    /// From the title's camera, if it is one: finite, its axes of length
    /// one and at right angles, and its projection the one the dispatch
    /// names.
    fn of(camera: &Camera, inputs: &Inputs) -> Option<View> {
        Self::of_parts(camera, inputs.planes, inputs.fov, inputs.depth_inverted)
    }

    fn of_parts(camera: &Camera, planes: [f32; 2], fov_given: f32, depth_inverted: bool) -> Option<View> {
        let m = camera.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let all = [right, up, back, at];
        if !all.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
            return None;
        }
        // Whichever way round the record has them (the title swaps the
        // dispatch's two when its depth is inverted).
        let (near, far) = (f64::from(camera.near.min(camera.far)), f64::from(camera.near.max(camera.far)));
        let fov = f64::from(camera.fov_degrees).to_radians();
        let aspect = f64::from(camera.aspect);
        if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
            return None;
        }
        // The dispatch's planes and field of view come from this record.
        let (least, most) = (f64::from(planes[0].min(planes[1])), f64::from(planes[0].max(planes[1])));
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        if !(close(near, least) && close(far, most) && close(fov, f64::from(fov_given))) {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        // The inverse of a rotation and a translation.
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        // The camera looks down its negative third axis; depth runs from 0
        // at the near plane to 1 at the far one, or the other way round.
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = if depth_inverted {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / sx, 0.0, 0.0, 0.0], [0.0, 1.0 / sy, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Some(View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far as f32, fov: fov as f32, aspect: aspect as f32 })
    }

    /// This camera's clip space to `other`'s.
    fn clip_to_clip_of(&self, other: &View) -> M4 {
        mul(&mul(&mul(&self.from_clip, &self.to_world), &other.from_world), &other.to_clip)
    }

    /// The camera in the world: its right, up and forward axes and its
    /// position.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }

    /// Detects discontinuous camera cuts, teleports, or FOV snaps relative to
    /// `earlier` so frame-generation resets optical flow / temporal history.
    fn is_camera_cut(&self, earlier: &View) -> bool {
        if !camera_cut_reset_enabled() {
            return false;
        }
        let [_, up_now, fwd_now, pos_now] = self.axes();
        let [_, up_prev, fwd_prev, pos_prev] = earlier.axes();
        let dx = pos_now[0] - pos_prev[0];
        let dy = pos_now[1] - pos_prev[1];
        let dz = pos_now[2] - pos_prev[2];
        let dist_sq = dx * dx + dy * dy + dz * dz;
        let fwd_dot = fwd_now[0] * fwd_prev[0] + fwd_now[1] * fwd_prev[1] + fwd_now[2] * fwd_prev[2];
        let up_dot = up_now[0] * up_prev[0] + up_now[1] * up_prev[1] + up_now[2] * up_prev[2];
        let fov_diff = (self.fov - earlier.fov).abs();
        !dist_sq.is_finite()
            || !fwd_dot.is_finite()
            || !up_dot.is_finite()
            || !fov_diff.is_finite()
            || dist_sq > 225.0
            || fwd_dot < 0.5
            || up_dot < 0.5
            || (dist_sq > 16.0 && fwd_dot < 0.85)
            || fov_diff > 0.25
    }
}

fn camera_cut_reset_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_FG_CAMERA_CUT_RESET")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
    })
}

/// A list of ours and its allocator, and our fence's value behind its
/// last run.
struct OwnList {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    sent: u64,
}

/// Our copy of a plane the title lays over its picture, the format it is
/// read in, and our copy of its world-marker layer, if it has one.
struct OverlayCopy {
    texture: ID3D12Resource,
    format: DXGI_FORMAT,
    markers: Option<ID3D12Resource>,
}

/// The pictures of ours a frame goes through: the title's own, kept until
/// it is shown, and the generated ones; and our copies of the planes the
/// title lays over its picture.
struct Pictures {
    kept: ID3D12Resource,
    generated: Vec<ID3D12Resource>,
    over: Vec<OverlayCopy>,
    made_for: (u32, u32, i32),
    /// Width, height and format of each of the title's planes over it, and
    /// whether it has a world-marker layer.
    over_for: Vec<((u64, u32, i32), bool)>,
}

/// What a generator's feature is made for: one is made again when any of
/// it changes.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Made {
    generator: Generator,
    /// The pictures' width, height and format.
    picture: (u32, u32, i32),
    render: [u32; 2],
    /// FSR's creation flags ([`crate::fsrfg::flags`]); 0 for DLSS.
    flags: u32,
}

/// A generator's feature: NGX's, or AMD's context.
struct Feature {
    of: Of,
    made_for: Made,
}

enum Of {
    Ngx(NgxFeature),
    Fsr(crate::fsrfg::Context),
    Mvfg(crate::mvfg::Context),
}

/// NGX's feature and the map it is evaluated with.
struct NgxFeature {
    handle: usize,
    params: usize,
}

impl Drop for NgxFeature {
    fn drop(&mut self) {
        let Some(ngx) = crate::dlss::ngx() else { return };
        let _held = crate::dlss::lock();
        // SAFETY: a handle and a map from the core; every list of ours that
        // evaluated the feature has run ([`Presenting::retire`], or waited
        // for when frame generation goes off: [`switch`]).
        unsafe {
            let result = (ngx.release)(self.handle as *mut c_void);
            if !succeeded(result) {
                tracing::warn!(result = format_args!("{result:#x}"), "DLSS frame generation: the feature could not be released");
            }
            (ngx.destroy)(self.params as *mut Params);
        }
    }
}

/// One of our pictures to show.
#[derive(Clone, Copy, PartialEq)]
enum Shown {
    Generated(usize),
    Kept,
}

/// A late pacer cannot display pictures at deadlines already passed.
/// Keep the newest one due, but never skip the title's own picture.
fn take_due(waiting: &mut VecDeque<(Instant, Shown)>, now: Instant) -> Option<(Shown, u64)> {
    let mut skipped = 0;
    while let Some(&(at, shown)) = waiting.front() {
        if at > now { break; }
        waiting.pop_front();
        if shown == Shown::Kept || waiting.front().is_none_or(|&(next, _)| next > now) {
            return Some((shown, skipped));
        }
        skipped += 1;
    }
    None
}

/// Schedule within the next title interval. If catch-up just showed the
/// previous real frame, reserve a slot before the first generated one and
/// shorten the steps so this real frame still has time to be presented.
fn schedule_pictures(waiting: &mut VecDeque<(Instant, Shown)>, now: Instant, interval: Duration, each: u32, recovering: bool) {
    let extra_slot = u32::from(recovering);
    let step = interval / (each + 1 + extra_slot);
    for index in (1 - extra_slot)..each {
        waiting.push_back((now + step * (index + extra_slot), Shown::Generated(index as usize)));
    }
    waiting.push_back((now + step * (each + extra_slot), Shown::Kept));
}

/// Keep the real frame's deadline while recovering or pacing three
/// generated pictures. Fit the pending pictures into the remaining time
/// rather than extending the batch into the next title interval.
fn anchor_deadlines(waiting: &mut VecDeque<(Instant, Shown)>, start: Instant, shift: Duration) {
    let recovering = matches!(waiting.front(), Some((_, Shown::Generated(0))));
    if recovering || waiting.len() == 3 {
        let last = waiting.back().expect("pending pictures").0;
        let first = (start + shift).min(last);
        let span = last - first;
        let count = waiting.len() as u32;
        for (i, (at, _)) in waiting.iter_mut().enumerate() {
            *at = first + span * (i as u32 + 1) / count;
        }
    } else {
        for (at, _) in waiting {
            *at += shift;
        }
    }
}

#[cfg(test)]
#[test]
fn four_x_anchor_preserves_the_title_deadline() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut pending = VecDeque::from([
        (at(8), Shown::Generated(1)),
        (at(16), Shown::Generated(2)),
        (at(24), Shown::Kept),
    ]);
    anchor_deadlines(&mut pending, start, Duration::from_millis(6));
    assert_eq!(pending.iter().map(|(at, _)| *at).collect::<Vec<_>>(), [at(12), at(18), at(24)]);

    let mut two_x = VecDeque::from([(at(16), Shown::Kept)]);
    anchor_deadlines(&mut two_x, start, Duration::from_millis(6));
    assert_eq!(two_x.front().unwrap().0, at(22));
}

#[cfg(test)]
#[test]
fn late_pacer_skips_only_superseded_generated_pictures() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let batch = || VecDeque::from([(at(8), Shown::Generated(1)), (at(16), Shown::Generated(2)), (at(24), Shown::Kept)]);
    let mut q = batch();
    assert!(take_due(&mut q, at(7)).is_none());
    for (ms, want) in [(8, Shown::Generated(1)), (16, Shown::Generated(2)), (24, Shown::Kept)] {
        assert!(take_due(&mut q, at(ms)) == Some((want, 0)));
    }
    let mut q = batch();
    assert!(take_due(&mut q, at(17)) == Some((Shown::Generated(2), 1)));
    assert!(take_due(&mut q, at(24)) == Some((Shown::Kept, 0)));
    let mut q = batch();
    assert!(take_due(&mut q, at(40)) == Some((Shown::Kept, 2)));
    assert!(q.is_empty());
}

/// Everything the presenting side has, under one lock: the thread that
/// presents the title's frames and [`pacer`] take turns.
struct Presenting {
    swap_chain: IDXGISwapChain3,
    /// The size and format of the swap chain's buffers.
    window: ([u32; 2], DXGI_FORMAT),
    fence: ID3D12Fence,
    /// The value last signalled behind a list of ours.
    sent: u64,
    lists: Vec<OwnList>,
    pictures: Option<Arc<Pictures>>,
    feature: Option<Arc<Feature>>,
    /// What a feature that could not be made was asked for: not asked again.
    refused: Option<Made>,
    /// Things lists of ours name, each until our fence passes its value.
    retiring: Vec<(u64, Box<dyn std::any::Any + Send>)>,
    /// The pictures still to show of the title's last frame, with their times.
    waiting: VecDeque<(Instant, Shown)>,
    /// The title's last present, and the time between its presents.
    last: Option<Instant>,
    interval: Duration,
    /// The last frame's camera, if the frame before this one was generated to.
    earlier: Option<View>,
    /// The next evaluation starts anew: the frame before it was not given
    /// to the feature.
    anew: bool,
    /// The time between the title's last two presents.
    step: Duration,
    failures: u32,
    /// The first generated picture of the title's last frame, until the card
    /// has made it: our fence's value behind it, and the title's present.
    /// The pictures that wait are shown at their steps from when it is made
    /// ([`pacer`]), not from the present: it is shown the moment it is made,
    /// a generation's time after the present, and the title's own picture,
    /// ready long before its time, would otherwise follow it by that much
    /// less than a step (short and long steps in turn).
    anchor: Option<(u64, Instant)>,
}

// SAFETY: host objects that are free-threaded (a swap chain, a fence, lists
// used by whoever holds the lock) and plain values.
unsafe impl Send for Presenting {}
// SAFETY: two integers that name NGX objects, used under `crate::dlss::lock`.
unsafe impl Send for NgxFeature {}
// SAFETY: as above.
unsafe impl Sync for NgxFeature {}

static PRESENTING: Mutex<Option<Presenting>> = Mutex::new(None);

/// Told when [`Presenting::waiting`] gains a picture.
static WAITING: Condvar = Condvar::new();

impl Presenting {
    fn new(host: &Host, swap_chain: &IDXGISwapChain3, window: ([u32; 2], DXGI_FORMAT)) -> Option<Presenting> {
        // SAFETY: plain object creation.
        let fence = unsafe { host.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        Some(Presenting {
            swap_chain: swap_chain.clone(),
            window,
            fence,
            sent: 0,
            lists: Vec::new(),
            pictures: None,
            feature: None,
            refused: None,
            retiring: Vec::new(),
            waiting: VecDeque::new(),
            last: None,
            interval: Duration::from_micros(33_333),
            earlier: None,
            anew: true,
            step: Duration::from_micros(33_333),
            failures: 0,
            anchor: None,
        })
    }

    /// Records with `record` into a list of ours whose last run has
    /// finished (a new one if none has), runs it on the graphics queue and
    /// signals our fence behind it. False if there was no list or it did
    /// not run.
    fn run(&mut self, host: &Host, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> bool {
        // SAFETY: our fence.
        let finished = unsafe { self.fence.GetCompletedValue() };
        self.retiring.retain(|(value, _)| *value > finished);
        let index = match self.lists.iter().position(|l| l.sent <= finished) {
            Some(i) => i,
            None => {
                // SAFETY: plain object creation.
                let made = unsafe {
                    (|| -> windows::core::Result<OwnList> {
                        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                        let list: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        list.Close()?;
                        Ok(OwnList { allocator, list, sent: 0 })
                    })()
                };
                match made {
                    Ok(list) => {
                        self.lists.push(list);
                        self.lists.len() - 1
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "frame generation: no host list");
                        return false;
                    }
                }
            }
        };
        let own = &mut self.lists[index];
        // SAFETY: the list's last run has finished; `record` records into
        // an open list; the list is closed before it runs.
        let ran = unsafe {
            (|| -> windows::core::Result<()> {
                own.allocator.Reset()?;
                own.list.Reset(&own.allocator, None)?;
                record(&own.list);
                own.list.Close()?;
                host.run_own(&own.list, &self.fence, self.sent + 1)
            })()
        };
        match ran {
            Ok(()) => {
                self.sent += 1;
                own.sent = self.sent;
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "frame generation: a list of ours did not run");
                false
            }
        }
    }

    /// Keeps `thing` until the list of ours run last has finished.
    fn retire(&mut self, thing: Box<dyn std::any::Any + Send>) {
        self.retiring.push((self.sent, thing));
    }

    /// Shows one of our pictures: put into the swap chain's buffer on a
    /// list of ours, with the planes over it, then presented.
    fn show(&mut self, host: &Host, shown: Shown) {
        let Some(pictures) = self.pictures.clone() else { return };
        let source = match shown {
            Shown::Kept => &pictures.kept,
            Shown::Generated(i) => &pictures.generated[i],
        };
        // SAFETY: our swap chain.
        let back = unsafe {
            let index = self.swap_chain.GetCurrentBackBufferIndex();
            self.swap_chain.GetBuffer::<ID3D12Resource>(index)
        };
        let Ok(back) = back else { return };
        let (size, format) = self.window;
        // Copied where it has the window's size, drawn stretched where not.
        let whole = [pictures.made_for.0, pictures.made_for.1] == size
            && !crate::planes::exposure_active()
            && crate::planes::aspect_viewport(size).is_none();
        // The layer's panel over the picture, if one shows: its buffer.
        let mut panel = None;
        let ran = self.run(host, |list| {
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                if *state != next {
                    // SAFETY: an open list of ours and the swap chain's
                    // current buffer, in the state the list left it in.
                    unsafe { list.ResourceBarrier(&[transition(&back, *state, next)]) };
                    *state = next;
                }
            };
            // SAFETY: an open list of ours, the swap chain's current buffer
            // and textures of ours in their states of rest.
            unsafe {
                if whole {
                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    list.CopyResource(&back, source);
                }
                if !whole || !pictures.over.is_empty() {
                    to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                    let viewed = DXGI_FORMAT(pictures.made_for.2);
                    let composed = !whole && match &pictures.over[..] {
                        [ui] if ui.markers.is_none() => crate::planes::record_composite(
                            host, list, &back, size, format, (source, viewed), (&ui.texture, ui.format),
                        ),
                        _ => false,
                    };
                    if !composed {
                        if !whole {
                            crate::planes::record(host, list, &back, size, format, source, viewed, false);
                        }
                        for plane in &pictures.over {
                            if let Some(markers) = &plane.markers {
                                crate::planes::record_markers(host, list, &back, size, format, markers, plane.format);
                            }
                            crate::planes::record(host, list, &back, size, format, &plane.texture, plane.format, true);
                        }
                    }
                }
                if crate::overlay::shown() {
                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    panel = crate::overlay::record(host, list, &back, format, size[0], size[1]);
                }
                to(&mut state, D3D12_RESOURCE_STATE_PRESENT);
            }
        });
        if let Some(panel) = panel {
            // Until that list has run (or at once, if it did not).
            self.retire(Box::new(panel));
        }
        if ran {
            self.present();
        }
    }

    fn present(&self) {
        let _zone = larp_tracy::zone!("frame generation: swap chain Present");
        // SAFETY: our swap chain, whose current buffer a list on the queue writes.
        crate::host::presented(unsafe { self.swap_chain.Present(0, crate::host::present_flags()) });
        PRESENTED.fetch_add(1, Relaxed);
    }

    /// The title's next frame is here: of what still waits, the generated
    /// pictures are let go and the title's own picture is shown now.
    fn catch_up(&mut self, host: &Host) -> bool {
        let mut showed_late = false;
        self.anchor = None;
        let waiting = std::mem::take(&mut self.waiting);
        for (_, shown) in waiting {
            match shown {
                Shown::Generated(_) => {
                    DROPPED.fetch_add(1, Relaxed);
                }
                Shown::Kept => {
                    LATE.fetch_add(1, Relaxed);
                    self.show(host, Shown::Kept);
                    showed_late = true;
                }
            }
        }
        showed_late
    }

    /// Waits until every list of ours has run (bounded: a removed device
    /// never signals).
    fn wait(&self) {
        let until = Instant::now() + Duration::from_secs(2);
        // SAFETY: our fence.
        while unsafe { self.fence.GetCompletedValue() } < self.sent && Instant::now() < until {
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Our pictures for a frame of this size and format, with `count`
    /// generated ones, and our copies for the planes `over` it.
    fn pictures_for(
        &mut self,
        size: [u32; 2],
        format: DXGI_FORMAT,
        count: usize,
        over: &[Over],
        markers: &[Option<ID3D12Resource>],
    ) -> Option<Arc<Pictures>> {
        let key = (size[0], size[1], format.0);
        let (over_descs, over_for): (Vec<_>, Vec<_>) = over.iter().enumerate().map(|(i, plane)| {
            let (desc, key) = describe(&plane.0.texture);
            (desc, (key, markers.get(i).is_some_and(Option::is_some)))
        }).unzip();
        if let Some(p) =
            self.pictures.as_ref().filter(|p| p.made_for == key && p.generated.len() == count && p.over_for == over_for)
        {
            return Some(p.clone());
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size[0]),
            Height: size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let kept = texture(&desc, PICTURE_REST)?;
        let generated = (0..count).map(|_| texture(&desc, PICTURE_REST)).collect::<Option<Vec<_>>>()?;
        // As the title's, less what only its own use needs: a copy is
        // written by copies and read by the draw.
        let over = over_descs
            .into_iter()
            .zip(over)
            .enumerate()
            .map(|(i, (mut desc, plane))| {
                desc.Alignment = 0;
                desc.Flags = D3D12_RESOURCE_FLAG_NONE;
                let markers = match markers.get(i).and_then(Option::as_ref) {
                    Some(markers) => {
                        let (mut desc, _) = describe(markers);
                        desc.Alignment = 0;
                        desc.Flags = D3D12_RESOURCE_FLAG_NONE;
                        Some(texture(&desc, OVER_REST)?)
                    }
                    None => None,
                };
                Some(OverlayCopy { texture: texture(&desc, OVER_REST)?, format: plane.1, markers })
            })
            .collect::<Option<Vec<_>>>()?;
        let made = Arc::new(Pictures { kept, generated, over, made_for: key, over_for });
        if let Some(old) = self.pictures.replace(made.clone()) {
            self.retire(Box::new(old));
        }
        Some(made)
    }
}

/// Makes the feature `made` names (NGX's on `list`).
fn make_feature(list: &ID3D12GraphicsCommandList, made: Made) -> Option<Feature> {
    let _zone = larp_tracy::zone!("frame generation: make the feature");
    let (picture, render) = (made.picture, made.render);
    // (What the feature takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the frame generation feature is made");
    let of = match made.generator {
        Generator::Dlss => make_ngx(list, picture, render).map(Of::Ngx),
        generator @ (Generator::Fsr | Generator::Ditto) => match crate::fsrfg::Context::make(
            generator.library(),
            [picture.0, picture.1],
            DXGI_FORMAT(picture.2),
            render,
            made.flags,
        ) {
            Ok(context) => Some(Of::Fsr(context)),
            Err(why) => {
                tracing::error!(
                    picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                    render = format_args!("{}x{}", render[0], render[1]),
                    flags = format_args!("{:#x}", made.flags),
                    "{} frame generation: {why}; the title's frames are presented as they are",
                    generator.name()
                );
                None
            }
        },
        Generator::Mvfg => match crate::mvfg::Context::make([picture.0, picture.1], DXGI_FORMAT(picture.2), render) {
            Ok(context) => Some(Of::Mvfg(context)),
            Err(why) => {
                tracing::error!(
                    picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                    render = format_args!("{}x{}", render[0], render[1]),
                    "MVFG frame generation: {why}; the title's frames are presented as they are"
                );
                None
            }
        },
        // Streamline makes Skodar's own ([`present_skodar`]); never here.
        Generator::Skodar => None,
    };
    memory("right after the frame generation feature is made");
    let of = of?;
    FEATURES[made.generator.index()].fetch_add(1, Relaxed);
    match &of {
        Of::Ngx(_) => tracing::info!(
            picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
            render = format_args!("{}x{}", render[0], render[1]),
            generated_each = generated_each(),
            "DLSS frame generation: feature made"
        ),
        Of::Fsr(context) => {
            if made.generator == Generator::Fsr {
                *held(&FSR_RUNS) = Some(context.provider.clone());
            }
            tracing::info!(
                picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                render = format_args!("{}x{}", render[0], render[1]),
                flags = format_args!("{:#x}", made.flags),
                version = %context.provider,
                card_memory_mb = context.memory / (1 << 20),
                "{} frame generation: context made",
                made.generator.name()
            );
        }
        Of::Mvfg(context) => tracing::info!(
            picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
            render = format_args!("{}x{}", render[0], render[1]),
            card_memory_mb = context.memory / (1 << 20),
            generated_each = generated_each(),
            "MVFG frame generation: context made"
        ),
    }
    Some(Feature { of, made_for: made })
}

/// Makes NGX's feature on `list` for pictures of `picture` and inputs of
/// `render`.
fn make_ngx(list: &ID3D12GraphicsCommandList, picture: (u32, u32, i32), render: [u32; 2]) -> Option<NgxFeature> {
    let ngx = crate::dlss::ngx()?;
    let _held = crate::dlss::lock();
    let mut params = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { (ngx.allocate)(&mut params) };
    if !succeeded(result) || params.is_null() {
        tracing::error!(result = format_args!("{result:#x}"), "DLSS frame generation: no parameter map");
        return None;
    }
    let map = Map { params, layout: ngx.layout };
    map.set_u32(c"CreationNodeMask", 1);
    map.set_u32(c"VisibilityNodeMask", 1);
    map.set_u32(c"Width", picture.0);
    map.set_u32(c"Height", picture.1);
    map.set_u32(c"DLSSG.Width", picture.0);
    map.set_u32(c"DLSSG.Height", picture.1);
    map.set_u32(c"DLSSG.BackbufferFormat", picture.2 as u32);
    map.set_u32(c"DLSSG.InternalWidth", render[0]);
    map.set_u32(c"DLSSG.InternalHeight", render[1]);
    map.set_u32(c"DLSSG.DynamicResolution", 0);
    map.set_u32(c"DLSSG.UserInterfaceRecompositionEnabled", 0);
    map.set_u32(c"DLSSG.LiteCandidateBlendingEnabled", 0);
    let mut handle = std::ptr::null_mut();
    // SAFETY: an open list of ours, a map of the core's and its out pointer.
    let result = unsafe { (ngx.create)(list.as_raw(), NGX_FEATURE_FRAME_GENERATION, params, &mut handle) };
    if !succeeded(result) || handle.is_null() {
        // SAFETY: a map from `allocate`.
        unsafe { (ngx.destroy)(params) };
        tracing::error!(
            result = format_args!("{result:#x}"),
            picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
            render = format_args!("{}x{}", render[0], render[1]),
            "DLSS frame generation: the feature could not be made; the title's frames are presented as they are"
        );
        return None;
    }
    Some(NgxFeature { handle: handle as usize, params: params as usize })
}

/// What one of NGX's evaluations is told, besides its index.
struct Evaluation<'a> {
    feature: &'a NgxFeature,
    pictures: &'a Pictures,
    inputs: &'a Inputs,
    view: &'a View,
    clip_to_earlier: [[f32; 4]; 4],
    earlier_to_clip: [[f32; 4]; 4],
    reset: bool,
    count: u32,
    frame_id: u64,
    /// The colour without the interface (`crate::hudless`), read as
    /// `DLSSG.HUDLess`; none: the input stays empty.
    hudless: Option<&'a ID3D12Resource>,
}

/// Checks whether a captured hudless texture matches the kept picture's size
/// and format so NGX / FSR / MVFG do not reject mismatched inputs.
fn hudless_fit<'a>(hudless: Option<&'a ID3D12Resource>, kept: &ID3D12Resource) -> Option<&'a ID3D12Resource> {
    hudless.filter(|h| {
        // SAFETY: both are live D3D12 resources for this call.
        let (a, b) = unsafe { (h.GetDesc(), kept.GetDesc()) };
        (a.Width, a.Height, a.Format) == (b.Width, b.Height, b.Format)
    })
}

/// Evaluates NGX's generated frame `index` (from 1) on `list`; the result
/// code.
fn evaluate(list: &ID3D12GraphicsCommandList, e: &Evaluation, index: u32) -> u32 {
    let Some(ngx) = crate::dlss::ngx() else { return 0xBAD0_0000 };
    let map = Map { params: e.feature.params as *mut Params, layout: ngx.layout };
    let (inputs, view) = (e.inputs, e.view);
    let to_clip = single(&view.to_clip);
    let from_clip = single(&view.from_clip);
    let identity = single(&[[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]);
    let [right, up, forward, at] = view.axes();
    let (width, height) = (inputs.render[0].max(1) as f32, inputs.render[1].max(1) as f32);
    let picture = [e.pictures.made_for.0, e.pictures.made_for.1];
    let hudless_size = if e.hudless.is_some() { picture } else { [0, 0] };
    let scale = |v: f32| if v == 0.0 { 1.0 } else { v };
    let _held = crate::dlss::lock();
    map.set_resource(c"DLSSG.Backbuffer", e.pictures.kept.as_raw());
    map.set_resource(c"DLSSG.MVecs", inputs.copies.vectors.as_raw());
    map.set_resource(c"DLSSG.Depth", inputs.copies.depth.as_raw());
    map.set_resource(
        c"DLSSG.HUDLess",
        e.hudless.map_or(std::ptr::null_mut(), |t| t.as_raw() as *mut c_void),
    );
    map.set_resource(c"DLSSG.UI", std::ptr::null_mut());
    map.set_resource(c"DLSSG.UIAlpha", std::ptr::null_mut());
    map.set_resource(c"DLSSG.BidirectionalDistortionField", std::ptr::null_mut());
    map.set_resource(c"DLSSG.OutputInterpolated", e.pictures.generated[index as usize - 1].as_raw());
    map.set_resource(c"DLSSG.OutputReal", std::ptr::null_mut());
    map.set_resource(c"DLSSG.OutputDisableInterpolation", std::ptr::null_mut());
    map.set_u32(c"DLSSG.MultiFrameCount", e.count);
    map.set_u32(c"DLSSG.MultiFrameIndex", index);
    map.set_u64(c"DLSSG.BackbufferFrameID", e.frame_id);
    map.set_pointer(c"DLSSG.CameraViewToClip", to_clip.as_ptr().cast());
    map.set_pointer(c"DLSSG.ClipToCameraView", from_clip.as_ptr().cast());
    map.set_pointer(c"DLSSG.ClipToLensClip", identity.as_ptr().cast());
    map.set_pointer(c"DLSSG.ClipToPrevClip", e.clip_to_earlier.as_ptr().cast());
    map.set_pointer(c"DLSSG.PrevClipToClip", e.earlier_to_clip.as_ptr().cast());
    // The upscaler's jitter is in render pixels; in clip space as the title
    // gives it to its shaders: twice it, with y down, over the size.
    map.set_f32(c"DLSSG.JitterOffsetX", 2.0 * inputs.jitter[0] / width);
    map.set_f32(c"DLSSG.JitterOffsetY", -2.0 * inputs.jitter[1] / height);
    map.set_f32(c"DLSSG.MvecScaleX", scale(inputs.vectors_scale[0]));
    map.set_f32(c"DLSSG.MvecScaleY", scale(inputs.vectors_scale[1]));
    map.set_f32(c"DLSSG.CameraPinholeOffsetX", 0.0);
    map.set_f32(c"DLSSG.CameraPinholeOffsetY", 0.0);
    for (names, v) in [
        ([c"DLSSG.CameraPosX", c"DLSSG.CameraPosY", c"DLSSG.CameraPosZ"], at),
        ([c"DLSSG.CameraUpX", c"DLSSG.CameraUpY", c"DLSSG.CameraUpZ"], up),
        ([c"DLSSG.CameraRightX", c"DLSSG.CameraRightY", c"DLSSG.CameraRightZ"], right),
        ([c"DLSSG.CameraFwdX", c"DLSSG.CameraFwdY", c"DLSSG.CameraFwdZ"], forward),
    ] {
        for (name, value) in names.into_iter().zip(v) {
            map.set_f32(name, value);
        }
    }
    map.set_f32(c"DLSSG.CameraNear", view.near);
    map.set_f32(c"DLSSG.CameraFar", view.far);
    map.set_f32(c"DLSSG.CameraFOV", view.fov);
    map.set_f32(c"DLSSG.CameraAspectRatio", view.aspect);
    map.set_u32(
        c"DLSSG.ColorBuffersHDR",
        u32::from(color_buffers_hdr(e.pictures.made_for.2, crate::hdr::hdr_active())),
    );
    map.set_u32(c"DLSSG.DepthInverted", u32::from(inputs.depth_inverted));
    map.set_u32(c"DLSSG.CameraMotionIncluded", 1);
    map.set_u32(c"DLSSG.Reset", u32::from(e.reset && index == 1));
    map.set_u32(c"DLSSG.AutomodeOverrideReset", 0);
    map.set_u32(c"DLSSG.NotRenderingGameFrames", 0);
    map.set_u32(c"DLSSG.OrthoProjection", 0);
    map.set_f32(c"DLSSG.MvecInvalidValue", f32::MAX);
    map.set_u32(c"DLSSG.MvecDilated", 0);
    map.set_u32(c"DLSSG.MvecJittered", u32::from(inputs.vectors_jittered));
    map.set_u32(c"DLSSG.MenuDetectionEnabled", 0);
    map.set_u32(c"DLSSG.BidirectionalDistortionFieldLowPrecision.IsLowPrecision", 0);
    map.set_f32(c"DLSSG.BidirectionalDistortionFieldLowPrecision.Bias", 0.0);
    map.set_f32(c"DLSSG.BidirectionalDistortionFieldLowPrecision.Scale", 0.0);
    map.set_f32(c"DLSSG.MinRelativeLinearDepthObjectSeparation", 40.0);
    for (base, size, used) in [
        ([c"DLSSG.MVecsSubrectBaseX", c"DLSSG.MVecsSubrectBaseY"], [c"DLSSG.MVecsSubrectWidth", c"DLSSG.MVecsSubrectHeight"], inputs.vectors_size),
        ([c"DLSSG.DepthSubrectBaseX", c"DLSSG.DepthSubrectBaseY"], [c"DLSSG.DepthSubrectWidth", c"DLSSG.DepthSubrectHeight"], inputs.render),
        ([c"DLSSG.HUDLessSubrectBaseX", c"DLSSG.HUDLessSubrectBaseY"], [c"DLSSG.HUDLessSubrectWidth", c"DLSSG.HUDLessSubrectHeight"], hudless_size),
        ([c"DLSSG.UISubrectBaseX", c"DLSSG.UISubrectBaseY"], [c"DLSSG.UISubrectWidth", c"DLSSG.UISubrectHeight"], [0, 0]),
        ([c"DLSSG.UIAlphaSubrectBaseX", c"DLSSG.UIAlphaSubrectBaseY"], [c"DLSSG.UIAlphaSubrectWidth", c"DLSSG.UIAlphaSubrectHeight"], [0, 0]),
        ([c"DLSSG.BidirectionalDistortionFieldSubrectBaseX", c"DLSSG.BidirectionalDistortionFieldSubrectBaseY"], [c"DLSSG.BidirectionalDistortionFieldSubrectWidth", c"DLSSG.BidirectionalDistortionFieldSubrectHeight"], [0, 0]),
        ([c"DLSSG.InputBackbufferSubrectBaseX", c"DLSSG.InputBackbufferSubrectBaseY"], [c"DLSSG.InputBackbufferSubrectWidth", c"DLSSG.InputBackbufferSubrectHeight"], picture),
        ([c"DLSSG.OutputInterpolatedSubrectBaseX", c"DLSSG.OutputInterpolatedSubrectBaseY"], [c"DLSSG.OutputInterpolatedSubrectWidth", c"DLSSG.OutputInterpolatedSubrectHeight"], picture),
        ([c"DLSSG.OutputRealSubrectBaseX", c"DLSSG.OutputRealSubrectBaseY"], [c"DLSSG.OutputRealSubrectWidth", c"DLSSG.OutputRealSubrectHeight"], [0, 0]),
    ] {
        map.set_u32(base[0], 0);
        map.set_u32(base[1], 0);
        map.set_u32(size[0], used[0]);
        map.set_u32(size[1], used[1]);
    }
    // SAFETY: an open list of ours, a live feature and its map; the
    // matrices the map points to live until the call returns.
    let result = unsafe { (ngx.evaluate)(list.as_raw(), e.feature.handle as *const c_void, map.params, std::ptr::null()) };
    if !succeeded(result) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            let depth_key = inputs.copies.made_for[0];
            let vectors_key = inputs.copies.made_for[1];
            tracing::warn!(
                result = format_args!("{result:#x}"),
                picture = format_args!("{}x{} fmt {}", picture[0], picture[1], e.pictures.made_for.2),
                depth = format_args!("{}x{} fmt {} sub {}x{}", depth_key.0, depth_key.1, depth_key.2, inputs.render[0], inputs.render[1]),
                vectors = format_args!("{}x{} fmt {} sub {}x{}", vectors_key.0, vectors_key.1, vectors_key.2, inputs.vectors_size[0], inputs.vectors_size[1]),
                hudless = e.hudless.is_some(),
                frame_id = e.frame_id,
                count = e.count,
                index,
                reset = e.reset,
                "DLSS frame generation: NGX evaluate parameters on first failure"
            );
        }
    }
    result
}

/// A plane the title lays over its picture (a title texture's host copy)
/// and the format it is read in.
pub(crate) type Over<'a> = (&'a crate::resource::HostTexture, DXGI_FORMAT);

/// `generator` goes off at the title's next present ([`switch`]) and stays
/// off: what failed would fail again.
fn give_up(generator: Generator, why: std::fmt::Arguments) {
    if GAVE_UP[generator.index()].set(why.to_string()).is_ok() {
        let after = if ASKED_GENERATOR.load(Relaxed) == 0 {
            "the other generator takes over where it can"
        } else {
            "the title's frames are presented as they are"
        };
        tracing::error!("{} frame generation is off for the rest of the run: {why}; {after}", generator.name());
    }
}

/// Inputs gathered so far are let go: no present takes them.
fn forget_inputs() {
    held(&PENDING).clear();
    PENDING_ANY.store(false, Relaxed);
    *held(&SUBMITTED) = None;
    let mut copies = held(&COPIES);
    copies.sets.clear();
    copies.next = 0;
}

/// Takes up `wanted`, the generator and count asked for, at this present
/// of the title's where they are not the ones in use (the module's comment
/// says what each change does); the count in use after.
fn switch(
    presenting: &mut Option<Presenting>,
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    window: ([u32; 2], DXGI_FORMAT),
    (generator, wanted): (Generator, u32),
) -> u32 {
    let current = generated_each();
    if wanted == current && (wanted == 0 || running() == Some(generator)) {
        return current;
    }
    if wanted == 0 {
        if let Some(mut p) = presenting.take() {
            // The last frame's own picture before the caller presents this
            // one; then nothing of ours runs when all of it is released.
            let _ = p.catch_up(host);
            p.wait();
        }
        forget_inputs();
        GENERATED_EACH.store(0, Relaxed);
        RUNNING.store(0, Relaxed);
        tracing::info!("frame generation: off; the title's frames are presented as they are");
        return 0;
    }
    match presenting {
        Some(p) => {
            p.anew = true;
            p.earlier = None;
            p.failures = 0;
        }
        None => {
            // Of frames before it was on, and maybe of one long before.
            forget_inputs();
            let Some(made) = Presenting::new(host, swap_chain, window) else {
                give_up(generator, format_args!("no fence"));
                return 0;
            };
            *presenting = Some(made);
            static PACER: Once = Once::new();
            PACER.call_once(|| {
                let _ = std::thread::Builder::new().name("larp-frame-pacer".into()).spawn(pacer);
            });
        }
    }
    GENERATED_EACH.store(wanted, Relaxed);
    RUNNING.store(generator.index() as u32 + 1, Relaxed);
    tracing::info!(
        generated_each = wanted,
        "{} frame generation: on, {wanted} generated to each frame of the title ({}x)",
        generator.name(),
        wanted + 1
    );
    wanted
}

/// The title presents `shown` (a title texture's host copy of `size`)
/// with the planes `over` it, in a window of `window`; `format` is the
/// swap chain's, which fits `shown`. True: its picture is shown by us,
/// after the frames generated before it. False: the caller presents it as
/// it always did (`plain`: it has to, the frame is read back at once), and
/// nothing of ours waits to be shown.
pub(crate) fn present(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    shown: &crate::resource::HostTexture,
    over: &[Over],
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    plain: bool,
) -> bool {
    // The frame's colour without the interface: this present's texture joins the
    // ring of textures the title presents, and the first copy submitted for it
    // since its last present, if any, is it (`crate::hudless`). Consumed
    // here whether or not this frame is generated: a copy of an earlier
    // frame's composite is never taken for a later one's.
    let hudless = crate::hudless::presented(&shown.texture);
    // The rectangles the hero composite's scissor left unwritten (a
    // cinematic's bars), for the frames generated from it.
    let bars = crate::hudless::take_bars(shown.texture.as_raw() as usize, size);
    let target = wanted();
    // Skodar: Streamline's swap chain makes, shows and paces the frames at
    // the caller's own present.
    if target.0 == Generator::Skodar {
        return present_skodar(host, swap_chain, (shown, over, hudless.as_ref()), (window, format), plain, target.1);
    }
    if target.1 == 0 && generated_each() == 0 {
        // Off, and nothing of ours is left.
        return false;
    }
    let mut presenting = held(&PRESENTING);
    let _zone = larp_tracy::zone!("frame generation: present");
    let each = switch(&mut presenting, host, swap_chain, (window, format), target);
    if each == 0 {
        return false;
    }
    let generator = target.0;
    let Some(p) = presenting.as_mut() else { return false };
    if p.swap_chain != *swap_chain {
        p.swap_chain = swap_chain.clone();
    }
    // What still waits is shown in the window as it was when it was made.
    let late = p.catch_up(host);
    p.window = (window, format);
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let now = Instant::now();
    if let Some(last) = p.last.replace(now) {
        p.step = now.duration_since(last);
        p.interval = smooth_step(p.interval, p.step);
    }
    let inputs = held(&SUBMITTED).take();
    // Why this frame is presented as it is, if it is.
    let aside = |p: &mut Presenting, counter: &AtomicU64| {
        counter.fetch_add(1, Relaxed);
        p.anew = true;
        p.earlier = None;
        false
    };
    if plain {
        return aside(p, &STEPPED_ASIDE);
    }
    let Some(inputs) = inputs else { return aside(p, &NO_INPUTS) };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                camera = ?inputs.camera,
                planes = ?inputs.planes,
                fov = inputs.fov,
                "frame generation: the title's viewport record is not the camera of its upscaler dispatch (no \
                 record, axes not of length one and at right angles, or other planes or field of view); such frames \
                 are presented as they are (said once; counted)"
            );
        }
        return aside(p, &NO_CAMERA);
    };
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                camera = ?inputs.camera,
                render = format_args!("{}x{}", inputs.render[0], inputs.render[1]),
                motion_vectors = format_args!("{}x{} scale {} {}", inputs.vectors_size[0], inputs.vectors_size[1], inputs.vectors_scale[0], inputs.vectors_scale[1]),
                jitter = format_args!("{} {}", inputs.jitter[0], inputs.jitter[1]),
                depth_inverted = inputs.depth_inverted,
                picture = format_args!("{}x{} format {}", size[0], size[1], format.0),
                window = format_args!("{}x{}", window[0], window[1]),
                planes_over = over.len(),
                "frame generation: the first frame with inputs"
            );
        }
    }
    let failed = &FAILED[generator.index()];
    let picture = (size[0], size[1], format.0);
    let wanted = Made {
        generator,
        picture,
        render: inputs.render,
        flags: match generator {
            Generator::Dlss | Generator::Mvfg | Generator::Skodar => 0,
            Generator::Fsr | Generator::Ditto => {
                crate::fsrfg::flags(inputs.depth_inverted, inputs.vectors_jittered, inputs.vectors_at_output, format)
            }
        },
    };
    if p.refused == Some(wanted) {
        return aside(p, failed);
    }
    let markers = if crate::world_marker::enabled() {
        over.iter().map(|plane| crate::world_marker::layer(&plane.0.texture)).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let Some(pictures) = p.pictures_for(size, format, each as usize, over, &markers) else {
        give_up(generator, format_args!("no textures for the generated frames"));
        return aside(p, failed);
    };
    let cut = p.earlier.as_ref().is_some_and(|e| view.is_camera_cut(e));
    let reset = p.anew || inputs.reset || p.earlier.is_none() || cut;
    let earlier = p.earlier.unwrap_or(view);
    // FSR, DittoSR, and MVFG treat `render` as `max_render`, so dynamic-res
    // steps below the created ceiling reuse the existing context without
    // destroying and recreating it.
    let feature_fits = |f: &Feature| match wanted.generator {
        Generator::Dlss | Generator::Skodar => f.made_for == wanted,
        Generator::Fsr | Generator::Ditto | Generator::Mvfg => {
            f.made_for.generator == wanted.generator
                && f.made_for.picture == wanted.picture
                && f.made_for.flags == wanted.flags
                && wanted.render[0] <= f.made_for.render[0]
                && wanted.render[1] <= f.made_for.render[1]
        }
    };
    let mut feature = p.feature.clone().filter(|f| feature_fits(f));
    if feature.is_none() && p.feature.is_some() {
        // Reclaim completed retiring work and drop the replaced FG context
        // before allocating its replacement so old and new contexts do not
        // overlap in VRAM.
        // SAFETY: our fence.
        let finished = unsafe { p.fence.GetCompletedValue() };
        p.retiring.retain(|(value, _)| *value > finished);
        if let Some(old) = p.feature.take() {
            if Arc::strong_count(&old) == 1 {
                drop(old);
            } else {
                p.retire(Box::new(old));
            }
        }
    }
    let mut made = None;
    // Why the generation failed, if it did.
    let mut failure: Option<String> = None;
    let swap_chain = p.swap_chain.as_raw();
    let frame_ms = clamp_step(p.step).as_secs_f32() * 1000.0;
    // The colour without the interface is only wanted where the interface is no
    // plane of the present ([`crate::hudless`]).
    let hudless = if over.is_empty() { hudless } else { None };
    let ran = p.run(host, |list| {
        if feature.is_none() {
            made = Some(make_feature(list, wanted).map(Arc::new));
            feature = made.clone().flatten();
        }
        // SAFETY: an open list of ours; the title's textures, read where
        // the layouts they have hold a copy's read or bracketed to where
        // one does (`crate::barriers::bracket`); our pictures and copies in
        // their states of rest, which they are left in.
        unsafe {
            let (mut read, mut unread) = crate::barriers::bracket(shown, crate::barriers::ACCESS_COPY_SOURCE);
            for plane in over {
                let (there, from) = crate::barriers::bracket(plane.0, crate::barriers::ACCESS_COPY_SOURCE);
                read.extend(there);
                unread.extend(from);
            }
            crate::barriers::record_textures(list, &read);
            list.ResourceBarrier(&[transition(&pictures.kept, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.CopyResource(&pictures.kept, &shown.texture);
            for (i, (ours, plane)) in pictures.over.iter().zip(over).enumerate() {
                let copy_dest = D3D12_RESOURCE_STATE_COPY_DEST;
                list.ResourceBarrier(&[transition(&ours.texture, OVER_REST, copy_dest)]);
                list.CopyResource(&ours.texture, &plane.0.texture);
                list.ResourceBarrier(&[transition(&ours.texture, copy_dest, OVER_REST)]);
                if let Some((dest, source)) = ours.markers.as_ref().zip(markers.get(i).and_then(Option::as_ref)) {
                    let copy_source = D3D12_RESOURCE_STATE_COPY_SOURCE;
                    let render_target = D3D12_RESOURCE_STATE_RENDER_TARGET;
                    list.ResourceBarrier(&[transition(dest, OVER_REST, copy_dest), transition(source, render_target, copy_source)]);
                    list.CopyResource(dest, source);
                    list.ResourceBarrier(&[transition(dest, copy_dest, OVER_REST), transition(source, copy_source, render_target)]);
                }
            }
            crate::barriers::record_textures(list, &unread);
            if let Some(feature) = &feature {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
                // Batch `kept`, generated outputs, and optional `hudless`
                // transitions into one stack-allocated `ResourceBarrier` call.
                let mut pre_barriers = [const { std::mem::MaybeUninit::<D3D12_RESOURCE_BARRIER>::uninit() }; MOST_GENERATED as usize + 2];
                let mut pre_len = 0usize;
                pre_barriers[pre_len].write(transition(
                    &pictures.kept,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ));
                pre_len += 1;
                for g in &pictures.generated {
                    pre_barriers[pre_len].write(transition(g, PICTURE_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS));
                    pre_len += 1;
                }
                // The colour without the interface, read by the evaluation
                // (ours, a copy's destination at rest).
                if let Some(hudless) = &hudless {
                    pre_barriers[pre_len].write(transition(
                        hudless,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    ));
                    pre_len += 1;
                }
                let pre_slice = std::slice::from_raw_parts(pre_barriers.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(), pre_len);
                list.ResourceBarrier(pre_slice);
                for b in &mut pre_barriers[..pre_len] {
                    b.assume_init_drop();
                }
                match &feature.of {
                    Of::Ngx(ngx) => {
                        static NGX_FRAME_ID: AtomicU64 = AtomicU64::new(1);
                        let frame_id = NGX_FRAME_ID.fetch_add(1, Relaxed);
                        let evaluation = Evaluation {
                            feature: ngx,
                            pictures: &pictures,
                            inputs: &inputs,
                            view: &view,
                            clip_to_earlier: single(&view.clip_to_clip_of(&earlier)),
                            earlier_to_clip: single(&earlier.clip_to_clip_of(&view)),
                            reset,
                            count: each,
                            frame_id,
                            hudless: hudless_fit(hudless.as_ref(), &pictures.kept),
                        };
                        for index in 1..=each {
                            let result = evaluate(list, &evaluation, index);
                            if !succeeded(result) {
                                failure = Some(format!("an evaluation returned {result:#x}"));
                                break;
                            }
                        }
                    }
                    Of::Fsr(context) => {
                        // DittoSR's generation ignores the picture without the
                        // interface its configuration names, and moves all it is
                        // given: it is given that picture, and the interface is
                        // put back over its frame, unmoved ([`crate::mvfg::interface`]).
                        let bare = crate::mvfg::interface_ready()
                            .then(|| hudless_fit(hudless.as_ref(), &pictures.kept))
                            .flatten()
                            .filter(|_| context.library() == crate::ffx::Library::Ditto);
                        let [right, up, forward, position] = view.axes();
                        let frame = crate::fsrfg::Frame {
                            swap_chain,
                            depth: &inputs.copies.depth,
                            vectors: &inputs.copies.vectors,
                            picture: bare.unwrap_or(&pictures.kept),
                            output: &pictures.generated[0],
                            size,
                            format,
                            render: inputs.render,
                            jitter: inputs.jitter,
                            vectors_scale: inputs.vectors_scale,
                            planes: inputs.planes,
                            fov: inputs.fov,
                            frame_ms,
                            reset,
                            position,
                            up,
                            right,
                            forward,
                            hudless: hudless.as_ref(),
                        };
                        failure = context.generate(list, &frame).err();
                        if let (None, Some(bare)) = (&failure, bare) {
                            let generated = &pictures.generated[..1];
                            if let Err(why) = crate::mvfg::interface(list, &pictures.kept, bare, generated, size, format) {
                                static SAID: AtomicBool = AtomicBool::new(false);
                                if !SAID.swap(true, Relaxed) {
                                    tracing::warn!("DittoSR frame generation: the interface not put back ({why})");
                                }
                            }
                        }
                    }
                    Of::Mvfg(context) => {
                        // Its generation is given the picture without the
                        // interface too, and what differs is put back over
                        // its frames, unmoved ([`crate::mvfg::interface`]).
                        let bare = crate::mvfg::interface_ready()
                            .then(|| hudless_fit(hudless.as_ref(), &pictures.kept))
                            .flatten();
                        let frame = crate::mvfg::Frame {
                            depth: &inputs.copies.depth,
                            vectors: &inputs.copies.vectors,
                            picture: bare.unwrap_or(&pictures.kept),
                            outputs: &pictures.generated,
                            size,
                            format,
                            render: inputs.vectors_size,
                            vectors_scale: inputs.vectors_scale,
                            planes: inputs.planes,
                            depth_inverted: inputs.depth_inverted,
                            reset,
                        };
                        failure = context.generate(list, &frame).err();
                        if let (None, Some(bare)) = (&failure, bare) {
                            if let Err(why) =
                                crate::mvfg::interface(list, &pictures.kept, bare, &pictures.generated, size, format)
                            {
                                static SAID: AtomicBool = AtomicBool::new(false);
                                if !SAID.swap(true, Relaxed) {
                                    tracing::warn!("MVFG frame generation: the interface not put back ({why})");
                                }
                            }
                        }
                    }
                }
                if !bars.is_empty() {
                    // The hero composite's scissor left these rectangles
                    // unwritten on the title's picture (a cinematic's bars,
                    // the clear colour): repaint them on the generated
                    // frames, which have scene there.
                    for (i, g) in pictures.generated.iter().enumerate() {
                        list.ResourceBarrier(&[transition(
                            g,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                        )]);
                        let rtv = host.rtv(i as u32, Some(g), None);
                        list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], Some(bars.as_slice()));
                    }
                }
                let generated_from = if bars.is_empty() {
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                } else {
                    D3D12_RESOURCE_STATE_RENDER_TARGET
                };
                let mut post_barriers = [const { std::mem::MaybeUninit::<D3D12_RESOURCE_BARRIER>::uninit() }; MOST_GENERATED as usize + 2];
                let mut post_len = 0usize;
                for g in &pictures.generated {
                    post_barriers[post_len].write(transition(g, generated_from, PICTURE_REST));
                    post_len += 1;
                }
                if let Some(hudless) = &hudless {
                    post_barriers[post_len].write(transition(
                        hudless,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    post_len += 1;
                }
                post_barriers[post_len].write(transition(
                    &pictures.kept,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    PICTURE_REST,
                ));
                post_len += 1;
                let post_slice =
                    std::slice::from_raw_parts(post_barriers.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(), post_len);
                list.ResourceBarrier(post_slice);
                for b in &mut post_barriers[..post_len] {
                    b.assume_init_drop();
                }
            } else {
                list.ResourceBarrier(&[transition(
                    &pictures.kept,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    PICTURE_REST,
                )]);
            }
        }
    });
    // What the list names, until it has run.
    p.retire(Box::new((pictures.clone(), inputs.copies.clone(), feature.clone(), hudless.clone(), markers)));
    match made {
        Some(Some(new)) => {
            if let Some(old) = p.feature.replace(new) {
                p.retire(Box::new(old));
            }
        }
        Some(None) => p.refused = Some(wanted),
        None => {}
    }
    if !ran {
        // Nothing of ours ran: the caller's copy shows the frame.
        give_up(generator, format_args!("a list of ours did not run"));
        return aside(p, failed);
    }
    if feature.is_none() || failure.is_some() {
        failed.fetch_add(1, Relaxed);
        if let Some(why) = failure {
            static SAID: [AtomicBool; GENERATORS] = [const { AtomicBool::new(false) }; GENERATORS];
            if !SAID[generator.index()].swap(true, Relaxed) {
                tracing::error!(
                    "{} frame generation: {why}; the frame is presented as it is (said once; counted)",
                    generator.name()
                );
            }
            p.failures += 1;
            if p.failures >= FAILURES_TO_GIVE_UP {
                give_up(generator, format_args!("{FAILURES_TO_GIVE_UP} generations failed in a row, the last: {why}"));
            }
        }
        // The title's picture is in ours: shown from there, once.
        p.anew = true;
        p.earlier = None;
        p.show(host, Shown::Kept);
        return true;
    }
    p.failures = 0;
    p.anew = false;
    p.earlier = Some(view);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    GENERATED[generator.index()].fetch_add(u64::from(each), Relaxed);
    // Show the first generated frame immediately unless catch-up just
    // presented the previous real frame. Queue the rest in either case.
    if !late {
        p.show(host, Shown::Generated(0));
    }
    p.anchor = pace_from_made().then_some((p.sent, now));
    let interval = p.interval;
    schedule_pictures(&mut p.waiting, now, interval, each, late);
    drop(presenting);
    WAITING.notify_one();
    true
}

struct SkodarColor {
    commands: Presenting,
    textures: Vec<Arc<ID3D12Resource>>,
}

static SKODAR_COLOR: Mutex<Option<SkodarColor>> = Mutex::new(None);

/// Draw the interface-free picture at swap-chain size for Skodar
/// (larp-dilih 1.2.3). A texture can be reused only after both our list
/// and Streamline have finished with it.
fn skodar_color(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    (shown, over, copy): (&crate::resource::HostTexture, &[Over], Option<&ID3D12Resource>),
    output: ([u32; 2], DXGI_FORMAT),
) -> Option<Arc<ID3D12Resource>> {
    if !crate::hudless::wanted() || (over.is_empty() && copy.is_none()) {
        return None;
    }
    let mut color = held(&SKODAR_COLOR);
    if color.as_ref().is_some_and(|c| c.commands.swap_chain != *swap_chain) {
        color.take()?.commands.wait();
    }
    if color.is_none() {
        *color = Some(SkodarColor {
            commands: Presenting::new(host, swap_chain, output)?,
            textures: Vec::new(),
        });
    }
    let color = color.as_mut()?;
    if color.commands.window != output {
        color.commands.window = output;
        color.textures.clear();
    }
    // SAFETY: our command fence.
    let finished = unsafe { color.commands.fence.GetCompletedValue() };
    color.commands.retiring.retain(|(value, _)| *value > finished);
    let (window, format) = output;
    let target = if let Some(free) = color.textures.iter().find(|t| Arc::strong_count(t) == 1) {
        free.clone()
    } else {
        if color.textures.len() == COPY_SETS || crate::cardmem::over_target() {
            return None;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(window[0]),
            Height: window[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let target = Arc::new(texture(&desc, PICTURE_REST)?);
        color.textures.push(target.clone());
        target
    };
    let mut drawn = false;
    let ran = color.commands.run(host, |list| {
        // SAFETY: the output is ours, and both source paths restore the
        // title texture or captured copy to its prior state.
        unsafe {
            list.ResourceBarrier(&[transition(&target, PICTURE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            if !over.is_empty() {
                let (read, restore) = crate::barriers::bracket(shown, crate::barriers::ACCESS_SHADER_RESOURCE);
                crate::barriers::record_textures(list, &read);
                drawn = crate::planes::record(host, list, &target, window, format, &shown.texture, format, false);
                crate::barriers::record_textures(list, &restore);
            } else if let Some(copy) = copy {
                list.ResourceBarrier(&[transition(copy, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                drawn = crate::planes::record(host, list, &target, window, format, copy, copy.GetDesc().Format, false);
                list.ResourceBarrier(&[transition(copy, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
            list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, PICTURE_REST)]);
        }
    });
    if ran {
        color.commands.retire(Box::new((target.clone(), shown.texture.clone(), copy.cloned())));
    }
    (ran && drawn).then_some(target)
}

/// [`present`] with Skodar: the frame's inputs are tagged
/// and Streamline's swap chain makes and paces the generated frames at the
/// host's own present; ours shows nothing. Always false: the caller
/// presents, through Streamline's proxy. (The larp-framegen build's.)
fn present_skodar(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    source: (&crate::resource::HostTexture, &[Over], Option<&ID3D12Resource>),
    (window, format): ([u32; 2], DXGI_FORMAT),
    plain: bool,
    wanted: u32,
) -> bool {
    let _zone = larp_tracy::zone!("frame generation: Skodar present");
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let inputs = held(&SUBMITTED).take();
    let count = if plain { 0 } else { wanted };
    if count > 0 && inputs.is_none() {
        NO_INPUTS.fetch_add(1, Relaxed);
    }
    if plain && wanted > 0 {
        STEPPED_ASIDE.fetch_add(1, Relaxed);
    }
    let view = inputs.as_ref().and_then(|i| i.camera.as_ref().and_then(|camera| View::of(camera, i)));
    let earlier = held(&SKODAR_INPUTS).earlier;
    let cut = match (&view, &earlier) {
        (Some(v), Some(e)) => v.is_camera_cut(e),
        _ => false,
    };
    let reset = inputs.as_ref().is_some_and(|i| i.reset) || view.is_some() != earlier.is_some() || cut;
    if reset {
        RESETS.fetch_add(1, Relaxed);
    }
    let camera = view.as_ref().map(|view| {
        let before = earlier.as_ref().filter(|_| !reset).unwrap_or(view);
        let [right, up, forward, position] = view.axes();
        crate::skodar::Camera {
            view_to_clip: single(&view.to_clip),
            clip_to_view: single(&view.from_clip),
            clip_to_prev_clip: single(&view.clip_to_clip_of(before)),
            prev_clip_to_clip: single(&before.clip_to_clip_of(view)),
            position,
            up,
            right,
            forward,
            near: view.near,
            far: view.far,
            fov: view.fov,
            aspect: view.aspect,
        }
    });
    let hudless = if count > 0 && inputs.is_some() {
        skodar_color(host, swap_chain, source, (window, format))
    } else {
        None
    };
    let frame = inputs.as_ref().map(|i| crate::skodar::Frame {
        depth: &i.copies.depth,
        vectors: &i.copies.vectors,
        render: i.render,
        vectors_size: i.vectors_size,
        vectors_scale: i.vectors_scale,
        jitter: i.jitter,
        reset,
        planes: i.planes,
        fov: i.fov,
        depth_inverted: i.depth_inverted,
        vectors_jittered: i.vectors_jittered,
        camera,
        hudless: hudless.as_deref().map(|texture| (texture, PICTURE_REST.0 as u32)),
    });
    let on = crate::skodar::present(
        crate::reflex::presenting(),
        frame.as_ref(),
        window,
        crate::host::swap_chain_buffer_count(),
        count,
    );
    {
        let mut tagged = held(&SKODAR_INPUTS);
        tagged.earlier = if on && count > 0 { view } else { None };
        if count > 0 && let Some(inputs) = &inputs {
            tagged.pending = Some(SkodarFrameInputs { _copies: inputs.copies.clone(), _hudless: hudless });
        }
    }
    let each = if on { count.min(crate::skodar::generating()) } else { 0 };
    let index = Generator::Skodar.index();
    if !on && count > 0 && inputs.is_some() {
        FAILED[index].fetch_add(1, Relaxed);
    }
    let before = GENERATED_EACH.swap(each, Relaxed);
    RUNNING.store(if each > 0 { index as u32 + 1 } else { 0 }, Relaxed);
    if before != each {
        tracing::info!(generated_each = each, streamline_on = on, "Skodar frame generation: {each} generated to each frame of the title");
    }
    false
}

/// Record Streamline's input-completion token for exactly the textures
/// tagged for this present. Without a token, use the donor's four-frame
/// rotation as a fallback, still respecting a recorded list's references.
pub(crate) fn skodar_presented(swap_chain: &IDXGISwapChain3, success: bool) {
    if !skodar_asked() {
        return;
    }
    let completion = success.then(|| crate::skodar::presented(swap_chain)).flatten().and_then(|(generated, completion)| {
        GENERATED[Generator::Skodar.index()].fetch_add(u64::from(generated), Relaxed);
        completion
    });
    let mut inputs = held(&SKODAR_INPUTS);
    inputs.present += 1;
    let present = inputs.present;
    if let Some(tagged) = inputs.pending.take() {
        inputs.tagged.push(TaggedInputs { _inputs: tagged, completion, present });
    }
    inputs.tagged.retain(|i| match &i.completion {
        Some(completion) => !completion.finished(),
        None => present - i.present < COPY_SETS as u64 - 1,
    });
}

/// CNF larp / larp-frontier's Streamline watchdog. Both Streamline paths
/// use this: suppression outside the foreground is intentional.
#[derive(Default)]
pub(crate) struct StreamlineRecovery {
    single: u32,
    tries: u32,
    next_try: Option<Instant>,
}

impl StreamlineRecovery {
    pub(crate) const fn new() -> Self {
        Self { single: 0, tries: 0, next_try: None }
    }

    pub(crate) fn retry(&mut self, swap_chain: &IDXGISwapChain3, presented: u32, status: u32) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetForegroundWindow};
        if presented > 1 {
            *self = Self::default();
            return false;
        }
        // SAFETY: live swap chain and plain Win32 window queries.
        let foreground = unsafe { swap_chain.GetHwnd().is_ok_and(|window| {
            let root = GetAncestor(window, GA_ROOT);
            !root.0.is_null() && root == GetForegroundWindow()
        }) };
        self.single = if foreground && status == 0 { self.single.saturating_add(1) } else { 0 };
        let now = Instant::now();
        if self.single < 90 || self.next_try.is_some_and(|at| now < at) {
            return false;
        }
        self.single = 0;
        self.tries = self.tries.saturating_add(1);
        self.next_try = (self.tries >= 3).then(|| now + Duration::from_secs(30));
        true
    }
}

/// The swap chain's buffers are about to be made again: nothing of ours
/// waits to be shown, and no list of ours that names a buffer still runs.
pub(crate) fn before_resize() {
    crate::skodar::resizing();
    held(&SKODAR_INPUTS).earlier = None;
    if let Some(color) = held(&SKODAR_COLOR).take() {
        color.commands.wait();
    }
    let mut presenting = held(&PRESENTING);
    let Some(p) = presenting.as_mut() else { return };
    DROPPED.fetch_add(p.waiting.len() as u64, Relaxed);
    p.waiting.clear();
    p.anchor = None;
    p.anew = true;
    p.earlier = None;
    p.wait();
}

/// Whether the steps between shown pictures start when the card has made
/// the first generated one (`LARP_FG_PACE_MADE`, on unless `0`) or at the
/// title's present, as before.
fn pace_from_made() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_FG_PACE_MADE").map_or(true, |v| v.trim() != "0"))
}

/// Bounds the measured interval for pacing and the FSR optical-flow input.
fn clamp_step(step: Duration) -> Duration {
    step.clamp(Duration::from_millis(8), Duration::from_millis(67))
}

fn smooth_step(previous: Duration, measured: Duration) -> Duration {
    (clamp_step(previous) * 3 + clamp_step(measured)) / 4
}

/// Maximum fence-wait / schedule-shift budget for `pacer()`'s anchor.
///
/// Bound the wait using the actual deadline of the queued real frame;
/// recovery uses shorter steps than a normal batch.
fn anchor_wait_cap(interval: Duration, last: Duration) -> Duration {
    let slack = interval.saturating_sub(last);
    let margin = Duration::from_millis(1).min(slack / 4);
    slack.saturating_sub(margin)
}

/// The thread that shows the pictures that wait, each at its time.
fn pacer() {
    crate::host::frame_thread();
    let Some(host) = crate::host::host() else { return };
    let mut presenting = held(&PRESENTING);
    loop {
        // The first generated picture not yet made: once the card has made
        // it, the pictures that wait move by the time that took, so that
        // each follows the one before by a whole step. Looked at every half
        // millisecond; the wait and shift are bounded by the real frame's
        // scheduled slack so a late batch doesn't overrun the next interval.
        if let Some(p) = presenting.as_mut()
            && let Some((value, since)) = p.anchor
        {
            // SAFETY: our fence.
            let made = unsafe { p.fence.GetCompletedValue() } >= value;
            let took = since.elapsed();
            let last = p.waiting.back().map_or(p.interval, |(at, _)| at.saturating_duration_since(since));
            let most = anchor_wait_cap(p.interval, last);
            if made || took >= most {
                p.anchor = None;
                anchor_deadlines(&mut p.waiting, since, took.min(most));
            } else {
                presenting = WAITING
                    .wait_timeout(presenting, Duration::from_micros(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
        }
        let due = presenting.as_ref().and_then(|p| p.waiting.front().map(|(at, _)| *at));
        presenting = match due {
            None => WAITING.wait(presenting).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let now = Instant::now();
                if at > now {
                    let left = at - now;
                    const SPIN_LEAD: Duration = Duration::from_micros(250);
                    if left > SPIN_LEAD {
                        WAITING.wait_timeout(presenting, left - SPIN_LEAD).unwrap_or_else(|e| e.into_inner()).0
                    } else {
                        drop(presenting);
                        while Instant::now() < at {
                            std::hint::spin_loop();
                        }
                        // The producer may have changed the queue while we spun.
                        held(&PRESENTING)
                    }
                } else {
                    if let Some(p) = presenting.as_mut()
                        && let Some((shown, skipped)) = take_due(&mut p.waiting, now)
                    {
                        if skipped != 0 { DROPPED.fetch_add(skipped, Relaxed); }
                        let _zone = larp_tracy::zone!("frame generation: show a waiting picture");
                        p.show(host, shown);
                    }
                    presenting
                }
            }
        };
    }
}

/// The report's line (diagnostics builds): what was counted since the last;
/// none for a stretch it was off all through.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let seconds = held(&LAST).replace(Instant::now()).map_or(0.0, |last| last.elapsed().as_secs_f64());
    if generated_each() == 0 && TITLE_FRAMES.load(Relaxed) == 0 {
        return;
    }
    let take = |v: &AtomicU64| v.swap(0, Relaxed) as f64;
    let per_second = |v: f64| if seconds > 0.0 { v / seconds } else { 0.0 };
    let [dlss, fsr, mvfg, ditto, skodar] = Generator::ALL.map(|g| g.index());
    for (name, index) in [("MVFG", mvfg), ("DittoSR", ditto)] {
        tracing::debug!(
            "  frame generation by {name}: per second {:.1} frames generated; per frame of the title {:.2} failed; \
             since the start {} contexts made",
            per_second(take(&GENERATED[index])),
            take(&FAILED[index]) / frames,
            FEATURES[index].load(Relaxed),
        );
    }
    if skodar_asked() {
        tracing::debug!(
            "  Skodar (Streamline): per second {:.1} generated frames presented, per frame of the title {:.2} failures",
            per_second(take(&GENERATED[skodar])),
            take(&FAILED[skodar]) / frames,
        );
    }
    let (presented, title) = (take(&PRESENTED), take(&TITLE_FRAMES));
    tracing::debug!(
        "  frame generation {}: per second {:.1} frames generated by DLSS and {:.1} by FSR, {:.1} presented by \
         it, {:.1} of the title's frames; per frame of the title {:.2} input copies, {:.2} presented as they are \
         for no submitted dispatch, {:.2} for no camera, {:.2} read back at once, {:.2} failed with DLSS and \
         {:.2} with FSR (generation, feature or list), {:.2} resets, {:.2} of its own pictures shown late (the \
         next frame was there), {:.2} generated pictures let go; {} inputs of lists never submitted; since the \
         start {} DLSS features and {} FSR contexts made, {} input copy pairs",
        match (running(), generated_each()) {
            (Some(generator), n) if n != 0 => format!("{} {}x", generator.name(), n + 1),
            _ => "off".to_owned(),
        },
        per_second(take(&GENERATED[dlss])),
        per_second(take(&GENERATED[fsr])),
        per_second(presented),
        per_second(title),
        take(&COPIED) / frames,
        take(&NO_INPUTS) / frames,
        take(&NO_CAMERA) / frames,
        take(&STEPPED_ASIDE) / frames,
        take(&FAILED[dlss]) / frames,
        take(&FAILED[fsr]) / frames,
        take(&RESETS) / frames,
        take(&LATE) / frames,
        take(&DROPPED) / frames,
        UNSUBMITTED.swap(0, Relaxed),
        FEATURES[dlss].load(Relaxed),
        FEATURES[fsr].load(Relaxed),
        COPIES_MADE.load(Relaxed),
    );
}


/// The frames asked to be generated to each of the title's (0 off, up to
/// three), for Streamline's frame generation (`crate::slfg`), which says
/// itself what the card gives.
pub(crate) fn asked_count() -> u32 {
    asked()
}

/// A frame's inputs for Streamline's frame generation: the copies of its
/// depth and motion vectors and what its constants are made of.
pub(crate) struct ForStreamline {
    pub depth: ID3D12Resource,
    pub vectors: ID3D12Resource,
    pub render: [u32; 2],
    pub vectors_size: [u32; 2],
    projection: StreamlineProjection,
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    reset: bool,
    depth_inverted: bool,
    vectors_jittered: bool,
    /// Held until a later present (the copies the tags name).
    pub keep: Box<dyn std::any::Any + Send>,
}

struct StreamlineProjection {
    to_clip: [[f32; 4]; 4],
    from_clip: [[f32; 4]; 4],
    near: f32,
    far: f32,
    fov: f32,
    aspect: f32,
}

impl StreamlineProjection {
    fn new(planes: [f32; 2], fov: f32, render: [u32; 2], depth_inverted: bool) -> Option<Self> {
        const FAR_LIMIT: f32 = 1e30;
        // The title can list the two planes in reverse order. Keep the
        // far-plane constant finite when the projection extends to infinity.
        let near = planes[0].min(planes[1]);
        let far = planes[0].max(planes[1]);
        if planes.iter().any(|plane| plane.is_nan())
            || !(0.0 < near && near < far.min(FAR_LIMIT) && 0.01 < fov && fov < 3.1)
            || render.contains(&0)
        {
            return None;
        }
        // Left-handed perspective in Streamline's row-vector layout.
        // Keep intermediate calculations in f64 for close or large planes.
        let aspect = f64::from(render[0]) / f64::from(render[1]);
        let y = 1.0 / (f64::from(fov) * 0.5).tan();
        let x = y / aspect;
        let (n, f) = (f64::from(near), f64::from(far));
        let (a, b) = match (far >= FAR_LIMIT, depth_inverted) {
            (false, false) => (f / (f - n), -n * f / (f - n)),
            (false, true) => (-n / (f - n), n * f / (f - n)),
            (true, false) => (1.0, -n),
            (true, true) => (0.0, n),
        };
        let to_clip = single(&[[x, 0.0, 0.0, 0.0], [0.0, y, 0.0, 0.0], [0.0, 0.0, a, 1.0], [0.0, 0.0, b, 0.0]]);
        let from_clip = single(&[[1.0 / x, 0.0, 0.0, 0.0], [0.0, 1.0 / y, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, 1.0, -a / b]]);
        if !to_clip.iter().chain(&from_clip).flatten().all(|v| v.is_finite()) {
            return None;
        }
        Some(Self { to_clip, from_clip, near, far: far.min(FAR_LIMIT), fov, aspect: aspect as f32 })
    }
}

#[cfg(test)]
#[test]
fn streamline_projection_maps_depth_and_inverts_clip_space() {
    let near = 0.2;
    for far in [900.0, f32::INFINITY, f32::MAX] {
        for inverted in [false, true] {
            let planes = if inverted { [far, near] } else { [near, far] };
            let projection = StreamlineProjection::new(planes, 1.0, [2560, 1080], inverted).unwrap();
            let m = projection.to_clip;
            let depth = |z: f32| m[2][2] + m[3][2] / z;
            let near_depth = if inverted { 1.0 } else { 0.0 };
            assert!((depth(near) - near_depth).abs() < 1e-6);
            assert!((depth(far) - (1.0 - near_depth)).abs() < 1e-6);
            assert!((m[1][1] / m[0][0] - 2560.0 / 1080.0).abs() < 1e-6);
            assert!(projection.far.is_finite());

            let to_double = |m: [[f32; 4]; 4]| m.map(|row| row.map(f64::from));
            let round_trip = mul(&to_double(m), &to_double(projection.from_clip));
            for (i, row) in round_trip.iter().enumerate() {
                for (j, value) in row.iter().enumerate() {
                    assert!((value - f64::from(i == j)).abs() < 1e-6);
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn streamline_projection_rejects_invalid_inputs() {
    for planes in [[f32::NAN, 20.0], [1.0, f32::NAN], [1.0, 1.0], [0.0, 20.0], [f32::INFINITY; 2]] {
        assert!(StreamlineProjection::new(planes, 1.0, [1280, 720], true).is_none());
    }
    assert!(StreamlineProjection::new([1.0, 20.0], f32::INFINITY, [1280, 720], true).is_none());
    assert!(StreamlineProjection::new([1.0, 20.0], 1.0, [0, 720], true).is_none());
}

/// The inputs of the frame last submitted, taken (each frame's once), for
/// Streamline's frame generation. Consume the frame even with generation off.
pub(crate) fn for_streamline(enabled: bool) -> Option<ForStreamline> {
    static SL_CAMERA_EARLIER: Mutex<Option<View>> = Mutex::new(None);
    let inputs = held(&SUBMITTED).take()?;
    if !enabled {
        *held(&SL_CAMERA_EARLIER) = None;
        return None;
    }
    for (size, (width, height, _)) in [inputs.render, inputs.vectors_size].into_iter().zip(inputs.copies.made_for) {
        if size.contains(&0) || u64::from(size[0]) > width || size[1] > height {
            return None;
        }
    }
    if !inputs.jitter.iter().chain(&inputs.vectors_scale).all(|v| v.is_finite()) {
        return None;
    }
    let Some(projection) = StreamlineProjection::new(inputs.planes, inputs.fov, inputs.render, inputs.depth_inverted) else {
        NO_CAMERA.fetch_add(1, Relaxed);
        return None;
    };
    let view = inputs.camera.as_ref().and_then(|c| View::of(c, &inputs));
    let mut earlier_slot = held(&SL_CAMERA_EARLIER);
    let cut = match (&view, earlier_slot.as_ref()) {
        (Some(v), Some(e)) => v.is_camera_cut(e),
        _ => false,
    };
    *earlier_slot = view;
    drop(earlier_slot);
    TITLE_FRAMES.fetch_add(1, Relaxed);
    Some(ForStreamline {
        depth: inputs.copies.depth.clone(),
        vectors: inputs.copies.vectors.clone(),
        render: inputs.render,
        vectors_size: inputs.vectors_size,
        projection,
        jitter: inputs.jitter,
        vectors_scale: inputs.vectors_scale,
        reset: inputs.reset || cut,
        depth_inverted: inputs.depth_inverted,
        vectors_jittered: inputs.vectors_jittered,
        keep: Box::new(inputs.copies.clone()),
    })
}

impl ForStreamline {
    /// Leave camera motion to the title's vectors, as in Darner. Using the
    /// title's clip-to-clip transforms here produced ghosting on object edges.
    pub(crate) fn constants(&self, reset_history: bool) -> crate::slfg::abi::Constants {
        use crate::slfg::abi;
        let scale = |v: f32| if v == 0.0 { 1.0 } else { v };
        let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        abi::Constants {
            base: abi::BaseStructure::new(abi::CONSTANTS, 2),
            camera_view_to_clip: self.projection.to_clip,
            clip_to_camera_view: self.projection.from_clip,
            clip_to_lens_clip: identity,
            clip_to_prev_clip: identity,
            prev_clip_to_clip: identity,
            jitter_offset: self.jitter,
            mvec_scale: [0, 1].map(|i| scale(self.vectors_scale[i]) / self.vectors_size[i] as f32),
            camera_pinhole_offset: [0.0, 0.0],
            camera_pos: [0.0, 0.0, 0.0],
            camera_up: [0.0, 1.0, 0.0],
            camera_right: [1.0, 0.0, 0.0],
            camera_fwd: [0.0, 0.0, 1.0],
            camera_near: self.projection.near,
            camera_far: self.projection.far,
            camera_fov: self.projection.fov,
            camera_aspect_ratio: self.projection.aspect,
            motion_vectors_invalid_value: 0.0,
            depth_inverted: abi::boolean(self.depth_inverted),
            camera_motion_included: abi::TRUE,
            motion_vectors_3d: abi::FALSE,
            reset: abi::boolean(self.reset || reset_history),
            orthographic_projection: abi::FALSE,
            motion_vectors_dilated: abi::FALSE,
            motion_vectors_jittered: abi::boolean(self.vectors_jittered),
            min_relative_linear_depth_object_separation: 40.0,
        }
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::{Duration, Instant, Shown, VecDeque, anchor_deadlines, anchor_wait_cap, clamp_step, schedule_pictures, take_due};

    #[test]
    fn clamp_step_bounds_low_fps_and_spikes() {
        assert_eq!(clamp_step(Duration::from_millis(1)), Duration::from_millis(8));
        assert_eq!(clamp_step(Duration::from_micros(33_333)), Duration::from_micros(33_333));
        assert_eq!(clamp_step(Duration::from_micros(66_667)), Duration::from_micros(66_667));
        assert_eq!(clamp_step(Duration::from_millis(250)), Duration::from_millis(67));
        assert_eq!(
            super::smooth_step(Duration::from_millis(24), Duration::from_millis(40)),
            Duration::from_millis(28)
        );
    }

    #[test]
    fn anchor_wait_cap_keeps_kept_before_next_present() {
        // 15 FPS (~66.7 ms), 30 FPS (~33.3 ms), 60 FPS (~16.7 ms), and clamped 160 ms.
        for interval in [
            Duration::from_micros(16_667),
            Duration::from_micros(33_333),
            Duration::from_micros(66_667),
            Duration::from_millis(160),
        ] {
            for each in 1..=3 {
                let step = interval / (each + 1);
                let last = step * each;
                let cap = anchor_wait_cap(interval, last);
                let kept_at = last + cap;
                assert!(
                    kept_at < interval,
                    "each={each} interval={interval:?}: kept_at={kept_at:?} must stay < interval"
                );
                assert!(cap > Duration::ZERO, "each={each} interval={interval:?}: cap must be positive");
            }
        }
        // Verify concrete 2x caps at 15 FPS and 30 FPS (slot - 1 ms margin).
        assert_eq!(anchor_wait_cap(Duration::from_millis(66), Duration::from_millis(33)), Duration::from_millis(32));
        assert_eq!(anchor_wait_cap(Duration::from_millis(34), Duration::from_millis(17)), Duration::from_millis(16));
        // At 4x (each=3), cap stays below 1/4 interval so 4x never overflows the next present.
        assert_eq!(anchor_wait_cap(Duration::from_millis(64), Duration::from_millis(48)), Duration::from_millis(15));
    }

    #[test]
    fn catch_up_reserves_time_before_the_next_title_frame() {
        let now = Instant::now();
        let interval = Duration::from_micros(33_333);
        for each in 1..=3 {
            let mut waiting = VecDeque::new();
            schedule_pictures(&mut waiting, now, interval, each, true);
            assert_eq!(waiting.len(), each as usize + 1);
            assert!(waiting.front().unwrap().0 > now);
            let last = waiting.back().unwrap().0;
            let shift = anchor_wait_cap(interval, last - now);
            anchor_deadlines(&mut waiting, now, shift);
            assert_eq!(waiting.back().unwrap().0, last);
            assert!(last < now + interval);
            for index in 0..each {
                let due = waiting.front().unwrap().0;
                assert!(take_due(&mut waiting, due) == Some((Shown::Generated(index as usize), 0)));
            }
            assert!(take_due(&mut waiting, last) == Some((Shown::Kept, 0)));
            assert!(waiting.is_empty());
        }
    }

    #[test]
    fn camera_cut_detects_teleports_snaps_and_fov_jumps() {
        use super::{Camera, View};
        let make = |pos: [f32; 3], yaw_rad: f32, fov_deg: f32| {
            let (s, c) = yaw_rad.sin_cos();
            let cam = Camera {
                matrix: [
                    [c, 0.0, s, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [-s, 0.0, c, 0.0],
                    [pos[0], pos[1], pos[2], 1.0],
                ],
                near: 0.1,
                far: 1000.0,
                fov_degrees: fov_deg,
                aspect: 16.0 / 9.0,
            };
            View::of_parts(&cam, [0.1, 1000.0], fov_deg.to_radians(), false).unwrap()
        };

        let base = make([0.0, 0.0, 0.0], 0.0, 60.0);
        // Fast driving: 7 m translation + 10 deg turn must NOT trigger reset.
        let driving = make([0.0, 0.0, 7.0], 10.0_f32.to_radians(), 60.0);
        assert!(!driving.is_camera_cut(&base));
        // 90 deg angle snap triggers reset.
        let snap90 = make([0.0, 0.0, 1.0], 90.0_f32.to_radians(), 60.0);
        assert!(snap90.is_camera_cut(&base));
        // 25 m teleport triggers reset.
        let teleport = make([25.0, 0.0, 0.0], 0.0, 60.0);
        assert!(teleport.is_camera_cut(&base));
        // 5 m + 40 deg cut triggers reset.
        let nearby_cut = make([5.0, 0.0, 0.0], 40.0_f32.to_radians(), 60.0);
        assert!(nearby_cut.is_camera_cut(&base));
        // 20 deg FOV snap triggers reset.
        let fov_jump = make([0.0, 0.0, 0.5], 0.0, 40.0);
        assert!(fov_jump.is_camera_cut(&base));
    }
}
