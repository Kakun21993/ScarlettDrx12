//! Everything specific to the title: its container formats, build
//! identities, and the hooks we place in its code (located by per-build
//! offsets or byte-pattern signatures).

pub mod hooks;
pub mod mips;
pub mod prompts;
pub mod settings;
pub mod sgd5;
pub mod subrender;
/// Upstream's table module for `DARNER_RECORD_THREADS` (ours: `subrender`).
pub mod subrender_up;

/// A specific build of the title executable we know how to run.
#[derive(Debug, Clone, Copy)]
pub struct KnownBuild {
    /// Our own label, e.g. "1.0.0 retail".
    pub label: &'static str,
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    /// Changes to its code made before it is mapped.
    pub patches: &'static [CodePatch],
    /// The RPF9 archive the title opens first during its start, beside the executable.
    pub startup_archive: &'static str,
    /// The archives beside the executable, by name.
    pub archives: &'static [&'static str],
    /// Files of the package the title cannot start without, checked before
    /// it runs.
    pub required_files: &'static [RequiredFile],
    /// Checked offsets for the button prompt hook.
    pub key_prompts: prompts::HookOffsets,
    /// The title's graphics heap, for `DARNER_HEAP_TWIN` (`None`: not known
    /// for this build, the switch does nothing).
    pub graphics_heap: Option<GraphicsHeap>,
    /// The changes `DARNER_CBV_ALIGN` makes (`None`: not known for this
    /// build, the switch does nothing).
    pub cbv_align: Option<CbvAlign>,
    /// Offsets in the mapped image of flag stores that `DARNER_WRITE_SITES=auto`
    /// makes look first (`darner_loader::write_sites`).
    pub write_sites: &'static [u32],
    /// The title's streaming pager, which `DARNER_STREAM_ARENA=1` replaces
    /// whole with an arena of ours (`darner_hle::pager`).
    pub stream_pager: Option<StreamPager>,
    /// The title's two descriptor table fills, `descriptor_table_fill`
    /// (graphics) and `cctx_descriptor_table_fill_impl` (async compute),
    /// `fn(binding block, layout, table)`, whose entries
    /// `DARNER_TABLEFILL=1` hooks (`darner_hle::tablefill`).
    pub table_fills: Option<[TitleFn; 2]>,
    /// The title's write-combined heap's allocator, whose hand-outs
    /// `DARNER_WC_ON_DEMAND=1` commits as they are made (`darner_hle::wcdemand`).
    pub wc_heap: Option<WcHeap>,
    /// The title's first-person view, which `DARNER_FIRST_PERSON=1` holds from
    /// the camera selector (`darner_hle::firstperson`; `None`: not known for
    /// this build, the switch does nothing).
    pub first_person: Option<FirstPerson>,
}

/// The title's first-person view, which no control of its reaches
/// (`DARNER_FIRST_PERSON=1`, `darner_hle::firstperson`). Taken from the port source
/// v1.1.0's table for this build (`reference/port-source/crates/*-game/src/hooks.rs`,
/// `FirstPerson`; GPL-3.0, as ours).
#[derive(Debug, Clone, Copy)]
pub struct FirstPerson {
    /// The camera selector, on the title's camera thread: it picks the
    /// first-person camera when the title's own test finds the view mode 2.
    /// Its arguments are not known: the hook keeps every register.
    pub select: TitleFn,
    /// Offset of the accessor (no arguments) of the object holding the view
    /// mode, a u32 at `view_mode_at` in it.
    pub view_state: u32,
    pub view_mode_at: u32,
}

/// The allocator of the title's write-combined heap (memtype 2, the heap
/// `xmem_init_memtype_heaps` commits whole at start). Taken from the port source
/// layer's table for this build (GPL-3.0, as ours).
#[derive(Debug, Clone, Copy)]
pub struct WcHeap {
    /// `g_mem_wc_heap_allocator`, the heap's allocator object.
    pub allocator: u32,
    /// `xmem_extheap_alloc_vfn(allocator, size, align) -> address` and
    /// `xmem_extheap_free_vfn(allocator, address)`: the two entries of the
    /// allocator's class every hand-out and free of the heap ends in.
    pub alloc: TitleFn,
    pub free: TitleFn,
}

/// A title function replaced whole: its offset and first whole
/// instructions, compared before the jump is written over them.
#[derive(Debug, Clone, Copy)]
pub struct TitleFn {
    pub rva: u32,
    pub entry: &'static [u8],
}

/// The title functions `xmem_readback_item_alloc_dest_q` calls, by offset
/// (read in its disassembly).
#[derive(Debug, Clone, Copy)]
pub struct ReadbackCalls {
    pub substitute: u32,
    pub blocks: u32,
    pub bits: u32,
    pub getter: u32,
    pub set_getter: u32,
    pub copy_wanted: u32,
    pub new16: u32,
    pub plain_size: u32,
}

/// The streaming pager's entry points and globals (offsets in the image).
/// Taken from the port source's table for this build (GPL-3.0, as ours).
#[derive(Debug, Clone, Copy)]
pub struct StreamPager {
    pub init: TitleFn,
    pub alloc_map: TitleFn,
    pub free_map: TitleFn,
    pub span_encode: TitleFn,
    pub readback_dest: TitleFn,
    pub readback_calls: ReadbackCalls,
    /// `g_xmem_pager_lock` and the title's functions that take and give it.
    pub lock: u32,
    pub lock_fn: u32,
    pub unlock_fn: u32,
    /// `g_mem_stream_pool_used`, `_budget`, `g_mem_stream_starved`, the
    /// peak, and the ten category budgets.
    pub used: u32,
    pub budget: u32,
    pub starved: u32,
    pub peak: u32,
    pub categories: u32,
    /// The prereserved window and its size; window A, the size, window B.
    pub prereserved: u32,
    pub prereserved_size: u32,
    pub window_a: u32,
    pub window_size: u32,
    pub window_b: u32,
}

