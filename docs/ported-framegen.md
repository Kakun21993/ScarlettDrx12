# The port source's frame generation against Darner's (ROADMAP E1)

This note compares the frame generation of the port source (`reference/port-source/`, read-only)
with Darner Main at `33ff92cc4`. It says, item by item, which side does it better and
why, whether the item needs the port source's direct NGX path, and which follow-up row should
port it: **E2a** (FSR 3 frame generation), **E2b** (DLSS frame generation and the
interface-free frame, keeping Streamline), **E2c** (the port source's own motion-vector frame
generation), or **keep** (Darner's stays as it is).

**The rule (E1, E2b):** DLSS frame generation stays on Streamline. The port source's direct NGX
path is ported only after a test on an RTX 30 card with MFG Unlocker shows that
Unlocker still works; a change that breaks it is not taken.

## Files compared

port-source paths are under `reference/port-source/crates/*-gpu/src/`; Darner paths are under
`crates/darner-gpu/src/`.

| The port source | What it is | Darner counterpart |
|---|---|---|
| `dlssfg.rs` | the port source's default DLSS frame generation: NGX called directly, frames shown by the port source's own pacing thread; also drives FSR, MVFG and DittoSR | `streamline.rs` (Streamline drives DLSS-G and paces) |
| `slfg.rs` | DLSS-G through Streamline, opt-in (`*_FG_BACKEND=streamline`); its header says it was ported from Darner (`slfg.rs:1-4`) | `streamline.rs` |
| `slfg/abi.rs` | Streamline C ABI | `streamline/abi.rs` (byte-for-byte the same file: `diff` prints nothing) |
| `fsrfg.rs` | AMD frame generation, driven by hand (no AMD swap chain) | `streamline/fsr.rs` (AMD's frame interpolation swap chain), `streamline/fsr/camera.rs` |
| `hudless.rs` | copy of the frame before the interface is drawn | `streamline.rs:2870-3089` |
| `mvfg.rs`, `mvfg.hlsl` | the port source's own frame generator from motion vectors and depth | none |
| `hud_layout.rs` | minimap placement and scale (not frame generation, see section 8) | none |
| (none) | | `streamline/fg_rect.rs` (FSR generation rectangle for letterbox bars) |

Darner's own write-up of its path is `docs/dlss.md`, sections "How it works" and
"Limits". This note does not repeat it.

## How to read this note

- Every claim names a file and line that was read. Where a reason or an effect is
  worked out and not written in the code, it says **inferred**.
- No speed figures: none of these files states one for frame generation. Every
  cost below is **not measured**.
- "Needs NGX path: yes" means the item only works on the port source's direct NGX path, so the
  rule above blocks it.

## 1. How DLSS frame generation is driven

**The port source (default).** `*_FG_BACKEND` unset means the port source's own path, "on Windows and
under Wine alike" (`slfg.rs:19-20`, `slfg.rs:66-81`). The port source makes NGX's frame
generation feature itself (feature 11, `dlssfg.rs:103`; `make_ngx`,
`dlssfg.rs:1264-1298`). At each title present it records one NGX evaluation per
generated frame on a list of its own (`dlssfg.rs:1659-1665`, `evaluate` at
`dlssfg.rs:1317-1392`). It reads the card's limit from NGX's capability map
(`FrameGeneration.Available`, `DLSSG.MultiFrameCountMax`, `dlssfg.rs:404-434`) and
never asks for more than 3 generated frames, that is 4x (`dlssfg.rs:105-106`).

**The port source (opt-in).** `slfg.rs` loads Streamline, makes the queue and swap chain through
its proxies, and tags depth and motion vectors at each present (`slfg.rs:640-719`).
When it is live, the port source's own path stays out (the port source `host.rs:13159-13163`).

**Darner.** Streamline only, manual hooking (`streamline.rs:1-33`; `docs/dlss.md`
"How it works"). Up to 6 frames shown for each rendered one (`DARNER_FRAMEGEN_X=2..6`,
`streamline.rs:3436-3443`), clamped to what the driver reports
(`dlssg_generated_frames`, `streamline.rs:3415-3434`). MFG Unlocker is loaded and
recognised: with it, DLSS-G is asked for whatever the card answers
(`streamline.rs:466-475`, `streamline.rs:855-870`).

**Verdict: keep Darner's.** It follows the rule, it reaches 6x where the port source stops at
4x, and it is the path the MFG Unlocker support is written for. The port source's direct path
also needs the port source's own NGX loader (`crate::dlss::ngx()`, `dlssfg.rs:405`); Darner
loads NGX only through Streamline (inferred from `streamline.rs:290-307`, which has
no NGX entry points).

- Needs NGX path: **yes**. Row: **keep**.

### 1a. The port source's `slfg.rs` against Darner's `streamline.rs`

`slfg.rs` is a cut-down copy of Darner's path. Darner already has everything in it,
and more:

| Point | the port source `slfg.rs` | Darner `streamline.rs` | Better |
|---|---|---|---|
| Colour without the interface tagged | no: only depth and motion vectors (`slfg.rs:673-676`) | yes, `BUFFER_HUDLESS_COLOR`, and on Series S also `BUFFER_UI_COLOR_AND_ALPHA` (`streamline.rs:3201-3220`) | Darner |
| Card's frame limit | asked once and cached (`slfg.rs:725-735`) | asked again at each switch, with the back buffers and size (`streamline.rs:3296-3311`) | Darner |
| Generation stuck at one frame | no watch | switched off and on after 90 presents, at most 3 tries in a row (`streamline.rs:3650-3698`, `streamline.rs:3618-3644`) | Darner |
| Pause or idle | no veto | `pause_idle_active` vetoes generation (`streamline.rs:3285-3286`) | Darner |
| Out-of-VRAM warning code 39 | taken as set (`slfg.rs:750`) | taken as set, with a warning (`streamline.rs:3336-3347`) | same, Darner says more |
| Back buffers | `*_SL_BUFFERS`, default 4 (`slfg.rs:163-169`) | the host's live count (`streamline.rs:3299`, `streamline.rs:3318`) | Darner (inferred: one source of truth) |
| Camera constants | from the title's camera record if found (section 3) | made, identity motion (`streamline/plan.rs:352-389`) | the port source, see section 3 |

- Needs NGX path: **no**. Row: **keep** (except the camera, section 3).

## 2. Presenting and pacing

**The port source.** At a title present, the port source generates on its own list, shows the first
generated frame at once, and queues the rest plus the title's own frame at even
steps of the title's frame time (`dlssfg.rs:1787-1799`). The step is half the last
step and half the one before, clamped to 4..100 ms (`dlssfg.rs:1519-1526`). A thread
of its own shows them (`pacer`, `dlssfg.rs:1823-1876`). The steps start when the card
has made the first generated frame, at most a quarter frame late
(`*_FG_PACE_MADE`, on by default, `dlssfg.rs:1815-1821`, `dlssfg.rs:1835-1855`).
A late pacer skips generated frames whose time has passed but never the title's own
(`take_due`, `dlssfg.rs:868-900`). At the next title present, generated frames still
waiting are dropped and the title's frame is shown (`catch_up`,
`dlssfg.rs:1112-1128`). The title's present never waits (`dlssfg.rs:36-40`).

**Darner.** DLSS-G's own swap chain paces (Streamline owns it, `streamline.rs:13-17`);
FSR 3 uses AMD's frame interpolation swap chain, which paces (`streamline/fsr.rs:4-9`,
`streamline/fsr.rs:562-623`). Darner's own present hold is bypassed for Streamline's
swap chain (`streamline.rs:367-372`; `docs/dlss.md`, "Latency and NVIDIA Reflex").

