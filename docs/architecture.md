# Architecture

```
 user's files (outside repo)             Darner
 ───────────────────────────             ─────────────────────────────────────────
 game assets ──────────────────────────► darner-pipeline + darner-game
                                         (darner-formats, darner-shader)
                                                    │
                                                    ▼
                                         cache_dir: converted data
                                                    │
 game executable ─► darner-loader ────► title code (native x86-64)
                    prepare, map, bind      │ imports
                                            ▼
                                         darner-hle ── host Windows (shared APIs)
                                            │ D3D12.X
                                            ▼
                                         darner-gpu ─► host D3D12
                                            │ shaders at pipeline creation
                                            ▼
                                         darner-shader ◄─► cache_dir
```

Shaders are translated when the title creates a pipeline, from the bytes it
passes, wherever it loaded them from (executable, archive, memory).
Converting them ahead of time from files is only a warm-up.

## Crates

| Crate | Role |
|-------|------|
| `darner-core` | config, asset-policy guard, logging |
| `darner-pe` | read-only PE32+ and import-library analysis |
| `darner-loader` | prepare, map, bind and start the title image |
| `darner-hle` | console API implementations, host pass-through policy |
| `darner-gpu` | D3D12.X objects, command lists and GPU memory → host D3D12 |
| `darner-shader` | Xbox shader containers → host shaders |
| `darner-formats` | texture layouts, BCPack, audio codecs (skeleton) |
| `darner-pipeline` | converter trait, content-addressed cache |
| `darner-game` | Grand Theft Auto VI-specific formats, build identities, hooks |
| `apps/darner` | command-line front end |
| `xtask` | asset-policy check, git hooks |
| `tests/fixtures/hle-probe` | a stand-in "title" (our own code) for loader tests |

Everything except `darner-game` is platform-level and can be tested with
any Xbox Series title.

## Import resolution

For every `dll!function` the title imports, in order:

1. our implementation in `darner-hle::modules` (always wins);
2. the host's own function, if `HostPolicy` allows that DLL;
3. an export of a DLL the title ships beside its executable, mapped like
   the executable (only DLLs neither of the above serves);
4. a generated stub that names the import when called (`--unimplemented
   trap` breaks into the debugger and aborts; `zero` logs once and returns 0).

`LoadLibrary*` of a console-only DLL we implement (e.g. `xgameruntime.dll`)
returns a pseudo handle; `GetProcAddress` on it finds our functions.
`LoadLibrary*` of a title DLL returns its mapped image, mapping it first if
nothing imports it.
`QueryApiImpl` hands out our runtime objects by provider (task queues and
async blocks so far, `darner-hle::modules::xasync`).

Title storage is a drive on the console, and titles build paths on that.
`darner-hle::modules::files` binds every path-taking title import
(kernel32 and the C/C++ runtime) and rewrites paths on a virtual drive to
the host folder behind it; persistent local storage is one such drive over
a folder under `DARNER_DATA_DIR`. Other paths reach the host unchanged.

An exe's code reaches its static TLS as slot 0; mapped as a DLL it gets
another slot, so the loader redirects those loads (`darner-loader::tls`).
`darner run --execute` installs a crash reporter that names faults as
`module+rva` (`darner-loader::crash`).

`darner census` shows this classification without running anything (it
does not map title DLLs; `darner run` without `--execute` does).

## Shaders

`darner_shader::ir::build` turns a native program into SSA, one
instruction per machine instruction. `darner_shader::structure` then
removes EXEC: lane masks become per-lane booleans, wave-wide mask tests
become per-lane branches, and vector instructions keep a guard only where
a lane can reach them with its EXEC bit clear. `darner translate` runs
every shader it finds (containers, SGD5 files) through both and lists what
they cannot handle yet.
