//! The GDeflate codec, Microsoft's DirectStorage runtime
//! (`DStorageCreateCompressionCodec`, `dstorage.dll` and `dstoragecore.dll`),
//! and the CPU decode the streams are checked against.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::{BCPACK, Range, ZLIB};

/// The most room tried for the zlib stage before BCPack.
const INTERMEDIATE_MAX: usize = 256 << 20;

type CreateCodec = unsafe extern "system" fn(u8, u32, *const u8, *mut *mut c_void) -> i32;
type Compress = unsafe extern "system" fn(*mut c_void, *const u8, usize, i32, *mut u8, usize, *mut usize) -> i32;
type Decompress = unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut u8, usize, *mut usize) -> i32;
type Bound = unsafe extern "system" fn(*mut c_void, usize) -> usize;
type Release = unsafe extern "system" fn(*mut c_void) -> u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
}

/// The folder the DirectStorage runtime is looked for in: `given`, else
/// `DARNER_DSTORAGE_RUNTIME`, else this program's.
pub(crate) fn runtime_place(given: Option<&Path>) -> Option<PathBuf> {
    given
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("DARNER_DSTORAGE_RUNTIME").map(PathBuf::from))
        .or_else(|| std::env::current_exe().ok()?.parent().map(Path::to_path_buf))
}

/// [`runtime_place`] when both of the runtime's libraries are in it.
pub(crate) fn runtime_dir(given: Option<&Path>) -> Option<PathBuf> {
    runtime_place(given).filter(|dir| dir.join("dstorage.dll").is_file() && dir.join("dstoragecore.dll").is_file())
}

/// The runtime loaded: what makes codecs. It may be shared by threads; each
/// codec it makes is used by one thread only.
#[derive(Clone, Copy)]
pub(crate) struct Runtime(CreateCodec);

/// An `IDStorageCompressionCodec` for GDeflate. Not `Send`: it is made, used
/// and released on one thread. Microsoft's header documents no thread safety
/// for the interface, so each worker makes its own (as the earlier repack tool
/// did).
pub(crate) struct Gdeflate(*mut c_void);

impl Runtime {
    pub(crate) fn load(dir: &Path) -> Result<Runtime> {
        use anyhow::Context;
        let dir = dir.canonicalize().with_context(|| format!("the runtime folder {}", dir.display()))?;
        let mut create = std::ptr::null();
        for name in ["dstoragecore.dll", "dstorage.dll"] {
            let wide: Vec<u16> = dir.join(name).as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: an absolute path; its dependencies are looked for beside it
            // (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).
            // The module stays loaded for the process.
            let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0x1100) };
            if module.is_null() {
                return Err(std::io::Error::last_os_error()).with_context(|| format!("loading {}", dir.join(name).display()));
            }
            if name == "dstorage.dll" {
                // SAFETY: a loaded module and a NUL-terminated name.
                create = unsafe { GetProcAddress(module, c"DStorageCreateCompressionCodec".as_ptr().cast()) };
            }
        }
        if create.is_null() {
            bail!("dstorage.dll in {} has no DStorageCreateCompressionCodec", dir.display());
        }
        // SAFETY: the export's signature, from dstorage.h.
        Ok(Runtime(unsafe { std::mem::transmute::<*const c_void, CreateCodec>(create) }))
    }

    /// A codec for the calling thread. It runs on that thread alone (one
    /// codec thread): the workers are the parallelism, and the runtime's
    /// default (a thread per processor in each codec) would oversubscribe.
    pub(crate) fn codec(&self) -> Result<Gdeflate> {
        // IDStorageCompressionCodec, in GUID byte order.
        const IID: [u8; 16] = [
            0x21, 0x51, 0xef, 0x84, 0x43, 0x9b, 0x03, 0x4d, 0xb5, 0xc1, 0xcc, 0x34, 0x60, 0x6b, 0x26, 0x2d,
        ];
        let mut codec = std::ptr::null_mut();
        // SAFETY: format 1 is GDeflate, one thread; one interface written to
        // `codec`, owned from here.
        let hr = unsafe { (self.0)(1, 1, IID.as_ptr(), &mut codec) };
        if hr < 0 || codec.is_null() {
            bail!("DStorageCreateCompressionCodec failed: {:#010x}", hr as u32);
        }
        Ok(Gdeflate(codec))
    }
}