**Verdict: keep Darner's for DLSS-G and FSR.** The vendor's swap chain is the paced
path each vendor supports. The port source's pacer is written carefully, but it exists to show
frames made outside a vendor swap chain. It makes no NGX call itself
(`dlssfg.rs:1044-1110`, `dlssfg.rs:1823-1876`), so it is not blocked by the rule; it
is needed only if E2c brings MVFG, whose frames have no other way to the screen
(inferred).

- Needs NGX path: **no** for the pacer itself; **yes** as the port source uses it for DLSS.
  Row: **keep** for DLSS and FSR; **E2c** only as MVFG's presenter.

## 3. Camera given to frame generation

**The port source.** The app reads the title's viewport record (camera matrix, near, far, field
of view, aspect) on the thread that records the upscaler dispatch
(`reference/port-source/apps/*/src/hooks.rs:1636-1667`). The record's offsets come from a per-build
hook table (`reference/port-source/crates/*-game/src/hooks.rs:275-300`), so it only works on known builds
(`reference/port-source/apps/*/src/hooks.rs:1669-1682`). The camera is used only if it is a clean
rotation plus translation and its planes and field of view match the dispatch
(`View::of`, `dlssfg.rs:723-779`). From it the port source builds the projection, the
clip-to-previous-clip matrices and the camera axes (`dlssfg.rs:781-791`). On the
Streamline path, a frame without a usable record falls back to Darner's way, a
projection-only camera (`dlssfg.rs:1965-1995`), and a switch between the two starts
generation anew (`dlssfg.rs:2010-2013`). The Streamline constants are then filled
from it (`dlssfg.rs:2039-2072`).

