//! The in-game route of the city camera bench kit: a benchmark tool, not a
//! game feature. Nothing of it runs unless `DARNER_BENCH_ROUTE` names a
//! route file and the remote block is open (`DARNER_REMOTE`,
//! `crate::remote`); then the block steps it at every pad poll and
//! Present, and it starts once the kit's tool raises route_go in the block.
//!
//! Why: the kit flew the player with a tool outside the process that read
//! the title's memory about 200 times a second and had rows written at every
//! Present and pad poll. Each read from outside takes the process's
//! address-space lock, which the write watch (`GetWriteWatch`) takes too: a
//! bench run spent several times the write watch time of normal play with
//! the same build. Here the layer itself moves the player along the route,
//! and no outside program touches the title's memory while it is flown: the
//! tool writes one word of the block to start, then only reads the block.
//!
//! The route file is the kit's: lines starting with a digit are
//! `SECONDS X Y Z [OVER]` (world metres, Z up), `# part: NAME FROM TO` names
//! a stretch in seconds (the tag record's segment, 1-based in file order).
//! Every point is raised by `DARNER_BENCH_ROUTE_UP` metres (default 50): the
//! title keeps the player's physics body in its in-the-air mode only with
//! nothing within about 15 m below him.
//!
//! What a step writes is what the kit's tool wrote, for the player the title
//! follows with its own camera: P = [image + 0x7efe9b0], O = [P + 0x38],
//! B = [O + 0x20]; P + 0x70 and O + 0x80 get the position in cell form (x, y
//! inside the 32 m cell, z, then the cell's two numbers as int16), and with
//! a body B + 0xc0 the same at the body's own offset (the three floats at
//! B + 0x140), B + 0x210 and B + 0x250 the world position, B + 0xd0, + 0x150
//! and + 0x170 the velocity (z + 0.5 while level, so the body does not
//! settle), and B + 0xe0, + 0x160 and + 0x180 zero (no spin).
//!
//! The phases (route_state in the block): holding the first point until the
//! body has been there 2 s (30 s at most, else given up), the route from
//! that moment (the route clock), then holding the last point 7 s, then
//! done: the writes stop and the player falls. Above the phase, route_state
//! says how much of the route (from 5 s on) had the body: the tool's clean
//! check. While flying and holding the last point, each Present gets the
//! route's tag record (segment, x, y, z, heading, speed) for the benchmark
//! record (`crate::bench`).
//!
//! The dev camera (`DARNER_BENCH_ROUTE_CAMERA=1`): the free camera flies the
//! route (not raised), and the player is held at the camera's x, y and
//! `DARNER_BENCH_ROUTE_CHAR_Z` (default 90 m) so the title fills the streets
//! around the camera. The camera: the debug director D = [image + 0x98c1488]
//! (its vtable at image + 0x65b1c60), both its frames (D + 0x20 and
//! D + 0x180, 0xb0 bytes each, from the template at image + 0xa02cf40:
//! right, forward and up rows, the position in cell form, depth of field
//! made neutral) and D + 0x258 = 1, D + 0x25d..0x25f = 0; the 8 bytes at
//! D + 0x258 are put back when the route ends. The heading is the route's
//! direction averaged over 0.75 s each side, the pitch -3 degrees.
//!
//! Memory: the title's pointers are read and its rows written in this
//! process by the remote block's copy (`crate::remote::load`,
//! `crate::remote::store`), not through `ReadProcessMemory`: to the guards
//! and the write watch a row written here is a store of the title's. Each
//! pointer must lie in the block's window, and whenever P, O or B is new its
//! rows' pages are checked with `VirtualQuery` (committed, not a guard page,
//! not no-access; read-only is the guards' and is served by them). A copy
//! that faults anyway (a body the title freed since) fails cleanly and the
//! step counts no body.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// In the title's image: the pointer to the player's entity.
const IMG_CHILD: u64 = 0x07ef_e9b0;

/// Positions are kept inside 32 m cells.
const CELL: f64 = 32.0;

/// The dev camera: the director's pointer, its vtable, the frame template.
const D_PTR: u64 = 0x098c_1488;
const D_VTABLE: u64 = 0x065b_1c60;
const FRAME_TEMPLATE: u64 = 0x0a02_cf40;
const FRAME_LEN: usize = 0xb0;
/// The heading table's step and its averaging half-width.
const DT: f64 = 0.02;
const EASE: f64 = 0.75;
/// The camera's pitch in degrees.
const PITCH: f64 = -3.0;

