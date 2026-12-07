//! `DARNER_TABLE_BUFFERS=census` (off by default): a census of the buffer
//! entries of the title's descriptor tables, one line every 5 s ([`line`]).
//! Logging only: nothing it counts changes what is translated, bound or
//! submitted. `DARNER_TABLE_BUFFERS=rows` keeps the card tables of that path
//! instead ([`rows`]); other values do nothing.
//!
//! Why: a planned path in which a buffer entry of a bound table needs no host
//! view, the translated shader reading the entry's record and then the bytes
//! from the buffer's card memory. Whether that pays depends on what the
//! entries are: their record kind, what backs their bytes (a piece, a host
//! copy of a title buffer object, a loose window of title memory), their
//! form (raw, structured, typed), and how many tables would then need no host
//! work at all.
//!
//! Where each figure comes from: `crate::draw`'s `tables`, at the place the
//! transient pool census looks, once per table a draw reads. Each table is
//! classified once a frame per content (its address and a hash of its
//! entries' offsets and records: another shader naming other entries of the
//! same table is another content); its binds are counted every time. Frames
//! are those the title had presented when the list was translated, as
//! `crate::transient_census`. Backing is told by address with nothing made:
//! a piece's range (`crate::pieces::holds`), a title buffer object's range
//! (`crate::shadow::in_title_buffer`), else a loose window. Tables in the
//! transient pool are told by the pool's globals, which `apps/darner` gives
//! with this switch too; without them the split says so.
//!
//! Not told on the CPU side: whether a shader reads an entry at a constant
//! index or a per-lane one.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::descriptor::View;

pub(crate) mod rows;

/// Whether the census is asked for (`DARNER_TABLE_BUFFERS=census`).
pub fn census() -> bool {
    crate::valued!("DARNER_TABLE_BUFFERS", bool, |v| v.is_some_and(|v| v.trim() == "census"))
}

const LINE_EVERY: Duration = Duration::from_secs(5);
/// A record's kinds (`crate::descriptor::record_kind`): an entry of the
/// table of views, and a placed view named whole.
const RECORD_ENTRY: u32 = 0;
const RECORD_PLACED: u32 = 2;
/// View dimensions of the description's word 1: a buffer, a ray-tracing
/// structure.
const DIM_BUFFER: u32 = 1;
const DIM_STRUCTURE: u32 = 11;
/// Formats counted apart (DXGI numbers; the console's own lie below 256).
const FORMATS: usize = 256;

/// What backs a buffer view's bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Backing {
    Piece = 0,
    /// The host copy of a title buffer object.
    Object = 1,
    /// A window of title memory no buffer object holds.
    Loose = 2,
    /// No address could be told (a dead resource, a view past 64 bits).
    None = 3,
}
const BACKINGS: usize = 4;

/// A buffer view's form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Form {
    Raw,
    Structured(u32),
    Typed(u32),
    /// A view of the resource's own description.
    Whole,
}

/// The form of a buffer view's description words: a shader view's (its
/// buffer member from word 4: first element, count, stride, flags at 8) or
/// an unordered one's (from word 2: first, count, stride, counter offset,
/// flags at 8). Flag bit 0 is raw for both.
pub(crate) fn form(words: &[u32; 10], unordered: bool) -> Form {
    let (stride, flags) = if unordered { (words[5], words[8]) } else { (words[7], words[8]) };
    if stride > 0 {
        Form::Structured(stride)
    } else if flags & 1 != 0 {
        Form::Raw
    } else {
        Form::Typed(words[0])
    }
}

/// The stride histogram's bucket: 4, 8, 12, 16, 32, other.
pub(crate) fn stride_bucket(stride: u32) -> usize {
    match stride {
        4 => 0,
        8 => 1,
        12 => 2,
        16 => 3,
        32 => 4,
        _ => 5,
    }
}

/// Buffer views of one class (shader or unordered), by what they are.
#[derive(Default, Clone, Copy)]
struct Split {
    entries: u64,
    /// By record kind: an entry of the table of views, placed, other.
    records: [u64; 3],
    backing: [u64; BACKINGS],
    /// Raw, structured, typed, whole.
    forms: [u64; 4],
    strides: [u64; 6],
    in_pool: u64,
}