**Darner.** No camera matrices for DLSS-G: projection from the dispatch, the camera at
the origin, clip-to-previous-clip the identity, "camera motion is in the motion
vectors" (`streamline/plan.rs:352-389`; `docs/dlss.md` "Limits": "Camera matrices are
made, not the title's"). Darner does have a real camera pose: `fsr/camera.rs` decodes
it from the title's full-screen velocity pass, with no per-build offsets
(`streamline/fsr/camera.rs:1-3`, `streamline/fsr/camera.rs:72-106`). But it is
recorded only when FSR 4 frame generation is active (Darner `draw.rs:7229-7232`,
`host.rs:12086-12091`) and only FSR 4 uses it (`streamline/fsr.rs:937-942`).

**Verdict: the port source's idea is better, the source should be Darner's.** NVIDIA's constants
have fields for camera motion and pose; filling them with the real camera could help
DLSS-G where motion vectors are wrong (inferred; `docs/dlss.md` "Limits" names wrong
motion vectors inside silhouettes). Not measured. For E2b: compute the
clip-to-previous-clip matrices and camera axes the way the port source does
(`dlssfg.rs:706-792`, `dlssfg.rs:2039-2072`), from Darner's velocity-pass pose
recorded also for DLSS-G, and keep the identity fallback plus the "start anew on a
source switch" rule. Do not port the port source's per-build viewport hook table.

