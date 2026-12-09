//! Sends depth-occluded world indicators to a layer with display coordinates.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
use windows::core::{GUID, IUnknown, Interface};

use crate::host::{Host, HostList};
use crate::pipeline::host::HostPipeline;

const LAYER: GUID = GUID::from_u128(0x9dc9c22f_565d_462f_ae00_604bb7bc8078);
const LEGACY_CANVAS: (i32, i32) = (3840, 2160);

// Scaleform DepthStencilOccluded pixel shaders in the Series X retail archive.
const OCCLUDED: &[&str] = &[
    "02a551986643d643",
    "0325cbdca3616333",
    "0a1799fb7d5da783",
    "0c1ed8d60b672368",
    "1579833b3d76cfb1",
    "22a3172d91443114",
    "28d4900c27d2de27",
    "2d9141a07a8f723a",
    "31d22c188183d6ca",
    "330b995018b05057",
    "39c15d2acf2d7bf1",
    "3ae2b1fe4945806d",
    "3e6dbba2c681838e",
    "4dd579164f78d9cb",
    "50b8012397f92085",
    "50f8b89c712e6aaa",
    "5280f1691027080a",
    "574c51af38ebc30f",
    "5df75167fc24daee",
    "5e5baa656e633353",
    "60f856f099347bf4",
    "637a823c9b9d7491",
    "675560db98e61347",
    "6e74c21c8f9156b8",
    "70de2bb0a5f7c443",
    "76d50eb2f6799aca",
    "7e5e4dd7cf82c937",
    "823fbfe25f32d01b",
    "8c708b3de86ea044",
    "91cbe89832eb575b",
    "97cb076e6ab60f6b",
    "9ac8c3ec84112320",
    "9b41ddf32d55a240",
    "9b889b7e5c40f0d3",
    "9d1d08c117ad0330",
    "a38a40eda87f3473",
    "ab3256599c8c7b7a",
    "ae0edc50abb259a9",
    "aee9e38b668df166",
    "b6d73bedf7bf7f0c",
    "bcb46c80dba24918",
    "bf7d126b2e0ae095",
    "c1f20fa939968895",
    "c4332f96c61df29d",
    "c45bafda4202205a",
    "c82fca24156f21bb",
    "c944dea8b658e62f",
    "c9f676d7c03fdba0",
    "ce80143ca1b0fea3",
    "d0e20608fa65e943",
    "d490f7b83d98034f",
    "d536eebf10f8404a",
    "d8b5a069aeb6f34a",
    "d93768376f4eefaf",
    "defe36ec41cc5f3b",
    "dfcb7f2adc8c76b6",
    "e2dd1c1d58b90f97",
    "e41a34f8d487806a",
    "eefbfdb9a7a38da0",
    "f5a8464359fd0297",
    "fbe513516e50cbe5",
    "fde6e72388b080ba",
    "fe0c1af484195ea0",
    "ff8feae806a74299",
];

pub(crate) fn canvas_size() -> (i32, i32) {
    crate::hud_layout::active_virtual_size()
        .map_or(LEGACY_CANVAS, |(w, h)| (w as i32, h as i32))
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("LARP_WORLD_MARKERS").is_none_or(|v| v != "0")) {
        return false;
    }
    larp_core::NATIVE_OUTPUT
        .get()
        .is_some_and(|&(w, h)| h > 0 && u64::from(w) * 9 > u64::from(h) * 16)
}

/// The constant buffer slot and size in which a retail Scaleform pixel shader receives its 2D transform.
pub(crate) fn transform_constant(pixel: &str) -> Option<(u64, u32)> {
    match pixel {
        "91cbe89832eb575b" => Some((96, 96)),
        "e370f602fa0db9b2" => Some((0, 1536)),
        "02c6cf86ca283ce1" => Some((0, 64)),
        "a1f23b1756077215" => Some((64, 96)),
        "fb0b42420f99e5e7" => Some((32, 64)),
        _ => None,
    }
}

fn scale() -> f32 {
    larp_core::NATIVE_OUTPUT.get().map_or(1.0, |&(w, h)| {
        (16.0 * h as f32 / (9.0 * w as f32)).min(1.0)
    })
}