/// How long the body must have been at the first point before the route starts.
const HOLD_FIRST_S: f64 = 2.0;
/// Given up when the body has not held the first point that long by then.
const HOLD_FIRST_MAX_S: f64 = 30.0;
/// The last point is held this long after the route.
const HOLD_LAST_S: f64 = 7.0;
/// The clean check counts from this far into the route (its own hold at the start).
const CHECK_FROM_S: f64 = 5.0;

/// route_state phases (low byte); 0 is idle: no route asked for.
pub const HOLDING_FIRST: u32 = 1;
pub const FLYING: u32 = 2;
pub const HOLDING_LAST: u32 = 3;
pub const DONE: u32 = 4;
pub const GAVE_UP: u32 = 5;
pub const NO_ROUTE: u32 = 6;

/// A route: keys `[seconds, x, y, z]` raised, and named parts.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    keys: Vec<[f64; 4]>,
    parts: Vec<(String, f64, f64)>,
    /// Heading (degrees) every `DT` seconds: the direction of travel, held
    /// through stops, averaged over `EASE` seconds each side.
    hd: Vec<f64>,
}

impl Route {
    /// Reads the kit's route text; every point raised by `up` metres. `None`
    /// with fewer than two points or times going backwards.
    pub fn parse(text: &str, up: f64) -> Option<Route> {
        let mut keys = Vec::new();
        let mut parts = Vec::new();
        for line in text.lines() {
            let line = line.trim_start();
            if line.starts_with(|c: char| c.is_ascii_digit()) {
                let body = line.split('#').next().unwrap_or("");
                let v: Vec<f64> = body
                    .split_whitespace()
                    .take(4)
                    .filter_map(|w| w.parse().ok())
                    .collect();
                if v.len() < 4 {
                    return None;
                }
                keys.push([v[0], v[1], v[2], v[3] + up]);
            } else if let Some(rest) = line
                .strip_prefix('#')
                .map(str::trim_start)
                .and_then(|l| l.strip_prefix("part:"))
            {
                let w: Vec<&str> = rest.split_whitespace().collect();
                if let [name, from, to, ..] = w[..]
                    && let (Ok(from), Ok(to)) = (from.parse(), to.parse())
                {
                    parts.push((name.to_string(), from, to));
                }
            }
        }
        let ordered = keys.windows(2).all(|w| w[1][0] >= w[0][0]);
        if keys.len() < 2 || !ordered {
            return None;
        }
        let mut route = Route {
            keys,
            parts,
            hd: Vec::new(),
        };
        route.hd = route.headings();
        Some(route)
    }

    /// The heading table: positions every `DT`, speed by central
    /// differences, the angle of the nearest earlier moving sample (the first
    /// moving one before any), then a box average of its cosine and sine over
    /// `EASE` seconds each side, ends held.
    fn headings(&self) -> Vec<f64> {
        let n = (self.end() / DT).floor() as usize + 1;
        let p: Vec<[f64; 2]> = (0..n)
            .map(|i| {
                let q = self.at(i as f64 * DT).0;
                [q[0], q[1]]
            })
            .collect();
        let v: Vec<[f64; 2]> = (0..n)
            .map(|i| {
                let (a, b, span) = match (i, n) {
                    (_, 1) => (0, 0, 1.0),
                    (0, _) => (0, 1, DT),
                    (i, n) if i == n - 1 => (n - 2, n - 1, DT),
                    (i, _) => (i - 1, i + 1, 2.0 * DT),
                };
                [(p[b][0] - p[a][0]) / span, (p[b][1] - p[a][1]) / span]
            })
            .collect();
        let moving: Vec<bool> = v.iter().map(|v| v[0].hypot(v[1]) > 0.05).collect();
        let first = moving.iter().position(|&m| m).unwrap_or(0);
        let mut last: Option<usize> = None;
        let ang: Vec<f64> = (0..n)
            .map(|i| {
                if moving[i] {
                    last = Some(i);
                }
                let j = last.unwrap_or(first);
                v[j][1].atan2(v[j][0])
            })
            .collect();
        let w = (EASE / DT) as usize;
        let at = |i: isize| ang[i.clamp(0, n as isize - 1) as usize];
        (0..n as isize)
            .map(|i| {
                let (mut c, mut s) = (0.0, 0.0);
                for k in i - w as isize..=i + w as isize {
                    c += at(k).cos();
                    s += at(k).sin();
                }
                s.atan2(c).to_degrees()
            })
            .collect()
    }

