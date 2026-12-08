# The port source's launcher helpers against Darner

The port source (GPL-3.0-or-later) is kept read-only in `reference/port-source/` (see
`reference/README.md`): it is read, never built or run. This page takes five small helpers of
its launcher, says what each does and what Darner has in its place, and whether Darner wants
it (ROADMAP task F10). It describes the port source's code in words and does not copy it. The ports
already made are listed in `docs/ported-switches.md` (PR
[#706](https://git.gtahub.st/TrustNo1/Darner/pulls/706)), not here.

Paths under "the port source" are under `reference/port-source/`. Line numbers are those of `main` at
`8758f2b3`.

| port-source file | What it does | In Darner | Verdict |
|---|---|---|---|
| `crates/*-core/src/pad.rs` | The keyboard's stand-in gamepad: the key behind each control | `crates/darner-core/src/pad.rs`, the same file byte for byte | Already in Darner |
| `crates/*-core/src/i18n.rs` | Display language and message catalogs | `crates/darner-core/src/i18n.rs`, the same core with a saved-settings step; no language change while running, no column widths | Already in Darner; the two extras are not wanted now |
| `apps/*/src/advisor.rs` | At start: NVIDIA shader heap still at the driver's default, RAM below its rated speed | RAM: the F2 advisor. Shader heap: only `darner nv-profile --status`; the start check is ROADMAP row F12 | RAM already in Darner; the heap check is F12's |
| `apps/*/src/host_name.rs` | Shows the main module under another file name while mods load | Nothing; mods load under `darner.exe`'s own name | Not wanted now |
| `apps/*/src/hud_virtual.rs` | Experimental: the interface laid out on a stage of an ultrawide output's shape | `apps/darner/src/native_1440p.rs` lays the interface out at 16:9 and scales it | Not wanted now |

## `pad.rs`: the keyboard's gamepad

**The port source.** One table says which key drives each gamepad control. Input reads keys through it,
and anything that names a control to the player takes the key's name from it, so the two
agree ([the port source pad.rs:1-5](../reference/port-source/crates/*-core/src/pad.rs#L1)).

**Darner.** [crates/darner-core/src/pad.rs](../crates/darner-core/src/pad.rs) is the same
182-line file: the two have the same SHA-256.

**Verdict: already in Darner.** Nothing to port.

## `i18n.rs`: display language

**The port source.** Message catalogs built from `locales/*.json`, a language picked from an explicit
tag, then `PORTED_LANGUAGE`, then Windows' preferred UI languages, falling back to English
([the port source i18n.rs:58-79](../reference/port-source/crates/*-core/src/i18n.rs#L58)), and `{n}`
templates ([:152-175](../reference/port-source/crates/*-core/src/i18n.rs#L152)). Beyond what
Darner has, it offers:

- `set_language`, a change of language while running
  ([:81-91](../reference/port-source/crates/*-core/src/i18n.rs#L81)), which the port source's settings menu
  calls ([the port source settings.rs:312](../reference/port-source/crates/*-hle/src/settings.rs#L312));
- `language()` and `language_name`, the current tag and a language's own name
  ([:54-56](../reference/port-source/crates/*-core/src/i18n.rs#L54),
  [:136-138](../reference/port-source/crates/*-core/src/i18n.rs#L136));
- `char_width` and `display_width`: 2 columns for CJK and full-width characters, 1 for others
  ([:177-202](../reference/port-source/crates/*-core/src/i18n.rs#L177)), for the port source's overlay and
  menu, which lay text out in character columns (for example
  [the port source menu.rs:723](../reference/port-source/crates/*-hle/src/settings/menu.rs#L723));
- nine bundled catalogs, and a test that each translates every English key
  ([:280-322](../reference/port-source/crates/*-core/src/i18n.rs#L280)).

**Darner.** [crates/darner-core/src/i18n.rs](../crates/darner-core/src/i18n.rs) has the same
catalog format, tag matching, system languages and templates (`git diff --no-index` counts 103 lines
added and 127 removed against the port source's). It differs in these ways:

- The switch is `DARNER_MENU_LANGUAGE`
  ([i18n.rs:7](../crates/darner-core/src/i18n.rs#L7)).
- A language saved by the F1 menu (`darner-settings.txt`, read with its BOM stripped) comes
  after the switch and before the system's
  ([:50-68](../crates/darner-core/src/i18n.rs#L50), [:85-94](../crates/darner-core/src/i18n.rs#L85)).
- The choice is made once, in a `OnceLock` ([:25](../crates/darner-core/src/i18n.rs#L25)).
  The F1 menu's language row is not live
  ([menu.rs:624](../crates/darner-gpu/src/host/menu.rs#L624)), so a new language takes effect
  at the next start.
- `chinese()` ([:124-126](../crates/darner-core/src/i18n.rs#L124)) picks a CJK font for the
  preload window ([preload_ui.rs:609](../apps/darner/src/preload_ui.rs#L609)).
- Two catalogs, `locales/en.json` and `locales/zh-CN.json`. Open PRs add more (#570, #196,
  #217).

**The difference that matters.** Darner measures its drawn menu and panel text in pixels
([font.rs:538](../crates/darner-gpu/src/host/font.rs#L538), as at
[menu.rs:2228](../crates/darner-gpu/src/host/menu.rs#L2228)), with a CJK face where the text
needs one ([font.rs:269](../crates/darner-gpu/src/host/font.rs#L269)), so it does not need
The port source's column widths. In the menu and panel, two places still fit text by counting
characters:
- **The menu's change line**
  ([menu.rs:1320](../crates/darner-gpu/src/host/menu.rs#L1320)). Its label is first put into
  the box's own letters, where anything the font lacks becomes a space
  ([menu.rs:1358-1367](../crates/darner-gpu/src/host/menu.rs#L1358)).
- **The start notice**
  ([panel.rs:1490](../crates/darner-gpu/src/host/panel.rs#L1490)).

Whether translated CJK text can reach either place was not checked in a run.

**Verdict: already in Darner; the extras are not wanted now.** Column widths would replace
pixel measurement and per-text face choice. A language change while running would need the
F1 row to become live and every cached text to be redrawn, for a setting changed once. Neither
is worth a row unless players ask for it.

## `advisor.rs`: the start-up advisor

**The port source.** Run once at start, read-only, and silenced by `*_NO_ADVISOR=1`
([the port source advisor.rs:1-32](../reference/port-source/apps/*/src/advisor.rs#L1)):

1. **Shader heap.** It asks the driver's profile for the port source's exe for the shader heap size and
   prints a warning and how to fix it when the size is unset or under 1 GiB
   ([:16-26](../reference/port-source/apps/*/src/advisor.rs#L16)). Its comment says the default
   512 MiB heap "can cause" `0x887A0005` device-lost crashes
   ([:4-5](../reference/port-source/apps/*/src/advisor.rs#L4)).
2. **RAM speed.** It reads the SMBIOS memory-device records and prints the slowest populated
   stick that runs more than 200 MT/s below its own rated speed: XMP or EXPO off
   ([:28-31](../reference/port-source/apps/*/src/advisor.rs#L28),
   [:37-102](../reference/port-source/apps/*/src/advisor.rs#L37)).

**Darner.**

1. **Shader heap.** `darner nv-profile` writes the setting into a driver profile of its own,
   and `--status` prints the heap each exe gets, including "the driver's 512 MiB" when it is
   unset ([nvprofile.rs:326-331](../apps/darner/src/nvprofile.rs#L326)). Its module comment
   gives the evidence for the setting: with ray tracing the device was lost with `0x887A0005`
   once the heap was full (issues #4 and #100), and a 1 or 2 GiB profile stopped those losses on
   five PCs ([nvprofile.rs:1-11](../apps/darner/src/nvprofile.rs#L1)). Nothing tells the player
   at start: the F2 advisor has no heap line, and the only text in `locales/en.json` about it is
   the help of the `nv-profile` command.
   That start check, with an offer to set the profile, is ROADMAP row F12 ("after F7, F6b").
   Open PR #164 also proposes an opt-in profile.
2. **RAM speed.** `specs::ram_below_rating` reads the same SMBIOS records and compares the speed
   the sticks run at with the higher of their rated speed and the speed in their part number
   ([specs.rs:248-264](../crates/darner-gpu/src/host/specs.rs#L248),
   [:267-281](../crates/darner-gpu/src/host/specs.rs#L267)). That catches kits whose SMBIOS
   rating is only the JEDEC speed (PR #455 added the 3333 and 3733 MT/s DDR4 kits). The result
   is logged ([:260](../crates/darner-gpu/src/host/specs.rs#L260)) and shown as a note in the F2
   advisor ([panel.rs:1708-1711](../crates/darner-gpu/src/host/panel.rs#L1708)).
   `DARNER_RAM_CHECK=0` silences it.

**Verdict: the RAM check is already in Darner, and the heap check is F12's.** Nothing to port
from `advisor.rs`.

## `host_name.rs`: the host's name while mods load

**The port source.** `*_HOST_NAME=<file name>` is for proxy DLLs and mods that start only in a host they
know by its file name, read in `DllMain`
([the port source host_name.rs:1-13](../reference/port-source/apps/*/src/host_name.rs#L1)). While the port source loads
its `winmm.dll` proxy, MFG Unlocker and `mods\`, the main module's entry in the Windows loader's
list (in the PEB) carries that name in the same folder. Afterwards the real name is put back
([the port source mods.rs:158-167](../reference/port-source/apps/*/src/mods.rs#L158)). It works as follows:

- It accepts only a plain file name ([host_name.rs:15-46](../reference/port-source/apps/*/src/host_name.rs#L15)).
- It finds the entry by walking the PEB's load-order list, with fixed x64 field offsets.
- It writes both name strings while holding the loader lock, taken through `ntdll`'s
  undocumented `LdrLockLoaderLock`.
- It leaks the new strings, so a reader that kept a pointer never sees freed memory.
- It restores the names when a guard is dropped
  ([:108-259](../reference/port-source/apps/*/src/host_name.rs#L108)).

For the proxy to see the name, the port source delay-loads `winmm.dll`
([the port source build.rs:34-37](../reference/port-source/apps/*/build.rs#L34)) and applies the name before
its advisor runs, because loading NVIDIA's API early can pull the proxy in as a dependency
([the port source main.rs:223-225](../reference/port-source/apps/*/src/main.rs#L223),
[host_name.rs:83-86](../reference/port-source/apps/*/src/host_name.rs#L83)).

**Darner.** Mods load under `darner.exe`'s own name.

- `play::load_mfg` and `play::load_mods` load MFG Unlocker and every `*.dll` of
  `<home>\mods` ([play.rs:2104-2110](../apps/darner/src/play.rs#L2104),
  [:2134-2157](../apps/darner/src/play.rs#L2134)). `load_mods` runs on every start, called
  at [main.rs:731](../apps/darner/src/main.rs#L731) and
  [main.rs:942](../apps/darner/src/main.rs#L942), and each load is a plain `LoadLibraryW`
  ([streamline.rs:1265](../crates/darner-gpu/src/streamline.rs#L1265)).
- `mod_dlls` only lists proxies beside the exe for the log
  ([play.rs:2390-2396](../apps/darner/src/play.rs#L2390)).
- `apps/darner/build.rs` delay-loads only `d3d12.dll`
  ([build.rs:29](../apps/darner/build.rs#L29)), and Darner calls `winmm.dll`'s
  `timeBeginPeriod` ([runtime.rs:342-348](../crates/darner-hle/src/runtime.rs#L342)). So, as
  read from the source, a `winmm.dll` proxy beside `darner.exe` loads while Windows starts the
  process, before any of Darner's code could rename anything. No import table was checked.
- ROADMAP row F7 (PR #736, in review) moves the mods folder into `apps/darner/src/mods.rs`
  behind `DARNER_MODS=1`, and removes `load_mods` from `play.rs`. It does nothing about the
  host's name, so this page does not overlap it.

**Verdict: not wanted now.** No Darner issue or pull request reports a mod that checks its
host's name: searches for `host_name`, `HOST_NAME` and "proxy host" found nothing related. The helper
writes undocumented loader structures by fixed offsets. For the `winmm.dll` proxy case it
would also need a delay-load change in `build.rs`. If such a mod is reported after F7 lands,
a follow-up row would be `apps/darner/src/host_name.rs` (new), `apps/darner/src/main.rs` (its
`mod` line and the call before anything loads a mod), `apps/darner/src/mods.rs` and
`apps/darner/build.rs`, size S, after F7.

## `hud_virtual.rs`: the interface on a wider stage

This section is written from the port source's source only.

**The port source.** It is marked experimental, for the one retail executable the port source verifies, and off unless
asked for ([the port source hud_virtual.rs:1-3](../reference/port-source/apps/*/src/hud_virtual.rs#L1)). It
runs only with `*_EXPERIMENTAL_VIRTUAL_HUD=1`, a 3440x1440 output and Series X
([the port source run.rs:177-188](../reference/port-source/apps/*/src/run.rs#L177)). It then works like this:

- **Install, before title threads start**
  ([hud_virtual.rs:130-209](../reference/port-source/apps/*/src/hud_virtual.rs#L130)):
  - It refuses any other executable.
  - It points every instruction in the title that reads the interface's size at a size of
    The port source's own, of the output's shape. Each site is first decoded and compared with the original
    image.
  - It lets a wider stage keep its width instead of being narrowed to 16:9.
  - It adds a checked stub so a size change can ask the title to rebuild its interface.
  - If any write fails, it undoes the earlier ones.
- **While running** ([the port source run.rs:223-229](../reference/port-source/apps/*/src/run.rs#L223)), it
  hooks two points:
  - At the start of a frame it asks for a reset when the size wanted has changed
    ([hud_virtual.rs:47-62](../reference/port-source/apps/*/src/hud_virtual.rs#L47)).
  - In the title's reset it writes the new size into the title's settings, grows the interface
    memory pool to fit and asks for the rebuild
    ([:64-89](../reference/port-source/apps/*/src/hud_virtual.rs#L64);
    callers at [the port source hooks.rs:1080](../reference/port-source/apps/*/src/hooks.rs#L1080) and
    [:1720](../reference/port-source/apps/*/src/hooks.rs#L1720)).

**Darner.** `native_1440p.rs` gives 21:9 and 32:9 outputs at 1440 lines (`DARNER_NATIVE_WIDE`,
F1's ASPECT RATIO). The title lays its interface and pause map out on the 16:9 size they are
made for and scales them onto the output-sized targets
([native_1440p.rs:1-23](../apps/darner/src/native_1440p.rs#L1),
[:44-53](../apps/darner/src/native_1440p.rs#L44)). Nothing gives the interface a stage of
the output's shape. Open PR #671 sizes the interface pool for other outputs.

**Verdict: not wanted now.** The port source itself marks it experimental, it supports one build and one
resolution, and it rewrites many code sites in the title at load and hooks two more points while running. It would build on
`native_1440p.rs` and the interface pool PR #671 changes. If a proposal comes later, it should
measure the interface on a 21:9 and a 32:9 monitor first and wait for #671.