impl Split {
    fn add(&mut self, o: &Split) {
        self.entries += o.entries;
        for (a, b) in self.records.iter_mut().zip(o.records) {
            *a += b;
        }
        for (a, b) in self.backing.iter_mut().zip(o.backing) {
            *a += b;
        }
        for (a, b) in self.forms.iter_mut().zip(o.forms) {
            *a += b;
        }
        for (a, b) in self.strides.iter_mut().zip(o.strides) {
            *a += b;
        }
        self.in_pool += o.in_pool;
    }
}

/// One buffer view noted for the merge: its record's payload (the same
/// record anywhere is the same view), the piece address it reads (0: none),
/// its typed format (`u32::MAX`: not typed), and whether it is unordered.
#[derive(Clone, Copy)]
struct Note {
    key: u64,
    piece: u64,
    format: u32,
    unordered: bool,
}

thread_local! {
    /// The notes of the table being classified, kept between tables.
    static NOTES: RefCell<Vec<Note>> = const { RefCell::new(Vec::new()) };
}

/// One table being classified ([`Table::entry`], then [`Table::done`]).
pub(crate) struct Table {
    in_pool: bool,
    srv: Split,
    uav: Split,
    /// Texture views, texture unordered views, constant buffers, ray-tracing
    /// structures, nulls.
    others: [u64; 5],
    /// Buffer shader views not raw or structured on a piece.
    not_piece_untyped: u64,
}

const O_TEXTURE: usize = 0;
const O_TEXTURE_UAV: usize = 1;
const O_CONSTANT: usize = 2;
const O_STRUCTURE: usize = 3;
const O_NULL: usize = 4;

impl Table {
    pub(crate) fn new(in_pool: bool) -> Table {
        NOTES.with_borrow_mut(Vec::clear);
        Table { in_pool, srv: Split::default(), uav: Split::default(), others: [0; 5], not_piece_untyped: 0 }
    }

    /// One entry: its record words (none: no view's) and the view they name.
    pub(crate) fn entry(&mut self, record: Option<[u32; 3]>, view: Option<&View>) {
        let Some(view) = view else {
            self.others[O_NULL] += 1;
            return;
        };
        let is_buffer = |r: usize| crate::resource::buffer_bytes(r as crate::object::This).is_some();
        let (unordered, words) = match view {
            View::Constant(..) => {
                self.others[O_CONSTANT] += 1;
                return;
            }
            View::Sampler(_) | View::ConsoleSampler(_) => return,
            View::Shader(_, Some(d)) if d[1] == DIM_STRUCTURE => {
                self.others[O_STRUCTURE] += 1;
                return;
            }
            View::Placed(false, _, d) if d[1] == DIM_STRUCTURE => {
                self.others[O_STRUCTURE] += 1;
                return;
            }
            View::Shader(r, desc) => match desc {
                Some(d) if d[1] == DIM_BUFFER => (false, Some(*d)),
                None if is_buffer(*r) => (false, None),
                _ => {
                    self.others[O_TEXTURE] += 1;
                    return;
                }
            },
            View::Placed(false, resource, d) => {
                if resource[0] != DIM_BUFFER {
                    self.others[O_TEXTURE] += 1;
                    return;
                }
                (false, d[..10].try_into().ok())
            }
            View::Unordered(r, _, desc) => match desc {
                Some(d) if d[1] == DIM_BUFFER => (true, Some(*d)),
                None if is_buffer(*r) => (true, None),
                _ => {
                    self.others[O_TEXTURE_UAV] += 1;
                    return;
                }
            },
            View::Placed(true, resource, d) => {
                if resource[0] != DIM_BUFFER {
                    self.others[O_TEXTURE_UAV] += 1;
                    return;
                }
                (true, d[..10].try_into().ok())
            }
        };
        let record_kind = record.map(crate::descriptor::record_kind);
        let range = match view {
            View::Shader(r, None) | View::Unordered(r, _, None) => {
                crate::resource::buffer_bytes(*r as crate::object::This).map(|(at, len)| (at as u64, len))
            }
            _ => crate::descriptor::host::buffer_range(view),
        };
        let backing = match range {
            Some((0, _)) => Backing::None,
            Some((at, len)) if crate::pieces::holds(at, len) => Backing::Piece,
            Some((at, len)) if crate::shadow::in_title_buffer(at, len) => Backing::Object,
            Some(_) => Backing::Loose,
            None => Backing::None,
        };
        let form = words.map_or(Form::Whole, |w| form(&w, unordered));
        let split = if unordered { &mut self.uav } else { &mut self.srv };
        split.entries += 1;
        split.records[match record_kind {
            Some(RECORD_ENTRY) => 0,
            Some(RECORD_PLACED) => 1,
            _ => 2,
        }] += 1;
        split.backing[backing as usize] += 1;
        split.in_pool += u64::from(self.in_pool);
        let format = match form {
            Form::Raw => {
                split.forms[0] += 1;
                u32::MAX
            }
            Form::Structured(stride) => {
                split.forms[1] += 1;
                split.strides[stride_bucket(stride)] += 1;
                u32::MAX
            }
            Form::Typed(format) => {
                split.forms[2] += 1;
                format
            }
            Form::Whole => {
                split.forms[3] += 1;
                u32::MAX
            }
        };
        if !unordered && !(backing == Backing::Piece && matches!(form, Form::Raw | Form::Structured(_))) {
            self.not_piece_untyped += 1;
        }
        let key = record.map_or(0, |r| u64::from(r[2]) << 32 | u64::from(r[1]));
        let piece = match (backing, range) {
            (Backing::Piece, Some((at, _))) => at,
            _ => 0,
        };
        NOTES.with_borrow_mut(|n| n.push(Note { key, piece, format, unordered }));
    }

