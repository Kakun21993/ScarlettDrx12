//! Presented planes as one image: the console's display shows each plane's
//! source rectangle scaled into its place on the screen, and puts the
//! second (the interface) over the first (the scene). The game presents two
//! planes on Series S; a title with a dynamic resolution presents part of
//! its texture (`D3D12XBOX_PRESENT_PLANE_PARAMETERS::pSrcViewRects`).

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::Host;

pub(crate) mod output_mode;

/// Display-space lift of dark scene pixels, before the interface is blended.
/// Zero preserves the title's output; the largest accepted lift is 0.3.
/// `DARNER_MENU_SIDES`: on (the default) a full-screen menu (the map, the
/// pause menu) in a wider or taller output than the game's 16:9 interface
/// has the picture beside it blurred and darkened and its edges faded into
/// that; `0` shows the picture beside it as it is.
pub(crate) fn menu_sides() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_MENU_SIDES").map_or(true, |v| v.trim() != "0"))
}

pub(crate) fn shadow_lift() -> f32 {
    std::env::var("DARNER_SHADOW_LIFT")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 0.3)
}

/// The picture's exposure offset in EV (`DARNER_EXPOSURE`): -2 to +2, 0 or unset is off.
pub(crate) fn exposure_ev() -> f32 {
    parse_exposure(std::env::var("DARNER_EXPOSURE").ok().as_deref())
}

/// An EV offset from the switch's text: a finite number, clamped to -2..=2; anything else is 0.
fn parse_exposure(value: Option<&str>) -> f32 {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(-2.0, 2.0)
}

/// The factor on linear light for an offset of `ev` stops: +1 EV doubles it, -1 EV halves it.
pub(crate) fn exposure_scale(ev: f32) -> f32 {
    ev.exp2()
}

/// Whether the exposure offset is active: every present path then draws the picture
/// instead of copying it (a scale of 1 leaves the copy as it was).
pub(crate) fn exposure_active() -> bool {
    exposure_scale(exposure_ev()) != 1.0
}

/// How a whole, overlay-free plane of view format `view` is shown while the exposure
/// is active: a linear float plane is drawn alone and unclamped (`ps_single`); any other
/// goes through the plane composer (`ps`, with the SDR or PQ maths).
pub(crate) fn exposure_uses_single(view: DXGI_FORMAT) -> bool {
    view == DXGI_FORMAT_R16G16B16A16_FLOAT
}

/// Where a plane is shown: its source rectangle (pixels of its texture,
/// left, top, right, bottom; `None`: all of it) and its place on the screen
/// (fractions of it, the same order; `None`: all of it), as
/// `pSrcViewRects` and `pDestPlacementBase` give them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Placement {
    pub source: Option<[i32; 4]>,
    pub dest: Option<[f32; 4]>,
}

impl Placement {
    pub const WHOLE: Placement = Placement { source: None, dest: None };

    /// The texture shown whole over the whole screen.
    pub(crate) fn is_whole(&self, width: u64, height: u32) -> bool {
        self.uv(width, height) == [0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0]
    }

    /// A legacy 16:9 interface filling an output of another shape needs a
    /// centered destination at its own aspect: the full height on a wider
    /// output (21:9), the full width on a narrower one (16:10, 4:3), where
    /// stretched over the whole screen its right side ran off the picture
    /// (the button prompts at the bottom right, 2304x1440, 2026-12-02).
    /// Explicitly positioned planes keep the title's placement.
    pub(crate) fn center_legacy_ui(
        self,
        surface: (u64, u32),
        (width, height): (u32, u32),
    ) -> Option<Self> {
        if self.dest.is_some_and(|dest| dest != [0.0, 0.0, 1.0, 1.0]) {
            return None;
        }
        let (source_width, source_height) = self.source.map_or(surface, |[l, t, r, b]| {
            ((r - l) as u64, (b - t) as u32)
        });
        if source_height == 0 || source_width * 9 != u64::from(source_height) * 16 || width == 0 || height == 0 {
            return None;
        }
        let band = (u64::from(height) * 16 + 4) / 9;
        if band < u64::from(width) {
            let left = (u64::from(width) - band) / 2;
            return Some(Self {
                dest: Some([left as f32 / width as f32, 0.0, (left + band) as f32 / width as f32, 1.0]),
                ..self
            });
        }
        let band = (u64::from(width) * 9 + 8) / 16;
        if band >= u64::from(height) {
            return None;
        }
        let top = (u64::from(height) - band) / 2;
        Some(Self {
            dest: Some([0.0, top as f32 / height as f32, 1.0, (top + band) as f32 / height as f32]),
            ..self
        })
    }

    /// The shader's constants: the source as texture coordinates, then the
    /// place on the screen.
    pub(crate) fn uv(&self, width: u64, height: u32) -> [f32; 8] {
        let [w, h] = [width as f32, height as f32];
        let source = self.source.map_or([0.0, 0.0, 1.0, 1.0], |[l, t, r, b]| {
            [l as f32 / w, t as f32 / h, r as f32 / w, b as f32 / h]
        });
        let dest = self.dest.unwrap_or([0.0, 0.0, 1.0, 1.0]);
        [source[0], source[1], source[2], source[3], dest[0], dest[1], dest[2], dest[3]]
    }
}

/// Root constants: each plane's source and place (8 each), whether there
/// is a second plane, the shadow lift, whether the output is HDR10 (PQ),
/// then the interface's paper white, then the exposure scale (1 is off),
/// then whether to clear cinematic bars, then whether a full-screen menu
/// softens the picture around the centred interface.
const CONSTANTS: u32 = 23;

const UI_COLOR_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
pub(crate) const UI_COLOR_STATE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0,
);

