//! The PC's parts for the stats panel (`DARNER_PANEL_SPECS`): the CPU's name,
//! its clock now and its threads, the memory's size, speed and sticks, and the
//! card's name and memory. What does not change is read once; the CPU's clock
//! is read at each text, as Task Manager reads it (the processor's
//! performance against its base clock).

use std::sync::{Mutex, OnceLock};

/// What is read once.
struct Fixed {
    cpu: String,
    base_mhz: u32,
    threads: usize,
    ram_gb: f64,
    /// The memory's speed in MT/s (the configured one where the firmware
    /// gives it) and its sticks, from the firmware's SMBIOS tables.
    ram_speed: Option<(u32, u32)>,
}

fn fixed() -> &'static Fixed {
    static FIXED: OnceLock<Fixed> = OnceLock::new();
    FIXED.get_or_init(|| {
        let key = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0";
        let (_, total, _) = super::panel::pc_memory();
        Fixed {
            cpu: registry_string(key, "ProcessorNameString").map(|n| short_cpu(&n)).unwrap_or_else(|| "UNKNOWN".to_owned()),
            base_mhz: registry_dword(key, "~MHz").unwrap_or(0),
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            ram_gb: total as f64 / (1u64 << 30) as f64,
            ram_speed: smbios_memory(),
        }
    })
}

/// The CPU's name as the panel's font can draw it, without the words every
/// name has.
fn short_cpu(name: &str) -> String {
    let mut s = name.to_ascii_uppercase();
    for cut in ["(R)", "(TM)", " CPU", " PROCESSOR", " WITH RADEON GRAPHICS", " W/ RADEON GRAPHICS"] {
        s = s.replace(cut, "");
    }
    if let Some(at) = s.find(" @ ") {
        s.truncate(at);
    }
    drawable(&s)
}

/// `s` in the font's characters, its runs of spaces made one.
pub(super) fn drawable(s: &str) -> String {
    let kept: String = s
        .to_ascii_uppercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || ".-/()+,_:%".contains(c) { c } else { ' ' })
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn registry_string(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let (key, value) = (wide(key), wide(value));
    let mut buffer = [0u16; 256];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: NUL-terminated names and a buffer of `bytes` bytes.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buffer.as_mut_ptr().cast(), &mut bytes)
    };
    if status != 0 {
        return None;
    }
    let n = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..n]))
}

fn registry_dword(key: &str, value: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let (key, value) = (wide(key), wide(value));
    let mut out = 0u32;
    let mut bytes = 4u32;
    // SAFETY: NUL-terminated names and room for a DWORD.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&raw mut out).cast(), &mut bytes)
    };
    (status == 0).then_some(out)
}

/// The memory's speed (MT/s) and how many sticks, from the firmware's
/// SMBIOS tables (type 17, a memory device each).
fn smbios_memory() -> Option<(u32, u32)> {
    memory_devices(smbios_tables()?.get(8..)?)
}

/// The firmware's SMBIOS tables, with their 8-byte header.
fn smbios_tables() -> Option<Vec<u8>> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemFirmwareTable, RSMB};
    // SAFETY: a size query, then a buffer of that size.
    let size = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if size < 8 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: as above.
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, data.as_mut_ptr(), size) };
    data.truncate(got.min(size) as usize);
    Some(data)
}

/// One filled memory slot (SMBIOS type 17).
#[derive(Clone, Debug, Default, PartialEq)]
struct Stick {
    /// Memory type (0x1A DDR4, 0x22 DDR5) and form factor (0x09 DIMM, 0x0D SO-DIMM).
    kind: u8,
    form: u8,
    /// The speed the stick reports and the one it runs at, in MT/s (0: not given).
    rated: u32,
    configured: u32,
    part: String,
}

const DDR4: u8 = 0x1A;
const DDR5: u8 = 0x22;
const DIMM: u8 = 0x09;

