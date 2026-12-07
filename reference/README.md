# Reference code

Upstream code kept here **read-only** so contributors can port what it does
better. Nothing in this folder is part of the Darner workspace: it is never
built, run, tested or shipped. Read it; do not build or run it, and do not
copy files out of it except as a roadmap task describes.

## port-source/

The port source: a GPL-3.0-or-later upstream copy as published on 2026-12-05,
updated on 2026-12-06 to a newer source archive. Its own `LICENSE` is kept
beside it. Left out: its README, CONTRIBUTING, `.github`, launcher scripts,
and `crates/*-formats/src/bcpack-tables.bin` (a binary of BCPack format tables
whose source the archive does not give; `bcpack.rs` includes it). Nothing else
was changed.

Its crate folders carry the copy's own prefix. Darner's code and docs name
them with a `*` in its place: `crates/*-gpu/src/host.rs` is the host file of
its GPU crate, `apps/*/src/run.rs` the run file of its application.

The roadmap (the pinned ROADMAP issue) names files here as
`reference/port-source/<path>`. `reference/port-source/shaders/replace/` holds
the port source's replacement shaders, which are decompiled programs of the
title; they are in the repository by the owner's decision, see
`docs/asset-policy.md`.