impl Gdeflate {
    /// Slot `n` of the codec's table: 3 `CompressBuffer`, 4
    /// `DecompressBuffer`, 5 `CompressBufferBound` (after IUnknown's three).
    fn slot(&self, n: usize) -> *const c_void {
        // SAFETY: a live COM object: its first word is its table.
        unsafe { *(*self.0.cast::<*const *const c_void>()).add(n) }
    }

    pub(crate) fn compress(&self, raw: &[u8]) -> Result<Vec<u8>> {
        // SAFETY: the table's slots as dstorage.h declares them.
        let (compress, bound) = unsafe {
            (
                std::mem::transmute::<*const c_void, Compress>(self.slot(3)),
                std::mem::transmute::<*const c_void, Bound>(self.slot(5)),
            )
        };
        // SAFETY: the codec is ours.
        let mut packed = vec![0u8; unsafe { bound(self.0, raw.len()) }];
        let mut n = 0;
        // SAFETY: disjoint input and output of the lengths given;
        // DSTORAGE_COMPRESSION_DEFAULT (0).
        let hr = unsafe { compress(self.0, raw.as_ptr(), raw.len(), 0, packed.as_mut_ptr(), packed.len(), &mut n) };
        if hr < 0 || n == 0 || n > packed.len() {
            bail!("GDeflate compression failed: {:#010x}, {n} bytes", hr as u32);
        }
        packed.truncate(n);
        Ok(packed)
    }

    /// Decodes `packed` into `out`, returning the bytes written.
    pub(crate) fn decompress(&self, packed: &[u8], out: &mut [u8]) -> Result<usize> {
        // SAFETY: the table's slot as dstorage.h declares it.
        let decompress = unsafe { std::mem::transmute::<*const c_void, Decompress>(self.slot(4)) };
        let mut n = 0;
        // SAFETY: disjoint input and output of the lengths given.
        let hr = unsafe { decompress(self.0, packed.as_ptr(), packed.len(), out.as_mut_ptr(), out.len(), &mut n) };
        if hr < 0 {
            bail!("GDeflate decompression failed: {:#010x}", hr as u32);
        }
        Ok(n)
    }
}

impl Drop for Gdeflate {
    fn drop(&mut self) {
        // SAFETY: IUnknown::Release of our only reference.
        unsafe { std::mem::transmute::<*const c_void, Release>(self.slot(2))(self.0) };
    }
}

/// A range decoded on the CPU as the game's request is: the decoded bytes and
/// the zlib intermediate length between the stages (0 without both).
/// `intermediate` is the request's room for that stage where the log gave
/// it, else 0.
pub(crate) fn decode(range: &Range, intermediate: u32, source: &[u8]) -> Result<(Vec<u8>, u32), String> {
    let mut out = vec![0u8; range.destination as usize];
    let both = range.options & ZLIB != 0 && range.options & BCPACK != 0;
    // Without the request's intermediate size room enough is tried, more each
    // time the inflate does not fit.
    let mut room = match intermediate {
        0 => (range.destination as usize).max(range.source as usize * 4).max(1 << 16),
        n => n as usize,
    };
    loop {
        match darner_hle::modules::dstorage::decode_on_cpu(range.options, room, source, &mut out) {
            Ok((n, between)) => {
                out.truncate(n);
                return Ok((out, between as u32));
            }
            Err(why) if both && intermediate == 0 && why == "zlib" && room < INTERMEDIATE_MAX => room *= 4,
            Err(why) => return Err(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the DirectStorage runtime (`DARNER_DSTORAGE_RUNTIME` or beside
    /// the test program); passes without testing anything where it is absent.
    #[test]
    fn gdeflate_round_trips_generated_bytes() {
        let Some(dir) = runtime_dir(None) else {
            eprintln!("skipped: no DirectStorage runtime");
            return;
        };
        let codec = Runtime::load(&dir).unwrap().codec().unwrap();
        let raw: Vec<u8> = (0..1_000_003u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 27) as u8 ^ (i / 4096) as u8).collect();
        let packed = codec.compress(&raw).unwrap();
        assert!(packed.len() < raw.len());
        let mut back = vec![0u8; raw.len()];
        assert_eq!(codec.decompress(&packed, &mut back).unwrap(), raw.len());
        assert_eq!(back, raw);
    }
}