pub(crate) const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=23, b0, visibility=SHADER_VISIBILITY_PIXEL), DescriptorTable(SRV(t0, numDescriptors=2), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D<float4> scene : register(t0);
Texture2D<float4> over : register(t1);
SamplerState smooth_ : register(s0);
cbuffer Planes : register(b0) {
    float4 scene_source; float4 scene_place;
    float4 over_source; float4 over_place;
    uint has_over; float shadow_lift;
    uint pq; float paper_white;
    float exposure;
    uint clear_cinematic_bars;
    uint menu_sides;
};
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
// A plane at screen position `uv`: its source rectangle stretched over its
// place, nothing (zero) outside that place.
float4 plane(Texture2D<float4> t, float4 source, float4 place, float2 uv) {
    float2 f = (uv - place.xy) / (place.zw - place.xy);
    if (any(f < 0) || any(f > 1)) return 0;
    float2 sample_uv = lerp(source.xy, source.zw, f);
    if (any(source.xy != 0) || any(source.zw != 1)) {
        // The sampler clamps at the texture edge. When a crop is enlarged,
        // clamp at its outer texel centres so the filter stays inside it.
        uint width, height;
        t.GetDimensions(width, height);
        float2 half_texel = 0.5 / float2(width, height);
        sample_uv = clamp(sample_uv, source.xy + half_texel, source.zw - half_texel);
    }
    return t.SampleLevel(smooth_, sample_uv, 0);
}
[RootSignature(RS)]
// Bit-level NaN/Inf-safe saturate (from aki-runtime 33c21b9 via ProjectLeonida/mandy a8d2f48):
// plain saturate(NaN) evaluates to 0.0 (black specks / black sun).
float clean1(float x) {
#if CLEAN
    return (asuint(x) & 0x7FFFFFFFu) > 0x7F800000u ? 1.0 : saturate(x);
#else
    return saturate(x);
#endif
}
float3 clean(float3 x) {
    return float3(clean1(x.r), clean1(x.g), clean1(x.b));
}
// SMPTE ST 2084 (PQ): a signal and linear light as a fraction of 10000 nits.
static const float PQ_M1 = 0.1593017578125, PQ_M2 = 78.84375;
static const float PQ_C1 = 0.8359375, PQ_C2 = 18.8515625, PQ_C3 = 18.6875;
float3 pq_to_linear(float3 n) {
    float3 p = pow(saturate(n), 1.0 / PQ_M2);
    return pow(max(p - PQ_C1, 0) / (PQ_C2 - PQ_C3 * p), 1.0 / PQ_M1);
}
float3 linear_to_pq(float3 l) {
    float3 p = pow(saturate(l), PQ_M1);
    return pow((PQ_C1 + PQ_C2 * p) / (1 + PQ_C3 * p), PQ_M2);
}
static const float3x3 BT709_TO_BT2020 = {
    0.6274039, 0.3292830, 0.0433131,
    0.0690973, 0.9195404, 0.0113623,
    0.0163914, 0.0880133, 0.8955953,
};
// An HDR10 scene with the SDR interface (gamma 2.2, BT.709, premultiplied)
// over it at paper white, blended in linear light.
float4 ps_pq(float4 s, float4 o) {
    float a = clean1(o.a);
    float3 colour = a > 0 ? saturate(o.rgb / a) : 0;
    float3 ui = mul(BT709_TO_BT2020, pow(colour, 2.2)) * (paper_white / 10000.0);
    // DARNER_EXPOSURE: scale the scene in linear light (1 leaves it as it was); the
    // interface is blended after, at paper white.
    float3 l = ui * a + pq_to_linear(clean(s.rgb)) * exposure * (1 - a);
    return float4(clean(linear_to_pq(l)), 1);
}
bool opaque_black(float4 color) {
    return color.a >= 0.995 && all(color.rgb <= 0.004);
}

// The legacy overlay sometimes contains a pair of opaque black strips.
// Sample across a row to distinguish them from black parts of HUD artwork.
bool black_overlay_row(float y) {
    [unroll]
    for (uint i = 0; i < 5; ++i) {
        float x = lerp(over_place.x, over_place.z, (i + 0.5) / 5.0);
        if (!opaque_black(plane(over, over_source, over_place, float2(x, y)))) return false;
    }
    return true;
}

bool covered_scene_row(float2 uv) {
    [branch]
    if (!black_overlay_row(uv.y)) return false;

    // Both edges must be covered and the middle of the overlay must be open.
    // Leave a full-screen fade or a black loading background alone.
    [branch]
    if (!black_overlay_row(lerp(over_place.y, over_place.w, 0.005))
        || !black_overlay_row(lerp(over_place.y, over_place.w, 0.995))
        || black_overlay_row(lerp(over_place.y, over_place.w, 0.5))) return false;

    // The scene under the strip must reach the frame edge. Check both sides
    // outside the legacy UI and the middle; leave a black scene unchanged.
    float3 left = plane(scene, scene_source, scene_place, float2(0.125, uv.y)).rgb;
    float3 middle = plane(scene, scene_source, scene_place, float2(0.5, uv.y)).rgb;
    float3 right = plane(scene, scene_source, scene_place, float2(0.875, uv.y)).rgb;
    return any(max(left, max(middle, right)) > 0.008);
}

// The interface plane's free edges: where it is centred at its own shape
// inside a wider (or taller) output, a full-screen menu (the map, the pause
// menu, briefs) fills it edge to edge; the HUD leaves its edges clear.
bool interface_inset_x() { return over_place.x > 0.002; }
bool interface_inset_y() { return over_place.y > 0.002; }
// All four edges, not only the free ones: a cutscene's letterbox bars cover
// the top and bottom edges (the free ones at 16:10 and 4:3), never the sides.
bool menu_open() {
    float covered = 0;
    float w = over_place.z - over_place.x;
    float h = over_place.w - over_place.y;
    [unroll]
    for (uint i = 0; i < 6; ++i) {
        float t = 0.2 + 0.12 * i;
        float y = lerp(over_place.y, over_place.w, t);
        float x = lerp(over_place.x, over_place.z, t);
        covered += plane(over, over_source, over_place, float2(over_place.x + 0.004 * w, y)).a
            + plane(over, over_source, over_place, float2(over_place.z - 0.004 * w, y)).a
            + plane(over, over_source, over_place, float2(x, over_place.y + 0.004 * h)).a
            + plane(over, over_source, over_place, float2(x, over_place.w - 0.004 * h)).a;
    }
    return covered >= 24 * 0.9;
}
// A cutscene's letterbox in an interface centred inside a wider (or taller)
// output: its top and bottom rows opaque black, its middle open.
bool letterbox() {
    float h = over_place.w - over_place.y;
    return black_overlay_row(over_place.y + 0.004 * h) && black_overlay_row(over_place.w - 0.004 * h)
        && !black_overlay_row(lerp(over_place.y, over_place.w, 0.5));
}

// The scene behind a menu, out of focus: an even disc (64 taps on a
// golden-angle spiral, a radius of 1.5% of the width), darkened.
float3 menu_background(float2 uv) {
    uint width, height;
    scene.GetDimensions(width, height);
    float aspect = float(width) / max(float(height), 1.0);
    float3 sum = 0;
    [loop]
    for (uint i = 0; i < 64; ++i) {
        float r = 0.015 * sqrt((i + 0.5) / 64.0);
        float a = i * 2.39996323;
        float2 at = clamp(uv + float2(cos(a), sin(a) * aspect) * r, 0.0005, 0.9995);
        sum += plane(scene, scene_source, scene_place, at).rgb;
    }
    return clean(sum / 64.0) * 0.4;
}
// How far `uv` is inside the interface plane's free edges, as a share of the
// output's width (negative outside it).
float interface_edge_distance(float2 uv) {
    if (interface_inset_x()) return min(uv.x - over_place.x, over_place.z - uv.x);
    uint width, height;
    scene.GetDimensions(width, height);
    float tall = float(height) / max(float(width), 1.0);
    return min(uv.y - over_place.y, over_place.w - uv.y) * tall;
}

float4 composite(V v, out float4 o) {
    float4 s = plane(scene, scene_source, scene_place, v.uv);
    o = has_over != 0 ? plane(over, over_source, over_place, v.uv) : 0;
    if (pq != 0) {
        return ps_pq(s, o);
    }
    // DARNER_EXPOSURE: scale linear light (gamma 2.2), before the lift and the interface.
    if (exposure != 1.0) {
        s.rgb = clean(pow(max(s.rgb, 0), 2.2) * exposure);
        s.rgb = pow(s.rgb, 1.0 / 2.2);
    }
    // Preserve bright and saturated highlights. The overlay is blended only
    // afterwards, so opaque phone/interface pixels retain their own colour.
    float dark = saturate(1.0 - 2.0 * max(s.r, max(s.g, s.b)));
    s.rgb += shadow_lift * dark * dark;
    [branch]
    if (clear_cinematic_bars != 0 && (v.uv.y < lerp(over_place.y, over_place.w, 0.16)
        || v.uv.y > lerp(over_place.y, over_place.w, 0.84))
        && opaque_black(o) && covered_scene_row(v.uv)) {
        o = 0;
    }
    float3 c = clean(o.rgb + s.rgb * (1 - clean1(o.a)));
    // A full-screen menu in a wider or taller output: the picture beside it
    // blurred and darkened, and the menu's free edges faded into that.
    static const float FADE = 0.0075;
    [branch]
    if (menu_sides != 0 && has_over != 0 && (interface_inset_x() || interface_inset_y())) {
        float d = interface_edge_distance(v.uv);
        [branch]
        if (d < FADE && menu_open()) {
            c = lerp(menu_background(v.uv), c, smoothstep(0.0, FADE, d));
        } else if (d < 0 && clear_cinematic_bars == 0) {
            // Beside (or above and below) a cutscene's letterbox: the bars
            // reach the output's edges. Beside it, the rows where the
            // interface is black across; above and below it, all of it.
            [branch]
            if (letterbox() && (interface_inset_y() || black_overlay_row(v.uv.y))) c = 0;
        }
    }
    return float4(c, 1);
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float4 o;
    return composite(v, o);
}
struct Composed { float4 color : SV_Target0; float4 ui : SV_Target1; };
[RootSignature(RS)]
Composed ps_with_ui(V v) {
    Composed out_;
    out_.color = composite(v, out_.ui);
    return out_;
}
// One plane alone, unclamped: what a copy into a swap chain of its family
// would show (a float swap chain keeps values above one).
[RootSignature(RS)]
float4 ps_single(V v) : SV_Target {
    float3 c = scene.SampleLevel(smooth_, v.uv, 0).rgb;
    // DARNER_EXPOSURE: the same offset as in `ps` and `ps_pq`. The plane is linear light
    // (a float format), so it is a plain multiply, unclamped; a PQ output is decoded,
    // scaled and encoded.
    if (pq != 0) {
        return float4(clean(linear_to_pq(pq_to_linear(clean(c)) * exposure)), 1);
    }
    if (exposure != 1.0) {
        c *= exposure;
    }
    return float4(c, 1);
}
"#;

/// Whether the composer's clamp keeps a NaN from coming out black
/// (`DARNER_COMPOSE_NAN=0`: plain `saturate`, as before).
fn clean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_COMPOSE_NAN").is_none_or(|v| v != "0"))
}