- Needs NGX path: **no** (the port source's Streamline path uses it too, `slfg.rs:662-667`).
  Row: **E2b**.

## 4. Depth and motion vector inputs

**The port source.** At every upscaler dispatch while frame generation is on, the port source copies depth
and motion vectors into textures of its own, in the title's list where the dispatch
stands (`dispatched`, `dlssfg.rs:609-668`). One pair of copies is reused while sizes
match (`input_copies`, `dlssfg.rs:578-607`). The inputs wait by title list until that
list is submitted (`dlssfg.rs:670-688`); a reset not taken by a present is carried on
(`dlssfg.rs:682-683`).

**Darner.** By default the present tags the title's own textures in the state the
submitted lists left them in, which needs the line of submissions
(`streamline.rs:781-788`, `streamline.rs:3116-3125`). Copies ("snapshots") are made
at the upscaling with `DARNER_FRAMEGEN_SNAPSHOT=1`, or when the inputs are aliased
textures (`streamline.rs:1901-1919`, `streamline.rs:2055-2068`). Snapshots come from a
pool of up to 8, retired by a fence signalled after each present
(`streamline.rs:2085-2110`, `streamline.rs:2137-2186`). FSR 3 reads the copies when
there is no line (`streamline/fsr.rs:860-873`).

**Verdict: Darner already has it.** The port source always copies; Darner copies when asked or
when needed, with a safer pool. Whether copies should be Darner's default is a test
question, not a port. The port source's single reused pair relies on queue order to stay
correct (inferred from `dlssfg.rs:31-34`), which Darner's pool does not need.

- Needs NGX path: **no**. Row: **keep**.

## 5. The colour without the interface (HUD-less frame)

Both detect the same draw: the title's interface composite, by the same two shader
hashes, one triangle, into a texture the title presents (`hudless.rs:33-38`,
`hudless.rs:118-126`; `streamline.rs:2870-2878`, `streamline.rs:2949-2960`). The port source's
file says it mirrors Darner's lineage (`hudless.rs:7`). Darner's design is in
`docs/dlss.md`, "The colour without the interface on Series X". The differences:

| Point | the port source | Darner | Better |
|---|---|---|---|
| Copy textures | 4, and a texture still named by a pending or submitted copy is never written over; counted as "busy" when all 4 are in use (`hudless.rs:202-258`) | 2, picked by `id % 2` with no busy check (`streamline.rs:3023-3058`) | the port source (inferred: with a third copy in flight, Darner's can overwrite a frame not yet presented) |
| When copies are made | only while frame generation is on (`hudless.rs:46-59`) | whenever the swap chain is Streamline's and frame generation is ready (`streamline.rs:1818`), even if the menu asked it off (inferred from `hudless_wanted`, `streamline.rs:2880-2885`) | the port source (cost not measured) |
| Taken at every present | yes, so an old copy is never used for a later frame (`dlssfg.rs:1493-1498`, `hudless.rs:280-318`) | DLSS path: only while frame generation is active and there is no interface plane (`streamline.rs:3174`); FSR path: at every present (`streamline/fsr.rs:826-833`); stale copies bounded at 8 (`streamline.rs:3070-3072`) | the port source, slightly |
| Barriers around the copy | the port source's layout tracking (`hudless.rs:153-175`) | Darner's state tracking and mode-2 alias check (`streamline.rs:2985-2996`) | keep Darner's (each fits its own host) |
| Log of other pipelines | names them with their shader hashes (`hudless.rs:133-143`) | names them, no hashes (`streamline.rs:2961-2975`) | the port source, small |
| Tagged to Streamline | no (section 1a) | yes (`streamline.rs:3211-3217`) | Darner |

**Verdict:** port the 4-texture ring with the busy check, "copy only while frame
generation is asked", and the hash in the log, into Darner's `before_target_draw` and
`hudless_texture`. Keep Darner's barriers and tagging.

- Needs NGX path: **no**. Row: **E2b**.

### 5a. Interface planes (Series S) and putting the interface back

**The port source.** When the title presents its interface as a separate plane, the port source generates
from the scene alone and blends copies of the interface planes over every frame it
shows, so no interface goes through generation (`dlssfg.rs:42-49`,
`dlssfg.rs:1085-1087`). For DittoSR it gives the generator the interface-free frame
and then puts the interface back, unmoved, with an MVFG shader pass
(`dlssfg.rs:1668-1709`; `mvfg::interface`, `mvfg.rs:586-673`; `mvfg.hlsl:483-501`).

**Darner.** Tags the scene plane as the colour without the interface and the
interface plane as interface colour and alpha, except on HDR output
(`streamline.rs:3201-3210`). FSR gets the scene plane as its interface-free frame
(`streamline/fsr.rs:827-828`).

**Verdict: keep Darner's for DLSS-G and FSR.** The port source's blending needs its own
presenter, which Streamline does not allow (inferred: Streamline presents the
generated frames itself, `slfg.rs:12-14`). The "put the interface back" pass is
useful only with MVFG.

- Needs NGX path: **yes** for the port source's DLSS use. Row: **keep**; the interface pass
  goes with **E2c**.

## 6. FSR 3 frame generation

**The port source.** Drives AMD's context by hand, without AMD's replacement swap chain,
with `NO_SWAPCHAIN_CONTEXT_NOTIFY` (`fsrfg.rs:7-13`, `fsrfg.rs:52-53`). Per frame:
configure, prepare, generate, on the port source's list, in the order FSR 4 requires
(`fsrfg.rs:15-23`, `fsrfg.rs:298-379`). The port source's pacer shows the result (section 2).
It runs AMD's newest frame generation for the card (`fsrfg.rs:1-5`). It can also run
DittoSR's runtime on the same path (`fsrfg.rs:29-35`, `dlssfg.rs:13-15`).

**Darner.** Uses AMD's frame interpolation swap chain, which calls the generation
and paces (`streamline/fsr.rs:4-9`, `streamline/fsr.rs:625-714`,
`streamline/fsr.rs:783-792`). Prepares and configures in the last list before the
present (`streamline/fsr.rs:794-1055`). FSR 4's ML providers are opt-in and checked
by version (`streamline/fsr.rs:585-607`, `streamline/fsr.rs:1122-1137`).

| Point | the port source | Darner | Better |
|---|---|---|---|
| Who shows the frames | the port source's pacer | AMD's swap chain | Darner (AMD's supported path; the ported way needs its presenter) |
| Generation rectangle (letterbox) | whole picture always (`fsrfg.rs:301`) | `DARNER_FG_RECT`, manual or auto bars (`streamline/fg_rect.rs:1-19`, `streamline/fsr.rs:1022-1025`) | Darner |
| Interface-free frame | given in the configuration (`fsrfg.rs:312`) | given, checked for size, and its own format told to the context (`streamline/fsr.rs:834-847`, `streamline/fsr.rs:1094-1100`) | Darner |
| Camera pose | the title's camera record (`dlssfg.rs:1678-1697`) | none for FSR 3 ("the analytical provider does not use the pose", `streamline/fsr/camera.rs:18-25`), velocity-pass pose for FSR 4 (`streamline/fsr.rs:937-942`) | same in effect; keep Darner's |
| HDR picture | scRGB transfer, 0..80 nits luminance (`fsrfg.rs:358-369`) | HDR creation flag for a float back buffer (`streamline/fsr.rs:1163-1167`); the swap chain fills the generation | not compared (different drivers of the same call) |
| Context remade on change | size, render size, flags (`dlssfg.rs:814-824`) | size, render size, format, flags, interface format (`streamline/fsr.rs:893-909`) | Darner |
| Failures | given up after 8 in a row (`dlssfg.rs:122-124`, `dlssfg.rs:1771-1774`) | a refused size is not asked again (`streamline/fsr.rs:910-925`) | about the same |
| DittoSR | yes | no | the port source, but it is a third-party runtime outside this task |
| Upscaler needed | any of the port source's own (`dlssfg.rs:9-11`) | DLSS upscaling for FSR 3 (`streamline/fsr.rs:537-545`, `streamline.rs:529-550`, which give the title-specific reason) | the port source is freer; Darner's limit has a written reason, so no port is proposed |

**Verdict: keep Darner's.** No item in `fsrfg.rs` is better than what
`streamline/fsr.rs` and `fg_rect.rs` already do on AMD's own swap chain. E2a has
nothing to port from this comparison (DittoSR would be a separate task).

- Needs NGX path: **no**. Row: **keep** (E2a: nothing found).

## 7. The port source's own motion-vector frame generation (MVFG)

**What it is.** A frame generator in one HLSL file, compiled per pass with
`D3DCompile` at `cs_5_1` (`mvfg.rs:16-18`, `mvfg.hlsl:1-12`). It needs no vendor
runtime, "so it runs on any card", and generates 1 to 3 frames, 2x to 4x
(`mvfg.rs:1-3`, `mvfg.rs:33-34`). It moves the newer frame's pixels to the time being
made, fills gaps from a motion pyramid, and blends the two frames where both see a
pixel (`mvfg.rs:5-10`). It keeps the previous frame's picture, depth and motion
vectors itself (`mvfg.rs:12-14`). Rules can be switched off for comparison with
`*_MVFG_OFF` (`mvfg.rs:66-90`). It says its rules were tuned on the PS5 version
of the title (`mvfg.rs:5-6`, `mvfg.hlsl:1-3`); no test data ships with it.

**What it needs from the rest of the port source.** The same inputs as FSR (`mvfg.rs:12`;
`mvfg::Frame`, `mvfg.rs:110-127`, which has no camera). A presenter to show its
frames: the port source's pacer (section 2). An interface-free frame and the interface pass to
keep the HUD still (section 5a). In the port source it is gated on a camera source
(`dlssfg.rs:438-444`) and skipped for frames without one (`dlssfg.rs:1538-1552`),
although it never reads the camera (inferred from `mvfg::Frame`).

**Darner.** Nothing like it. DLSS-G needs an RTX 40 or newer, or a mod
(`streamline.rs:693-731`); FSR 3 gives 2x at most (`streamline.rs:740-745`).

**Verdict: worth an opt-in try in E2c, after E2b.** It is the only way here to more
than 2x on cards without DLSS-G and without a mod (inferred from the two lines
above). Its quality and cost on Darner are **not measured**; the port source's own memory
estimate is a formula, not a measurement (`mvfg.rs:372`). E2c needs three pieces:
`mvfg.rs` and `mvfg.hlsl`; a presenter (the port source's pacer and `Presenting::show`,
`dlssfg.rs:902-1180`, `dlssfg.rs:1823-1876`, without the NGX parts); and the
interface pass. It must stay off whenever Streamline or AMD's swap chain owns the
present, as the port source keeps its own path out when Streamline is live
(the port source `host.rs:13159-13163`). It should not copy the port source's camera gate.

- Needs NGX path: **no** (none of MVFG, its interface pass or the pacer calls NGX).
  Row: **E2c**.

## 8. `hud_layout.rs` (not frame generation)

It moves and scales the minimap: "Experimental minimap placement and scale, applied
before HUD composition" (`hud_layout.rs:1`). It changes the viewport of some
interface draws into the 3840x2160 interface target (`hud_layout.rs:78-97`;
The port source `draw.rs:6195-6244`) and turns off one 16:9 viewport fit in the port source's plane composer
(the port source `planes.rs:392`). No frame generation code reads it (`grep hud_layout::` finds only
`draw.rs`, `planes.rs` and the settings and mouse code in `*-hle`). It does not
change the interface composite draw that the HUD-less copy watches (inferred: it
touches viewports, not the composite's shaders).

- Needs NGX path: **no**. Row: **none** (out of E1's scope; a separate task if wanted).

## 9. Smaller points

- **HDR with DLSS-G.** The port source's NGX path tells NGX the colour is HDR for a float back
  buffer (`dlssfg.rs:1370`). Darner's Streamline path reports status 4 ("HDR format")
  and lists HDR as not supported (`streamline.rs:3611-3616`; `docs/dlss.md`
  "Limits"). Whether NGX accepts it is not tested here. Needs NGX path: **yes**.
  Row: **keep**.
- **Generator choice at run time.** The port source switches between DLSS, FSR, MVFG and DittoSR
  at the next present, keeping one presenter (`dlssfg.rs:51-77`,
  `dlssfg.rs:1419-1475`). Darner picks DLSS-G or FSR 3 by which swap chain was made
  (`streamline.rs:1772-1815`, `streamline/fsr.rs:562-580`). the ported way depends on its
  own presenter. Needs NGX path: **yes** for DLSS. Row: **keep**.
- **Reflex.** Both send PCL markers and the Reflex sleep through Streamline when
  DLSS-G is on (`slfg.rs:581-613`; `streamline.rs:3141-3166`). Darner's covers more
  (stand-alone Reflex, a latency read-out: `streamline.rs:3529-3570`). Row: **keep**.
- **Diagnostics.** Darner has a stand-alone check, `darner upscaler-check`
  (`streamline.rs:3719-3732`) and a start notice that names the reason frame
  generation is off (`streamline.rs:661-768`). The port source has a per-generator report line
  (`dlssfg.rs:1878-1929`). Row: **keep**.

## Summary

| Item | the port source | Darner | Better | Needs NGX path | Row |
|---|---|---|---|---|---|
| 1. DLSS-G driver | NGX direct, own pacer, up to 4x (`dlssfg.rs:103-106`, `1264-1392`) | Streamline, up to 6x, MFG Unlocker aware (`streamline.rs:3415-3443`, `466-475`) | Darner | yes | keep |
| 1a. The port source's Streamline copy | no HUD-less tag, limit cached (`slfg.rs:673-676`, `725-735`) | HUD-less and UI tags, stuck watch, pause veto (`streamline.rs:3201-3220`, `3650-3698`, `3285`) | Darner | no | keep |
| 2. Presenting and pacing | own thread, even steps, anchored to the first frame made (`dlssfg.rs:1787-1876`) | vendor swap chains pace (`streamline.rs:13-17`, `fsr.rs:4-9`) | Darner for DLSS/FSR | pacer itself no | keep; E2c as MVFG's presenter |
| 3. Camera for DLSS-G | title's camera, checked, clip-to-previous matrices (`dlssfg.rs:723-791`, `2039-2072`) | identity motion, origin camera (`plan.rs:352-389`); pose exists for FSR 4 only (`fsr/camera.rs`) | the port source's idea, Darner's pose as source | no | E2b |
| 4. Depth and motion inputs | always copied at dispatch (`dlssfg.rs:609-668`) | live by default, snapshots opt-in with a fenced pool (`streamline.rs:1901-1919`, `2137-2186`) | Darner already has it | no | keep |
| 5. HUD-less copy | 4-texture ring with busy check, only while on, taken every present (`hudless.rs:46-59`, `202-258`, `280-318`) | 2 textures by `id % 2`, copies while ready (`streamline.rs:3023-3058`, `1818`) | the port source | no | E2b |
| 5a. Interface planes, interface pass | blended after generation; MVFG pass puts HUD back (`dlssfg.rs:42-49`, `mvfg.rs:586-673`) | HUD-less and UI tags (`streamline.rs:3201-3210`) | Darner for DLSS/FSR | yes (as the port source uses it) | keep; pass with E2c |
| 6. FSR 3 frame generation | by hand, no AMD swap chain, whole picture (`fsrfg.rs:7-13`, `301`) | AMD swap chain, letterbox rect, HUD-less format (`fsr.rs:625-714`, `fg_rect.rs`, `fsr.rs:1094-1100`) | Darner | no | keep (E2a: nothing found) |
| 7. MVFG | own generator, any card, 2x-4x (`mvfg.rs:1-3`, `33-34`) | none | the port source (quality and cost not measured) | no | E2c |
| 8. `hud_layout.rs` | minimap layout (`hud_layout.rs:1`) | none | not frame generation | no | none |
| 9. HDR with DLSS-G | tells NGX (`dlssfg.rs:1370`) | status 4, not supported (`docs/dlss.md` "Limits") | untested | yes | keep |
| 9. Run-time generator switch | one presenter for all (`dlssfg.rs:1419-1475`) | by swap chain made (`streamline.rs:1772-1815`) | the port source, but needs its presenter | yes (DLSS) | keep |