/// The filled memory slots in `tables` (after the 8-byte header).
fn sticks(tables: &[u8]) -> Vec<Stick> {
    let word = |s: &[u8], at: usize| s.get(at..at + 2).map_or(0, |b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let dword = |s: &[u8], at: usize| s.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 4 <= tables.len() {
        let (kind, length) = (tables[at], usize::from(tables[at + 1]));
        if length < 4 || at + length > tables.len() {
            break;
        }
        // The strings after the formatted part, each NUL-ended, the set ended by a second NUL.
        let mut end = at + length;
        while end + 1 < tables.len() && !(tables[end] == 0 && tables[end + 1] == 0) {
            end += 1;
        }
        let strings = &tables[at + length..end.min(tables.len())];
        let s = &tables[at..at + length];
        if kind == 17 {
            let size = word(s, 0x0C);
            if size != 0 && size != 0xFFFF && s.len() > 0x1A {
                // 0xFFFF: the speed is in the extended field (SMBIOS 3.3).
                let speed = |short: usize, long: usize| match word(s, short) {
                    0xFFFF => dword(s, long),
                    v => v,
                };
                let part = match s[0x1A] {
                    0 => String::new(),
                    n => strings
                        .split(|&b| b == 0)
                        .nth(usize::from(n) - 1)
                        .map(|b| String::from_utf8_lossy(b).trim().to_owned())
                        .unwrap_or_default(),
                };
                out.push(Stick {
                    kind: s[0x12],
                    form: s[0x0E],
                    rated: speed(0x15, 0x54),
                    configured: if s.len() >= 0x22 { speed(0x20, 0x58) } else { 0 },
                    part,
                });
            }
        }
        if kind == 127 {
            break;
        }
        at = end + 2;
    }
    out
}

/// The speed (MT/s) a stick's part number says it is made for, where the maker writes it
/// there: G.Skill `F5-6000J3038F16G`, Corsair `CMK32GX4M2E3200C16`, TeamGroup
/// `FF3D516G6000HC38A`, Kingston Fury `KF560C36BBE-16` (gen, then hundreds), Crucial
/// Ballistix `BL2K8G36C16U4B` (hundreds before the CAS latency).
fn part_speed(part: &str) -> Option<u32> {
    let p = part.to_ascii_uppercase();
    let b = p.as_bytes();
    let plausible = |v: u32| (2400..=10000).contains(&v);
    let digits = |from: usize, n: usize| -> Option<u32> {
        let d = b.get(from..from + n)?;
        d.iter().all(u8::is_ascii_digit).then(|| d.iter().fold(0u32, |a, &c| a * 10 + u32::from(c - b'0')))
    };
    let hundreds = |v: u32| match v {
        26 => 2666,
        29 => 2933,
        34 => 3466,
        v => v * 100,
    };
    let mut best = None::<u32>;
    let mut take = |v: u32| {
        if plausible(v) {
            best = Some(best.map_or(v, |b| b.max(v)));
        }
    };
    // Non-hundred DDR4 XMP speeds (`3333`, `3733`) only in documented G.Skill (`F4-3733C17...`)
    // and Corsair (`CM...GX4M...3333C16...`) rate fields, not arbitrary SKU digits.
    let ddr4_vendor_rate = |i: usize, v: u32| {
        matches!(v, 3333 | 3733)
            && b.get(i + 4) == Some(&b'C')
            && digits(i + 5, 2).is_some()
            && b.get(i + 7).is_none_or(|c| !c.is_ascii_digit())
            && ((i == 3 && p.starts_with("F4-"))
                || (i >= 4
                    && p.starts_with("CM")
                    && b[i - 1].is_ascii_alphabetic()
                    && b[..i].windows(4).any(|w| w == b"GX4M")))
    };
    // Four digits standing alone (not part of a longer number).
    for i in 0..b.len() {
        let alone = (i == 0 || !b[i - 1].is_ascii_digit()) && b.get(i + 4).is_none_or(|c| !c.is_ascii_digit());
        if alone
            && let Some(v) = digits(i, 4)
            && (v % 100 == 0 || matches!(v, 2666 | 2933 | 3466 | 4266) || ddr4_vendor_rate(i, v))
        {
            take(v);
        }
    }
    // Kingston Fury: KF + gen (4 or 5) + two digits.
    if let Some(at) = p.find("KF")
        && matches!(b.get(at + 2), Some(b'4' | b'5'))
        && let Some(v) = digits(at + 3, 2)
        && b.get(at + 5).is_none_or(|c| !c.is_ascii_digit())
    {
        take(hundreds(v));
    }
    // Crucial Ballistix: two digits, then C and the latency (BL...G36C16...).
    if p.starts_with("BL") {
        for i in 1..b.len() {
            if b[i - 1] == b'G'
                && let Some(v) = digits(i, 2)
                && b.get(i + 2) == Some(&b'C')
                && digits(i + 3, 2).is_some()
            {
                take(hundreds(v));
            }
        }
    }
    best
}

/// Desktop DDR4/DDR5 memory running well under the speed its sticks are made for (XMP or
/// EXPO left off in the BIOS): (running, made for) in MT/s. The game copies a lot of memory
/// each frame, so this costs frame rate. Only desktop sticks (DIMM): a laptop's speed is
/// fixed. `DARNER_RAM_CHECK=0`: never said.
pub(super) fn ram_below_rating() -> Option<(u32, u32)> {
    static SLOW: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *SLOW.get_or_init(|| {
        if std::env::var_os("DARNER_RAM_CHECK").is_some_and(|v| v == "0") {
            return None;
        }
        let found = slow_sticks(&sticks(smbios_tables()?.get(8..)?));
        if let Some((running, made_for)) = found {
            tracing::info!("memory runs at {running} MT/s; its sticks are made for {made_for} MT/s (XMP/EXPO off in the BIOS?)");
        }
        found
    })
}

/// [`ram_below_rating`] of the sticks found.
fn slow_sticks(sticks: &[Stick]) -> Option<(u32, u32)> {
    let desktop: Vec<&Stick> = sticks.iter().filter(|s| s.form == DIMM && matches!(s.kind, DDR4 | DDR5)).collect();
    if desktop.is_empty() || desktop.len() != sticks.len() {
        return None;
    }
    // The slowest stick's speed is the one they all run at.
    let running = desktop.iter().map(|s| s.configured).filter(|&v| v > 0).min()?;
    // What all of them are made for: the lowest any one of them says.
    let made_for = desktop
        .iter()
        .map(|s| part_speed(&s.part).unwrap_or(0).max(s.rated))
        .min()?;
    // 200 MT/s of slack: boards round (3466 for 3600), and small gaps are not worth a note.
    (made_for >= running + 200).then_some((running, made_for))
}

/// [`smbios_memory`] of the tables after the 8-byte header.
fn memory_devices(tables: &[u8]) -> Option<(u32, u32)> {
    let word = |s: &[u8], at: usize| s.get(at..at + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let (mut at, mut sticks, mut speed) = (0usize, 0u32, 0u32);
    while at + 4 <= tables.len() {
        let (kind, length) = (tables[at], usize::from(tables[at + 1]));
        if length < 4 || at + length > tables.len() {
            break;
        }
        let s = &tables[at..at + length];
        if kind == 17 {
            let size = word(s, 0x0C).unwrap_or(0);
            if size != 0 && size != 0xFFFF {
                sticks += 1;
                let configured = if length >= 0x22 { word(s, 0x20).unwrap_or(0) } else { 0 };
                let rated = word(s, 0x15).unwrap_or(0);
                let this = if configured != 0 && configured != 0xFFFF { configured } else { rated };
                if this != 0xFFFF {
                    speed = speed.max(this);
                }
            }
        }
        if kind == 127 {
            break;
        }
        // The strings after the formatted part end with two NULs.
        let mut end = at + length;
        while end + 1 < tables.len() && !(tables[end] == 0 && tables[end + 1] == 0) {
            end += 1;
        }
        at = end + 2;
    }
    (sticks > 0).then_some((speed, sticks))
}

/// The processors' performance now against their base clock, in percent
/// (`\Processor Information(_Total)\% Processor Performance`); none at the
/// first call, which starts the count.
fn performance() -> Option<f64> {
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterValue, PdhOpenQueryW,
    };
    struct Query(usize, usize);
    static QUERY: OnceLock<Option<Mutex<Query>>> = OnceLock::new();
    let query = QUERY.get_or_init(|| {
        let (mut q, mut c) = (std::ptr::null_mut(), std::ptr::null_mut());
        let path = wide("\\Processor Information(_Total)\\% Processor Performance");
        // SAFETY: room for the handles; a NUL-terminated path.
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut q) != 0 || PdhAddEnglishCounterW(q, path.as_ptr(), 0, &mut c) != 0 {
                return None;
            }
            PdhCollectQueryData(q);
        }
        Some(Mutex::new(Query(q as usize, c as usize)))
    });
    let q = query.as_ref()?.lock().ok()?;
    let mut value = PDH_FMT_COUNTERVALUE::default();
    // SAFETY: the query's own handles, kept for the process's life.
    unsafe {
        if PdhCollectQueryData(q.0 as _) != 0 {
            return None;
        }
        if PdhGetFormattedCounterValue(q.1 as _, PDH_FMT_DOUBLE, std::ptr::null_mut(), &mut value) != 0 || value.CStatus > 1 {
            return None;
        }
        Some(value.Anonymous.doubleValue)
    }
}