pub(crate) struct Composer {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    ui: Option<UiTargets>,
    views: Vec<ID3D12DescriptorHeap>,
    step: u32,
    format: DXGI_FORMAT,
}
struct UiTargets {
    pso: ID3D12PipelineState,
    colors: Vec<Option<ID3D12Resource>>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Composer {}
// SAFETY: as above.
unsafe impl Sync for Composer {}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let source = format!("#define CLEAN {}\n{SOURCE}", u8::from(clean()));
    // The system's compiler, then DXC (`crate::hlsl::compile_for`).
    // SAFETY: both are NUL-terminated literals of our own.
    let (entry, target) = unsafe { (entry.to_string().unwrap_or_default(), target.to_string().unwrap_or_default()) };
    crate::hlsl::blob(&crate::hlsl::compile_for("compose", &source, &entry, &target)?)
}

impl Composer {
    pub(crate) fn new(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        Self::for_device(&host.device, format)
    }

    /// Draws the first plane alone into a swap chain of `format`: for a
    /// plane no swap chain can be copied from (the packed float formats).
    /// [`Composer::record`] is given that plane twice; the second is unread.
    pub(crate) fn single(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        Self::with_entry(&host.device, format, s!("ps_single"))
    }

    /// The back buffer format its pipeline draws into.
    pub(crate) fn format(&self) -> DXGI_FORMAT {
        self.format
    }

