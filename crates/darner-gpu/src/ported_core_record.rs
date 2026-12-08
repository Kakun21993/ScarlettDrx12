//! `DARNER_PORTED_CORE_RECORD=1`: the port source's way of recording the
//! title's lists into host lists, for what its recording path does once per
//! list (or not at all) where the layer did it once per draw. Off by default.
//!
//! Four parts, all on with `1`; a `+`-separated list of their names turns on
//! only those (`DARNER_PORTED_CORE_RECORD=inputs+targets`), to tell them
//! apart in a run:
//!
//! - `barriers`: the title's barrier groups are passed through to the host
//!   as it states them (the port source's `title_groups`), in the form the
//!   layer's texture states allow: `crate::list`'s `enhanced` (its global and
//!   buffer entries as global barriers with the title's own sync and access,
//!   its texture entries as moves of the list's state tracking at the
//!   title's barrier, where the port source records a texture barrier). A
//!   legacy transition of the title's already drives the same tracking
//!   (`crate::list` `host_barrier`, the port source's `title_transition`),
//!   and a submission already leaves each texture's state as its lists'
//!   barriers and uses left it (`HostList::prepare_prelude`'s swap of
//!   `HostTexture::state`, the port source's `layouts_submitted`). What was
//!   missing for the layer's own work behind a submission is [`bracket`].
//!
//!   Not ported: title textures in enhanced layouts (made in the title's
//!   initial layout and named by texture barriers alone). D3D12 lets one
//!   texture take legacy and enhanced barriers only through the common
//!   state, and the layer moves title textures by legacy transitions in the
//!   list's prelude, at every use (`HostList::transition`), for twins, the
//!   alias pool, the upscalers, frame generation and the present; all of
//!   those would have to move to layouts at once.
//!
//! - `inputs`: the vertex buffers and the index buffer are recorded on the
//!   host list where the title set them anew or what the recording rests on
//!   moved ([`Recorded::input_buffers`], the port source's `input_buffers`).
//!   A draw that finds both as recorded finds no host copy, asks no refresh
//!   and records nothing: it only notes its use of the copies. Without it
//!   every draw found each buffer's host copy again, asked the list for its
//!   refresh (the list's lock, a set's insert that finds it there) and
//!   recorded `IASetVertexBuffers` and `IASetIndexBuffer` again.
//!
//! - `targets`: the depth target's use is noted once while nothing moved
//!   ([`Recorded::depth_stands`], the port source's `targets_used`). Without
//!   it every draw asked the list for the depth texture's state (its host
//!   copy looked up, the list's states locked) and for its twin.
//!
//! - `roots`: a graphics root argument the host list already holds is not
//!   set again (the port source's `Sent`): `crate::root_args`, as with
//!   `DARNER_ROOT_ARG_SKIP=1`.
//!
//! What a recording rests on ([`ListKey`], [`InputKey`]): the host list and
//! its epoch (`HostList::epoch`: it moves when the list is reset, when a
//! texture changes state in it, when a twin's use changes and whenever what
//! the list had refreshed is forgotten, which is more often than the port
//! source's two counts of the same), the counts of changes of what
//! `crate::shadow::find` answers ([`changes`]), and the frame.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_INDEX_BUFFER_VIEW, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_STATES, D3D12_VERTEX_BUFFER_VIEW,
    ID3D12GraphicsCommandList,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use crate::askwhy::{Ask, Who};
use crate::host::HostList;
use crate::resource::HostTexture;
use crate::shadow::Shadow;

const BARRIERS: u8 = 1;
const INPUTS: u8 = 2;
const TARGETS: u8 = 4;
const ROOTS: u8 = 8;
const ALL: u8 = BARRIERS | INPUTS | TARGETS | ROOTS;

/// The parts a value of the switch turns on: all for `1`, the named ones
/// for a `+`-separated list, none for anything else.
fn parse(value: &str) -> u8 {
    let value = value.trim();
    if value == "1" {
        return ALL;
    }
    value.split('+').fold(0, |parts, name| {
        parts
            | match name.trim() {
                "barriers" => BARRIERS,
                "inputs" => INPUTS,
                "targets" => TARGETS,
                "roots" => ROOTS,
                _ => 0,
            }
    })
}