    /// The camera's heading (degrees) at route second `t`.
    pub fn heading(&self, t: f64) -> f64 {
        let i = ((t.clamp(0.0, self.end()) / DT).round() as usize).min(self.hd.len() - 1);
        self.hd[i]
    }

    /// The route's length in seconds.
    pub fn end(&self) -> f64 {
        self.keys.last().map_or(0.0, |k| k[0])
    }

    /// Where the player is at route second `t` and how fast he moves there
    /// (straight lines between the points, held at both ends; no speed on a
    /// jump over 150 m/s, as the kit).
    pub fn at(&self, t: f64) -> ([f64; 3], [f64; 3]) {
        let k = &self.keys;
        let t = t.clamp(k[0][0], self.end());
        let i = k
            .windows(2)
            .position(|w| t <= w[1][0])
            .unwrap_or(k.len() - 2);
        let (a, b) = (k[i], k[i + 1]);
        let span = b[0] - a[0];
        let f = if span > 0.0 {
            ((t - a[0]) / span).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let pos = std::array::from_fn(|j| a[j + 1] + (b[j + 1] - a[j + 1]) * f);
        let d: [f64; 3] = std::array::from_fn(|j| b[j + 1] - a[j + 1]);
        let len = d.iter().map(|x| x * x).sum::<f64>().sqrt();
        let vel = if span > 0.0 && len / span < 150.0 {
            d.map(|x| x / span)
        } else {
            [0.0; 3]
        };
        (pos, vel)
    }

    /// The part (1-based, in file order) route second `t` is in; 0 for none.
    pub fn segment(&self, t: f64) -> u32 {
        self.parts
            .iter()
            .position(|&(_, a, b)| a <= t && t < b)
            .map_or(0, |i| i as u32 + 1)
    }

    /// The first point.
    pub fn first(&self) -> [f64; 3] {
        self.at(self.keys[0][0]).0
    }
}

/// A position in the title's cell form: x and y inside the 32 m cell, z, then
/// the cell's two numbers as int16 (rounded half to even, as the kit's Python).
pub fn cell_row(p: [f64; 3]) -> [u8; 16] {
    let cx = (p[0] / CELL).round_ties_even();
    let cy = (p[1] / CELL).round_ties_even();
    let mut row = [0u8; 16];
    row[0..4].copy_from_slice(&((p[0] - cx * CELL) as f32).to_le_bytes());
    row[4..8].copy_from_slice(&((p[1] - cy * CELL) as f32).to_le_bytes());
    row[8..12].copy_from_slice(&(p[2] as f32).to_le_bytes());
    row[12..14].copy_from_slice(&(cx as i16).to_le_bytes());
    row[14..16].copy_from_slice(&(cy as i16).to_le_bytes());
    row
}

/// route_state: the phase in the low byte, the body's share of the checked
/// steps in thousandths above it.
pub fn state_word(phase: u32, body_permille: u32) -> u32 {
    phase | (body_permille.min(1000) << 8)
}

/// The run's state between steps.
struct Run {
    route: Route,
    /// When route_go was seen.
    asked: Instant,
    phase: u32,
    /// Since when the body has held the first point.
    body_since: Option<Instant>,
    /// The route clock's zero, once flying.
    began: Option<Instant>,
    /// When the last point's hold began.
    end_hold: Option<Instant>,
    /// Checked steps, and those with a body.
    checked: u64,
    with_body: u64,
    /// P, O, B whose rows were last found usable (0: check again).
    known: (u64, u64, u64),
    /// Heading of the last moving step (degrees), for the tags.
    heading: f64,
    /// The tag record's own seq (even, never 0).
    seq: u32,
    /// The dev camera: `Some` in camera mode.
    camera: Option<CameraMode>,
}

/// The dev camera's state.
struct CameraMode {
    /// The player's height while he is held over the camera.
    char_z: f64,
    /// The director, the 8 bytes at D + 0x258 to put back, and the frame
    /// template; `None` until found.
    found: Option<(u64, [u8; 8], [u8; FRAME_LEN])>,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);

/// Set when the route file could not be read: it is not tried again.
static NO_ROUTE_FILE: AtomicBool = AtomicBool::new(false);

/// Whether `DARNER_BENCH_ROUTE` is set: read when the remote block opens.
#[allow(dead_code)]
pub(crate) fn wanted() -> bool {
    std::env::var_os("DARNER_BENCH_ROUTE").is_some_and(|v| !v.is_empty())
}

/// The route file, read once at the first route_go; `None` (and route_state
/// NO_ROUTE) when unset or not a route.
fn load_route() -> Option<Route> {
    let path = std::env::var_os("DARNER_BENCH_ROUTE").filter(|v| !v.is_empty())?;
    let up = if camera_mode() {
        0.0
    } else {
        std::env::var("DARNER_BENCH_ROUTE_UP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50.0)
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        let shown = std::path::Path::new(&path).display();
        tracing::warn!(path = %shown, "bench route not read: the file could not be read");
        return None;
    };
    let route = Route::parse(&text, up);
    let shown = std::path::Path::new(&path).display();
    match &route {
        Some(r) => tracing::info!(
            path = %shown,
            up,
            seconds = r.end(),
            "bench route loaded: the layer flies the player"
        ),
        None => tracing::warn!(path = %shown, "bench route not read: not a route file"),
    }
    route
}

/// `DARNER_BENCH_ROUTE_CAMERA=1`: the dev camera flies the route.
fn camera_mode() -> bool {
    std::env::var_os("DARNER_BENCH_ROUTE_CAMERA").is_some_and(|v| v == "1")
}

/// One step, at a Present (`frame` Some, tags written for it) or a pad poll.
/// `go` is whether the tool has asked for the route; `image` the title's
/// image base. Returns the new route_state and the tags for this Present.
pub fn step(
    go: bool,
    image: Option<u64>,
    frame: Option<u64>,
) -> Option<(u32, Option<crate::remote::Tags>)> {
    let mut slot = RUN.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        if !go {
            return None;
        }
        if NO_ROUTE_FILE.load(Ordering::Relaxed) {
            return Some((state_word(NO_ROUTE, 0), None));
        }
        let Some(route) = load_route() else {
            NO_ROUTE_FILE.store(true, Ordering::Relaxed);
            return Some((state_word(NO_ROUTE, 0), None));
        };
        *slot = Some(Run {
            route,
            asked: Instant::now(),
            phase: HOLDING_FIRST,
            body_since: None,
            began: None,
            end_hold: None,
            checked: 0,
            with_body: 0,
            known: (0, 0, 0),
            heading: 0.0,
            seq: 0,
            camera: camera_mode().then(|| CameraMode {
                char_z: std::env::var("DARNER_BENCH_ROUTE_CHAR_Z")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(90.0),
                found: None,
            }),
        });
    }
    let run = slot.as_mut()?;
    let now = Instant::now();
    let (tgt, vel, t) = match run.phase {
        HOLDING_FIRST => (run.route.first(), [0.0; 3], 0.0),
        FLYING => {
            let t = run
                .began
                .map_or(0.0, |b| now.duration_since(b).as_secs_f64());
            let (p, v) = run.route.at(t);
            (p, v, t)
        }
        HOLDING_LAST => (run.route.at(run.route.end()).0, [0.0; 3], run.route.end()),
        _ => return Some((state_word(run.phase, permille(run)), None)),
    };
    let body = match (image, run.camera.as_ref().map(|c| c.char_z)) {
        (None, _) => false,
        (Some(base), None) => {
            let bias = if vel[2].abs() < 0.1 { 0.5 } else { 0.0 };
            place(run, base, tgt, vel, bias)
        }
        (Some(base), Some(char_z)) => {
            let hdg = run.route.heading(t);
            if !put_camera(run, base, tgt, hdg) {
                run.phase = GAVE_UP;
                tracing::warn!(
                    "bench route: given up, the dev camera's director was not found or not writable"
                );
                return Some((state_word(run.phase, permille(run)), None));
            }
            place(
                run,
                base,
                [tgt[0], tgt[1], char_z],
                [vel[0], vel[1], 0.0],
                0.5,
            )
        }
    };
    match run.phase {
        HOLDING_FIRST => {
            run.body_since = if body {
                Some(run.body_since.unwrap_or(now))
            } else {
                None
            };
            if run
                .body_since
                .is_some_and(|s| now.duration_since(s).as_secs_f64() >= HOLD_FIRST_S)
            {
                run.phase = FLYING;
                run.began = Some(now);
                tracing::info!(
                    after_s = now.duration_since(run.asked).as_secs_f64(),
                    "bench route: the body held the first point; flying"
                );
            } else if now.duration_since(run.asked).as_secs_f64() > HOLD_FIRST_MAX_S {
                run.phase = GAVE_UP;
                tracing::warn!(
                    "bench route: given up, the body never held the first point for 2 s in 30 s"
                );
            }
        }
        FLYING => {
            if t >= CHECK_FROM_S {
                run.checked += 1;
                run.with_body += u64::from(body);
            }
            if t >= run.route.end() {
                run.phase = HOLDING_LAST;
                run.end_hold = Some(now);
            }
        }
        HOLDING_LAST => {
            if run
                .end_hold
                .is_some_and(|e| now.duration_since(e).as_secs_f64() >= HOLD_LAST_S)
            {
                release_camera(run);
                run.phase = DONE;
                tracing::info!(
                    body_permille = permille(run),
                    "bench route: done; the writes stop"
                );
            }
        }
        _ => {}
    }
    let speed = vel.iter().map(|x| x * x).sum::<f64>().sqrt();
    if run.camera.is_some() {
        run.heading = run.route.heading(t);
    } else if speed >= 0.05 {
        run.heading = vel[1].atan2(vel[0]).to_degrees();
    }
    if run.phase == GAVE_UP {
        release_camera(run);
    }
    let tags = frame
        .filter(|_| matches!(run.phase, FLYING | HOLDING_LAST))
        .map(|_| {
            run.seq = run.seq.wrapping_add(2).max(2);
            let hdg = if speed < 0.05 && run.camera.is_none() {
                0.0
            } else {
                run.heading
            };
            let f = |x: f64| (x as f32).to_bits();
            [
                run.seq,
                run.route.segment(t),
                f(tgt[0]),
                f(tgt[1]),
                f(tgt[2]),
                f(hdg),
                f(speed),
                f(tgt[2]),
            ]
        });
    Some((state_word(run.phase, permille(run)), tags))
}

fn permille(run: &Run) -> u32 {
    (run.with_body * 1000)
        .checked_div(run.checked)
        .map_or(0, |p| p as u32)
}

/// Whether `a` lies in the window of the title's memory (the remote block's).
fn inside(a: u64) -> bool {
    let (lo, hi) = crate::remote::WINDOW;
    (lo..hi).contains(&a)
}

/// The pointer the title keeps at `a`; 0 when the read faulted.
fn pointer_at(a: u64) -> u64 {
    let mut word = [0u8; 8];
    if crate::remote::load(a, &mut word) {
        u64::from_le_bytes(word)
    } else {
        0
    }
}

/// True when `[a, a + len)` is committed memory that is neither a guard
/// page nor no-access (one `VirtualQuery` a region). Read-only pages pass:
/// the guards make title memory so and serve a store to it.
fn usable(a: u64, len: u64) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    let mut at = a;
    while at < a + len {
        // SAFETY: a plain query of our own address space into a local.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = size_of::<MEMORY_BASIC_INFORMATION>();
        // SAFETY: as above.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, size) };
        if got == 0 || info.State != MEM_COMMIT || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0
        {
            return false;
        }
        let end = info.BaseAddress as u64 + info.RegionSize as u64;
        if end <= at {
            return false;
        }
        at = end;
    }
    true
}

