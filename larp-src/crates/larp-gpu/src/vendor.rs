//! The host card's maker, and what the layer does differently by it
//! (`docs/vendor-support.md`). Decided once, when the host device is made
//! ([`at_device`], before Streamline and before the first translation):
//!
//! - NVIDIA only: DLSS, DLSS Ray Reconstruction, DLSS frame generation,
//!   Streamline, Reflex and the driver profile ([`nvidia_only`]). On another
//!   card the upscaler and the frame generator fall back to AMD's FSR
//!   (`crate::dlss`, `crate::dlssfg`), whatever the settings say.
//! - Wave size: the console's wave64 compute programs run as they are on a
//!   card whose waves reach 64 lanes (AMD), in 32-lane forms elsewhere
//!   (NVIDIA, Intel). `LARP_HOST_MAX_WAVE=32` asks for the 32-lane forms on
//!   AMD too, for comparing ([`effective_max_wave`]).
//! - AMD only: the translator's switches for AMD's shader compiler
//!   (`larp_shader::emit::set_host_vendor`).
//!
//! Under Wine the card's maker is what vkd3d-proton says, which may hide an
//! NVIDIA card as AMD's: there [`nvidia_only`] lets everything be tried, as
//! before, and the translator's AMD switches stay off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

pub const NVIDIA: u32 = 0x10DE;
pub const AMD: u32 = 0x1002;
pub const INTEL: u32 = 0x8086;

/// The host card's PCI vendor id; 0 until the device is made or where it
/// cannot be asked.
static VENDOR: AtomicU32 = AtomicU32::new(0);
/// The line [`at_device`] wrote.
static LINE: OnceLock<String> = OnceLock::new();

/// The maker's name for vendor id `id`.
pub fn name(id: u32) -> &'static str {
    match id {
        NVIDIA => "NVIDIA",
        AMD => "AMD",
        INTEL => "Intel",
        0x1414 => "Microsoft (software)",
        0 => "unknown",
        _ => "other",
    }
}

/// The host card's PCI vendor id (0: not known).
pub fn vendor() -> u32 {
    VENDOR.load(Relaxed)
}

/// Ok where NVIDIA's features may be tried: an NVIDIA card, a card not
/// known, or any card under Wine (module comment); else why not.
pub(crate) fn nvidia_only() -> Result<(), String> {
    nvidia_only_for(vendor(), crate::host::on_wine())
}

fn nvidia_only_for(vendor: u32, wine: bool) -> Result<(), String> {
    if wine || vendor == 0 || vendor == NVIDIA {
        Ok(())
    } else {
        Err(format!("the host card is {}'s, not NVIDIA's", name(vendor)))
    }
}

/// The widest wave the translations are made for: the card's own
/// `WaveLaneCountMax`, or what `LARP_HOST_MAX_WAVE` asks where the card can
/// run it (a power of two within its range; 32 on AMD gives the 32-lane
/// forms NVIDIA and Intel get).
fn effective_max_wave(min: u32, max: u32, asked: Option<&str>) -> u32 {
    asked
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&w| w.is_power_of_two() && (min..=max).contains(&w))
        .unwrap_or(max)
}

/// The driver's version as its maker shows it: NVIDIA's as `572.42`,
/// others' as Windows' four numbers.
fn driver_text(vendor: u32, umd: u64) -> String {
    let [a, b, c, d] = [48, 32, 16, 0].map(|s| (umd >> s) as u16);
    if vendor == NVIDIA {
        let n = u32::from(c % 10) * 10_000 + u32::from(d);
        format!("{}.{:02}", n / 100, n % 100)
    } else {
        format!("{a}.{b}.{c}.{d}")
    }
}

/// What the layer does differently on a card of `vendor`, for the line.
fn plan(vendor: u32, native_wave64: bool) -> String {
    let nvidia = vendor == NVIDIA || vendor == 0;
    let mut said = vec![if nvidia {
        "upscaler DLSS where the driver has it, else FSR; DLSS-RR, DLSS-FG, Reflex, driver profile where present"
    } else {
        "upscaler and frame generation FSR (DLSS, DLSS-RR, DLSS-FG, Streamline, Reflex, driver profile: NVIDIA only)"
    }];
    said.push(if native_wave64 { "console wave64 compute at wave64" } else { "console wave64 compute in 32-lane forms" });
    if vendor == AMD {
        said.push("AMD shader switches on unless 0 (LARP_LOOP_EXIT, LARP_JOIN_EDGES, LARP_MAD64_CARRY_DWORDS, LARP_BVH_FENCES)");
    }
    said.join("; ")
}