pub(crate) fn draws_marker(pipeline: &HostPipeline) -> bool {
    pipeline
        .stages
        .iter()
        .any(|stage| OCCLUDED.binary_search(&stage.shader.hash.as_str()).is_ok())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptBatch {
    Marker,
    Glyphs,
    Shape,
}

impl PromptBatch {
    pub(crate) fn binding(pipeline: &HostPipeline) -> Option<(Self, u64, u32)> {
        let mut vertex = "";
        let mut pixel = "";
        for stage in &pipeline.stages {
            let hash = stage.shader.hash.as_str();
            match hash {
                "223f27deecba7ecc" | "d166c341988178de" | "571fe570756bc393" => vertex = hash,
                "91cbe89832eb575b" | "e370f602fa0db9b2" | "02c6cf86ca283ce1" => pixel = hash,
                _ => {}
            }
        }
        let batch = match (vertex, pixel) {
            ("223f27deecba7ecc", "91cbe89832eb575b") => Self::Marker,
            ("d166c341988178de", "e370f602fa0db9b2") => Self::Glyphs,
            ("571fe570756bc393", "02c6cf86ca283ce1") => Self::Shape,
            _ => return None,
        };
        let (slot, bytes) = transform_constant(pixel)?;
        Some((batch, slot, bytes))
    }
}

/// The 2D button starts at a fixed canvas offset in pixels from the coloured world sprite, matched within a
/// quarter pixel.
const BUTTON_OFFSET: [f32; 2] = [76.17, 1.12];
const BUTTON_SLACK: f32 = 0.25;

#[derive(Clone, Copy)]
pub(crate) enum ProjectedPrompt {
    Marker([f32; 2]),
    Caption { marker_x: f32, button: [f32; 2] },
}

impl ProjectedPrompt {
    pub(crate) fn advance(
        previous: Option<Self>,
        batch: PromptBatch,
        origin: [f32; 2],
        canvas: (i32, i32),
    ) -> Option<(Self, Option<f32>)> {
        if !origin.iter().all(|value| value.is_finite()) {
            return None;
        }
        if batch == PromptBatch::Marker {
            return Some((Self::Marker(origin), None));
        }
        let half_width = canvas.0 as f32 / 2.0;
        let half_height = canvas.1 as f32 / 2.0;
        let (marker_x, button) = match previous? {
            Self::Marker(marker) if batch == PromptBatch::Glyphs => {
                let dx = (marker[0] - origin[0]) * half_width;
                let dy = (origin[1] - marker[1]) * half_height;
                if (dx - BUTTON_OFFSET[0]).abs() > BUTTON_SLACK
                    || (dy - BUTTON_OFFSET[1]).abs() > BUTTON_SLACK
                {
                    return None;
                }
                (marker[0], origin)
            }
            // The glyphs and inline shapes share a baseline with the button.
            Self::Caption { marker_x, button }
                if origin[0] >= button[0]
                    && ((origin[1] - button[1]) * half_height).abs() <= 1.0 =>
            {
                (marker_x, button)
            }
            _ => return None,
        };
        Some((Self::Caption { marker_x, button }, Some(marker_x)))
    }
}

pub(crate) fn anchor_constant<'a>(
    mut shaders: impl Iterator<Item = &'a str> + Clone,
) -> Option<(u64, u32, Option<(u64, bool)>)> {
    let pixel = shaders.clone().find(|hash| {
        matches!(
            *hash,
            "1579833b3d76cfb1" | "ab3256599c8c7b7a" | "91cbe89832eb575b"
        )
    });
    // VBatchVertexCxformEAlpha stores the same x transform in its first 64-byte entry.
    shaders.find_map(|hash| match hash {
        "223f27deecba7ecc" => Some((
            24 * 4,
            96,
            (pixel == Some("91cbe89832eb575b")).then_some((32 * 4, false)),
        )),
        "67e814f3c3be6dac" => Some((8 * 4, 96, None)),
        "ea212fca1f658aef" if pixel == Some("1579833b3d76cfb1") => {
            Some((16 * 4, 1536, Some((24 * 4, true))))
        }
        "e2974aa5215d4a7f" if pixel == Some("ab3256599c8c7b7a") => {
            Some((16 * 4, 64, Some((24 * 4, true))))
        }
        _ => None,
    })
}

