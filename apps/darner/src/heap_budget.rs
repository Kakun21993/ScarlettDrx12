//! Room for a full-size scene in the supported Series X retail image (the
//! game, 1.0.2.1). With the scene drawn at the output's 3840x2160
//! (`DARNER_DLSS_MODE=dlaa`, or `DARNER_NATIVE_4K=1`) the title stops a
//! few seconds in at its out-of-memory break (+0x2219650): two of its memory
//! budgets are sized for the console's 2560x1440 scene, and both are
//! constants of the image, so telling the title of more memory changes
//! nothing. The two switches below make them bigger before the image is
//! mapped. Every place is checked against the stock image first: another
//! build is refused, not patched. Series S has budgets of its own: its
//! render-target heap (the first table, 1,277 MB) can be made bigger too, for
//! an output above 1920x1080 (`DARNER_NATIVE_1440P`), and so can its scene pool
//! (below).
//!
//! 1. The render-target heap (`DARNER_RT_HEAP_MB=<MB>`). The title makes
//!    nine heaps at start from one of two tables of sizes in its read-only
//!    data (+0x6186250: 0x50 bytes each, a total and then nine sizes; the
//!    second is the Series X's, 13,312 MB in all). Heap 2 of it (2,199 MB) is
//!    where the scene's render targets go (+0x1e1d4bd: committed at once,
//!    then handed to the allocator at +0x71c2808). A 3840x2160 scene has
//!    2.25 times the pixels and does not fit: the break is reached from
//!    +0x4fac3c0, which found no room for 2 MB or 32 MB. Heap 2 is made the
//!    size asked and the total raised by as much. On an RTX 5090: 6,000 MB
//!    still ran out, 8,000 MB runs, 12,000 MB upset the title's allocator.
//!
//! 2. The scene pool (`DARNER_SCENE_POOL_MB=<MB>`). A second pool of
//!    64 KiB units (+0x1d488a0: 0x2c60 units, 710 MB, on Series X; reserved
//!    there and checked at +0x2473e83, whose `int3` at +0x2473e88 stopped a
//!    full-size start asking 1,357 MB of it once heap 2 had room). Its
//!    array of one 8-byte entry per unit lies in the title's data, sized
//!    for the stock count (+0x75eaee0): more units ran past it, over a
//!    lookup table's count at +0x760b030, which the next lookup read 60 MB
//!    past the image (an access violation at +0x5524010). So the array
//!    goes to a new zeroed section of its own, big enough, and the four
//!    places that take its address are pointed there, before the count is
//!    raised. 1,600 MB runs. Series S has 0x1290 units, 297 MB, and stops at
//!    the same `int3` with a 3840x2160 output from a 1280x720 scene, asking
//!    517.9 MB. Its entries are the same array's, so up to the Series X's
//!    710 MB needs no other array; nothing larger is done for it.
//!
//! 3. The streaming (tile) heap (`DARNER_TILE_HEAP_MB=<MiB>`), the other
//!    way round: smaller, for a PC with little RAM. On Series X the title
//!    asks for a 6,236 MiB streaming heap at start (`movabs r11, imm64` at
//!    +0x24796bc) and fills it as a cache; all title memory is pinned RAM
//!    here, so on 16 GB of RAM little stays free. The size in that
//!    instruction is replaced. Below 1,024 MiB the title stops in System
//!    Init. The offset and bytes are from lobomfz/VIctory-xmem PR #264
//!    (author Simo). Their numbers (RX 9070 16 GB, Ryzen 7 5700X3D, 16 GB
//!    RAM, not ours): stock 6,236 MiB was OOM-killed, 127-151 MB free; 3,977
//!    (the Series S size) ran through, least free RAM 1,808 MB, p99 80 ms
//!    against 150-238 ms.
//!
//! 4. The transient view pool (`DARNER_TRANSIENT_PAGES=<N>`), smaller. The
//!    title's view heap is one reservation of 32-byte records: 0x20000 +
//!    0x30000 views, 0x8000 lasting tables, then the transient pool of 216
//!    pages of 0x20000 bytes (4,096 records each), 1,245,184 slots in all.
//!    One `movabs rcx, imm64` (+0x43a485e) gives the pool's page size (low
//!    dword) and page count (high dword) to the title's startup settings;
//!    the reservation (+0x5c5ff00), the view heap and the pool
//!    (`transient_pool_init`, +0x247ac20) are all made from those settings
//!    (no other immediate holds the count or the total). With N pages the
//!    heap is 360,448 + 4,096 x N slots; with N <= 60 all of it fits beside
//!    the host heap's dynamic slots. A pool too small stalls the title (it
//!    waits for a page whose fence has passed), it does not stop it. The
//!    count is replaced; the page size is not.