/// The host device is made: finds its card's maker and features, tells the
/// translator its vendor and wave size, and says it all in one line (the
/// log, and [`line`] for the start's output).
pub(crate) fn at_device(device: &ID3D12Device) {
    // SAFETY: plain factory and adapter queries.
    let adapter = unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .ok()
    };
    // SAFETY: as above.
    let desc = adapter.as_ref().and_then(|a| unsafe { a.GetDesc1() }.ok()).unwrap_or_default();
    // SAFETY: the driver package version (as `host::windows_pipeline_identity` asks it).
    let umd = adapter.as_ref().and_then(|a| unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()).unwrap_or(0) as u64;
    VENDOR.store(desc.VendorId, Relaxed);
    larp_shader::emit::set_host_vendor(desc.VendorId);
    // NVIDIA's graphics stages read user data at rows the driver cannot know
    // (`larp_shader::emit::USER_ZERO`), whichever way the device was chosen.
    larp_shader::emit::set_host_nvidia(desc.VendorId == NVIDIA);

    // The features, from the one query of `crate::hostcaps` (less what LARP_PRETEND_GPU hides).
    let caps = crate::hostcaps::of(device);
    let asked = std::env::var("LARP_HOST_MAX_WAVE").ok();
    let wave = effective_max_wave(caps.waves.0, caps.waves.1, asked.as_deref());
    larp_shader::emit::set_host_max_wave(wave);
    // The narrowest wave: where every wave has one size, the retry after a refusal leaves the
    // wave-size pin out (`crate::pipeline::host`).
    larp_shader::emit::set_host_min_wave(caps.waves.0);
    let card = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
    let sm = caps.shader_model;
    let line = format!(
        "{} {card} (vendor {:#06x}, device {:#06x}), driver {}; SM {}.{}, waves {}-{} lanes{}, mesh shaders {}, ray \
         tracing tier {}.{}, int64 ops {}, GPU upload heaps (ReBAR) {}, {} MiB own memory; {}",
        name(desc.VendorId),
        desc.VendorId,
        desc.DeviceId,
        driver_text(desc.VendorId, umd),
        sm >> 4,
        sm & 0xf,
        caps.waves.0,
        caps.waves.1,
        if wave == caps.waves.1 { String::new() } else { format!(" (made for {wave}: LARP_HOST_MAX_WAVE)") },
        if caps.mesh { "yes" } else { "no" },
        caps.rt_tier / 10,
        caps.rt_tier % 10,
        if caps.int64 { "yes" } else { "no" },
        if caps.upload_heaps { "yes" } else { "no" },
        desc.DedicatedVideoMemory >> 20,
        plan(desc.VendorId, wave >= 64),
    );
    let missing = caps.missing();
    let line = if missing.is_empty() {
        format!("{line}; has every device feature the translations use")
    } else {
        format!("{line}; lacks {}", missing.join(", "))
    };
    tracing::info!("host GPU: {line}");
    caps.warn_missing();
    let _ = LINE.set(line);
}

/// The host card's line (module comment), making the host device first;
/// `None` without one.
pub fn line() -> Option<&'static str> {
    crate::host::host()?;
    LINE.get().map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_features_only_on_nvidia_or_unknown_or_wine() {
        assert!(nvidia_only_for(NVIDIA, false).is_ok());
        assert!(nvidia_only_for(0, false).is_ok());
        assert!(nvidia_only_for(AMD, true).is_ok());
        assert_eq!(nvidia_only_for(AMD, false).unwrap_err(), "the host card is AMD's, not NVIDIA's");
        assert!(nvidia_only_for(INTEL, false).is_err());
    }

    #[test]
    fn the_wave_override_takes_what_the_card_runs() {
        // AMD RDNA: 32..64; NVIDIA 32..32; Intel Arc 8..32 (or 16..32).
        assert_eq!(effective_max_wave(32, 64, None), 64);
        assert_eq!(effective_max_wave(32, 64, Some(" 32 ")), 32);
        assert_eq!(effective_max_wave(32, 32, Some("64")), 32);
        assert_eq!(effective_max_wave(8, 32, Some("16")), 16);
        assert_eq!(effective_max_wave(32, 64, Some("48")), 64);
        assert_eq!(effective_max_wave(32, 64, Some("x")), 64);
    }

    #[test]
    fn driver_versions_read_as_their_maker_shows_them() {
        let umd = |a: u64, b: u64, c: u64, d: u64| a << 48 | b << 32 | c << 16 | d;
        assert_eq!(driver_text(NVIDIA, umd(32, 0, 15, 7242)), "572.42");
        assert_eq!(driver_text(NVIDIA, umd(32, 0, 16, 1742)), "617.42");
        assert_eq!(driver_text(AMD, umd(32, 0, 21025, 1)), "32.0.21025.1");
    }

    #[test]
    fn the_plan_names_the_vendors_paths() {
        assert!(plan(NVIDIA, false).starts_with("upscaler DLSS"));
        assert!(plan(NVIDIA, false).contains("32-lane forms"));
        let amd = plan(AMD, true);
        assert!(amd.contains("FSR") && amd.contains("at wave64") && amd.contains("LARP_LOOP_EXIT"));
        let intel = plan(INTEL, false);
        assert!(intel.contains("NVIDIA only") && !intel.contains("LARP_LOOP_EXIT"));
    }
}