#[derive(Clone, Copy)]
pub(crate) struct LabelAnchor {
    depth: [u8; 32],
    pub(crate) x: f32,
}

impl LabelAnchor {
    pub(crate) fn for_batch(previous: Option<Self>, depth: [u8; 32], x: f32) -> Self {
        Self::matching(previous, &depth).unwrap_or(Self { depth, x })
    }

    pub(crate) fn matching(previous: Option<Self>, depth: &[u8; 32]) -> Option<Self> {
        // Depth, fade and scene stamp identify consecutive batches of the same label.
        previous.filter(|label| label.depth[..12] == depth[..12])
    }
}

pub(crate) fn fit_sprite(
    viewport: D3D12_VIEWPORT,
    anchor: f32,
    canvas_width: i32,
) -> Option<D3D12_VIEWPORT> {
    fit_sprite_for_display(viewport, anchor, canvas_width, scale())
}

fn fit_sprite_for_display(
    viewport: D3D12_VIEWPORT,
    anchor: f32,
    canvas_width: i32,
    display_scale: f32,
) -> Option<D3D12_VIEWPORT> {
    let canvas_scale = canvas_width as f32 / (viewport.Height * 16.0 / 9.0);
    fit_at(viewport, anchor, (display_scale * canvas_scale).min(1.0))
}

fn fit_at(viewport: D3D12_VIEWPORT, anchor: f32, scale: f32) -> Option<D3D12_VIEWPORT> {
    let width = viewport.Width * scale;
    let x = (anchor + 1.0) * 0.5;
    let left = viewport.TopLeftX + x * (viewport.Width - width);
    // D3D12 viewport bounds still apply to sprites anchored outside the picture.
    (left >= D3D12_VIEWPORT_BOUNDS_MIN as f32 && left + width <= D3D12_VIEWPORT_BOUNDS_MAX as f32)
        .then_some(D3D12_VIEWPORT {
            TopLeftX: left,
            Width: width,
            ..viewport
        })
}

fn canvas(desc: &D3D12_RESOURCE_DESC) -> bool {
    let (width, height) = canvas_size();
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && (desc.Width, desc.Height) == (width as u64, height as u32)
        && desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM
        && desc.MipLevels == 1
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
}

pub(crate) fn layer(overlay: &ID3D12Resource) -> Option<ID3D12Resource> {
    let mut pointer = std::ptr::null_mut::<std::ffi::c_void>();
    let mut size = size_of_val(&pointer) as u32;
    // SAFETY: this key holds an AddRef'd IUnknown and the buffer has pointer size.
    unsafe {
        overlay
            .GetPrivateData(
                &LAYER,
                &mut size,
                Some(std::ptr::from_mut(&mut pointer).cast()),
            )
            .ok()?;
        (!pointer.is_null())
            .then(|| IUnknown::from_raw(pointer))?
            .cast()
            .ok()
    }
}

pub(crate) fn target(host: &Host, overlay: &ID3D12Resource) -> Option<ID3D12Resource> {
    // SAFETY: the overlay is a live render target.
    unsafe {
        let mut desc = overlay.GetDesc();
        if !canvas(&desc) {
            return None;
        }
        if let Some(layer) = layer(overlay) {
            return Some(layer);
        }
        // One failure ends the attempts for the run: retrying a canvas-sized allocation
        // per draw only adds to the failure behind it.
        static GAVE_UP: AtomicBool = AtomicBool::new(false);
        static CREATE: Mutex<()> = Mutex::new(());
        let _create = CREATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(layer) = layer(overlay) {
            return Some(layer);
        }
        if GAVE_UP.load(Ordering::Relaxed) {
            return None;
        }
        desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        match make_layer(host, overlay, &desc) {
            Ok(markers) => {
                tracing::info!("drawing depth-occluded world indicators at display coordinates");
                Some(markers)
            }
            Err(error) => {
                GAVE_UP.store(true, Ordering::Relaxed);
                tracing::warn!(%error, "no world marker layer: world indicators stay in the interface plane");
                None
            }
        }
    }
}

