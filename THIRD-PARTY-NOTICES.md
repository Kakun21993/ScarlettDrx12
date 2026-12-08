# Third-party notices

Darner is licensed under the GNU General Public License, version 3 or (at your option) any
later version: see [LICENSE](LICENSE).

## Upstream GPL-3.0-or-later work

Darner is a modified version of earlier GPL-3.0-or-later work: the base its tree was forked
from, code ported from contributors' forks, and the upstream copy kept read-only in
`reference/port-source/` (with its own `LICENSE`). That work is used under GPL-3.0-or-later
and has been modified throughout since, from November 2026 on; the history of this repository
records each change and its date. The authors whose commits are in that history are named in
[CREDITS.md](CREDITS.md).

## FFmpeg (LGPL-2.1-or-later)

The XMA frame decoder (`crates/darner-formats/src/xma.rs`) follows FFmpeg's
`libavcodec/wmaprodec.c`, and its tables (`crates/darner-formats/src/xma/tables.rs`) are
converted from `libavcodec/wmaprodata.h`. Both are licensed under the GNU Lesser General Public
License, version 2.1 or later, and are used here under GPL-3.0-or-later, as that licence
allows.

## AMD addrlib (MIT)

The texture layouts in `crates/darner-formats/src/texture.rs` follow AMD's address library
(addrlib, as shipped in Mesa under `src/amd/addrlib`), and its micro tile patterns are taken
from `gfx10SwizzlePattern.h`. addrlib carries this notice:

```
Copyright (C) 2007-2026 Advanced Micro Devices, Inc. All rights reserved.
SPDX-License-Identifier: MIT

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the
following conditions: the above copyright notice and this permission
notice shall be included in all copies or substantial portions of the
Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED.
```

## Mesa (MIT)

The GFX10 opcode names in `crates/darner-shader/src/gfx10/opcodes.rs` are generated from
Mesa's `src/amd/compiler/aco_opcodes.py`; the file keeps its notice, which is:

```
Copyright (c) 2018 Valve Corporation

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next
paragraph) shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS
IN THE SOFTWARE.
```

## BCPack BC2 constants and reconstruction (MIT)

The BC2 constants in `crates/darner-formats/src/bcpack_bc2_tables.rs` and the BC2
reconstruction are adapted from revision `d049001ab9a906588f47868277b77e9a00e27053` of a
third-party project, under this licence:

```
MIT License

Copyright (c) 2026 Xbox2Windows contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

The BCPack per-lane scheduling algorithm originates in `mdu_minirans.v` of Microsoft's
silicon-rans, revision `2f6827d`:

```
MIT License

Copyright (c) Microsoft Corporation.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Apache-2.0 work in the GPU-owned memory path

The dedicated copy-queue readback transport of `crates/darner-gpu/src/gpu_owned.rs` is adapted
from CHZM-SiliconFuse by shiman1901, licensed under the Apache License, Version 2.0
(<https://www.apache.org/licenses/LICENSE-2.0>), and was modified for Darner.

## Vendored files with their own licences

These are kept as published, each with its own licence file or header:

- D3D12 Memory Allocator (AMD, MIT): `crates/darner-gpu/d3d12ma/`, see its `LICENSE.txt` and
  `NOTICES.txt`.
- NVIDIA Image Scaling SDK (NVIDIA, MIT): `crates/darner-gpu/src/nis/LICENSE.txt` and
  `crates/darner-gpu/src/sharpen/LICENSE`.
- AMD FidelityFX CAS (AMD, MIT): the header of `crates/darner-gpu/src/sharpen/cas.hlsl`.
- NVIDIA Streamline, DLSS and Reflex are not in this repository: they are loaded at run time
  from a folder the player supplies, under NVIDIA's licences.

## Ported from GIMZZY's larp fork v3.0.0 (GPL-3.0-or-later)

Written by GIMZZY in the larp fork v3.0.0 (`COPYRIGHT-GIMZZY.txt`) and fitted by the
DropItLikeItsHot (larp-dilih) project, both under GPL-3.0-or-later; ported to Darner and
modified, each off by default:

- `DARNER_DENORMALS=flush` (`crates/darner-hle/src/modules/placement.rs`), from `LARP_DENORMALS`.
- `DARNER_WC_KEEP=1` (`crates/darner-gpu/src/wcdemand.rs`), from `LARP_WC_KEEP`.

- The wait around a readback item's copy (`DARNER_PHOTO_WAIT`, phone photos no longer black): larpcity/larp #2259
  by laranjeirajulianoo, GPL-3.0-or-later, as fitted by the DropItLikeItsHot project.
- The ray-tracing setting defaults (`DARNER_RT_FAST_DEFAULTS`): the DropItLikeItsHot project, 1.2.3, GPL-3.0-or-later.

## Ported from the VIgilante fork of larp (GPL-3.0-or-later)

Written in VIgilante (a fork of larp, snapshot of 2026-12-08), licensed under GPL-3.0-or-later; its
README's credits name no separate author for these items. Ported to Darner and modified, each off by
default:

- `DARNER_PREMAKE_DRAWN=1` and `DARNER_DRAWN_KEEP_MAX` (`crates/darner-gpu/src/pipeline/make.rs`), from
  `LARP_PREMAKE_DRAWN` and `LARP_DRAWN_KEEP_MAX`; Darner keeps the pipelines of its own early list.
- `DARNER_HEAP_ONE=1` (`crates/darner-gpu/src/heaps.rs`), from `LARP_HEAP_ONE`.
- `DARNER_STALL_SAMPLE_MS` (`crates/darner-gpu/src/stall.rs`), from `LARP_STALL_SAMPLE_MS`.
- The water tiles' replacement shader `reference/port-source/shaders/replace/1aa247ed3653b616.compute.hlsl`,
  used only with `DARNER_PORTED_SHADER_REPLACE=1` once compiled.
