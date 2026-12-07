# The port source's audio changes against Darner

Roadmap task F1. The port source's copy is `reference/port-source/crates/*-hle/src/modules/` and
`reference/port-source/crates/*-formats/src/` (written `L/`); Darner's is
`crates/darner-hle/src/modules/` and `crates/darner-formats/src/` (`D/`).

**Result: the port source has no fix in `audio.rs`, `apu.rs`, `dsp.rs` or `xma.rs` that Darner lacks.**
F2a and F2b have nothing to port from these four files; the one open item (below) is a
test, not a fix.

**How this was made:** each pair was diffed (`git diff --no-index`), every hunk that is not
a rename (`*_*` to `DARNER_*`, `ported_formats` to `darner_formats`) was read, and every
function, constant and struct that is in the port source's file and not in Darner's was searched for
in Darner under any name. The first pass was done by three readers, one per file group;
the diffs below were then re-run by the author of this file. **Nothing was built, tested
or run in the game:** every statement is read from code.

| File | Lines changed (the port source / Darner) | Result |
|---|---|---|
| `modules/audio.rs` | 66 / 66 | renames, and four places where Darner is ahead (below) |
| `modules/apu.rs` | 1 / 1 | one doc comment (`*_VOICE_LOG` / `DARNER_VOICE_LOG`) |
| `modules/dsp.rs` | 503 / 392 | Darner moved the convolution into `dsp/convolve.rs`; same behaviour found |
| `xma.rs` (formats) | 7 / 109 | the 109 are Darner's extra tests; non-test code is identical |
| `xma/tables.rs` (formats) | none | identical |

## The phone-call voices fix (`DECODE_CONVERT_OPUS`, `CONVERT_PCM`, XMA2 overlap carry)

The port source's troubleshooting guide says its "missing voices during phone calls" fix is a port of
Opus decode and PCM sample-rate conversion (`xapu.dll`) and of XMA2 overlap-buffer carry and
resume (`acphal.dll`, *-formats). Darner already has all of it: `apu.rs` is the same file
in both trees (the two commands are at `D/apu.rs:38-39`, `:177-178`, `:396`, `:509`, with
tests at `:771-831`), and the non-test code of `xma.rs` is identical. Not run: whether
Darner's phone calls sound right in the game was not checked.

## Where Darner is ahead of the port source (not for porting back)

- `audio.rs`: if the XMA decoder thread cannot start, Darner decodes on demand
  (`if !wake_decoder() { self.pump_voice(index); }`); the port source does not. A host allocator
  refusal goes to `xmem::report_allocator_refusal` (`D/xmem.rs:3791`); the port source only logs a
  warning.
- `audio.rs`: Darner has `audio/output.rs` (the checks for a playback device and for a
  spatial audio stream, see `docs/crash-addresses.md`) and `audio/capture.rs`, and
  `modules/xaudio2.rs`; the port source has none of the three. The port source's `timing_probe` (a diagnostics
  `Sleep(1)` timer in `audio.rs`) is covered by `D/audio/capture.rs` (`start`, about :56-69).
- `dsp.rs`: the port source's 2048-point FFT and convolution sit inline in the file; Darner's are in
  `dsp/convolve.rs`, with SIMD kernels and a switch (`DARNER_DSP_CONVOLVE=0` turns the
  convolution off). Darner treats the response's last block the way the port source does: the port source skips a
  final partition that starts with the word `0xFFFFACE1` (`L/dsp.rs:38`, :173); Darner has the
  same rule (`D/dsp/convolve.rs:11`, `TRAILER` :27, used where the block count is taken) and
  also drops trailing blocks of all zeros (`D/dsp/convolve.rs`, `Convolver::new`); the port source's
  `from_desc` has no such loop. Both give silence for the modes they
  do not compute (stereo, 512-frame and the other block transforms): `D/dsp.rs:16-17` and the
  `else` arm of `XDspSubmitCommand`.
- `xma.rs`: Darner has five tests the port source lacks (bit reads, signed reads, large values,
  `log2`, sample rounding and clamping).

## The one open item: tests

The port source's `dsp.rs` has four tests: `convolution_bin_scale_and_gain_ramp`,
`ir_sentinel_skips_final_partition`, `spectrum_ring_delays_by_partition` and
`unsupported_modes_output_silence_and_publish_completion` (`L/dsp.rs:488`, :516, :543, :574).
Darner's tests of the same behaviour are different ones (`D/dsp.rs:327-728`,
`D/dsp/convolve.rs:280-299`). Whether they cover the same four cases was not compared case
by case; a test for the unsupported modes (a stereo and a non-convolution stream: output
silence, ticket 1, completion published) is the one that has no Darner counterpart by name.

- **Darner file it would change:** `crates/darner-hle/src/modules/dsp.rs` (its tests
  module). This is within F2b's file list, not a fix.

## Not checked

- `host.rs` and `modules/mod.rs` in both trees were searched for audio-related differences
  and showed none that the port source has and Darner lacks (Darner's `mod.rs` registers
  `xaudio2::module()`, the port source's does not have it).
- Other files that touch audio (`xmem.rs`, the XAudio2 side) are not in F1's list and were
  not compared.
- The port source's release notes were not checked for audio fixes outside these four files.