fn make_layer(
    host: &Host,
    overlay: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // Every clear of the layer is to transparent black: the fast-clear value must match it.
    let clear = D3D12_CLEAR_VALUE {
        Format: desc.Format,
        Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0; 4] },
    };
    let mut markers: Option<ID3D12Resource> = None;
    // SAFETY: a valid description, clear value and out pointer.
    unsafe {
        host.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            desc,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            Some(&raw const clear),
            &mut markers,
        )?;
    }
    let markers = markers.ok_or_else(windows::core::Error::empty)?;
    crate::hostmem::committed(crate::hostmem::Pool::Textures, &heap, &markers);
    crate::residency::set_resource(&host.device, &markers, crate::residency::Priority::Critical);
    // Queue the first clear before other recorders can see the target.
    host.initialize_marker_layer(&markers)?;
    // SAFETY: a live overlay keeps its own reference to our resource.
    unsafe { overlay.SetPrivateDataInterface(&LAYER, &markers)? };
    Ok(markers)
}

pub(crate) fn clear(
    host: &Host,
    list: &HostList,
    overlay: &ID3D12Resource,
    rects: Option<&[windows::Win32::Foundation::RECT]>,
) {
    // SAFETY: an open command list and a live render target.
    unsafe {
        if enabled()
            && canvas(&overlay.GetDesc())
            && let Some(markers) = layer(overlay)
        {
            list.keep(&markers);
            list.list
                .ClearRenderTargetView(host.rtv(0, Some(&markers), None), &[0.0; 4], rects);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occluded_hashes_are_sorted_for_binary_search() {
        assert!(OCCLUDED.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn fit_sprite_preserves_width_on_a_proportional_canvas() {
        for (output_width, output_height, canvas_width, canvas_height) in [
            (3440.0, 1440.0, 5160, 2160.0),
            (3840.0, 1080.0, 7680, 2160.0),
            (5120.0, 1440.0, 7680, 2160.0),
            (3440.0, 1440.0, 6880, 2880.0),
        ] {
            let viewport = D3D12_VIEWPORT {
                Width: canvas_width as f32,
                Height: canvas_height,
                MaxDepth: 1.0,
                ..Default::default()
            };
            let display_scale = 16.0 * output_height / (9.0 * output_width);
            for anchor in [-0.8, 0.8] {
                let fitted =
                    fit_sprite_for_display(viewport, anchor, canvas_width, display_scale).unwrap();
                let fraction = (anchor + 1.0) * 0.5;
                let anchor_x = fitted.TopLeftX + fraction * fitted.Width;
                assert!((fitted.Width - viewport.Width).abs() < 0.001);
                assert!((anchor_x - fraction * viewport.Width).abs() < 0.001);
                assert_eq!(fitted.Height, viewport.Height);
            }
        }
    }

    #[test]
    fn narrow_a_sprite_around_its_own_anchor() {
        let original = D3D12_VIEWPORT {
            Width: 3840.0,
            Height: 2160.0,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let pixel =
            |viewport: D3D12_VIEWPORT, x| viewport.TopLeftX + (x + 1.0) * 0.5 * viewport.Width;
        for x in [-0.875, 0.0, 0.625, 0.875] {
            let fit = fit_at(original, x, 0.5).unwrap();
            assert_eq!(fit.Width, 1920.0);
            assert_eq!(fit.Height, original.Height);
            assert_eq!(pixel(fit, x), pixel(original, x));
            assert_eq!(pixel(fit, x + 0.125) - pixel(fit, x), 120.0);
        }
    }

    #[test]
    fn a_flat_world_caption_keeps_its_button_and_glyphs_with_the_marker() {
        let viewport = D3D12_VIEWPORT {
            Width: 3840.0,
            Height: 2160.0,
            ..Default::default()
        };
        let canvas_x =
            |viewport: D3D12_VIEWPORT, x| viewport.TopLeftX + (x + 1.0) * 0.5 * viewport.Width;
        for x in [-0.65, 0.0, 0.65] {
            let marker = [x, 0.2];
            let (pending, unmodified) =
                ProjectedPrompt::advance(None, PromptBatch::Marker, marker, LEGACY_CANVAS).unwrap();
            assert_eq!(unmodified, None);
            let button = [x - 76.17 / 1920.0, marker[1] + 1.12 / 1080.0];
            let (caption, anchor) =
                ProjectedPrompt::advance(Some(pending), PromptBatch::Glyphs, button, LEGACY_CANVAS)
                    .unwrap();
            let text = [button[0] + 0.08, button[1] - 0.0004];
            let (_, text_anchor) =
                ProjectedPrompt::advance(Some(caption), PromptBatch::Shape, text, LEGACY_CANVAS)
                    .unwrap();
            let fitted = fit_at(viewport, anchor.unwrap(), 0.5).unwrap();
            let fitted_text = fit_at(viewport, text_anchor.unwrap(), 0.5).unwrap();
            let centred = D3D12_VIEWPORT {
                TopLeftX: 960.0,
                Width: 1920.0,
                ..viewport
            };
            assert!(
                (canvas_x(fitted, button[0]) - canvas_x(viewport, x) + 76.17 * 0.5).abs() < 0.001
            );
            assert!(
                (canvas_x(fitted_text, text[0]) - canvas_x(fitted, button[0]) - 76.8).abs() < 0.001
            );
            assert!(
                (canvas_x(fitted, button[0]) - canvas_x(centred, button[0]) - 960.0 * x).abs()
                    < 0.001
            );
            assert!(
                ProjectedPrompt::advance(
                    Some(caption),
                    PromptBatch::Glyphs,
                    [0.88, 0.92],
                    LEGACY_CANVAS
                )
                .is_none()
            );
            assert!(
                ProjectedPrompt::advance(
                    Some(pending),
                    PromptBatch::Glyphs,
                    [x, marker[1]],
                    LEGACY_CANVAS
                )
                .is_none()
            );
            assert!(
                ProjectedPrompt::advance(None, PromptBatch::Glyphs, button, LEGACY_CANVAS)
                    .is_none()
            );
        }
    }

    #[test]
    fn a_batched_world_prompt_uses_the_vertex_transform_table() {
        assert_eq!(
            anchor_constant(["ea212fca1f658aef", "1579833b3d76cfb1"].into_iter()),
            Some((64, 1536, Some((96, true)))),
        );
        assert_eq!(
            anchor_constant(["ea212fca1f658aef", "e370f602fa0db9b2"].into_iter()),
            None
        );
    }

    #[test]
    fn overlapping_outline_and_text_use_the_same_label_anchor() {
        assert_eq!(
            anchor_constant(["e2974aa5215d4a7f", "ab3256599c8c7b7a"].into_iter()),
            Some((64, 64, Some((96, true)))),
        );
        let depth = [0x36; 32];
        let cap = LabelAnchor::for_batch(None, depth, -0.37);
        let outline = LabelAnchor::for_batch(Some(cap), depth, -0.29);
        let mut text_depth = depth;
        text_depth[12..].fill(0x52);
        let text = LabelAnchor::for_batch(Some(outline), text_depth, -0.32);
        assert_eq!([cap.x, outline.x, text.x], [-0.37; 3]);
        let next = LabelAnchor::for_batch(Some(text), [0x73; 32], 0.45);
        assert_eq!(next.x, 0.45);
    }

    #[test]
    fn label_icons_share_the_caption_anchor_and_standalone_icons_do_not() {
        assert_eq!(
            anchor_constant(["223f27deecba7ecc", "91cbe89832eb575b"].into_iter()),
            Some((96, 96, Some((128, false)))),
        );
        let depth = [0x36; 32];
        let cap = LabelAnchor::for_batch(None, depth, -0.37);
        assert_eq!(
            LabelAnchor::matching(Some(cap), &depth).map(|a| a.x),
            Some(-0.37)
        );
        assert!(LabelAnchor::matching(Some(cap), &[0x11; 32]).is_none());
        assert!(LabelAnchor::matching(None, &depth).is_none());
    }
}