/// Stores `bytes` at `a`; false when the store faulted.
fn put(a: u64, bytes: &[u8]) -> bool {
    crate::remote::store(a, bytes)
}

/// The camera's three rows (right, forward, up) for `heading` and `pitch` in degrees.
fn camera_rows(heading: f64, pitch: f64) -> [[f64; 3]; 3] {
    let (a, e) = (heading.to_radians(), pitch.to_radians());
    let f = [e.cos() * a.cos(), e.cos() * a.sin(), e.sin()];
    let r = [a.sin(), -a.cos(), 0.0];
    let u = [
        r[1] * f[2] - r[2] * f[1],
        r[2] * f[0] - r[0] * f[2],
        r[0] * f[1] - r[1] * f[0],
    ];
    [r, f, u]
}

/// One camera frame from the template.
pub fn camera_frame(template: &[u8; FRAME_LEN], pos: [f64; 3], heading: f64) -> [u8; FRAME_LEN] {
    let mut fb = *template;
    for (k, row) in camera_rows(heading, PITCH).iter().enumerate() {
        for (j, x) in row.iter().enumerate() {
            fb[16 * k + 4 * j..16 * k + 4 * j + 4].copy_from_slice(&(*x as f32).to_le_bytes());
        }
    }
    fb[0x30..0x40].copy_from_slice(&cell_row(pos));
    fb[0x70..0x74].copy_from_slice(&500.0f32.to_le_bytes());
    fb[0x74..0x78].copy_from_slice(&0.0f32.to_le_bytes());
    fb
}