use anyhow::{Context, Result, ensure};
use darner_loader::PreparedImage;

use super::native_1440p::{RETAIL_BUILD, same};

/// A console's table of heap sizes: where it is (a total, then nine sizes),
/// its stock total and its stock heap 2, the render-target one.
pub(super) struct HeapTable {
    table: u32,
    stock_total: u64,
    pub(super) stock_heap: u64,
}

impl HeapTable {
    /// Heap 2's size.
    const fn rt_heap(&self) -> u32 {
        self.table + 8 + 2 * 8
    }
}

pub(super) const SERIES_S: HeapTable =
    HeapTable { table: 0x0618_6250, stock_total: 8_572 << 20, stock_heap: 1_277 << 20 };
pub(super) const SERIES_X: HeapTable =
    HeapTable { table: 0x0618_6250 + 0x50, stock_total: 13_312 << 20, stock_heap: 2_199 << 20 };

/// The size asked for (`DARNER_RT_HEAP_MB`), if it is more than the stock
/// one and no more than 24 GB.
pub(super) fn rt_heap_asked(console: &HeapTable) -> Option<u64> {
    let mb: u64 = std::env::var("DARNER_RT_HEAP_MB").ok()?.trim().parse().ok()?;
    let bytes = mb.checked_mul(1 << 20)?;
    (bytes > console.stock_heap && mb <= 24 * 1024).then_some(bytes)
}

/// Patches `image`: `console`'s heap 2 is `bytes` long and its total grows by
/// as much.
pub(super) fn prepare_rt_heap(image: &mut PreparedImage, console: &HeapTable, bytes: u64) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the render-target heap is only known for the retail build {RETAIL_BUILD}"
    );
    let total = u64::from_le_bytes(*field::<8>(image, console.table)?);
    let heap = u64::from_le_bytes(*field::<8>(image, console.rt_heap())?);
    ensure!(
        total == console.stock_total && heap == console.stock_heap,
        "the console's heap table is not the stock one (total {total:#x}, heap 2 {heap:#x})"
    );
    ensure!(bytes > heap, "the render-target heap asked for is not bigger than the stock one");
    *field::<8>(image, console.rt_heap())? = bytes.to_le_bytes();
    *field::<8>(image, console.table)? = (total + (bytes - heap)).to_le_bytes();
    Ok(())
}

/// The title's Series X streaming heap size, in MiB.
const STOCK_TILE_HEAP_MB: u64 = 6236;
/// The least `DARNER_TILE_HEAP_MB` accepted (below it the title stops in System Init).
const MIN_TILE_HEAP_MB: u64 = 1024;
/// `movabs r11, 0x185c00000`: the stock size load.
const TILE_HEAP_SITE: u32 = 0x0247_96bc;
const STOCK_TILE_HEAP_CODE: [u8; 10] = [0x49, 0xbb, 0x00, 0x00, 0xc0, 0x85, 0x01, 0x00, 0x00, 0x00];