/// The parts that are on (read once).
fn parts() -> u8 {
    static PARTS: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *PARTS.get_or_init(|| {
        let parts = std::env::var("DARNER_PORTED_CORE_RECORD").map_or(0, |v| parse(&v));
        if parts != 0 {
            tracing::info!(
                barriers = parts & BARRIERS != 0,
                inputs = parts & INPUTS != 0,
                targets = parts & TARGETS != 0,
                roots = parts & ROOTS != 0,
                "DARNER_PORTED_CORE_RECORD: the title's lists are recorded the port source's way (barrier groups passed \
                 through, input buffers and the depth target's use recorded once while they stand, root arguments the \
                 list holds not set again)"
            );
        }
        parts
    })
}

/// Whether any part is on.
pub(crate) fn on() -> bool {
    parts() != 0
}

/// Whether the title's barrier groups are passed through (`crate::list`'s
/// `enhanced`).
pub(crate) fn barriers() -> bool {
    parts() & BARRIERS != 0
}

/// Whether a graphics root argument the list holds is not set again
/// (`crate::root_args`).
pub(crate) fn roots() -> bool {
    parts() & ROOTS != 0
}

/// Whether the input buffers are recorded where they changed
/// ([`Recorded::input_buffers`]).
pub(crate) fn inputs() -> bool {
    parts() & INPUTS != 0
}

// ----- What a recording rests on -----

/// Changes of the host copy that answers for an address which the table of
/// title buffers does not count (`crate::shadow` `stage_changed`: where the
/// port source tells its staged views).
static TOLD: AtomicU64 = AtomicU64::new(0);

/// The host copy that answers for some address may be another from now on
/// (`crate::shadow` `stage_changed`).
pub(crate) fn told() {
    TOLD.fetch_add(1, Ordering::SeqCst);
}

/// The counts of changes of what `crate::shadow::find` answers: an answer
/// taken while they were these is what `find` gives while they still are
/// (the port source's `stage::seq`). The table of title buffers counts its
/// own (`crate::shadow::changes`); a window of memory outside buffers is not
/// let go while a recording holds its copy (`crate::shadow::let_go_idle`
/// lets one go only when nothing else holds it), as in the port source.
fn changes() -> (u64, u64) {
    (crate::shadow::changes(), TOLD.load(Ordering::SeqCst))
}

/// A host list and its epoch (`HostList::epoch`): while both are the same,
/// a refresh the list was asked for is still asked, and every texture is in
/// the state the list last moved it to.
type ListKey = (usize, u64);

fn list_key(list: &HostList) -> ListKey {
    (std::ptr::from_ref(list) as usize, list.epoch())
}

/// What a recording of the vertex buffers or the index buffer on a host list
/// rests on, beside the title's own set calls (which empty the note): the
/// list and its epoch (another host list has nothing set, and after the
/// list's refreshes were forgotten each copy is asked again), the counts of
/// changes and the frame the host copies were found at, and the pipeline's
/// vertex slots (0 for the index buffer).
type InputKey = (ListKey, (u64, u64), u64, u32);

/// A vertex or index buffer view as the title set it: address, bytes, and
/// the stride or the index format.
pub(crate) type View = (u64, u32, u32);

/// What a title list's state keeps of its host list's recording
/// (`crate::draw::State`).
#[derive(Default)]
pub(crate) struct Recorded {
    /// What the host list's vertex buffers and its index buffer were
    /// recorded from; none: the next draw that reads them records them.
    vertex: Option<InputKey>,
    index: Option<InputKey>,
    /// The host copies those recordings named (whether the index buffer's,
    /// the copy, the address and bytes asked): a draw that records nothing
    /// again still notes its use of each (`Shadow::used_by`).
    copies: Vec<(bool, Arc<Shadow>, u64, u64)>,
    /// The list and the depth target (the title's resource, what its view
    /// needs of it, and the depth a draw's shaders test and read) whose use
    /// was noted last: while they are the same it is not noted again.
    depth: Option<(ListKey, usize, u32, (usize, bool))>,
}