/// Puts the dev camera at `pos` facing `heading`; false when the director is
/// not there (found once, then reused).
fn put_camera(run: &mut Run, image: u64, pos: [f64; 3], heading: f64) -> bool {
    let Some(cam) = run.camera.as_mut() else {
        return false;
    };
    if cam.found.is_none() {
        let d = pointer_at(image + D_PTR);
        if !inside(d) || !usable(d, 0x260) || pointer_at(d).wrapping_sub(image) != D_VTABLE {
            return false;
        }
        let mut st0 = [0u8; 8];
        let mut template = [0u8; FRAME_LEN];
        if !crate::remote::load(d + 0x258, &mut st0)
            || !crate::remote::load(image + FRAME_TEMPLATE, &mut template)
        {
            return false;
        }
        cam.found = Some((d, st0, template));
        tracing::info!(
            director = format_args!("{d:#x}"),
            "bench route: the dev camera flies the route"
        );
    }
    let Some((d, _, template)) = cam.found else {
        return false;
    };
    let fb = camera_frame(&template, pos, heading);
    put(d + 0x20, &fb)
        & put(d + 0x180, &fb)
        & put(d + 0x258, &1i32.to_le_bytes())
        & put(d + 0x25d, &[0, 0])
}

/// Gives the title its camera back: D + 0x258's 8 bytes as they were.
fn release_camera(run: &mut Run) {
    if let Some((d, st0, _)) = run.camera.as_mut().and_then(|c| c.found.take()) {
        put(d + 0x258, &st0);
        tracing::info!("bench route: the dev camera released");
    }
}