    fn for_device(
        device: &ID3D12Device,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Self> {
        Self::with_entry(device, format, s!("ps"))
    }

    fn with_entry(
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        entry: PCSTR,
    ) -> windows::core::Result<Self> {
        let vs = compile(s!("vs"), s!("vs_5_1"))?;
        // SAFETY: the blob owns the bytes through signature creation.
        let bytes = unsafe {
            std::slice::from_raw_parts(vs.GetBufferPointer().cast::<u8>(), vs.GetBufferSize())
        };
        crate::pipeline::samplers::know_own(device, bytes);
        let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, bytes) }?;
        let pso = Self::pipeline(device, &root, &vs, format, entry, false)?;
        Ok(Self {
            root,
            pso,
            ui: None,
            views: Vec::new(),
            step: unsafe {
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            },
            format,
        })
    }

    fn pipeline(
        device: &ID3D12Device,
        root: &ID3D12RootSignature,
        vs: &ID3DBlob,
        format: DXGI_FORMAT,
        entry: PCSTR,
        with_ui: bool,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let ps = compile(entry, s!("ps_5_1"))?;
        // SAFETY: the shaders and root signature live through pipeline creation.
        unsafe {
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(root),
                VS: code(vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0].RenderTargetWriteMask =
                D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            if with_ui {
                desc.NumRenderTargets = 2;
                desc.RTVFormats[1] = UI_COLOR_FORMAT;
                desc.BlendState.IndependentBlendEnable = true.into();
                desc.BlendState.RenderTarget[1].RenderTargetWriteMask =
                    D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
            }
            device.CreateGraphicsPipelineState(&desc)
        }
    }

    // Each command-list slot retains its UI color target until that slot can
    // be reused, just like its shader resource views.
    fn ui_target(
        &mut self,
        device: &ID3D12Device,
        slot: usize,
        (width, height): (u32, u32),
    ) -> windows::core::Result<(ID3D12Resource, ID3D12PipelineState)> {
        let ui = match self.ui {
            Some(ref mut ui) => ui,
            None => {
                let vs = compile(s!("vs"), s!("vs_5_1"))?;
                let pso = Self::pipeline(device, &self.root, &vs, self.format, s!("ps_with_ui"), true)?;
                self.ui.insert(UiTargets { pso, colors: Vec::new() })
            }
        };
        if ui.colors.len() <= slot {
            ui.colors.resize_with(slot + 1, || None);
        }
        let color = &mut ui.colors[slot];
        if let Some(texture) = color {
            // SAFETY: this slot owns a live texture.
            let desc = unsafe { texture.GetDesc() };
            if (desc.Width, desc.Height) == (u64::from(width), height) {
                return Ok((texture.clone(), ui.pso.clone()));
            }
        }
        let mut texture = None;
        // SAFETY: a fresh single-sample RGBA render target.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(width),
                    Height: height,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: UI_COLOR_FORMAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                UI_COLOR_STATE,
                None,
                &mut texture,
            )?;
        }
        let texture: ID3D12Resource = texture.ok_or(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_FAIL,
        ))?;
        *color = Some(texture.clone());
        Ok((texture, ui.pso.clone()))
    }

    /// Each presenter command-list slot owns its own pair of SRVs. The swap
    /// chain may have several outstanding presents; the slot is selected by
    /// the completion fence, and its descriptors are only overwritten on reuse.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &Host,
        slot: usize,
        list: &ID3D12GraphicsCommandList,
        base: (&ID3D12Resource, DXGI_FORMAT, Placement),
        overlay: Option<(&ID3D12Resource, DXGI_FORMAT, Placement)>,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        capture_ui: bool,
        clear_cinematic_bars: bool,
        menu_sides: bool,
    ) -> windows::core::Result<Option<ID3D12Resource>> {
        let ui = if capture_ui {
            self.ui_target(&host.device, slot, (width, height)).map_err(|err| {
                static WARN: std::sync::Once = std::sync::Once::new();
                WARN.call_once(|| tracing::warn!(%err, "could not make the centered UI target for frame generation"));
            }).ok()
        } else {
            None
        };
        let mut constants = [0u32; CONSTANTS as usize];
        let planes = [Some(base), overlay];
        for (i, plane) in planes.iter().enumerate() {
            let Some((resource, _, placement)) = plane else { continue };
            // SAFETY: a live resource.
            let desc = unsafe { resource.GetDesc() };
            for (k, v) in placement.uv(desc.Width, desc.Height).into_iter().enumerate() {
                constants[i * 8 + k] = v.to_bits();
            }
        }
        constants[16] = u32::from(overlay.is_some());
        constants[17] = shadow_lift().to_bits();
        constants[18] = u32::from(self.format == DXGI_FORMAT_R10G10B10A2_UNORM && crate::host::hdr_active());
        constants[19] = crate::host::paper_white().to_bits();
        constants[20] = exposure_scale(exposure_ev()).to_bits();
        constants[21] = u32::from(clear_cinematic_bars);
        constants[22] = u32::from(menu_sides);
        while self.views.len() <= slot {
            let heap = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })?
            };
            crate::cardledger::descriptors(&heap);
            self.views.push(heap);
        }
        let views = &self.views[slot];
        // SAFETY: an open list; the views are made in slots no frame in flight
        // reads; live textures.
        unsafe {
            let (cpu, gpu) = (
                views.GetCPUDescriptorHandleForHeapStart(),
                views.GetGPUDescriptorHandleForHeapStart(),
            );
            for (i, plane) in planes.iter().enumerate() {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu.ptr + (i * self.step as usize),
                };
                // No second plane: an empty view (the shader does not read it).
                let (resource, format) = plane.map_or((None, DXGI_FORMAT_R8G8B8A8_UNORM), |(r, f, _)| (Some(r), f));
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                };
                crate::host::settle();
                host.device.CreateShaderResourceView(resource, Some(&desc), at);
            }
            let rtv = host.rtv(Some(back), None);
            if let Some((target, pso)) = &ui {
                list.ResourceBarrier(&[crate::host::transition(
                    target, UI_COLOR_STATE, D3D12_RESOURCE_STATE_RENDER_TARGET,
                )]);
                let rtvs = [rtv, host.rtv(Some(target), None)];
                list.OMSetRenderTargets(2, Some(rtvs.as_ptr()), false, None);
                list.SetPipelineState(pso);
            } else {
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.SetPipelineState(&self.pso);
            }
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
            list.SetGraphicsRootDescriptorTable(1, gpu);
            list.IASetPrimitiveTopology(
                windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            );
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }]);
            list.DrawInstanced(3, 1, 0, 0);
            if let Some((target, _)) = &ui {
                list.ResourceBarrier(&[crate::host::transition(
                    target, D3D12_RESOURCE_STATE_RENDER_TARGET, UI_COLOR_STATE,
                )]);
            }
        }
        Ok(ui.map(|(target, _)| target))
    }
}

/// Select a legal float-sampled view of a display plane, preserving a typed
/// resource's format. Typeless resources use the corresponding display type.
/// sRGB planes are read as plain UNORM: the bytes go to the screen as they
/// are, as a one-plane present's copy does, not decoded to linear first.
pub(crate) fn view(d: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.DepthOrArraySize != 1
        || d.SampleDesc.Count != 1
        || d.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
    {
        return None;
    }
    match d.Format.0 {
        9 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        23 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        27 | 29 => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        90 | 91 => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        92 | 93 => Some(DXGI_FORMAT_B8G8R8X8_UNORM),
        10 | 11 | 13 | 24 | 26 | 28 | 31 | 67 | 87 | 88 => Some(d.Format),
        _ => None,
    }
}

#[cfg(test)]
mod exposure_tests {
    use super::*;

    #[test]
    fn exposure_text_is_parsed_and_clamped() {
        assert_eq!(parse_exposure(None), 0.0);
        assert_eq!(parse_exposure(Some("")), 0.0);
        assert_eq!(parse_exposure(Some("abc")), 0.0);
        assert_eq!(parse_exposure(Some("NaN")), 0.0);
        assert_eq!(parse_exposure(Some("inf")), 0.0);
        assert_eq!(parse_exposure(Some("0")), 0.0);
        assert_eq!(parse_exposure(Some("-1")), -1.0);
        assert_eq!(parse_exposure(Some(" 0.5 ")), 0.5);
        assert_eq!(parse_exposure(Some("+1")), 1.0);
        assert_eq!(parse_exposure(Some("1.25")), 1.25);
        assert_eq!(parse_exposure(Some("9")), 2.0);
        assert_eq!(parse_exposure(Some("-9")), -2.0);
    }