impl Recorded {
    /// The title set vertex buffers anew (or something of the layer's set
    /// its own on the host list): the next draw records them.
    pub(crate) fn vertex_set(&mut self) {
        self.vertex = None;
    }

    /// The title set the index buffer anew: the next indexed draw records it.
    pub(crate) fn index_set(&mut self) {
        self.index = None;
    }

    /// The title set its targets anew: their use is noted by the next draw.
    pub(crate) fn targets_set(&mut self) {
        self.depth = None;
    }

    /// The host list has none of what was recorded (a pass of the layer's
    /// left its own state, `ClearState`, a list that continues another), or
    /// the list has run: nothing stands, and no copy is held.
    pub(crate) fn forget(&mut self) {
        self.vertex = None;
        self.index = None;
        self.copies.clear();
        self.depth = None;
    }

    /// The vertex buffers the pipeline's input layout reads (`slots`; slot
    /// `i`'s view is `vertex(i)`) and, for an indexed draw, the index buffer
    /// `index`, on the host list, each brought up to date when the list is
    /// submitted. Recorded where the title set them anew or what a recording
    /// rests on moved ([`InputKey`]); a draw that finds both as recorded
    /// notes its use of the copies and records nothing. False if the index
    /// buffer has no host copy (the draw is dropped).
    pub(crate) fn input_buffers(
        &mut self,
        list: &HostList,
        vertex: impl Fn(usize) -> View,
        index: View,
        slots: u32,
        indexed: bool,
    ) -> bool {
        let l = &list.list;
        // Before the finds: a change they do not see moves the counts after.
        let at = (list_key(list), changes(), crate::frame::current());
        let vertex_key = (at.0, at.1, at.2, slots);
        let index_key = (at.0, at.1, at.2, 0);
        let vertex_stands = self.vertex == Some(vertex_key);
        let index_stands = !indexed || self.index == Some(index_key);
        // What stands: its copies' use noted.
        for (index, shadow, address, len) in &self.copies {
            let (stands, who) = if *index { (indexed && index_stands, Who::Index) } else { (vertex_stands, Who::Vertex) };
            if stands {
                shadow.used_by(list, *address, *len, Ask::sized(who, *len));
            }
        }
        COUNTS[usize::from(vertex_stands && index_stands)].fetch_add(1, Ordering::Relaxed);
        if !vertex_stands {
            self.vertex = None;
            self.copies.retain(|c| c.0);
            // Whether every slot the layout reads got its host copy (one
            // without is asked again by the next draw).
            let mut whole = true;
            let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
            let mut count = 0;
            for (slot, view) in views.iter_mut().enumerate() {
                if slots & 1 << slot == 0 {
                    continue;
                }
                count = slot + 1;
                let (address, size, stride) = vertex(slot);
                if address == 0 || size == 0 {
                    continue;
                }
                let Some(shadow) = crate::shadow::find_any(address, u64::from(size)) else {
                    whole = false;
                    continue;
                };
                shadow.refresh(list, address, u64::from(size));
                *view = D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: shadow.gpu(address),
                    SizeInBytes: size.min(u32::try_from(shadow.left(address)).unwrap_or(u32::MAX)),
                    StrideInBytes: stride,
                };
                self.copies.push((false, shadow, address, u64::from(size)));
            }
            // SAFETY: an open list; the views name live host buffers.
            unsafe {
                if count > 0 {
                    l.IASetVertexBuffers(0, Some(&views[..count]));
                }
            }
            if whole {
                self.vertex = Some(vertex_key);
            }
        }
        if !index_stands {
            self.index = None;
            self.copies.retain(|c| !c.0);
            let (address, size, format) = index;
            let Some(shadow) = crate::shadow::find_any(address, u64::from(size)) else {
                return false;
            };
            shadow.refresh(list, address, u64::from(size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(address),
                SizeInBytes: size.min(u32::try_from(shadow.left(address)).unwrap_or(u32::MAX)),
                Format: DXGI_FORMAT(format as i32),
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
            self.copies.push((true, shadow, address, u64::from(size)));
            self.index = Some(index_key);
        }
        true
    }

    /// Whether the use of depth target `depth` by a draw whose view needs
    /// `needs` of it and whose shaders test and read `tested` was noted in
    /// `list` with nothing moved since ([`Recorded::note_depth`]): the
    /// texture is in the state the draw needs and its twin was asked.
    pub(crate) fn depth_stands(&self, list: &HostList, depth: usize, needs: u32, tested: (usize, bool)) -> bool {
        let stands = parts() & TARGETS != 0 && self.depth == Some((list_key(list), depth, needs, tested));
        if parts() & TARGETS != 0 {
            COUNTS[2 + usize::from(stands)].fetch_add(1, Ordering::Relaxed);
        }
        stands
    }

    /// The draw's use of its depth target was noted in `list` just now
    /// (its state asked of the list, its twin's use). Not kept for a
    /// texture of the alias pool: each of its uses is a place in the order
    /// of the uses of the pages it shares (`crate::alias_rt`), so each is
    /// told.
    pub(crate) fn note_depth(&mut self, list: &HostList, depth: usize, needs: u32, tested: (usize, bool)) {
        if parts() & TARGETS == 0 {
            return;
        }
        let aliased = crate::resource::host_copy(depth as crate::object::This).is_none_or(|c| c.aliased_rt.is_some());
        // (After the note: what it moved is in the epoch.)
        self.depth = (!aliased).then(|| (list_key(list), depth, needs, tested));
    }
}

/// Draws that recorded an input buffer and draws that found both standing;
/// draws that noted their depth target's use and draws that found it noted.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The counts since the last call as a line, with the switch on (for the
/// frame-rate line's neighbours; `frames`: the frames since).
pub(crate) fn log(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "recording per frame (DARNER_PORTED_CORE_RECORD): input buffers recorded by {:.1} draws, standing for {:.1}; \
         the depth target's use noted by {:.1} draws, standing for {:.1}",
        c[0],
        c[1],
        c[2],
        c[3],
    );
}