/// Writes the player's rows at `tgt` moving at `vel`; true when the body
/// exists and was written.
fn place(run: &mut Run, image: u64, tgt: [f64; 3], vel: [f64; 3], bias: f64) -> bool {
    let p = pointer_at(image + IMG_CHILD);
    if !inside(p) || (run.known.0 != p && !usable(p, 0x80)) {
        return false;
    }
    let o = pointer_at(p + 0x38);
    if !inside(o) || (run.known.1 != o && !usable(o, 0x90)) {
        return false;
    }
    let b = pointer_at(o + 0x20);
    let mut body = inside(b) && (run.known.2 == b || usable(b, 0x260));
    run.known = (p, o, if body { b } else { 0 });
    if body {
        let mut raw = [0u8; 12];
        let off: [f32; 3] = if crate::remote::load(b + 0x140, &mut raw) {
            std::array::from_fn(|j| f32::from_le_bytes(raw[4 * j..4 * j + 4].try_into().unwrap()))
        } else {
            [f32::NAN; 3]
        };
        let off = if off.iter().all(|x| x.is_finite() && x.abs() < 3.0) {
            off.map(f64::from)
        } else {
            [0.0; 3]
        };
        body &= put(
            b + 0xc0,
            &cell_row(std::array::from_fn(|j| tgt[j] + off[j])),
        );
        let world: Vec<u8> = tgt.iter().flat_map(|&x| (x as f32).to_le_bytes()).collect();
        body &= put(b + 0x210, &world) & put(b + 0x250, &world);
        let v: Vec<u8> = [vel[0], vel[1], vel[2] + bias, 0.0]
            .iter()
            .flat_map(|&x| (x as f32).to_le_bytes())
            .collect();
        for at in [0xd0, 0x150, 0x170] {
            body &= put(b + at, &v);
        }
        for at in [0xe0, 0x160, 0x180] {
            body &= put(b + at, &[0u8; 16]);
        }
        if !body {
            run.known.2 = 0;
        }
    }
    let row = cell_row(tgt);
    if !(put(p + 0x70, &row) & put(o + 0x80, &row)) {
        run.known = (0, 0, 0);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTE: &str = "# name: t\n# part: fast 1.0 3.0\n# part: slow 3.0 4.0\n0.00 0 0 10 8.0  # start\n2.00 20 0 10\n4.00 20 10 12 8.0\n";

    #[test]
    fn a_route_is_read_raised_and_followed() {
        let r = Route::parse(ROUTE, 50.0).unwrap();
        assert_eq!(r.end(), 4.0);
        assert_eq!(r.first(), [0.0, 0.0, 60.0]);
        let (p, v) = r.at(1.0);
        assert_eq!(p, [10.0, 0.0, 60.0]);
        assert_eq!(v, [10.0, 0.0, 0.0]);
        let (p, v) = r.at(3.0);
        assert_eq!(p, [20.0, 5.0, 61.0]);
        assert_eq!(v, [0.0, 5.0, 1.0]);
        assert_eq!(r.at(9.0).0, [20.0, 10.0, 62.0]);
        assert_eq!(
            (
                r.segment(0.5),
                r.segment(1.0),
                r.segment(3.5),
                r.segment(4.0)
            ),
            (0, 1, 2, 0)
        );
    }

    #[test]
    fn the_camera_faces_the_way_the_route_goes() {
        let r = Route::parse(
            "0 0 0 10\n5 0 0 10\n15 100 0 10\n25 100 100 10\n30 100 100 10\n",
            0.0,
        )
        .unwrap();
        assert!(
            (r.heading(0.0) - 0.0).abs() < 1e-6,
            "a hold takes the first moving heading: {}",
            r.heading(0.0)
        );
        assert!((r.heading(10.0) - 0.0).abs() < 1e-6);
        assert!((r.heading(20.0) - 90.0).abs() < 1e-6);
        assert!(
            (r.heading(30.0) - 90.0).abs() < 1e-6,
            "held after the end: {}",
            r.heading(30.0)
        );
        let mid = r.heading(15.0);
        assert!(mid > 30.0 && mid < 60.0, "eased through the corner: {mid}");
        let t = [7u8; FRAME_LEN];
        let fb = camera_frame(&t, [10.0, 20.0, 30.0], 90.0);
        let f = |i: usize| f32::from_le_bytes(fb[i..i + 4].try_into().unwrap());
        // facing +y: right is +x, forward (0, cos -3, sin -3)
        assert!((f(0) - 1.0).abs() < 1e-6 && f(4).abs() < 1e-6);
        assert!(f(16).abs() < 1e-6 && (f(20) - (-3f32).to_radians().cos()).abs() < 1e-6);
        assert_eq!((fb[12], fb[0x40], f(0x70), f(0x74)), (7, 7, 500.0, 0.0));
    }

    #[test]
    fn not_a_route() {
        assert_eq!(Route::parse("# nothing\n", 0.0), None);
        assert_eq!(Route::parse("0 1 2 3\n", 0.0), None);
        assert_eq!(Route::parse("2 0 0 0\n1 0 0 0\n", 0.0), None);
    }

    #[test]
    fn cells_as_the_kit_writes_them() {
        let f = |row: &[u8; 16], i: usize| f32::from_le_bytes(row[i..i + 4].try_into().unwrap());
        let h = |row: &[u8; 16], i: usize| i16::from_le_bytes(row[i..i + 2].try_into().unwrap());
        // -690 / 32 = -21.56 -> -22, -690 + 704 = 14; 300 / 32 = 9.375 -> 9, 300 - 288 = 12
        let a = cell_row([-690.0, 300.0, 60.1]);
        assert_eq!(
            (f(&a, 0), f(&a, 4), f(&a, 8), h(&a, 12), h(&a, 14)),
            (14.0, 12.0, 60.1, -22, 9)
        );
        // half to even: 16 / 32 = 0.5 -> 0, 48 / 32 = 1.5 -> 2
        let b = cell_row([16.0, 48.0, 0.0]);
        assert_eq!((h(&b, 12), h(&b, 14)), (0, 2));
    }

    #[test]
    fn state_words() {
        assert_eq!(state_word(DONE, 987), DONE | (987 << 8));
        assert_eq!(state_word(FLYING, 5000) >> 8, 1000);
    }
}