    #[test]
    fn an_ev_step_is_a_factor_of_two_in_linear_light() {
        assert_eq!(exposure_scale(0.0), 1.0);
        assert_eq!(exposure_scale(1.0), 2.0);
        assert_eq!(exposure_scale(-1.0), 0.5);
        assert_eq!(exposure_scale(2.0), 4.0);
        assert!((exposure_scale(0.5) - std::f32::consts::SQRT_2).abs() < 1e-6);
        assert!((exposure_scale(-0.5) * exposure_scale(0.5) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn the_shader_scales_before_the_interface_and_only_for_a_real_offset() {
        assert!(SOURCE.contains("float exposure;"));
        assert!(SOURCE.contains("pq_to_linear(clean(s.rgb)) * exposure"));
        assert!(SOURCE.contains("if (exposure != 1.0)"));
    }

    #[test]
    fn single_plane_shader_applies_exposure() {
        let start = SOURCE.find("float4 ps_single").expect("ps_single");
        let body = &SOURCE[start..];
        assert!(body.contains("* exposure"));
        assert!(body.contains("pq_to_linear(clean(c)) * exposure"));
    }

    #[test]
    fn exposure_picks_the_drawing_format_path() {
        assert!(exposure_uses_single(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert!(!exposure_uses_single(DXGI_FORMAT_R8G8B8A8_UNORM));
        assert!(!exposure_uses_single(DXGI_FORMAT_R10G10B10A2_UNORM));
        assert!(SOURCE.contains("num32BitConstants=23"));
        assert_eq!(CONSTANTS, 23);
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::*;

    /// Renders a `W`x1 output from a uniform scene and a uniform overlay
    /// placed at `dest` (uv), with the menu-sides switch, on WARP.
    fn menu_sides_on_warp(scene_color: [f32; 4], overlay_color: [f32; 4], dest: [f32; 4], sides: bool) -> Vec<[u8; 4]> {
        menu_sides_grid_on_warp(scene_color, overlay_color, dest, sides, 1, 0, false)
    }

    /// `H` rows; with `bars` rows over zero, the interface is clear but for
    /// `bars` opaque rows of `overlay_color` at its top and bottom (a
    /// cutscene's letterbox). Row-major output.
    fn menu_sides_grid_on_warp(
        scene_color: [f32; 4],
        overlay_color: [f32; 4],
        dest: [f32; 4],
        sides: bool,
        rows: u32,
        bars: i32,
        clear_bars: bool,
    ) -> Vec<[u8; 4]> {
        use crate::indirect::tests::WarpHarness;
        const W: u32 = 40;
        let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let composer = Composer::for_device(&gpu.device, format).unwrap();
        let (readback, mapped, _) = gpu.shared_buffer(256 * u64::from(rows));
        // SAFETY: every resource and descriptor remains alive until the
        // harness fence completes; all transitions and view formats agree.
        unsafe {
            let texture = || {
                let mut texture = None;
                gpu.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: u64::from(W),
                            Height: rows,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: format,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut texture,
                    )
                    .unwrap();
                texture.unwrap()
            };
            let base: ID3D12Resource = texture();
            let overlay = texture();
            let output = texture();
            let rtvs: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 3,
                    ..Default::default()
                })
                .unwrap();
            let views: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .unwrap();
            let rtv_step = gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            let rtv = |i| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtvs.GetCPUDescriptorHandleForHeapStart().ptr + i * rtv_step };
            let l = &gpu.list;
            for (i, resource) in [&base, &overlay, &output].iter().enumerate() {
                gpu.device.CreateRenderTargetView(*resource, None, rtv(i));
            }
            l.ClearRenderTargetView(rtv(0), &scene_color, None);
            if bars > 0 {
                l.ClearRenderTargetView(rtv(1), &[0.0; 4], None);
                let edges = [
                    windows::Win32::Foundation::RECT { left: 0, right: W as i32, top: 0, bottom: bars },
                    windows::Win32::Foundation::RECT { left: 0, right: W as i32, top: rows as i32 - bars, bottom: rows as i32 },
                ];
                l.ClearRenderTargetView(rtv(1), &overlay_color, Some(&edges));
            } else {
                l.ClearRenderTargetView(rtv(1), &overlay_color, None);
            }
            let srv_step = gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            for (i, resource) in [&base, &overlay].iter().enumerate() {
                gpu.device.CreateShaderResourceView(
                    *resource,
                    None,
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + i * srv_step },
                );
            }
            crate::barstat::rb(l, &[
                crate::host::transition(&base, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                crate::host::transition(&overlay, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
            ]);
            l.OMSetRenderTargets(1, Some(&rtv(2)), false, None);
            l.SetDescriptorHeaps(&[Some(views.clone())]);
            l.SetGraphicsRootSignature(&composer.root);
            l.SetPipelineState(&composer.pso);
            let mut constants = [0u32; CONSTANTS as usize];
            for (i, v) in [0.0f32, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0].into_iter().enumerate() {
                constants[i] = v.to_bits();
            }
            for (i, v) in [0.0f32, 0.0, 1.0, 1.0].into_iter().chain(dest).enumerate() {
                constants[8 + i] = v.to_bits();
            }
            constants[16] = 1;
            constants[20] = 1.0f32.to_bits();
            constants[21] = u32::from(clear_bars);
            constants[22] = u32::from(sides);
            l.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
            l.SetGraphicsRootDescriptorTable(1, views.GetGPUDescriptorHandleForHeapStart());
            l.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            l.RSSetViewports(&[D3D12_VIEWPORT { Width: W as f32, Height: rows as f32, MaxDepth: 1.0, ..Default::default() }]);
            l.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, right: W as i32, top: 0, bottom: rows as i32 }]);
            l.DrawInstanced(3, 1, 0, 0);
            crate::barstat::rb(l, &[crate::host::transition(
                &output,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let destination = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&readback),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: W, Height: rows, Depth: 1, RowPitch: 256 },
                    },
                },
            };
            let source = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&output),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            l.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
            gpu.submit_and_wait();
            std::slice::from_raw_parts(mapped, 256 * rows as usize)
                .chunks(256)
                .flat_map(|row| row[..W as usize * 4].chunks(4).map(|p| [p[0], p[1], p[2], p[3]]))
                .collect()
        }
    }

    #[test]
    fn a_full_screen_menu_softens_the_picture_beside_it_on_warp() {
        let scene = [0.5, 0.25, 0.75, 1.0];
        let near = |a: [u8; 4], b: [f32; 3]| (0..3).all(|c| (f32::from(a[c]) - b[c] * 255.0).abs() <= 3.0);
        // The interface centred over the middle half of a wider output.
        let dest = [0.25, 0.0, 0.75, 1.0];
        // A full-screen menu: opaque edge to edge. Beside it the (uniform)
        // scene is darkened to 40%, the menu's middle is the menu.
        let menu = [0.1, 0.2, 0.3, 1.0];
        let out = menu_sides_on_warp(scene, menu, dest, true);
        assert!(near(out[2], [0.2, 0.1, 0.3]), "beside the menu: {:?}", out[2]);
        assert!(near(out[37], [0.2, 0.1, 0.3]), "beside the menu: {:?}", out[37]);
        assert!(near(out[20], [0.1, 0.2, 0.3]), "the menu: {:?}", out[20]);
        // Switched off: the scene beside it as it is.
        let out = menu_sides_on_warp(scene, menu, dest, false);
        assert!(near(out[2], [0.5, 0.25, 0.75]), "switch off: {:?}", out[2]);
        // The HUD (clear at its edges): the scene beside it untouched.
        let out = menu_sides_on_warp(scene, [0.0; 4], dest, true);
        assert!(near(out[2], [0.5, 0.25, 0.75]), "HUD: {:?}", out[2]);
        assert!(near(out[20], [0.5, 0.25, 0.75]), "HUD: {:?}", out[20]);
        // A whole-screen interface (16:9 output): nothing to soften.
        let out = menu_sides_on_warp(scene, menu, [0.0, 0.0, 1.0, 1.0], true);
        assert!(near(out[2], [0.1, 0.2, 0.3]), "16:9: {:?}", out[2]);
    }

    #[test]
    fn a_cutscenes_letterbox_reaches_the_output_edges_on_warp() {
        let scene = [0.5, 0.25, 0.75, 1.0];
        let near = |a: [u8; 4], b: [f32; 3]| (0..3).all(|c| (f32::from(a[c]) - b[c] * 255.0).abs() <= 3.0);
        // A taller output (4:3): the interface centred over the middle 3/4,
        // its free edges the top and bottom. Row 1 is above it, row 20 its middle.
        let dest = [0.0, 0.125, 1.0, 0.875];
        let at = |out: &[[u8; 4]], row: usize| out[row * 40 + 20];
        // Letterbox bars along the top and bottom of the interface: not a
        // menu (no softened picture), the bars reach the output's edges, the
        // picture between them is the scene.
        let out = menu_sides_grid_on_warp(scene, [0.0, 0.0, 0.0, 1.0], dest, true, 40, 6, false);
        assert!(near(at(&out, 1), [0.0, 0.0, 0.0]), "above a letterbox: {:?}", at(&out, 1));
        assert!(near(at(&out, 38), [0.0, 0.0, 0.0]), "below a letterbox: {:?}", at(&out, 38));
        assert!(near(at(&out, 20), [0.5, 0.25, 0.75]), "between the bars: {:?}", at(&out, 20));
        // Switched off: the picture above and below left as it is.
        let out = menu_sides_grid_on_warp(scene, [0.0, 0.0, 0.0, 1.0], dest, false, 40, 6, false);
        assert!(near(at(&out, 1), [0.5, 0.25, 0.75]), "switched off: {:?}", at(&out, 1));
        // A full-screen menu there: the picture above it darkened.
        let menu = [0.1, 0.2, 0.3, 1.0];
        let out = menu_sides_grid_on_warp(scene, menu, dest, true, 40, 0, false);
        assert!(near(at(&out, 1), [0.2, 0.1, 0.3]), "above a menu: {:?}", at(&out, 1));
        assert!(near(at(&out, 20), [0.1, 0.2, 0.3]), "the menu: {:?}", at(&out, 20));
    }

    #[test]
    fn clearing_cinematic_bars_uses_the_edges_of_the_centered_interface() {
        let scene = [0.5, 0.25, 0.75, 1.0];
        let black = [0.0, 0.0, 0.0, 1.0];
        // Six black rows at either end of the source overlay. At 4:3 and
        // 16:10 these rows begin inside the output, not at its top edge.
        for (inset, bar_row) in [(0.125, 6), (0.05, 3)] {
            let dest = [0.0, inset, 1.0, 1.0 - inset];
            let out = menu_sides_grid_on_warp(scene, black, dest, true, 40, 6, true);
            for row in [bar_row, 20, 39 - bar_row] {
                let pixel = out[row * 40 + 20];
                assert!((0..3).all(|c| (f32::from(pixel[c]) - 255.0 * scene[c]).abs() <= 3.0),
                    "inset {inset}, row {row}: {pixel:?}");
            }
            // A full, opaque black overlay is a fade and must still cover the scene.
            let fade = menu_sides_grid_on_warp(scene, black, dest, true, 40, 0, true);
            assert_eq!(fade[bar_row * 40 + 20], [0, 0, 0, 255]);
        }
    }

    #[test]
    fn shadow_lift_preserves_highlights_and_opaque_ui_on_warp() {
        use crate::indirect::tests::WarpHarness;
        // Black, dark gray, a bright neutral, a saturated highlight, opaque
        // phone/UI, and a translucent overlay over black, respectively.
        let scenes = [
            [0.0; 4],
            [0.1, 0.1, 0.1, 1.0],
            [0.8, 0.8, 0.8, 1.0],
            [0.8, 0.0, 0.0, 1.0],
            [0.0; 4],
            [0.0; 4],
        ];
        let overlays = [
            [0.0; 4],
            [0.0; 4],
            [0.0; 4],
            [0.0; 4],
            [0.1, 0.2, 0.3, 1.0],
            [0.0, 0.25, 0.0, 0.5],
        ];
        for lift in [0.0f32, 0.03, 0.12, 0.3] {
            let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
            let format = DXGI_FORMAT_R8G8B8A8_UNORM;
            let composer = Composer::for_device(&gpu.device, format).unwrap();
            let (readback, mapped, _) = gpu.shared_buffer(256);
            // SAFETY: every resource and descriptor remains alive until the
            // harness fence completes; all transitions and view formats agree.
            unsafe {
                let texture = || {
                    let mut texture = None;
                    gpu.device
                        .CreateCommittedResource(
                            &D3D12_HEAP_PROPERTIES {
                                Type: D3D12_HEAP_TYPE_DEFAULT,
                                ..Default::default()
                            },
                            D3D12_HEAP_FLAG_NONE,
                            &D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                                Width: 6,
                                Height: 1,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                Format: format,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                ..Default::default()
                            },
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                            None,
                            &mut texture,
                        )
                        .unwrap();
                    texture.unwrap()
                };
                let base: ID3D12Resource = texture();
                let overlay = texture();
                let output = texture();
                let rtvs: ID3D12DescriptorHeap = gpu
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                        NumDescriptors: 3,
                        ..Default::default()
                    })
                    .unwrap();
                let views: ID3D12DescriptorHeap = gpu
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })
                    .unwrap();
                let rtv_step = gpu
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)
                    as usize;
                let rtv = |i| D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: rtvs.GetCPUDescriptorHandleForHeapStart().ptr + i * rtv_step,
                };
                let l = &gpu.list;
                for (i, resource) in [&base, &overlay, &output].iter().enumerate() {
                    gpu.device.CreateRenderTargetView(*resource, None, rtv(i));
                }
                for (i, colors) in [&scenes, &overlays].iter().enumerate() {
                    for (x, color) in colors.iter().enumerate() {
                        l.ClearRenderTargetView(
                            rtv(i),
                            color,
                            Some(&[windows::Win32::Foundation::RECT {
                                left: x as i32,
                                right: x as i32 + 1,
                                top: 0,
                                bottom: 1,
                            }]),
                        );
                    }
                }
                let srv_step = gpu
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize;
                for (i, resource) in [&base, &overlay].iter().enumerate() {
                    gpu.device.CreateShaderResourceView(
                        *resource,
                        None,
                        D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + i * srv_step,
                        },
                    );
                }
                crate::barstat::rb(l, &[
                    crate::host::transition(
                        &base,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                    crate::host::transition(
                        &overlay,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ),
                ]);
                l.OMSetRenderTargets(1, Some(&rtv(2)), false, None);
                l.SetDescriptorHeaps(&[Some(views.clone())]);
                l.SetGraphicsRootSignature(&composer.root);
                l.SetPipelineState(&composer.pso);
                // Both planes whole over the whole screen, then the lift.
                let mut constants = [0u32; CONSTANTS as usize];
                for (i, v) in Placement::WHOLE.uv(1, 1).into_iter().cycle().take(16).enumerate() {
                    constants[i] = v.to_bits();
                }
                constants[16] = 1;
                constants[17] = lift.to_bits();
                constants[20] = 1.0f32.to_bits();
                l.SetGraphicsRoot32BitConstants(0, CONSTANTS, constants.as_ptr().cast(), 0);
                l.SetGraphicsRootDescriptorTable(1, views.GetGPUDescriptorHandleForHeapStart());
                l.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                );
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: 6.0,
                    Height: 1.0,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                l.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                    left: 0,
                    right: 6,
                    top: 0,
                    bottom: 1,
                }]);
                l.DrawInstanced(3, 1, 0, 0);
                crate::barstat::rb(l, &[crate::host::transition(
                    &output,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let destination = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: format,
                                Width: 6,
                                Height: 1,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                let source = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&output),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                l.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
                gpu.submit_and_wait();
                let actual = std::slice::from_raw_parts(mapped, 24);
                // Render-target clears quantize the input before composition.
                let quantize = |v: f32| (v * 255.0).round() / 255.0;
                for x in 0..6 {
                    let s = scenes[x].map(quantize);
                    let o = overlays[x].map(quantize);
                    let dark = (1.0 - 2.0 * s[0].max(s[1]).max(s[2])).clamp(0.0, 1.0);
                    for channel in 0..4 {
                        let expected = if channel == 3 {
                            255
                        } else {
                            ((o[channel] + (s[channel] + lift * dark * dark) * (1.0 - o[3]))
                                .clamp(0.0, 1.0)
                                * 255.0)
                                .round() as u8
                        };
                        assert!(
                            actual[x * 4 + channel].abs_diff(expected) <= 1,
                            "lift={lift}, pixel={x}, channel={channel}: {actual:?}, expected {expected}"
                        );
                    }
                }
                eprintln!("shadow lift {lift}: WARP RGBA {actual:?}");
            }
        }
    }

    #[test]
    fn composes_scaled_premultiplied_plane_on_gpu() {
        check_composite(DXGI_FORMAT_R8G8B8A8_UNORM);
    }

    #[test]
    fn composes_bgrx_scene_with_rgba_overlay() {
        check_composite(DXGI_FORMAT_B8G8R8X8_UNORM);
    }

    #[test]
    fn bgrx_plane_selects_a_typed_view() {
        for (storage, expected) in [
            (DXGI_FORMAT_B8G8R8X8_TYPELESS, DXGI_FORMAT_B8G8R8X8_UNORM),
            (DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM),
            (
                DXGI_FORMAT_B8G8R8X8_UNORM_SRGB,
                DXGI_FORMAT_B8G8R8X8_UNORM_SRGB,
            ),
        ] {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                DepthOrArraySize: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Format: storage,
                ..Default::default()
            };
            assert_eq!(view(&desc), Some(expected));
        }
    }

    fn check_composite(base_format: DXGI_FORMAT) {
        let _one = crate::watch::one_view_test();
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut compositor = Composer::new(host, format).unwrap();
        let list = host.new_list().unwrap();
        let texture = |width: u64, format: DXGI_FORMAT| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        // A half-red base at one resolution. The overlay at output resolution
        // contains transparent, half-opaque green and fully opaque blue pixels.
        let base = texture(1, base_format);
        let overlay = texture(3, format);
        let output = texture(3, format);
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let cmds = &list.list;
        unsafe {
            cmds.ClearRenderTargetView(host.rtv(Some(&base), None), &[0.5, 0.0, 0.0, 1.0], None);
            let overlay_rtv = host.rtv(Some(&overlay), None);
            let colors = [
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.5, 0.0, 0.5],
                [0.0, 0.0, 1.0, 1.0],
            ];
            for (i, color) in colors.iter().enumerate() {
                let rect = windows::Win32::Foundation::RECT {
                    left: i as i32,
                    right: i as i32 + 1,
                    top: 0,
                    bottom: 1,
                };
                cmds.ClearRenderTargetView(overlay_rtv, color, Some(&[rect]));
            }
            crate::barstat::rb(cmds, &[
                crate::host::transition(&base, target, read),
                crate::host::transition(&overlay, target, read),
            ]);
            compositor
                .record(
                    host,
                    0,
                    cmds,
                    (&base, view(&base.GetDesc()).expect("sampled display plane"), Placement::WHOLE),
                    Some((&overlay, format, Placement::WHOLE)),
                    &output,
                    (3, 1),
                    false,
                    false,
                    false,
                )
                .unwrap();
            crate::barstat::rb(cmds, &[crate::host::transition(
                &output,
                target,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            let (buffer, footprint) =
                crate::capture::read_back(&host.device, cmds, &output).unwrap();
            list.close();
            host.execute(&[&list]);
            host.device.GetDeviceRemovedReason().unwrap();
            let mut mapped = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut mapped)).unwrap();
            let start = mapped.cast::<u8>().add(footprint.Offset as usize);
            let pixels: [u8; 12] = std::slice::from_raw_parts(start, 12).try_into().unwrap();
            buffer.Unmap(0, None);
            for (actual, expected) in pixels
                .iter()
                .zip([128, 0, 0, 255, 64, 128, 0, 255, 0, 0, 255, 255])
            {
                assert!(
                    actual.abs_diff(expected) <= 1,
                    "unexpected composite {pixels:?}"
                );
            }
            eprintln!("D3D12 display-plane readback RGBA: {pixels:?}");
        }
    }

    /// One plane, part of it shown (a dynamic resolution's source
    /// rectangle), then all of it in the right half of the screen.
    #[test]
    fn shows_a_planes_source_rectangle_in_its_place() {
        let _one = crate::watch::one_view_test();
        let Some(host) = crate::host::host() else {
            eprintln!("skipping display-plane readback: no D3D12 device");
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut composer = Composer::new(host, format).unwrap();
        let texture = |width: u64| -> ID3D12Resource {
            let mut resource = None;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            // SAFETY: a description and an out pointer of ours.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut resource,
                    )
                    .unwrap()
            };
            resource.unwrap()
        };
        let mut shown = |placement: Placement| -> [u8; 8] {
            let list = host.new_list().unwrap();
            // Red, green, blue, white.
            let base = texture(4);
            let output = texture(2);
            let (target, read) = (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
            let cmds = &list.list;
            // SAFETY: an open list and live textures of ours.
            unsafe {
                let rtv = host.rtv(Some(&base), None);
                let colors = [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [1.0; 4]];
                for (i, color) in colors.iter().enumerate() {
                    let rect = windows::Win32::Foundation::RECT { left: i as i32, right: i as i32 + 1, top: 0, bottom: 1 };
                    cmds.ClearRenderTargetView(rtv, color, Some(&[rect]));
                }
                cmds.ResourceBarrier(&[crate::host::transition(&base, target, read)]);
                composer.record(host, 0, cmds, (&base, format, placement), None, &output, (2, 1), false, false, false).unwrap();
                cmds.ResourceBarrier(&[crate::host::transition(&output, target, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let (buffer, footprint) = crate::capture::read_back(&host.device, cmds, &output).unwrap();
                list.close();
                host.execute(&[&list]);
                host.device.GetDeviceRemovedReason().unwrap();
                let mut mapped = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut mapped)).unwrap();
                let start = mapped.cast::<u8>().add(footprint.Offset as usize);
                let pixels = std::slice::from_raw_parts(start, 8).try_into().unwrap();
                buffer.Unmap(0, None);
                eprintln!("crop-readback {pixels:?}");
                pixels
            }
        };
        // Texels 1 and 2 (green, blue) over the two pixels of the screen.
        assert_eq!(
            shown(Placement { source: Some([1, 0, 3, 1]), dest: None }),
            [0, 255, 0, 255, 0, 0, 255, 255]
        );
        // The first texel alone, in the right half: black, then red.
        assert_eq!(
            shown(Placement { source: Some([0, 0, 1, 1]), dest: Some([0.5, 0.0, 1.0, 1.0]) }),
            [0, 0, 0, 255, 255, 0, 0, 255]
        );
        // Linear filtering inside a three-texel crop still mixes neighbours.
        assert_eq!(
            shown(Placement { source: Some([0, 0, 3, 1]), dest: None }),
            [191, 64, 0, 255, 0, 64, 191, 255]
        );
        // Enlarge the green texel to fill the screen. Neither excluded
        // neighbour (red on its left, blue on its right) belongs in it.
        assert_eq!(
            shown(Placement { source: Some([1, 0, 2, 1]), dest: None }),
            [0, 255, 0, 255, 0, 255, 0, 255]
        );
    }
}