// ----- The layer's own use of a title texture at a submission -----

const SHADER_RESOURCE: u32 = 0x40 | 0x80;
const COPY_DEST: u32 = 0x400;
const COPY_SOURCE: u32 = 0x800;

/// The legacy state of a use of the layer's with barrier access `access`
/// (`crate::barriers::ACCESS_COPY_SOURCE`, `ACCESS_COPY_DEST`, or
/// `ACCESS_SHADER_RESOURCE` for a shader of the layer's that reads the
/// texture).
fn state_of(access: u32) -> u32 {
    match access {
        crate::barriers::ACCESS_COPY_DEST => COPY_DEST,
        crate::barriers::ACCESS_SHADER_RESOURCE => SHADER_RESOURCE,
        _ => COPY_SOURCE,
    }
}

/// Whether a texture in legacy state `state` may be used in `wanted` with
/// no transition: a read state holds every read it names; a write state
/// only itself. (The common state holds neither for a texture: it is
/// promoted only where the texture allows simultaneous access.)
fn holds(state: u32, wanted: u32) -> bool {
    state == wanted || (wanted != COPY_DEST && state != 0 && state & wanted == wanted)
}

/// The transitions that take host texture `texture` of a title texture, at
/// a submission (ahead of or behind its lists: the state it has is the one
/// the lists submitted so far left it in, `HostTexture::state`, which each
/// list's prelude sets as the list is taken), to a state in which a list of
/// the layer's may use it with `access` (`crate::barriers`'
/// `ACCESS_COPY_SOURCE`, `ACCESS_COPY_DEST` or `ACCESS_SHADER_RESOURCE`),
/// and those that take it back: none where its state holds the access.
///
/// The port source's `bracket`, by legacy states (the layer's textures have
/// no enhanced layouts, the module's notes) and for the whole texture (the
/// list's tracking does not tell subresources apart). The barriers borrow
/// the texture: whoever records them holds it. For the list behind a
/// submission (the port source's `copyback::behind`): record `there`, the
/// copies, then `back`, with [`record_textures`]. Not for a texture of the
/// alias pool whose pages another took since (`crate::alias_rt`): what it
/// holds is not its own.
// (No caller yet: the list behind a submission is the read-back's.)
#[allow(dead_code)]
pub(crate) fn bracket(texture: &HostTexture, access: u32) -> (Vec<D3D12_RESOURCE_BARRIER>, Vec<D3D12_RESOURCE_BARRIER>) {
    let wanted = crate::host::legal_for(texture.flags(), state_of(access));
    let state = texture.state.load(Ordering::Relaxed);
    if wanted == 0 || holds(state, wanted) {
        return (Vec::new(), Vec::new());
    }
    let [to, from] = around(texture, state, wanted);
    BRACKETS.fetch_add(1, Ordering::Relaxed);
    (vec![to], vec![from])
}