    /// The table is classified: its counts go to the frame's.
    pub(crate) fn done(self) {
        NOTES.with_borrow(|notes| {
            let mut c = CENSUS.lock().unwrap_or_else(PoisonError::into_inner);
            c.merge(&self, notes);
        });
    }
}

/// Table binds since the last fold (each table a draw reads).
static BINDS: AtomicU64 = AtomicU64::new(0);

/// Period columns of tables: distinct, in the pool, only buffer shader
/// views (and nulls), only piece raw or structured buffer shader views, with
/// a texture, with an unordered view, with a constant buffer.
const T_DISTINCT: usize = 0;
const T_POOL: usize = 1;
const T_ONLY_SRV: usize = 2;
const T_ONLY_PIECE: usize = 3;
const T_TEXTURE: usize = 4;
const T_UAV: usize = 5;
const T_CONSTANT: usize = 6;
const T_COLUMNS: usize = 7;

struct Census {
    /// The frame gathered (`u64::MAX`: none yet) and its distinct tables,
    /// buffer shader views and pieces.
    tag: u64,
    tables: HashSet<(u64, u64)>,
    views: HashSet<u64>,
    pieces: HashSet<u64>,
    /// Sums over the period's frames.
    frames: u64,
    binds: u64,
    t: [u64; T_COLUMNS],
    srv: Split,
    uav: Split,
    others: [u64; 5],
    srv_formats: [u64; FORMATS],
    uav_formats: [u64; FORMATS],
    distinct_views: u64,
    distinct_pieces: u64,
    /// Piece addresses with no live piece (not in the distinct pieces).
    pieces_gone: u64,
    since: Option<Instant>,
}

static CENSUS: LazyLock<Mutex<Census>> = LazyLock::new(|| {
    Mutex::new(Census {
        tag: u64::MAX,
        tables: HashSet::with_capacity(1 << 14),
        views: HashSet::with_capacity(1 << 15),
        pieces: HashSet::with_capacity(1 << 13),
        frames: 0,
        binds: 0,
        t: [0; T_COLUMNS],
        srv: Split::default(),
        uav: Split::default(),
        others: [0; 5],
        srv_formats: [0; FORMATS],
        uav_formats: [0; FORMATS],
        distinct_views: 0,
        distinct_pieces: 0,
        pieces_gone: 0,
        since: None,
    })
});

/// The frame of now: the one gathered ends when the title has presented
/// another.
fn frame(c: &mut Census) {
    let frame = crate::queue::presented();
    if c.tag != frame {
        if c.tag != u64::MAX && frame > c.tag {
            c.fold();
        }
        if c.tag == u64::MAX || frame > c.tag {
            c.tag = frame;
        }
    }
}

/// A draw reads the table at `table` whose entries hash to `records`:
/// whether it is the first time this frame (then it is to be classified).
pub(crate) fn table_bound(table: u64, records: u64) -> bool {
    BINDS.fetch_add(1, Relaxed);
    let mut c = CENSUS.lock().unwrap_or_else(PoisonError::into_inner);
    frame(&mut c);
    c.tables.insert((table, records))
}