/// The card's name and its own memory in bytes.
fn card(host: &super::Host) -> Option<(String, u64)> {
    static CARD: OnceLock<Option<(String, u64)>> = OnceLock::new();
    CARD.get_or_init(|| {
        let adapter = host.adapter.as_ref()?;
        // SAFETY: a plain query.
        let desc = unsafe { adapter.GetDesc1() }.ok()?;
        let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..n]).to_ascii_uppercase();
        let name = name.replace("NVIDIA ", "").replace("AMD ", "").replace("(R)", "").replace("(TM)", "");
        Some((drawable(&name), desc.DedicatedVideoMemory as u64))
    })
    .clone()
}

/// The panel's lines of the PC's parts, each at most `columns` long.
pub(super) fn lines(host: &super::Host, columns: usize) -> Vec<String> {
    let f = fixed();
    let clock = match (performance(), f.base_mhz) {
        (Some(p), base) if base > 0 => format!("{:.2} GHZ", f64::from(base) * p / 100.0 / 1000.0),
        (_, base) if base > 0 => format!("BASE {:.2} GHZ", f64::from(base) / 1000.0),
        _ => String::new(),
    };
    let ram = match f.ram_speed {
        Some((speed, sticks)) if speed > 0 => format!("RAM {:.0} GB  {speed} MT/S  {sticks} STICKS", f.ram_gb),
        Some((_, sticks)) => format!("RAM {:.0} GB  {sticks} STICKS", f.ram_gb),
        None => format!("RAM {:.0} GB", f.ram_gb),
    };
    let gpu = match card(host) {
        Some((name, vram)) => format!("GPU {name}  {:.0} GB", vram as f64 / (1u64 << 30) as f64),
        None => "GPU UNKNOWN".to_owned(),
    };
    let mut out = vec![format!("CPU {}", f.cpu), format!("CPU {clock}  {} THREADS", f.threads), ram, gpu];
    for line in &mut out {
        line.truncate(columns);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_and_drawable() {
        assert_eq!(short_cpu("AMD Ryzen 7 7800X3D 8-Core Processor           "), "AMD RYZEN 7 7800X3D 8-CORE");
        assert_eq!(short_cpu("Intel(R) Core(TM) i9-14900K CPU @ 3.20GHz"), "INTEL CORE I9-14900K");
        assert_eq!(drawable("GeForce RTX 5090 [x]"), "GEFORCE RTX 5090 X");
    }

    #[test]
    fn memory_devices_of_a_table() {
        // two type-17 records (one empty slot), then the end record
        let mut t = Vec::new();
        for size in [16384u16, 0, 16384] {
            let mut s = vec![0u8; 0x28];
            s[0] = 17;
            s[1] = 0x28;
            s[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
            s[0x15..0x17].copy_from_slice(&6000u16.to_le_bytes());
            s[0x20..0x22].copy_from_slice(&5600u16.to_le_bytes());
            t.extend(s);
            t.extend([b'A', 0, 0]);
        }
        t.extend([127, 4, 0, 0, 0, 0]);
        assert_eq!(memory_devices(&t), Some((5600, 2)));
    }

    #[test]
    fn part_numbers_say_their_speed() {
        assert_eq!(part_speed("F5-6000J3038F16G"), Some(6000));
        assert_eq!(part_speed("F4-3600C16-16GTZNC"), Some(3600));
        assert_eq!(part_speed("CMK32GX4M2E3200C16"), Some(3200));
        assert_eq!(part_speed("CMH32GX5M2B6000C30"), Some(6000));
        assert_eq!(part_speed("FF3D516G6000HC38ABK"), Some(6000));
        assert_eq!(part_speed("KF560C36BBE-16"), Some(6000));
        assert_eq!(part_speed("KF432C16BB/8"), Some(3200));
        assert_eq!(part_speed("KF426C16BB/8"), Some(2666));
        assert_eq!(part_speed("BL2K8G36C16U4B"), Some(3600));
        // No speed in it: Samsung, SK hynix, Micron OEM sticks, Kingston ValueRAM.
        assert_eq!(part_speed("M378A2K43EB1-CWE"), None);
        assert_eq!(part_speed("HMCG88AGBUA081N"), None);
        assert_eq!(part_speed("MTC8C1084S1UC48BA1"), None);
        assert_eq!(part_speed("KVR32N22S8/8"), None);
        assert_eq!(part_speed(""), None);
    }

    fn stick(kind: u8, form: u8, rated: u32, configured: u32, part: &str) -> Stick {
        Stick { kind, form, rated, configured, part: part.to_owned() }
    }

    #[test]
    fn slow_desktop_memory_is_found() {
        // XMP off: a 6000 kit at its 4800 JEDEC speed.
        let off = [stick(DDR5, DIMM, 4800, 4800, "F5-6000J3038F16G"), stick(DDR5, DIMM, 4800, 4800, "F5-6000J3038F16G")];
        assert_eq!(slow_sticks(&off), Some((4800, 6000)));
        // XMP on.
        let on = [stick(DDR5, DIMM, 4800, 6000, "F5-6000J3038F16G"), stick(DDR5, DIMM, 4800, 6000, "F5-6000J3038F16G")];
        assert_eq!(slow_sticks(&on), None);
        // A board rounding 3600 to 3466 is not worth a note.
        assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 2133, 3466, "F4-3600C16-16GTZNC")]), None);
        // OEM sticks with nothing in the name, at their own speed.
        assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 3200, 3200, "M378A2K43EB1-CWE")]), None);
        // Firmware that reports the rated speed itself.
        assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 3200, 2133, "")]), Some((2133, 3200)));
        // Mixed kits: the slowest stick's rating counts.
        let mixed = [stick(DDR4, DIMM, 2133, 2133, "F4-3600C16-16GTZNC"), stick(DDR4, DIMM, 2133, 2133, "M378A2K43EB1-CWE")];
        assert_eq!(slow_sticks(&mixed), None);
        // Laptops (SO-DIMM, soldered LPDDR) are left alone.
        assert_eq!(slow_sticks(&[stick(DDR5, 0x0D, 4800, 4800, "KF560S40IB-16")]), None);
        assert_eq!(slow_sticks(&[stick(0x23, 0x0B, 6400, 6400, "")]), None);
        assert_eq!(slow_sticks(&[]), None);
    }

    #[test]
    fn non_round_ddr4_xmp_part_numbers_are_found() {
        // Real Corsair and G.Skill DDR4 kits whose XMP rate is not a multiple of 100.
        for (part, rate) in [("CMK16GX4M2B3333C16", 3333), ("F4-3733C17D-16GTZA", 3733)] {
            assert_eq!(part_speed(part), Some(rate));
            assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 2133, 2133, part), stick(DDR4, DIMM, 2133, 2133, part)]), Some((2133, rate)));
            assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 2133, rate, part)]), None);
        }
        // Unrelated OEM/numeric identifiers, DDR5 prefix, and unrecognised digits must not match.
        for part in ["M378A3333EB1-CWE", "CMK16GX5M2B3333C16", "CMK16GX4M2B3334C16", "F4-3735C17D-16GTZA"] {
            assert_eq!(part_speed(part), None);
        }
        assert_eq!(slow_sticks(&[stick(DDR4, DIMM, 2133, 2133, "M378A3333EB1-CWE")]), None);
    }

    #[test]
    fn sticks_of_a_table() {
        let mut t = Vec::new();
        for (size, part) in [(16384u16, 2u8), (0, 0), (16384, 2)] {
            let mut s = vec![0u8; 0x5C];
            s[0] = 17;
            s[1] = 0x5C;
            s[0x0C..0x0E].copy_from_slice(&size.to_le_bytes());
            s[0x0E] = DIMM;
            s[0x12] = DDR5;
            s[0x15..0x17].copy_from_slice(&4800u16.to_le_bytes());
            s[0x1A] = part;
            // configured speed in the extended field
            s[0x20..0x22].copy_from_slice(&0xFFFFu16.to_le_bytes());
            s[0x58..0x5C].copy_from_slice(&4800u32.to_le_bytes());
            t.extend(s);
            t.extend(b"DIMM_A1\0F5-6000J3038F16G\0\0");
        }
        t.extend([127, 4, 0, 0, 0, 0]);
        let found = sticks(&t);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0], stick(DDR5, DIMM, 4800, 4800, "F5-6000J3038F16G"));
        assert_eq!(slow_sticks(&found), Some((4800, 6000)));
    }

    #[test]
    #[ignore = "reads this PC"]
    fn this_pc() {
        let f = fixed();
        eprintln!("{} {} MHz {} threads {:.1} GB {:?} perf {:?}", f.cpu, f.base_mhz, f.threads, f.ram_gb, f.ram_speed, performance());
        eprintln!("sticks {:?} below rating {:?}", smbios_tables().map(|t| sticks(&t[8..])), ram_below_rating());
    }
}