/// The two transitions that take `texture` from legacy state `state` to
/// `wanted` and back.
fn around(texture: &HostTexture, state: u32, wanted: u32) -> [D3D12_RESOURCE_BARRIER; 2] {
    let (state, wanted) = (D3D12_RESOURCE_STATES(state as i32), D3D12_RESOURCE_STATES(wanted as i32));
    [crate::host::transition(&texture.texture, state, wanted), crate::host::transition(&texture.texture, wanted, state)]
}

/// Textures bracketed since the start ([`bracket`]).
static BRACKETS: AtomicU64 = AtomicU64::new(0);

/// One `ResourceBarrier` call of the transitions `barriers` into `list`, a
/// list of the layer's own (nothing for none): the port source's
/// `record_textures`, for what [`bracket`] gives.
#[allow(dead_code)]
pub(crate) fn record_textures(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    if barriers.is_empty() {
        return;
    }
    // SAFETY: an open list; the caller holds the textures the barriers
    // borrow.
    unsafe { crate::barstat::rb(list, barriers) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_turns_every_part_on_and_names_turn_on_their_own() {
        assert_eq!(parse("1"), ALL);
        assert_eq!(parse(" 1 "), ALL);
        assert_eq!(parse("0"), 0);
        assert_eq!(parse(""), 0);
        assert_eq!(parse("yes"), 0);
        assert_eq!(parse("inputs"), INPUTS);
        assert_eq!(parse("inputs+targets"), INPUTS | TARGETS);
        assert_eq!(parse("barriers + roots"), BARRIERS | ROOTS);
        assert_eq!(parse("inputs+nothing"), INPUTS);
    }

    #[test]
    fn a_read_state_holds_the_reads_it_names_and_a_write_state_only_itself() {
        // A texture its shaders read holds the layer's shader read, not a copy's.
        assert!(holds(SHADER_RESOURCE, SHADER_RESOURCE));
        assert!(!holds(SHADER_RESOURCE, COPY_SOURCE));
        // Several read states together hold each.
        assert!(holds(SHADER_RESOURCE | COPY_SOURCE | 0x20, COPY_SOURCE));
        assert!(holds(SHADER_RESOURCE | COPY_SOURCE, SHADER_RESOURCE));
        // One of the two shader read states does not hold both.
        assert!(!holds(0x80, SHADER_RESOURCE));
        // A target, a written depth plane, unordered access, the common state: bracketed.
        for state in [0x4, 0x10, 0x8, 0] {
            assert!(!holds(state, COPY_SOURCE));
            assert!(!holds(state, COPY_DEST));
        }
        assert!(holds(COPY_DEST, COPY_DEST));
        assert!(holds(COPY_SOURCE, COPY_SOURCE));
    }

    #[test]
    fn an_access_is_the_state_of_its_use() {
        assert_eq!(state_of(crate::barriers::ACCESS_COPY_SOURCE), COPY_SOURCE);
        assert_eq!(state_of(crate::barriers::ACCESS_COPY_DEST), COPY_DEST);
        assert_eq!(state_of(crate::barriers::ACCESS_SHADER_RESOURCE), SHADER_RESOURCE);
    }

    #[test]
    fn a_change_told_moves_the_counts() {
        let before = changes();
        told();
        assert_ne!(changes(), before);
    }
}