impl KnownBuild {
    /// The places of the title's code the layer hooks in this build
    /// (`hooks`), if the table has the build.
    #[must_use]
    pub fn hooks(&self) -> Option<&'static hooks::Hooks> {
        hooks::hooks(self.blake3)
    }
}

/// How the title asks for its graphics heap: one reservation below 4 GiB of
/// `total` bytes with allocation type `kind`, later split into parts whose
/// first `prefix` bytes (the heap's first two parts) stay as they are and
/// whose rest gets the twin in the card's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsHeap {
    pub total: usize,
    pub prefix: usize,
    pub kind: u32,
}

/// A change to title code that goes through code of ours: at `rva`, the
/// bytes `expect` become a jump to `body` (our own instructions), which
/// jumps back to the instruction after them.
#[derive(Debug, Clone, Copy)]
pub struct CodeDetour {
    pub name: &'static str,
    pub rva: u32,
    pub expect: &'static [u8],
    pub body: &'static [u8],
}

/// The places `DARNER_CBV_ALIGN` changes so that the title's constant
/// buffers start on 256 bytes, the PC's constant buffer placement, instead
/// of 16. Each is checked against `expect` before anything is written.
#[derive(Debug, Clone, Copy)]
pub struct CbvAlign {
    /// Level 1: the alignment its transient pool is asked for, 16 -> 256,
    /// at each place a constant buffer is put in that pool (the same
    /// instruction with another immediate). Each place on its own.
    pub pool: &'static [CodePatch],
    /// Level 2: the per-view constant block's alignment, 1 -> 256.
    pub view_block: CodePatch,
    /// Level 2: the material constant heap counted in 256-byte units instead
    /// of 16: three shift counts 4 -> 8 in place, and two round-ups that need
    /// a longer immediate than fits, through code of ours. All or none.
    pub heap_shifts: &'static [CodePatch],
    pub heap_rounds: &'static [CodeDetour],
}

/// `mov r8d, 10h` and `mov r8d, 100h`.
const MOV_R8D_16: &[u8] = &[0x41, 0xb8, 0x10, 0x00, 0x00, 0x00];
const MOV_R8D_256: &[u8] = &[0x41, 0xb8, 0x00, 0x01, 0x00, 0x00];

/// A pool alignment place of [`CbvAlign::pool`].
const fn pool_site(name: &'static str, rva: u32) -> CodePatch {
    CodePatch { name, rva, expect: MOV_R8D_16, write: MOV_R8D_256 }
}

/// A file of the package that the build needs, relative to its folder
/// (`/`-separated), with its size in a copy that runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequiredFile {
    pub path: &'static str,
    pub size: u64,
    /// What the title does without it, as told to the player.
    pub without: &'static str,
}

/// A change to title code: at `rva`, the bytes `expect` (a short signature
/// checked before anything is written) become `write`, our own code.
#[derive(Debug, Clone, Copy)]
pub struct CodePatch {
    /// Our name for it, as logged.
    pub name: &'static str,
    pub rva: u32,
    pub expect: &'static [u8],
    pub write: &'static [u8],
}

/// `mov eax, 6; ret`: the upscaler a Series X uses.
const UPSCALER_6: &[u8] = &[0xb8, 0x06, 0x00, 0x00, 0x00, 0xc3];

