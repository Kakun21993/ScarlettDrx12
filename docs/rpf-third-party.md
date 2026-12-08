# `.rpf` reader third-party notices

The `.rpf` (RPF9) reader in `crates/darner-repack/src/rpf.rs` and `rpf/`
was written anew for Darner. The archive layout it reads (header fields,
directory descriptors, row matrix, file, resource and chunk-map records)
and the structure of the directory cipher (the round taps, the order of the
substitution and table stages, CBC chaining, the shape checks that find its
tables) were learned from gta6-explorer's `gta6x/rpf9.py`,
`rpf9_crypto.py` and `rpf9_payload.py`, which in turn adapt forge9's RPF9
reader (commit `4381033b41de3bcddb2ef2c267ceaa14a5ccf5e6`). Both are under
the licences below. The texture descriptor fields that `rpf/textures.rs`
reads (the census of texture dictionaries) were learned from
gta6-explorer's `gta6x/embedded.py`, and the `0DRP` marker that
`rpf/graphics.rs` recognises from its `gta6x/anim.py`; the other layouts
there were measured on samples of the archives.

Neither project's key material is used or included, and neither is this
repository's: the tables and keys are found in the user's own executable at
run time, by their shape, and kept in memory only.

## gta6-explorer

MIT License

Copyright (c) 2026 HolyRoses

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

## forge9

MIT License

Copyright (c) 2026 nineforge0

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