impl Census {
    fn merge(&mut self, t: &Table, notes: &[Note]) {
        self.t[T_DISTINCT] += 1;
        self.t[T_POOL] += u64::from(t.in_pool);
        let only_srv = t.srv.entries > 0
            && t.uav.entries == 0
            && t.others[O_TEXTURE] + t.others[O_TEXTURE_UAV] + t.others[O_CONSTANT] + t.others[O_STRUCTURE] == 0;
        self.t[T_ONLY_SRV] += u64::from(only_srv);
        self.t[T_ONLY_PIECE] += u64::from(only_srv && t.not_piece_untyped == 0);
        self.t[T_TEXTURE] += u64::from(t.others[O_TEXTURE] > 0);
        self.t[T_UAV] += u64::from(t.uav.entries + t.others[O_TEXTURE_UAV] > 0);
        self.t[T_CONSTANT] += u64::from(t.others[O_CONSTANT] > 0);
        self.srv.add(&t.srv);
        self.uav.add(&t.uav);
        for (a, b) in self.others.iter_mut().zip(t.others) {
            *a += b;
        }
        for n in notes {
            if n.format != u32::MAX {
                let formats = if n.unordered { &mut self.uav_formats } else { &mut self.srv_formats };
                formats[(n.format as usize).min(FORMATS - 1)] += 1;
            }
            if n.unordered || n.key == 0 || !self.views.insert(n.key) || n.piece == 0 {
                continue;
            }
            match crate::pieces::piece_at(n.piece) {
                Some(start) => {
                    self.pieces.insert(start);
                }
                None => self.pieces_gone += 1,
            }
        }
    }

    /// The frame gathered ends: its distinct counts, and the line when due.
    fn fold(&mut self) {
        self.frames += 1;
        self.binds += BINDS.swap(0, Relaxed);
        self.distinct_views += self.views.len() as u64;
        self.distinct_pieces += self.pieces.len() as u64;
        // (Cleared, not dropped: their room stays for the next frame.)
        self.tables.clear();
        self.views.clear();
        self.pieces.clear();
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) >= LINE_EVERY {
            self.line();
            self.since = Some(now);
        }
    }

    /// The line of the period, and the period's counts reset.
    fn line(&mut self) {
        let frames = self.frames.max(1) as f64;
        let per = |v: u64| format!("{:.0}", v as f64 / frames);
        let split = |s: &Split, formats: &[u64; FORMATS]| {
            format!(
                "{}: records entry {} placed {} other {}; backing piece {} title buffer object {} loose window {} no \
                 address {}; raw {}, structured {} (stride 4/8/12/16/32/other {}/{}/{}/{}/{}/{}), typed {} ({}), whole \
                 resource {}; in pool tables {} lasting {}",
                per(s.entries),
                per(s.records[0]),
                per(s.records[1]),
                per(s.records[2]),
                per(s.backing[Backing::Piece as usize]),
                per(s.backing[Backing::Object as usize]),
                per(s.backing[Backing::Loose as usize]),
                per(s.backing[Backing::None as usize]),
                per(s.forms[0]),
                per(s.forms[1]),
                per(s.strides[0]),
                per(s.strides[1]),
                per(s.strides[2]),
                per(s.strides[3]),
                per(s.strides[4]),
                per(s.strides[5]),
                per(s.forms[2]),
                top_formats(formats, 6, self.frames.max(1)),
                per(s.forms[3]),
                per(s.in_pool),
                per(s.entries - s.in_pool),
            )
        };
        let pool = if crate::transient_census::pool_range().is_some() {
            per(self.t[T_POOL])
        } else {
            "not known (no hook table: every table counts as lasting)".to_owned()
        };
        tracing::info!(
            "table buffers census (DARNER_TABLE_BUFFERS=census): {} frames, per frame (mean): table binds {}, tables {} \
             (in the transient pool {pool}): only buffer views and nulls {}, only piece raw or structured buffer views \
             {}, with a texture {}, with an unordered view {}, with a constant buffer {}; buffer views {}; distinct \
             buffer views {}, distinct pieces {} (piece addresses with no live piece {}); unordered buffer views {}; \
             other entries: texture views {}, texture unordered views {}, constant buffers {}, ray-tracing structures \
             {}, null {}",
            self.frames,
            per(self.binds),
            per(self.t[T_DISTINCT]),
            per(self.t[T_ONLY_SRV]),
            per(self.t[T_ONLY_PIECE]),
            per(self.t[T_TEXTURE]),
            per(self.t[T_UAV]),
            per(self.t[T_CONSTANT]),
            split(&self.srv, &self.srv_formats),
            per(self.distinct_views),
            per(self.distinct_pieces),
            per(self.pieces_gone),
            split(&self.uav, &self.uav_formats),
            per(self.others[O_TEXTURE]),
            per(self.others[O_TEXTURE_UAV]),
            per(self.others[O_CONSTANT]),
            per(self.others[O_STRUCTURE]),
            per(self.others[O_NULL]),
        );
        let (tag, tables, views, pieces, since) = (
            self.tag,
            std::mem::take(&mut self.tables),
            std::mem::take(&mut self.views),
            std::mem::take(&mut self.pieces),
            self.since,
        );
        *self = Census {
            tag,
            tables,
            views,
            pieces,
            frames: 0,
            binds: 0,
            t: [0; T_COLUMNS],
            srv: Split::default(),
            uav: Split::default(),
            others: [0; 5],
            srv_formats: [0; FORMATS],
            uav_formats: [0; FORMATS],
            distinct_views: 0,
            distinct_pieces: 0,
            pieces_gone: 0,
            since,
        };
    }
}

