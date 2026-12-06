# Reference code

Code from other projects, kept here **read-only** so contributors can port
what it does better. Nothing in this folder is part of the Darner workspace:
it is never built, run, tested or shipped. Read it; do not build or run it,
and do not copy files out of it except as a roadmap task describes.

## larp/

larp, a GPL-3.0-or-later fork of Darner: v1.1.0 as published on 2026-12-05,
updated on 2026-12-06 to a newer `larp-main` source archive. Its own `LICENSE`
is kept beside it. Left out: its README, CONTRIBUTING, `.github`, launcher
scripts, and `crates/larp-formats/src/bcpack-tables.bin` (a binary of BCPack
format tables whose source the archive does not give; `bcpack.rs` includes
it). Nothing else was changed.

The roadmap (the pinned ROADMAP issue) names files here as
`reference/larp/<path>`. `reference/larp/shaders/replace/` holds larp's
replacement shaders, which are decompiled programs of the title; they are in
the repository by the owner's decision, see `docs/asset-policy.md`.