/// `DARNER_TILE_HEAP_MB=<MiB>`, 1,024 to 6,236; `None` if unset or out of
/// range (said why on standard error).
pub(super) fn tile_heap_asked() -> Option<u64> {
    let spec = std::env::var("DARNER_TILE_HEAP_MB").ok()?;
    let mb = parse_tile_heap_mb(&spec);
    if mb.is_none() {
        eprintln!("DARNER_TILE_HEAP_MB={spec}: expected MiB from {MIN_TILE_HEAP_MB} to {STOCK_TILE_HEAP_MB}; ignored");
    }
    mb
}

fn parse_tile_heap_mb(spec: &str) -> Option<u64> {
    spec.trim().parse::<u64>().ok().filter(|mb| (MIN_TILE_HEAP_MB..=STOCK_TILE_HEAP_MB).contains(mb))
}

/// The size load with `mb` MiB in place of the title's.
fn tile_heap_code(mb: u64) -> [u8; 10] {
    let mut code = STOCK_TILE_HEAP_CODE;
    code[2..].copy_from_slice(&(mb << 20).to_le_bytes());
    code
}

/// Patches `image`: the Series X streaming heap is `mb` MiB. Refused unless
/// the build is the retail one and the instruction is the stock one.
pub(super) fn prepare_tile_heap(image: &mut PreparedImage, mb: u64) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the streaming heap is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!((MIN_TILE_HEAP_MB..=STOCK_TILE_HEAP_MB).contains(&mb), "the streaming heap asked for is out of range");
    let at = field::<10>(image, TILE_HEAP_SITE)?;
    ensure!(*at == STOCK_TILE_HEAP_CODE, "unexpected bytes at the streaming heap size (+{TILE_HEAP_SITE:#x}); another build?");
    *at = tile_heap_code(mb);
    Ok(())
}

/// The transient pool's stock page count and the fewest and most pages
/// `DARNER_TRANSIENT_PAGES` takes.
pub(super) const STOCK_TRANSIENT_PAGES: u32 = 0xd8;
const MIN_TRANSIENT_PAGES: u32 = 16;
/// The view heap's slots before the transient pool (0x20000 + 0x30000 views,
/// 0x8000 lasting tables) and a page's (0x20000 bytes of 32-byte records).
const LASTING_VIEW_SLOTS: u32 = 0x20000 + 0x30000 + 0x8000;
const TRANSIENT_PAGE_SLOTS: u32 = 0x20000 / 32;
/// `movabs rcx, 0x000000d8_00020000`: the pool's page size and page count,
/// the count in the last four bytes.
const TRANSIENT_PAGES_SITE: u32 = 0x043a_485e;
const STOCK_TRANSIENT_PAGES_CODE: [u8; 10] = [0x48, 0xb9, 0x00, 0x00, 0x02, 0x00, 0xd8, 0x00, 0x00, 0x00];

/// `DARNER_TRANSIENT_PAGES=<N>`, 16 to 216; `None` if unset or out of
/// range (said why on standard error).
pub(super) fn transient_pages_asked() -> Option<u32> {
    let spec = std::env::var("DARNER_TRANSIENT_PAGES").ok()?;
    let pages = parse_transient_pages(&spec);
    if pages.is_none() {
        eprintln!("DARNER_TRANSIENT_PAGES={spec}: expected pages from {MIN_TRANSIENT_PAGES} to {STOCK_TRANSIENT_PAGES}; ignored");
    }
    pages
}

fn parse_transient_pages(spec: &str) -> Option<u32> {
    spec.trim().parse::<u32>().ok().filter(|n| (MIN_TRANSIENT_PAGES..=STOCK_TRANSIENT_PAGES).contains(n))
}

/// The title's view heap slots with a pool of `pages` pages.
pub(super) const fn title_view_slots(pages: u32) -> u32 {
    LASTING_VIEW_SLOTS + TRANSIENT_PAGE_SLOTS * pages
}