/// A format's DXGI name, for the common buffer formats.
fn format_name(format: usize) -> Option<&'static str> {
    Some(match format {
        2 => "R32G32B32A32_FLOAT",
        3 => "R32G32B32A32_UINT",
        4 => "R32G32B32A32_SINT",
        6 => "R32G32B32_FLOAT",
        7 => "R32G32B32_UINT",
        10 => "R16G16B16A16_FLOAT",
        12 => "R16G16B16A16_UINT",
        13 => "R16G16B16A16_SNORM",
        16 => "R32G32_FLOAT",
        17 => "R32G32_UINT",
        24 => "R10G10B10A2_UNORM",
        28 => "R8G8B8A8_UNORM",
        30 => "R8G8B8A8_UINT",
        34 => "R16G16_FLOAT",
        36 => "R16G16_UINT",
        41 => "R32_FLOAT",
        42 => "R32_UINT",
        43 => "R32_SINT",
        54 => "R16_FLOAT",
        57 => "R16_UINT",
        61 => "R8_UNORM",
        62 => "R8_UINT",
        _ => return None,
    })
}

/// The `most` most counted formats as `name=count` per frame (by number
/// where unnamed), then the rest summed; "none" when nothing is typed.
fn top_formats(formats: &[u64; FORMATS], most: usize, frames: u64) -> String {
    let mut order: Vec<usize> = (0..FORMATS).filter(|&f| formats[f] > 0).collect();
    if order.is_empty() {
        return "none".to_owned();
    }
    order.sort_by(|&a, &b| formats[b].cmp(&formats[a]).then(a.cmp(&b)));
    let per = |v: u64| format!("{:.0}", v as f64 / frames as f64);
    let mut parts: Vec<String> = order
        .iter()
        .take(most)
        .map(|&f| match format_name(f) {
            Some(name) => format!("{name}={}", per(formats[f])),
            None => format!("#{f}={}", per(formats[f])),
        })
        .collect();
    let rest: u64 = order.iter().skip(most).map(|&f| formats[f]).sum();
    if rest > 0 {
        parts.push(format!("rest={}", per(rest)));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::{FORMATS, Form, form, stride_bucket, top_formats};

    #[test]
    fn forms_strides_and_formats_read_as_meant() {
        // Shader view: stride at word 7, flags at 8; unordered: stride at 5.
        let mut w = [0u32; 10];
        w[0] = 42;
        assert_eq!(form(&w, false), Form::Typed(42));
        w[8] = 1;
        assert_eq!(form(&w, false), Form::Raw);
        w[7] = 12;
        assert_eq!(form(&w, false), Form::Structured(12));
        assert_eq!(form(&w, true), Form::Raw);
        w[5] = 16;
        assert_eq!(form(&w, true), Form::Structured(16));
        assert_eq!([4, 8, 12, 16, 32, 48, 1].map(stride_bucket), [0, 1, 2, 3, 4, 5, 5]);
        let mut f = [0u64; FORMATS];
        assert_eq!(top_formats(&f, 2, 1), "none");
        f[42] = 40;
        f[41] = 20;
        f[200] = 20;
        f[2] = 6;
        assert_eq!(top_formats(&f, 2, 2), "R32_UINT=20 R32_FLOAT=10 rest=13");
        assert_eq!(top_formats(&f, 3, 2), "R32_UINT=20 R32_FLOAT=10 #200=10 rest=3");
    }
}
