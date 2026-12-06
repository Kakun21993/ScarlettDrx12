# Darner

Runs Grand Theft Auto VI (Xbox Series X|S) natively on Windows, from files
the user supplies.

> **Rule #1: nothing from the game is ever stored in this repository**:
> no assets, no code, nothing derived from them. Everything is built on the
> user's machine from the user's own files. See
> [docs/asset-policy.md](docs/asset-policy.md).

The title's x86-64 code runs unchanged inside our process; Darner supplies
the platform underneath it and converts the title's data, ahead of time where
it can and on first use where it must (shaders). See
[docs/architecture.md](docs/architecture.md).

## Getting started

Requirements: Windows 10/11 x64, a CPU with AVX2, Rust (pinned in
`rust-toolchain.toml`).

```powershell
cargo xtask install-hooks                # asset-policy check on every commit
copy darner.example.toml darner.toml   # then set your paths (outside the repo)
cargo test --workspace                   # needs no game data
cargo run -p darner -- config           # check your paths
```

## Commands

```
darner inspect <exe|dll> [--imports] [--exports]
darner census [paths...] [--missing] [--strict]
darner lib-exports <import.lib> [--list]
darner shader-info [paths...] [--verbose] [--disasm]
darner run <exe> [--execute] [--unimplemented trap|zero] [--strict]
darner config
```

Logging: `DARNER_LOG=darner_loader=trace,info`.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