#[cfg(test)]
mod placement_tests {
    use super::Placement;

    #[test]
    fn legacy_ui_is_centered_at_its_original_aspect() {
        let overlay = Placement {
            source: Some([0, 0, 3840, 2160]),
            dest: Some([0.0, 0.0, 1.0, 1.0]),
        };
        let fitted = overlay.center_legacy_ui((3840, 2160), (3840, 1080)).unwrap();
        assert_eq!(fitted.uv(3840, 2160), [0.0, 0.0, 1.0, 1.0, 0.25, 0.0, 0.75, 1.0]);
        assert_eq!(overlay.center_legacy_ui((3840, 2160), (2560, 1440)), None);
        // Narrower outputs: the full width, centered top to bottom.
        let tall = overlay.center_legacy_ui((3840, 2160), (1920, 1440)).unwrap();
        assert_eq!(tall.uv(3840, 2160), [0.0, 0.0, 1.0, 1.0, 0.0, 0.125, 1.0, 0.875]);
        let sixteen_ten = overlay.center_legacy_ui((3840, 2160), (2304, 1440)).unwrap().uv(3840, 2160);
        assert_eq!(&sixteen_ten[..5], &[0.0, 0.0, 1.0, 1.0, 0.0]);
        assert!((sixteen_ten[5] - 72.0 / 1440.0).abs() < 1e-6 && (sixteen_ten[7] - 1368.0 / 1440.0).abs() < 1e-6, "{sixteen_ten:?}");
        assert_eq!(Placement::WHOLE.center_legacy_ui((3840, 1080), (3840, 1080)), None);
        let placed = Placement { dest: Some([0.25, 0.25, 0.75, 0.75]), ..overlay };
        assert_eq!(placed.center_legacy_ui((3840, 2160), (3840, 1080)), None);
    }

    #[test]
    fn placements_are_texture_coordinates_and_screen_fractions() {
        assert!(Placement::WHOLE.is_whole(1920, 1080));
        // A source rectangle that is the whole texture is whole too.
        let all = Placement { source: Some([0, 0, 1920, 1080]), dest: Some([0.0, 0.0, 1.0, 1.0]) };
        assert!(all.is_whole(1920, 1080));
        // A dynamic resolution's 1280x720 of a 1920x1080 texture.
        let part = Placement { source: Some([0, 0, 1280, 720]), dest: None };
        assert!(!part.is_whole(1920, 1080));
        let uv = part.uv(1920, 1080);
        assert!((uv[2] - 2.0 / 3.0).abs() < 1e-6 && (uv[3] - 2.0 / 3.0).abs() < 1e-6, "{uv:?}");
        assert_eq!(&uv[4..], &[0.0, 0.0, 1.0, 1.0]);
        let placed = Placement { source: None, dest: Some([0.25, 0.0, 0.75, 1.0]) };
        assert_eq!(placed.uv(8, 8), [0.0, 0.0, 1.0, 1.0, 0.25, 0.0, 0.75, 1.0]);
    }
}