/// Patches `image`: the transient pool has `pages` pages. Refused unless the
/// build is the retail one and the instruction is the stock one.
pub(super) fn prepare_transient_pages(image: &mut PreparedImage, pages: u32) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the transient pool is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!((MIN_TRANSIENT_PAGES..=STOCK_TRANSIENT_PAGES).contains(&pages), "the page count asked for is out of range");
    let at = field::<10>(image, TRANSIENT_PAGES_SITE)?;
    ensure!(
        *at == STOCK_TRANSIENT_PAGES_CODE,
        "unexpected bytes at the transient pool's size (+{TRANSIENT_PAGES_SITE:#x}: {at:02x?}); another build?"
    );
    at[6..].copy_from_slice(&pages.to_le_bytes());
    Ok(())
}

/// Tells, once `transient_pool_init` has written the title's page count
/// (the u32 at `count_at`) and page size (at `size_at`), whether the pool
/// has the `pages` asked for: a thread looks every half second, for at most
/// ten minutes.
#[cfg(windows)]
pub(super) fn check_transient_pages(count_at: usize, size_at: usize, pages: u32) {
    let looked = std::thread::Builder::new().name("darner-transient-check".into()).spawn(move || {
        for _ in 0..1200 {
            // SAFETY: two aligned u32 globals of the title's mapped image,
            // which stays mapped for the run; written once by the title.
            let (count, size) = unsafe { ((count_at as *const u32).read_volatile(), (size_at as *const u32).read_volatile()) };
            if count != 0 {
                if count == pages && size == 0x20000 {
                    println!("transient pool: {pages} pages as asked ({} title view slots)", title_view_slots(pages));
                } else {
                    println!("transient pool: {count} pages of {size:#x} bytes found, {pages} pages of 0x20000 asked (DARNER_TRANSIENT_PAGES)");
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        println!("transient pool: not set up after ten minutes; {pages} pages not checked (DARNER_TRANSIENT_PAGES)");
    });
    if let Err(e) = looked {
        println!("transient pool: no thread to check the page count: {e}");
    }
}

/// The two loads of the pool's unit count (`mov eax, <Series S>; mov esi,
/// <Series X>`, 10 bytes): the Series X count is its last four bytes.
const SCENE_POOL_UNITS: u32 = 0x01d4_88ac;
const STOCK_SCENE_POOL: &str = "24ee573f2d52472e3a964bcf583618cb9f02f00ec4d9d98735fdab6bd3034a88";
const STOCK_UNITS: u32 = 0x2c60;
/// Series S's stock count.
const STOCK_UNITS_S: u32 = 0x1290;

/// `DARNER_SCENE_POOL_MB=<MB>` on Series S: more than its stock 297 MB, at
/// most the 710 MB the title's own array has entries for.
pub(super) fn scene_pool_s_asked() -> Option<u32> {
    let mb: u32 = std::env::var("DARNER_SCENE_POOL_MB").ok()?.trim().parse().ok()?;
    scene_pool_s_units(mb)
}

/// A 3840x2160 output on Series S without either size asked for: the
/// Series X's render-target heap (2199 MB) and scene pool (710 MB), the
/// sizes its title draws that output with. Run 2 of 2026-12-02 reached the
/// world with them; the stock ones stop at the title screen.
pub(super) const S_4K_RT_HEAP: u64 = SERIES_X.stock_heap;
pub(super) const S_4K_SCENE_POOL: u32 = STOCK_UNITS;

fn scene_pool_s_units(mb: u32) -> Option<u32> {
    mb.checked_mul(16).filter(|units| *units > STOCK_UNITS_S && *units <= STOCK_UNITS)
}

/// Patches `image`: the Series S's scene pool is `units` of 64 KiB (no more
/// than the title's array holds, which stays where it is).
pub(super) fn prepare_scene_pool_s(image: &mut PreparedImage, units: u32) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the scene pool is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(units > STOCK_UNITS_S && units <= STOCK_UNITS, "the scene pool asked for is not between the stock one and 710 MB");
    let counts = field::<10>(image, SCENE_POOL_UNITS)?;
    ensure!(same(&counts[..], STOCK_SCENE_POOL), "unexpected scene pool unit counts");
    counts[1..5].copy_from_slice(&units.to_le_bytes());
    Ok(())
}

/// The render-target heap and scene pool (MB) a Series X scene of `scene`'s
/// size needs at the aspect ratios the F1 menu offers, when it has more
/// pixels than the console's 2560x1440; `None` when the stock ones do.
/// Measured on the retail build with DLSS off (RTX 4090, the world loaded):
/// 3440x1440 stopped with the stock budgets, ran with 2,600 / 1,000 and with
/// 3,000 / 1,000, and stopped with 3,000 / 850 (the scene pool's `int3`);
/// 5120x1440 stopped with 4,500 / 1,400 and 6,000 / 1,600 and ran with
/// 8,000 / 1,600, the sizes 3840x2160 at DLAA is given (`play.rs`). Some
/// room above the least that ran.
pub(super) fn wide_scene(scene: (u32, u32)) -> Option<(u32, u32)> {
    let pixels = u64::from(scene.0) * u64::from(scene.1);
    if pixels <= 2560 * 1440 {
        None
    } else if pixels <= 3440 * 1440 {
        Some((3200, 1100))
    } else {
        Some((8000, 1600))
    }
}

/// `DARNER_SCENE_POOL_MB=<MB>`: the pool's size, as its count of 64 KiB
/// units (more than the stock 710 MB, less than 4,096 MB).
pub(super) fn scene_pool_asked() -> Option<u32> {
    let mb: u32 = std::env::var("DARNER_SCENE_POOL_MB").ok()?.trim().parse().ok()?;
    let units = mb.checked_mul(16)?;
    (units > STOCK_UNITS && units <= 0xffff).then_some(units)
}

/// Patches `image`: the Series X's scene pool is `units` of 64 KiB, and its
/// per-unit array lies in a section of its own, whose RVA is returned.
pub(super) fn prepare_scene_pool(image: &mut PreparedImage, units: u32) -> Result<u32> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the scene pool is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(units > STOCK_UNITS && units <= 0xffff, "the scene pool asked for is not bigger than the stock one");
    ensure!(same(&field::<10>(image, SCENE_POOL_UNITS)?[..], STOCK_SCENE_POOL), "unexpected scene pool unit counts");
    let array = relocate_unit_array(image, units)?;
    field::<10>(image, SCENE_POOL_UNITS)?[6..10].copy_from_slice(&units.to_le_bytes());
    Ok(array)
}

/// The only four places that take the per-unit array's address, each a
/// 7-byte `lea reg, [rip+disp]` (its RVA and the stock bytes' hash): the
/// pool's allocation and check (three) and its reservation, which fills the
/// array. Nothing else in the code addresses the array or inside it (every
/// RIP-relative displacement of `.text` into its range was looked at).
const UNIT_ARRAY_LEAS: [(u32, &str); 4] = [
    (0x0247_3fa1, "b7518a48bc0007deaa9966263959502315c9561f0fbc5ef8bb2623f6f104ab2a"),
    (0x0247_4079, "16882fd85dc4b9c44488bb550045230deb00eadcb0221819e2a1b67b845321bb"),
    (0x0247_40ec, "4a927d3bf20744b6f3eb7094de6a6ac4fb05b379da6857c8e201b614de915c4a"),
    (0x05eb_278d, "91f9b4974217482cdbfa4505b428080afa2e8b1fb49d5e8b22983da0ef30bdf8"),
];

/// Points the four `lea`s at a new uninitialised section of `units` entries
/// and returns its RVA. Everything is checked before anything is written.
fn relocate_unit_array(image: &mut PreparedImage, units: u32) -> Result<u32> {
    for &(rva, stock) in &UNIT_ARRAY_LEAS {
        ensure!(same(&field::<7>(image, rva)?[..], stock), "the scene pool's array is not taken where the stock image takes it (+{rva:#x})");
    }
    let section = add_section(image, b".vicpool", units as usize * 8 + 0x1000)?;
    for &(rva, _) in &UNIT_ARRAY_LEAS {
        let disp = i32::try_from(i64::from(section) - (i64::from(rva) + 7)).context("the new array is out of reach")?;
        field::<7>(image, rva)?[3..7].copy_from_slice(&disp.to_le_bytes());
    }
    Ok(section)
}

/// Appends an uninitialised read-write section of at least `size` bytes
/// after the image's last one and returns its RVA. The Windows loader maps
/// it zeroed. Refused unless the headers have an empty slot for it and the
/// last section ends at the image's size.
fn add_section(image: &mut PreparedImage, name: &[u8; 8], size: usize) -> Result<u32> {
    const UNINITIALISED_READ_WRITE: u32 = 0xc000_0080;
    let b = &mut image.bytes;
    let u16_at = |b: &[u8], o: usize| b.get(o..o + 2).map(|v| u16::from_le_bytes([v[0], v[1]]));
    let u32_at = |b: &[u8], o: usize| b.get(o..o + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
    let short = "incomplete image headers";
    let pe = u32_at(b, 0x3c).context(short)? as usize;
    ensure!(b.get(pe..pe + 4) == Some(b"PE\0\0".as_slice()), "no PE header");
    let file = pe + 4;
    let count = usize::from(u16_at(b, file + 2).context(short)?);
    let optional = file + 20;
    ensure!(u16_at(b, optional) == Some(0x20b), "not a PE32+ image");
    let align = u32_at(b, optional + 32).context(short)?;
    ensure!(align.is_power_of_two(), "unexpected section alignment");
    let size_of_image_at = optional + 56;
    let headers = u32_at(b, optional + 60).context(short)? as usize;
    let table = optional + usize::from(u16_at(b, file + 16).context(short)?);
    let slot = table + count * 40;
    ensure!(slot + 40 <= headers && headers <= b.len(), "no room in the headers for another section");
    ensure!(b[slot..slot + 40].iter().all(|&x| x == 0), "the next section header slot is not empty");
    // Each section's virtual address plus its virtual size.
    let end = (0..count)
        .filter_map(|i| u32_at(b, table + i * 40 + 12)?.checked_add(u32_at(b, table + i * 40 + 8)?))
        .max()
        .context("no sections")?;
    let rva = end.checked_next_multiple_of(align).context("image too big")?;
    ensure!(Some(rva) == u32_at(b, size_of_image_at), "the last section does not end at the image's size");
    let virtual_size = u32::try_from(size).ok().and_then(|s| s.checked_next_multiple_of(align)).context("section too big")?;
    let new_size = rva.checked_add(virtual_size).context("image too big")?;
    b[slot..slot + 8].copy_from_slice(name);
    b[slot + 8..slot + 12].copy_from_slice(&virtual_size.to_le_bytes());
    b[slot + 12..slot + 16].copy_from_slice(&rva.to_le_bytes());
    // (No raw data: its size and pointer stay zero.)
    b[slot + 36..slot + 40].copy_from_slice(&UNINITIALISED_READ_WRITE.to_le_bytes());
    b[file + 2..file + 4].copy_from_slice(&u16::try_from(count + 1).context("too many sections")?.to_le_bytes());
    b[size_of_image_at..size_of_image_at + 4].copy_from_slice(&new_size.to_le_bytes());
    image.info.size_of_image = new_size;
    Ok(rva)
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("memory budget field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete memory budget field")?
        .try_into()
        .context("invalid memory budget field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wider_scene_gets_the_budgets_it_needs() {
        // The console's 1440p and the narrower shapes: the stock budgets.
        for scene in [(2560, 1440), (2304, 1440), (1920, 1440), (2580, 1080), (1920, 1080)] {
            assert_eq!(wide_scene(scene), None, "{scene:?}");
        }
        assert_eq!(wide_scene((3440, 1440)), Some((3200, 1100)));
        assert_eq!(wide_scene((5120, 1440)), Some((8000, 1600)));
        // Both inside what the switches accept.
        for (heap, pool) in [wide_scene((3440, 1440)).unwrap(), wide_scene((5120, 1440)).unwrap()] {
            assert!(u64::from(heap) << 20 > SERIES_X.stock_heap && heap <= 24 * 1024);
            assert!(pool * 16 > STOCK_UNITS && pool * 16 <= 0xffff);
        }
    }

    #[test]
    fn tile_heap_sizes_parse() {
        assert_eq!(parse_tile_heap_mb("3977"), Some(3977));
        assert_eq!(parse_tile_heap_mb(" 6236 "), Some(6236));
        assert_eq!(parse_tile_heap_mb("1024"), Some(1024));
        assert_eq!(parse_tile_heap_mb("1023"), None);
        assert_eq!(parse_tile_heap_mb("6237"), None);
        assert_eq!(parse_tile_heap_mb("big"), None);
        assert_eq!(parse_tile_heap_mb(""), None);
    }

    #[test]
    fn transient_pages_parse_and_total() {
        assert_eq!(parse_transient_pages(" 60 "), Some(60));
        assert_eq!(parse_transient_pages("16"), Some(16));
        assert_eq!(parse_transient_pages("216"), Some(216));
        assert_eq!(parse_transient_pages("15"), None);
        assert_eq!(parse_transient_pages("217"), None);
        assert_eq!(parse_transient_pages("many"), None);
        assert_eq!(title_view_slots(STOCK_TRANSIENT_PAGES), 1_245_184);
        assert_eq!(title_view_slots(60), 606_208);
        assert_eq!(u32::from_le_bytes(STOCK_TRANSIENT_PAGES_CODE[6..].try_into().unwrap()), STOCK_TRANSIENT_PAGES);
    }

    #[test]
    fn tile_heap_code_keeps_the_instruction() {
        assert_eq!(tile_heap_code(STOCK_TILE_HEAP_MB), STOCK_TILE_HEAP_CODE);
        assert_eq!(tile_heap_code(3977), [0x49, 0xbb, 0x00, 0x00, 0x90, 0xf8, 0x00, 0x00, 0x00, 0x00]);
    }

    /// With the retail executable (as below): patched, then refused because
    /// the bytes are no longer the stock ones; without it, nothing is checked.
    #[test]
    fn shrinks_the_tile_heap() {
        let Some(bytes) = retail() else { return };
        let mut image = darner_loader::prepare(&bytes).unwrap();
        assert_eq!(*field::<10>(&mut image, TILE_HEAP_SITE).unwrap(), STOCK_TILE_HEAP_CODE);
        assert!(prepare_tile_heap(&mut image, 512).is_err());
        prepare_tile_heap(&mut image, 3977).unwrap();
        assert_eq!(*field::<10>(&mut image, TILE_HEAP_SITE).unwrap(), tile_heap_code(3977));
        assert!(prepare_tile_heap(&mut image, 3000).is_err());
    }

    fn retail() -> Option<Vec<u8>> {
        Some(std::fs::read(std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE")?).unwrap())
    }

    /// With the retail executable named by `DARNER_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): heap 2 and the total grow by the same
    /// amount, and a patched image is refused; without it, nothing is checked.
    #[test]
    fn grows_the_render_target_heap() {
        let Some(bytes) = retail() else { return };
        for console in [&SERIES_S, &SERIES_X] {
            let mut image = darner_loader::prepare(&bytes).unwrap();
            prepare_rt_heap(&mut image, console, 8_000 << 20).unwrap();
            assert_eq!(u64::from_le_bytes(*field::<8>(&mut image, console.rt_heap()).unwrap()), 8_000 << 20);
            assert_eq!(
                u64::from_le_bytes(*field::<8>(&mut image, console.table).unwrap()),
                console.stock_total + (8_000 << 20) - console.stock_heap
            );
            // Nothing else of the two tables changed.
            let mut fresh = darner_loader::prepare(&bytes).unwrap();
            let mut patched = image;
            for at in (0..20).map(|n| SERIES_S.table + n * 8).filter(|&at| at != console.table && at != console.rt_heap()) {
                assert_eq!(field::<8>(&mut fresh, at).unwrap(), field::<8>(&mut patched, at).unwrap());
            }
            assert!(prepare_rt_heap(&mut patched, console, 9_000 << 20).is_err());
        }
    }

    /// With the retail executable (as above): the scene pool's count is the
    /// one asked, the four `lea`s name the new section, which is the image's
    /// last, zero-filled by the loader and big enough; the Series S count is
    /// untouched.
    #[test]
    fn grows_the_scene_pool() {
        let Some(bytes) = retail() else { return };
        let mut image = darner_loader::prepare(&bytes).unwrap();
        let before = image.info.size_of_image;
        let stock = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
        let units = 1_600 * 16;
        assert_eq!(prepare_scene_pool(&mut image, units).unwrap(), before);
        let now = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
        assert_eq!(now[..6], stock[..6]);
        assert_eq!(now[6..], units.to_le_bytes());
        assert!(image.info.size_of_image >= before + units * 8);
        for (rva, _) in UNIT_ARRAY_LEAS {
            let lea = *field::<7>(&mut image, rva).unwrap();
            let disp = i32::from_le_bytes(lea[3..].try_into().unwrap());
            assert_eq!(rva.wrapping_add(7).wrapping_add_signed(disp), before);
        }
        // Patched once, the image is no longer the stock one: refused.
        assert!(prepare_scene_pool(&mut image, units).is_err());
    }

    /// With the retail executable (as above): only the Series S count
    /// changes; sizes outside its range are not taken.
    #[test]
    fn grows_the_series_s_scene_pool() {
        assert_eq!(scene_pool_s_units(297), None);
        assert_eq!(scene_pool_s_units(710), Some(STOCK_UNITS));
        assert_eq!(scene_pool_s_units(711), None);
        assert_eq!(scene_pool_s_units(u32::MAX), None);
        let Some(bytes) = retail() else { return };
        let mut image = darner_loader::prepare(&bytes).unwrap();
        let stock = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
        assert_eq!(stock[1..5], STOCK_UNITS_S.to_le_bytes());
        prepare_scene_pool_s(&mut image, STOCK_UNITS).unwrap();
        let now = *field::<10>(&mut image, SCENE_POOL_UNITS).unwrap();
        assert_eq!(now[1..5], STOCK_UNITS.to_le_bytes());
        assert_eq!((now[0], &now[5..]), (stock[0], &stock[5..]));
        assert!(prepare_scene_pool_s(&mut image, STOCK_UNITS).is_err());
    }

    /// With the retail executable (as above): a section is added after the
    /// image's last one, at the image's size rounded up to the section
    /// alignment, and the next one after it.
    #[test]
    fn adds_sections_after_the_last() {
        let Some(bytes) = retail() else { return };
        let mut image = darner_loader::prepare(&bytes).unwrap();
        let before = image.info.size_of_image;
        let rva = add_section(&mut image, b".victest", 0x2345).unwrap();
        assert_eq!(rva, before);
        assert_eq!(image.info.size_of_image, before + 0x3000);
        // The next one goes after it.
        assert_eq!(add_section(&mut image, b".victwo\0", 1).unwrap(), before + 0x3000);
    }
}