/// Builds we support.
pub const KNOWN_BUILDS: &[KnownBuild] = &[KnownBuild {
    label: "Xbox Series master",
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    // The title picks its upscaler by console: on a Series S with the
    // FidelityFX upscaler's capability, FSR 4 (type 7), else its own
    // (type 6, as on a Series X). Both functions that make the choice
    // return 6, so a Series S runs its own render profile with its own
    // upscaler. (From an upstream report, where FSR 4's frames were
    // black with `--console series-s`.) On this tree FSR 4 runs, through
    // the translator, and costs: in the prologue's cell (RTX 3090 Ti,
    // 4,300 to 4,700 draws a frame) a median of 28.5 frames a second with
    // it against 30.9 without, 88 against 38 MB a frame of title memory
    // copied for the card and 21.6 against 0.8 MB a frame copied back.
    // Not applied when the title's FidelityFX path is asked for (DLSS,
    // frame generation, `DARNER_FSR_PATH`: `darner run` says so).
    patches: &[
        CodePatch {
            name: "upscaler choice",
            rva: 0x7e_93f0,
            expect: &[0x48, 0x83, 0xec, 0x28, 0x80, 0x3d],
            write: UPSCALER_6,
        },
        CodePatch {
            name: "upscaler choice (the per-frame copy)",
            rva: 0x540_0190,
            expect: &[0x48, 0x83, 0xec, 0x28, 0x48, 0x8b],
            write: UPSCALER_6,
        },
    ],
    startup_archive: "appdata0.rpf",
    archives: &[
        "anim.rpf",
        "appdata0.rpf",
        "audio.rpf",
        "common.rpf",
        "data.rpf",
        "levels.rpf",
        "movies.rpf",
        "navmeshes.rpf",
        "packs.rpf",
        "script.rpf",
        "shaders.rpf",
        "textures.rpf",
    ],
    // A key the title looks up while loading is registered only from this
    // texture database. A package without it (a `data/ttdb` of another
    // packaging: `ttdb_peds.ttpf`, `ttdb_props.ttpf`, `textures_loose.ttpf`
    // and no `graphics` folder) never opens it, and the title stops at its
    // own breakpoint, +0x3e42541, with nothing saying why (#421, #595,
    // #1622).
    required_files: &[RequiredFile {
        path: "data/ttdb/graphics/ttdb_graphics.ttpf",
        size: 34_411_776,
        without: "the title stops while loading, at its own breakpoint +0x3e42541 (#421)",
    }],
    key_prompts: prompts::HookOffsets {
        movie_address_builder: prompts::PointerOffset(0x62f_3388),
        string_assign: prompts::CodeOffset(0xeb_ba60),
    },
    // 185 MB in five parts; the first two (10 MB and 1 MB) keep their
    // treatment, the last three are the transient pool, the per-frame arenas
    // and the constant heaps the card reads.
    graphics_heap: Some(GraphicsHeap { total: 0xb90_0000, prefix: 0xb0_0000, kind: 0x4_2000 }),
    cbv_align: Some(CbvAlign {
        pool: &[
            pool_site("graphics constants, copied", 0x3_78dd),
            pool_site("graphics constants, written by a callback", 0x248_d6ed),
            pool_site("graphics constants, copied (second form)", 0x4d9_f530),
            pool_site("compute constants, copied", 0x4_c11d),
            pool_site("compute constants, written by a callback", 0x248_d79d),
            pool_site("compute constants, copied (second form)", 0x4ee_ccd0),
        ],
        view_block: CodePatch {
            name: "per-view constant block",
            rva: 0x2bd_271a,
            expect: &[0x41, 0xb8, 0x01, 0x00, 0x00, 0x00],
            write: MOV_R8D_256,
        },
        heap_shifts: &[
            // shr rdx, 4 -> 8: the heap's units from its bytes.
            CodePatch {
                name: "material heap: units",
                rva: 0x5ac_f120,
                expect: &[0x48, 0xc1, 0xea, 0x04],
                write: &[0x48, 0xc1, 0xea, 0x08],
            },
            // shl rax, 4 -> 8: a unit's address.
            CodePatch {
                name: "material heap: address of a unit",
                rva: 0xf_a08f,
                expect: &[0x48, 0xc1, 0xe0, 0x04],
                write: &[0x48, 0xc1, 0xe0, 0x08],
            },
            // shr rax, 4 -> 8: the first unit given back.
            CodePatch {
                name: "material heap: first unit given back",
                rva: 0x4fb_0356,
                expect: &[0x48, 0xc1, 0xe8, 0x04],
                write: &[0x48, 0xc1, 0xe8, 0x08],
            },
        ],
        heap_rounds: &[
            // add rdx, 0Fh; shr rdx, 4 -> add rdx, 0FFh; shr rdx, 8.
            CodeDetour {
                name: "material heap: units taken",
                rva: 0xf_9f11,
                expect: &[0x48, 0x83, 0xc2, 0x0f, 0x48, 0xc1, 0xea, 0x04],
                body: &[0x48, 0x81, 0xc2, 0xff, 0x00, 0x00, 0x00, 0x48, 0xc1, 0xea, 0x08],
            },
            // add r8, 0Fh; shr r8, 4 -> add r8, 0FFh; shr r8, 8.
            CodeDetour {
                name: "material heap: units given back",
                rva: 0x4fb_033b,
                expect: &[0x49, 0x83, 0xc0, 0x0f, 0x49, 0xc1, 0xe8, 0x04],
                body: &[0x49, 0x81, 0xc0, 0xff, 0x00, 0x00, 0x00, 0x49, 0xc1, 0xe8, 0x08],
            },
        ],
    }),
    // `or byte [r9+9eh], 1` and `or byte [r9+31h], 80h`: "drawn this frame"
    // flags raised again at nearly every use, in memory the card reads.
    write_sites: &[0x4e9_d2ae, 0x4e9_d821],
    stream_pager: Some(StreamPager {
        // Four pushes (r15, r14, r13, r12).
        init: TitleFn { rva: 0x1e6_c110, entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54] },
        // Four pushes (r14, rsi, rdi, rbx).
        alloc_map: TitleFn { rva: 0x14_c640, entry: &[0x41, 0x56, 0x56, 0x57, 0x53] },
        // Three pushes (r15, r14, r13).
        free_map: TitleFn { rva: 0x4f8_ed40, entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55] },
        // Four pushes (r14, rsi, rdi, rbx).
        span_encode: TitleFn { rva: 0x4ff_d920, entry: &[0x41, 0x56, 0x56, 0x57, 0x53] },
        // Six pushes (r15, r14, rsi, rdi, rbp, rbx).
        readback_dest: TitleFn { rva: 0x97_99e0, entry: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53] },
        readback_calls: ReadbackCalls {
            substitute: 0x248_4b20,
            blocks: 0x515_1f10,
            bits: 0x4d9_f3c0,
            getter: 0x97_9bc0,
            set_getter: 0x19_c380,
            copy_wanted: 0x4f6_68f0,
            new16: 0x4f9_7130,
            plain_size: 0x97_9820,
        },
        lock: 0x71b_fad8,
        lock_fn: 0x4b40,
        unlock_fn: 0x4d9_dab0,
        used: 0x98d_26d8,
        budget: 0x9c3_e060,
        starved: 0x98d_26d0,
        peak: 0x75d_db98,
        categories: 0x98d_26e0,
        prereserved: 0x71b_f970,
        prereserved_size: 0x71b_f980,
        window_a: 0x9e1_dac0,
        window_size: 0x9e1_dac8,
        window_b: 0x9e1_dad0,
    }),
    // From the port source's table for this build: each fill begins with
    // eight pushes; the first four (r15, r14, r13, r12) are the prologue.
    table_fills: Some([
        TitleFn { rva: 0x4d9_efd0, entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54] },
        TitleFn { rva: 0x4ee_c8e0, entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54] },
    ]),
    wc_heap: Some(WcHeap {
        allocator: 0x71c_2808,
        // Four pushes (r14, rsi, rdi, rbx) and the frame's allocation.
        alloc: TitleFn { rva: 0x221_a620, entry: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28] },
        // Three pushes (rsi, rdi, rbx) and the frame's allocation.
        free: TitleFn { rva: 0x53e_a000, entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20] },
    }),
    // From the port source's table for this build (*-game `hooks.rs`
    // `FirstPerson`); seen working on foot and in a car there.
    first_person: Some(FirstPerson {
        // Five pushes (r15, r14, rsi, rdi, rbx).
        select: TitleFn { rva: 0x83_17a0, entry: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53] },
        view_state: 0x507_3c20,
        view_mode_at: 0x98,
    }),
}];

