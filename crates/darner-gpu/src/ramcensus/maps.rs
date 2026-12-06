//! D3D12 resources mapped for the CPU, by address (with `DARNER_RAM_CENSUS=1`
//! only): `crate::memhook` patches `Map` and `Unmap` of the resources'
//! vtables and tells each mapping here, with its heap kind and the return
//! addresses of the call. A mapping is listed from its first `Map` of a
//! subresource to the `Unmap` that ends it (D3D12 counts them) or the
//! resource's last `Release`.

use std::collections::HashMap;
use std::sync::Mutex;

/// Return addresses kept per mapping.
pub(crate) const FRAMES: usize = 3;

/// What a mapped resource's heap is.
pub(crate) const KINDS: [&str; 6] = ["UPLOAD", "READBACK", "GPU_UPLOAD", "custom write-combined", "custom write-back", "other heap"];

struct Mapped {
    /// The pointer `Map` gave (0 until a `Map` asked for it).
    at: usize,
    len: usize,
    kind: u8,
    site: [usize; FRAMES],
    count: u32,
}

/// (resource, subresource) -> its mapping.
static MAPS: Mutex<Option<HashMap<(usize, u32), Mapped>>> = Mutex::new(None);

/// Whether `resource`'s `subresource` is mapped already (its next `Map`
/// only counts).
pub(crate) fn known(resource: usize, subresource: u32) -> bool {
    MAPS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&(resource, subresource)))
}

/// A `Map` that succeeded; `at` is 0 where the call asked for no pointer,
/// `len`, `kind` and `site` are read only for the first.
pub(crate) fn mapped(resource: usize, subresource: u32, at: usize, len: usize, kind: u8, site: [usize; FRAMES]) {
    let mut held = MAPS.lock().unwrap_or_else(|e| e.into_inner());
    let e = held.get_or_insert_with(HashMap::new).entry((resource, subresource)).or_insert(Mapped { at: 0, len, kind, site, count: 0 });
    e.count += 1;
    if e.at == 0 {
        e.at = at;
    }
}

/// An `Unmap`: the mapping ends with the last.
pub(crate) fn unmapped(resource: usize, subresource: u32) {
    let mut held = MAPS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = held.as_mut() else { return };
    if let Some(e) = m.get_mut(&(resource, subresource)) {
        e.count = e.count.saturating_sub(1);
        if e.count == 0 {
            m.remove(&(resource, subresource));
        }
    }
}

/// `resource` is gone: its mappings with it.
pub(crate) fn gone(resource: usize) {
    let mut held = MAPS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = held.as_mut()
        && !m.is_empty()
    {
        m.retain(|&(r, _), _| r != resource);
    }
}

/// Calls `f` for each mapping with a pointer: start, length, kind, return
/// addresses.
pub(crate) fn each(mut f: impl FnMut(usize, usize, u8, [usize; FRAMES])) {
    let held = MAPS.lock().unwrap_or_else(|e| e.into_inner());
    for m in held.iter().flat_map(|m| m.values()) {
        if m.at != 0 && m.len != 0 {
            f(m.at, m.len, m.kind, m.site);
        }
    }
}