/// What is wrong with a package's required files: those not there, and
/// those of another size than in a copy that runs (`(path, size)`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PackageCheck {
    pub missing: Vec<&'static RequiredFile>,
    pub other_size: Vec<(&'static RequiredFile, u64)>,
}

/// Checks the build's required files in the package folder `dir`.
#[must_use]
pub fn check_package(build: &'static KnownBuild, dir: &std::path::Path) -> PackageCheck {
    let mut check = PackageCheck::default();
    for file in build.required_files {
        let path = file
            .path
            .split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part));
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() == file.size => {}
            Ok(m) if m.is_file() => check.other_size.push((file, m.len())),
            _ => check.missing.push(file),
        }
    }
    check
}

/// Looks up a build by the BLAKE3 hash of its executable.
#[must_use]
pub fn identify(blake3_hex: &str) -> Option<&'static KnownBuild> {
    KNOWN_BUILDS
        .iter()
        .find(|b| b.blake3.eq_ignore_ascii_case(blake3_hex))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The heap-event detours (`DARNER_HEAP_ANNOUNCE`) overwrite each hooked
    /// function's entry bytes: no other change to title code may touch them,
    /// or the detour finds other bytes and refuses (and none after it is
    /// placed), or one undoes the other.
    #[test]
    fn heap_event_hooks_touch_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(e) = build.hooks().and_then(|h| h.heap_events) else { continue };
            let hooked = [
                &e.writeback, &e.flip, &e.enqueue_lists, &e.enqueue_batch, &e.discard_batch, &e.kick, &e.kick_async,
                &e.end_phase_submit, &e.material_create, &e.material_set_param, &e.material_copy_param,
                &e.material_set_texture, &e.material_rebuild_textures, &e.material_bind, &e.hit_record, &e.record_rebuild,
                &e.drawpacket_build, &e.view_finish,
            ];
            let mut changed: Vec<(&str, usize, usize)> =
                build.patches.iter().map(|p| (p.name, p.rva as usize, p.expect.len())).collect();
            if let Some(cbv) = build.cbv_align {
                changed.extend(cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]).map(|p| (p.name, p.rva as usize, p.expect.len())));
                changed.extend(cbv.heap_rounds.iter().map(|d| (d.name, d.rva as usize, d.expect.len())));
            }
            // (A write site's instruction: at most 15 bytes.)
            changed.extend(build.write_sites.iter().map(|&rva| ("write site", rva as usize, 15)));
            for f in hooked {
                for &(name, rva, len) in &changed {
                    let apart = rva + len <= f.rva || f.rva + f.entry.len() <= rva;
                    assert!(apart, "{}: the hook at {:#x} overlaps {name} at {rva:#x}", build.label, f.rva);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has heap-event hooks");
    }

    /// The stream pager's counting detours (`DARNER_STREAM_PAGER=count`) as
    /// above: apart from every other code change and from one another.
    #[test]
    fn stream_pager_hooks_touch_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let (Some(p), Some(s)) = (hooks.stream_pager, hooks.streamed) else { continue };
            let hooked = [
                &p.init, &p.alloc_map, &p.free_map, &p.span_encode, &p.readback_dest, &s.place, &s.release,
                &s.release_map, &s.vertex_copy_fills[0], &s.vertex_copy_fills[1], &s.vertex_copy_fills[2],
            ];
            let mut changed: Vec<(&str, usize, usize)> =
                build.patches.iter().map(|p| (p.name, p.rva as usize, p.expect.len())).collect();
            if let Some(cbv) = build.cbv_align {
                changed.extend(cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]).map(|p| (p.name, p.rva as usize, p.expect.len())));
                changed.extend(cbv.heap_rounds.iter().map(|d| (d.name, d.rva as usize, d.expect.len())));
            }
            changed.extend(build.write_sites.iter().map(|&rva| ("write site", rva as usize, 15)));
            if let Some(e) = hooks.heap_events {
                let events = [
                    &e.writeback, &e.flip, &e.enqueue_lists, &e.enqueue_batch, &e.discard_batch, &e.kick, &e.kick_async,
                    &e.end_phase_submit, &e.material_create, &e.material_set_param, &e.material_copy_param,
                    &e.material_set_texture, &e.material_rebuild_textures, &e.material_bind, &e.hit_record,
                    &e.record_rebuild, &e.drawpacket_build, &e.view_finish,
                ];
                changed.extend(events.iter().map(|f| ("heap event hook", f.rva, f.entry.len())));
            }
            for (i, f) in hooked.iter().enumerate() {
                assert!(f.entry.len() >= 5, "{}: the hook at {:#x} is shorter than a jump", build.label, f.rva);
                for &(name, rva, len) in &changed {
                    let apart = rva + len <= f.rva || f.rva + f.entry.len() <= rva;
                    assert!(apart, "{}: the hook at {:#x} overlaps {name} at {rva:#x}", build.label, f.rva);
                }
                for g in &hooked[i + 1..] {
                    let apart = g.rva + g.entry.len() <= f.rva || f.rva + f.entry.len() <= g.rva;
                    assert!(apart, "{}: the hooks at {:#x} and {:#x} overlap", build.label, f.rva, g.rva);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has stream pager hooks");
    }

    /// The range allocator's detour and patch (`apps/darner`
    /// `range_allocator.rs`, on by default) as above: apart from the build's
    /// own code changes and from each other.
    #[test]
    fn range_allocator_fix_touches_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(r) = build.hooks().and_then(|h| h.range_allocator) else { continue };
            let mut changed: Vec<(&str, usize, usize)> =
                build.patches.iter().map(|p| (p.name, p.rva as usize, p.expect.len())).collect();
            if let Some(cbv) = build.cbv_align {
                changed.extend(cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]).map(|p| (p.name, p.rva as usize, p.expect.len())));
                changed.extend(cbv.heap_rounds.iter().map(|d| (d.name, d.rva as usize, d.expect.len())));
            }
            changed.extend(build.write_sites.iter().map(|&rva| ("write site", rva as usize, 15)));
            let ours = [
                (r.slot_ensure.rva, r.slot_ensure.entry.len()),
                (r.is_free_node_head.rva, r.is_free_node_head.old.len()),
            ];
            for &(at, len) in &ours {
                for &(name, rva, n) in &changed {
                    assert!(rva + n <= at || at + len <= rva, "{}: the range allocator's {at:#x} overlaps {name} at {rva:#x}", build.label);
                }
            }
            assert!(ours[0].0 + ours[0].1 <= ours[1].0 || ours[1].0 + ours[1].1 <= ours[0].0);
            checked += 1;
        }
        assert!(checked > 0, "no build has the range allocator's fix");
    }

    /// The audio mix's patch and the no-output mode's hook (`apps/darner`
    /// `audio_lock.rs`, on by default), and the unlocking exit the patch
    /// compares, as above: apart from the build's own code changes, from the
    /// heap-event hooks and the range allocator's fix, and from each other.
    #[test]
    fn audio_lock_fix_touches_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let Some(a) = hooks.audio_mix_unlock else { continue };
            let mut changed: Vec<(&str, usize, usize)> =
                build.patches.iter().map(|p| (p.name, p.rva as usize, p.expect.len())).collect();
            if let Some(cbv) = build.cbv_align {
                changed.extend(cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]).map(|p| (p.name, p.rva as usize, p.expect.len())));
                changed.extend(cbv.heap_rounds.iter().map(|d| (d.name, d.rva as usize, d.expect.len())));
            }
            changed.extend(build.write_sites.iter().map(|&rva| ("write site", rva as usize, 15)));
            if let Some(e) = hooks.heap_events {
                let events = [
                    &e.writeback, &e.flip, &e.enqueue_lists, &e.enqueue_batch, &e.discard_batch, &e.kick, &e.kick_async,
                    &e.end_phase_submit, &e.material_create, &e.material_set_param, &e.material_copy_param,
                    &e.material_set_texture, &e.material_rebuild_textures, &e.material_bind, &e.hit_record,
                    &e.record_rebuild, &e.drawpacket_build, &e.view_finish,
                ];
                changed.extend(events.iter().map(|f| ("heap event hook", f.rva, f.entry.len())));
            }
            if let Some(r) = hooks.range_allocator {
                changed.push(("range allocator's slot ensure", r.slot_ensure.rva, r.slot_ensure.entry.len()));
                changed.push(("range allocator's free-node check", r.is_free_node_head.rva, r.is_free_node_head.old.len()));
            }
            let ours = [
                (a.rva, a.bytes.len()),
                (a.tail, a.tail_bytes.len()),
                (a.no_output.rva, a.no_output.entry.len()),
            ];
            for (i, &(at, len)) in ours.iter().enumerate() {
                for &(name, rva, n) in &changed {
                    assert!(rva + n <= at || at + len <= rva, "{}: the audio lock fix's {at:#x} overlaps {name} at {rva:#x}", build.label);
                }
                for &(other, n) in &ours[i + 1..] {
                    assert!(other + n <= at || at + len <= other, "{}: the audio lock fix's {at:#x} and {other:#x} overlap", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has the audio lock fix");
    }

    /// The most a five-byte jump displaces (4 bytes and one 15-byte
    /// instruction), and one instruction.
    #[cfg(windows)]
    const ENTRY: usize = 19;
    #[cfg(windows)]
    const INSN: usize = 15;

    /// What `subrender` rewrites, calls after or detours, and the moved
    /// tables' named instructions: (name, offset, bytes).
    #[cfg(windows)]
    fn subrender_sites(s: &subrender::Subrender) -> Vec<(String, usize, usize)> {
        let mut ours: Vec<(String, usize, usize)> = Vec::new();
        let mut site = |name: &str, x: &subrender::Site| ours.push((name.to_owned(), x.rva, x.old.len()));
        site("count", &s.count);
        site("index_store", &s.index_store);
        site("tag_index", &s.tag_index);
        site("async_compute", &s.async_compute);
        site("context_slots", &s.context_slots);
        site("async_queue.alloc", &s.async_queue.alloc);
        site("async_queue.free", &s.async_queue.free);
        site("particles.alloc", &s.particles.alloc);
        site("particles.free", &s.particles.free);
        for x in s.rank_bounds.iter().chain(&s.track_slots).chain(&s.shadow_views).chain(s.grown.iter().map(|(x, _)| x)) {
            site("site", x);
        }
        ours.extend(s.particles.uses.iter().map(|&(rva, _)| ("particle offset".to_owned(), rva, 4)));
        let calls = [&s.async_queue.construct, &s.track_made].into_iter().chain(s.built.iter().map(|b| &b.call));
        ours.extend(calls.map(|c| (format!("call {:#x}", c.rva), c.rva, 5)));
        let entries = s.replay.iter().map(|&(rva, _)| rva).chain([
            s.particles.constructor,
            s.slot_viewports.create,
            s.slot_viewports.refresh,
            s.reset.0,
            s.run_phases,
        ]);
        ours.extend(entries.map(|rva| (format!("detour {rva:#x}"), rva, ENTRY)));
        for t in s.tables {
            ours.extend(t.extra.iter().map(|&rva| (format!("table {:#x} extra", t.rva), rva as usize, INSN)));
            ours.extend(t.fields.iter().map(|&(rva, _)| (format!("table {:#x} field", t.rva), rva as usize, 4)));
            ours.push((format!("table {:#x}", t.rva), t.rva, t.len));
        }
        ours
    }

    /// Every other change to title code the tables know, but `subrender`'s
    /// and the pieces': (name, offset, bytes).
    #[cfg(windows)]
    fn other_code_changes(build: &KnownBuild, hooks: &hooks::Hooks) -> Vec<(String, usize, usize)> {
        let mut changed: Vec<(String, usize, usize)> =
            build.patches.iter().map(|p| (p.name.to_owned(), p.rva as usize, p.expect.len())).collect();
        if let Some(cbv) = build.cbv_align {
            changed.extend(cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]).map(|p| (p.name.to_owned(), p.rva as usize, p.expect.len())));
            changed.extend(cbv.heap_rounds.iter().map(|d| (d.name.to_owned(), d.rva as usize, d.expect.len())));
        }
        changed.extend(build.write_sites.iter().map(|&rva| ("write site".to_owned(), rva as usize, INSN)));
        if let Some(e) = hooks.heap_events {
            let events = [
                &e.writeback, &e.flip, &e.enqueue_lists, &e.enqueue_batch, &e.discard_batch, &e.kick, &e.kick_async,
                &e.end_phase_submit, &e.material_create, &e.material_set_param, &e.material_copy_param,
                &e.material_set_texture, &e.material_rebuild_textures, &e.material_bind, &e.hit_record,
                &e.record_rebuild, &e.drawpacket_build, &e.view_finish,
            ];
            changed.extend(events.iter().map(|f| ("heap event hook".to_owned(), f.rva, f.entry.len())));
        }
        if let (Some(p), Some(st)) = (hooks.stream_pager, hooks.streamed) {
            let hooked = [
                &p.init, &p.alloc_map, &p.free_map, &p.span_encode, &p.readback_dest, &st.place, &st.release,
                &st.release_map, &st.vertex_copy_fills[0], &st.vertex_copy_fills[1], &st.vertex_copy_fills[2],
            ];
            changed.extend(hooked.iter().map(|f| ("stream pager hook".to_owned(), f.rva, f.entry.len())));
        }
        changed.extend(record_guard_places(hooks));
        if let Some(r) = hooks.rain_height_range {
            changed.push(("rain height range's prepare hook".to_owned(), r.prepare.rva, r.prepare.entry.len()));
            changed.extend(r.reads.iter().map(|c| ("rain height range's build call".to_owned(), c.rva, c.bytes.len())));
        }
        changed.push(("key prompts' hook".to_owned(), build.key_prompts.string_assign.0 as usize, ENTRY));
        changed.extend(darner_loader::frame_rate::SITES.iter().map(|x| ("frame rate site".to_owned(), x.at, x.len)));
        changed.extend(darner_loader::weather::SITES.iter().map(|x| ("weather fix site".to_owned(), x.at, x.len())));
        changed.extend(darner_loader::heap_sites::sites().iter().map(|x| (format!("heap hook site {}", x.name), x.window, x.len as usize)));
        changed
    }

    /// The record guard's hooked entry and the places it relies on unchanged
    /// (it calls the kill and the compaction): (name, offset, bytes).
    #[cfg(windows)]
    fn record_guard_places(hooks: &hooks::Hooks) -> Vec<(String, usize, usize)> {
        let Some(r) = hooks.record_set_guard else { return Vec::new() };
        let mut ours = vec![
            ("record guard's pusher hook".to_owned(), r.pusher.rva, r.pusher.entry.len()),
            ("record guard's pusher call".to_owned(), r.pusher_call.rva, r.pusher_call.bytes.len()),
        ];
        for (name, c) in [
            ("pusher body", &r.pusher_body),
            ("kill", &r.kill),
            ("kill clear", &r.kill_clear),
            ("kill release", &r.kill_release),
            ("compaction", &r.compact),
            ("grow's store", &r.grow_cap_store),
            ("dedup's keep", &r.dedup_keep),
        ] {
            ours.push((format!("record guard's {name}"), c.rva, c.bytes.len()));
        }
        ours
    }

    /// The record guard (`apps/darner` `record_guard.rs`, on by default):
    /// its hooked entry and every place it relies on, apart from every other
    /// change to title code the tables know (`subrender`'s, the range
    /// allocator's, the audio lock's and the console instructions' too), and
    /// from one another.
    #[cfg(windows)]
    #[test]
    fn record_guard_touches_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let ours = record_guard_places(hooks);
            if ours.is_empty() {
                continue;
            }
            let mut changed: Vec<(String, usize, usize)> =
                other_code_changes(build, hooks).into_iter().filter(|(name, _, _)| !name.starts_with("record guard's")).collect();
            if let Some(s) = hooks.subrender {
                changed.extend(subrender_sites(s));
            }
            if let Some(r) = hooks.range_allocator {
                changed.push(("range allocator's slot ensure".to_owned(), r.slot_ensure.rva, r.slot_ensure.entry.len()));
                changed.push(("range allocator's free-node check".to_owned(), r.is_free_node_head.rva, r.is_free_node_head.old.len()));
            }
            if let Some(a) = hooks.audio_mix_unlock {
                changed.push(("audio mix's return".to_owned(), a.rva, a.bytes.len()));
                changed.push(("audio mix's no-output hook".to_owned(), a.no_output.rva, a.no_output.entry.len()));
            }
            changed.extend(hooks.console_places.iter().map(|p| ("console instruction".to_owned(), p.rva, p.bytes.len())));
            for (i, (name, rva, len)) in ours.iter().enumerate() {
                for (other, o_rva, o_len) in &changed {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
                for (other, o_rva, o_len) in &ours[i + 1..] {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has the record guard");
    }

    /// The rain height range (`apps/darner` `rain_range.rs`, on by default):
    /// its detoured prepare and the build's two calls, apart from every other
    /// change to title code the tables know (`subrender`'s, the range
    /// allocator's, the audio lock's and the console instructions' too), and
    /// from one another.
    #[cfg(windows)]
    #[test]
    fn rain_range_touches_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let Some(r) = hooks.rain_height_range else { continue };
            let mut ours = vec![("prepare hook".to_owned(), r.prepare.rva, r.prepare.entry.len())];
            ours.extend(r.reads.iter().map(|c| (format!("build call {:#x}", c.rva), c.rva, c.bytes.len())));
            let mut changed: Vec<(String, usize, usize)> =
                other_code_changes(build, hooks).into_iter().filter(|(name, _, _)| !name.starts_with("rain height range's")).collect();
            if let Some(s) = hooks.subrender {
                changed.extend(subrender_sites(s));
            }
            if let Some(a) = hooks.range_allocator {
                changed.push(("range allocator's slot ensure".to_owned(), a.slot_ensure.rva, a.slot_ensure.entry.len()));
                changed.push(("range allocator's free-node check".to_owned(), a.is_free_node_head.rva, a.is_free_node_head.old.len()));
            }
            if let Some(a) = hooks.audio_mix_unlock {
                changed.push(("audio mix's return".to_owned(), a.rva, a.bytes.len()));
                changed.push(("audio mix's no-output hook".to_owned(), a.no_output.rva, a.no_output.entry.len()));
            }
            changed.extend(hooks.console_places.iter().map(|p| ("console instruction".to_owned(), p.rva, p.bytes.len())));
            for (i, (name, rva, len)) in ours.iter().enumerate() {
                for (other, o_rva, o_len) in &changed {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: rain height range's {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
                for (other, o_rva, o_len) in &ours[i + 1..] {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: rain height range's {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has the rain height range");
    }

    /// The weather fix (`darner_loader::weather`, `DARNER_WEATHER=classic`):
    /// its six rewrites, apart from every other change to title code the
    /// tables know (`subrender`'s, the range allocator's, the audio lock's and
    /// the console instructions' too), and from one another.
    #[cfg(windows)]
    #[test]
    fn weather_touches_no_other_code_change() {
        let ours: Vec<(String, usize, usize)> =
            darner_loader::weather::SITES.iter().map(|s| (format!("site {:#x}", s.at), s.at, s.len())).collect();
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let mut changed: Vec<(String, usize, usize)> =
                other_code_changes(build, hooks).into_iter().filter(|(name, _, _)| !name.starts_with("weather fix")).collect();
            if let Some(s) = hooks.subrender {
                changed.extend(subrender_sites(s));
            }
            if let Some(a) = hooks.range_allocator {
                changed.push(("range allocator's slot ensure".to_owned(), a.slot_ensure.rva, a.slot_ensure.entry.len()));
                changed.push(("range allocator's free-node check".to_owned(), a.is_free_node_head.rva, a.is_free_node_head.old.len()));
            }
            if let Some(a) = hooks.audio_mix_unlock {
                changed.push(("audio mix's return".to_owned(), a.rva, a.bytes.len()));
                changed.push(("audio mix's no-output hook".to_owned(), a.no_output.rva, a.no_output.entry.len()));
            }
            changed.extend(hooks.console_places.iter().map(|p| ("console instruction".to_owned(), p.rva, p.bytes.len())));
            for (i, (name, rva, len)) in ours.iter().enumerate() {
                for (other, o_rva, o_len) in &changed {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: weather fix {name} overlaps {other} at {o_rva:#x}", build.label);
                }
                for (other, o_rva, o_len) in &ours[i + 1..] {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: weather fix {name} overlaps {other} at {o_rva:#x}", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has hooks to compare the weather fix with");
    }

    /// More recording threads (`DARNER_RECORDING_THREADS`, apps/darner
    /// `subrender.rs`): every place it rewrites, calls after or detours, and
    /// the moved tables' named instructions, apart from every other change to
    /// title code the tables know, and from one another. The instructions
    /// `move_data` finds itself are not in the table, so not checked here.
    #[cfg(windows)]
    #[test]
    fn subrender_sites_touch_no_other_code_change() {
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let Some(s) = hooks.subrender else { continue };
            let ours = subrender_sites(s);
            let changed = other_code_changes(build, hooks);

            for (i, (name, rva, len)) in ours.iter().enumerate() {
                for (other, o_rva, o_len) in &changed {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: subrender {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
                for (other, o_rva, o_len) in &ours[i + 1..] {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: subrender {name} at {rva:#x} overlaps subrender {other} at {o_rva:#x}", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has a subrender table");
    }

    /// Streamed buffers as pieces (`DARNER_PIECES`, apps/darner `pieces.rs`):
    /// the six replaced functions (their entries, and for the known build
    /// their whole bodies, which no longer run: ends from the image's unwind
    /// table, the leaf `cctx_set_root_srv` to its `ret`), the thirteen
    /// rewritten loads and the detour of `gbuf_release`, apart from every
    /// other change to title code the tables know (`subrender`'s too), and
    /// from one another.
    #[cfg(windows)]
    #[test]
    fn pieces_sites_touch_no_other_code_change() {
        const BODIES: &[(&str, &[(usize, usize)])] = &[(
            "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
            &[
                (0x006_DC20, 0x006_DE5E),
                (0x512_1690, 0x512_1973),
                (0x4F8_0240, 0x4F8_02BC),
                (0x248_FF90, 0x248_FFCE),
                (0x4EE_0430, 0x4EE_0564),
                (0x06E_B570, 0x06E_B6B0),
            ],
        )];
        let mut checked = 0;
        for build in KNOWN_BUILDS {
            let Some(hooks) = build.hooks() else { continue };
            let Some(p) = hooks.pieces else { continue };
            let bodies = BODIES.iter().find(|(hash, _)| hash.eq_ignore_ascii_case(build.blake3)).map_or(&[][..], |b| b.1);
            let mut ours: Vec<(String, usize, usize)> = Vec::new();
            let replaced = [
                ("gbuf_create_resource", &p.create),
                ("tex_lock", &p.lock),
                ("gctx_set_root_srv", &p.graphics_root_view),
                ("cctx_set_root_srv", &p.compute_root_view),
                ("xmem_bvh_title_geometry_from_drawable_q", &p.bvh_geometry),
                ("gbuf_uav_alias_slot_create_q", &p.uav_alias),
            ];
            for (name, f) in replaced {
                assert!(f.entry.len() >= 5, "{}: {name} at {:#x} is shorter than a jump", build.label, f.rva);
                let len = bodies.iter().find(|&&(at, _)| at == f.rva).map_or(f.entry.len(), |&(at, end)| end - at);
                ours.push((name.to_owned(), f.rva, len));
            }
            for l in p.loads {
                assert_eq!(l.old.len(), l.new.len(), "{}: the load at {:#x}", build.label, l.rva);
                ours.push((format!("load {:#x}", l.rva), l.rva, l.old.len()));
            }
            if let Some(w) = hooks.wcheap {
                ours.push(("gbuf_release".to_owned(), w.buffer_release.rva, w.buffer_release.entry.len()));
            }
            let mut changed = other_code_changes(build, hooks);
            if let Some(s) = hooks.subrender {
                changed.extend(subrender_sites(s));
            }
            changed.extend(darner_loader::descriptor_sites::SITES.iter().map(|x| ("descriptor site".to_owned(), x.window, x.len as usize)));

            for (i, (name, rva, len)) in ours.iter().enumerate() {
                for (other, o_rva, o_len) in &changed {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: pieces {name} at {rva:#x} overlaps {other} at {o_rva:#x}", build.label);
                }
                for (other, o_rva, o_len) in &ours[i + 1..] {
                    let apart = rva + len <= *o_rva || o_rva + o_len <= *rva;
                    assert!(apart, "{}: pieces {name} at {rva:#x} overlaps pieces {other} at {o_rva:#x}", build.label);
                }
            }
            checked += 1;
        }
        assert!(checked > 0, "no build has a pieces table");
    }

    #[test]
    fn known_builds_are_well_formed() {
        for build in KNOWN_BUILDS {
            assert_eq!(build.blake3.len(), 64);
            assert!(build.blake3.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(
                identify(&build.blake3.to_uppercase()).map(|b| b.label),
                Some(build.label)
            );
            for patch in build.patches {
                assert!(!patch.write.is_empty(), "{}", patch.name);
                assert_eq!(patch.expect.len(), patch.write.len(), "{}", patch.name);
            }
            if let Some(cbv) = build.cbv_align {
                // Same-length swaps; detours long enough for a 5-byte jump.
                for p in cbv.pool.iter().chain(cbv.heap_shifts).chain([&cbv.view_block]) {
                    assert_eq!(p.expect.len(), p.write.len(), "{}", p.name);
                    assert_ne!(p.expect, p.write, "{}", p.name);
                }
                for d in cbv.heap_rounds {
                    assert!(d.expect.len() >= 5 && !d.body.is_empty(), "{}", d.name);
                }
            }
            if let Some(heap) = build.graphics_heap {
                // Whole 64 KiB pages below 4 GiB, the twin's part not empty.
                assert!(heap.prefix < heap.total && u32::try_from(heap.total).is_ok(), "{heap:?}");
                assert!(heap.total.is_multiple_of(64 << 10) && heap.prefix.is_multiple_of(64 << 10), "{heap:?}");
            }
            if let Some(fp) = build.first_person {
                // Room for the entry hook's 5-byte jump; the mode is a u32.
                assert!(fp.select.entry.len() >= 5, "{fp:?}");
                assert!(fp.view_mode_at.is_multiple_of(4), "{fp:?}");
                assert_ne!(fp.view_state, fp.select.rva, "{fp:?}");
            }
        }
        assert!(identify("00").is_none());
    }

    #[test]
    fn required_files_are_relative_and_sized() {
        for build in KNOWN_BUILDS {
            for file in build.required_files {
                assert!(
                    !file.path.starts_with('/')
                        && !file.path.contains('\\')
                        && !file.path.contains(".."),
                    "{}",
                    file.path
                );
                assert!(file.size > 0 && !file.without.is_empty(), "{}", file.path);
            }
        }
    }

    /// A package folder of our own making, with the build's required files
    /// at the given sizes (`None`: left out).
    fn package(name: &str, sizes: &[Option<u64>]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("darner-game-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (file, size) in KNOWN_BUILDS[0].required_files.iter().zip(sizes) {
            if let Some(size) = size {
                let path = file
                    .path
                    .split('/')
                    .fold(dir.clone(), |p, part| p.join(part));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(*size)
                    .unwrap();
            }
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_complete_package_passes() {
        let build = &KNOWN_BUILDS[0];
        let sizes: Vec<_> = build.required_files.iter().map(|f| Some(f.size)).collect();
        let dir = package("complete", &sizes);
        assert_eq!(check_package(build, &dir), PackageCheck::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_resized_file_is_named() {
        let build = &KNOWN_BUILDS[0];
        let none: Vec<_> = build.required_files.iter().map(|_| None).collect();
        let dir = package("missing", &none);
        let check = check_package(build, &dir);
        assert_eq!(check.missing.len(), build.required_files.len());
        assert!(check.other_size.is_empty());
        let _ = std::fs::remove_dir_all(&dir);

        let short: Vec<_> = build
            .required_files
            .iter()
            .map(|f| Some(f.size / 2))
            .collect();
        let dir = package("short", &short);
        let check = check_package(build, &dir);
        assert!(check.missing.is_empty());
        assert_eq!(
            check
                .other_size
                .iter()
                .map(|(f, n)| (f.path, *n))
                .collect::<Vec<_>>(),
            build
                .required_files
                .iter()
                .map(|f| (f.path, f.size / 2))
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
