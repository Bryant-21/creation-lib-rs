# Third-party components

creation-lib-rs is GPL-3.0 (see `LICENSE`). The components below keep their own licenses.

## Bundled in this repository

| Files | Component | License | Notice |
|---|---|---|---|
| `crates/audio/src/xwma/codec.rs`, `decode.rs` | WMAv2 codec ported from FFmpeg n7.1 `libavcodec/wma.c` (Copyright (c) 2002-2007 The FFmpeg Project) and `wmadec.c` (Copyright (c) 2002 The FFmpeg Project), translated to Rust | LGPL-2.1-or-later, used under GPL-3.0 as LGPL-2.1 section 3 permits | `LICENSE-LGPL-2.1.txt` |
| `crates/audio/src/xwma/tables.rs` | Tables generated from FFmpeg n7.1 `libavcodec/wmadata.h` (Copyright (c) 2002 The FFmpeg Project) and `aactab.c` (Copyright (c) 2005-2006 Oded Shimon, (c) 2006-2007 Maxim Gavrilov) | LGPL-2.1-or-later, as above | `LICENSE-LGPL-2.1.txt` |
| `crates/nif_core/schema/nif.xml` | nifxml, the NIF format description by the NifTools team | GPL-3.0 | `LICENSE`; upstream [niftools/nifxml](https://github.com/niftools/nifxml) |
| `crates/havok/src/collision/{sphere,multi_body,compressed_mesh,hull}.rs` | Collision packing translated from PyNifly (BadDog) `bhk_autopack.py` / `collision.py` | GPL-3.0 | upstream [BadDogSkyrim/PyNifly](https://github.com/BadDogSkyrim/PyNifly) `LICENSE` |
| `crates/esp_schema/generated/*.json`, `crates/esp/src/editor/{reference_info,reachable,override_ops}.rs`, `crates/esp/src/{validate,validate_refs,validate_walker,authoring_serialize}.rs` | Record definitions generated from xEdit's definitions; reference, reachability and error-check behaviour modelled on xEdit | MPL-2.0 | `LICENSE-MPL-2.0.txt`; upstream [TES5Edit/TES5Edit](https://github.com/TES5Edit/TES5Edit) |
| `crates/bsarchive` | Fork of bsa-rs (the `ba2` crate), Copyright (C) 2024 Ryan McKenzie, with its test archives in `data/` | 0BSD | `crates/bsarchive/NOTICE.md` |
| `crates/havok/src/geometry/quickhull.rs` | 3D quickhull ported from scirs2-spatial 0.4.4; the changes are listed in the file header | Apache-2.0 | `LICENSE-Apache-2.0.txt` |
| `crates/terrain/src/btd.rs` | BTD decoding checked against fo76utils `btdfile.cpp`, Copyright (c) 2021-2025 fo76utils | MIT | `LICENSE-fo76utils.txt` |
| `crates/palette/src/color.rs`, `crates/palette/src/ops.rs` | Colour conversions and filters matching OpenCV (`cvtColor` RGB to HSV fixed-point tables, `GaussianBlur`, `bilateralFilter`) and scikit-image (`rgb2lab`) | OpenCV: Apache-2.0; scikit-image: BSD-3-Clause | `LICENSE-Apache-2.0.txt`; upstream [scikit-image](https://github.com/scikit-image/scikit-image) `LICENSE.txt` |
| `crates/palette/src/resize.rs` | Pillow's 8-bit bilinear `Image.resize`, ported (Copyright 1997-2011 Secret Labs AB, 1995-2011 Fredrik Lundh and contributors, 2010 Jeffrey A. Clark and contributors) | MIT-CMU | `LICENSE-Pillow.txt` |
| `crates/directxtex/vendored_shaders/*.inc` | BC6H and BC7 encoder compute shaders, precompiled from DirectXTex's `Shaders/BC6HEncode.hlsl` and `BC7Encode.hlsl` | MIT | `crates/directxtex/external/DirectXTex/LICENSE` |
| `crates/directxtex/ffi/include/sal.h` | .NET Foundation `sal.h` | MIT | file header |
| `crates/ui_kit/assets/fonts/Roboto-*.ttf` | Roboto, Copyright 2011 Google Inc. | Apache-2.0 | `crates/ui_kit/assets/fonts/Roboto-LICENSE.txt` |
| `crates/ui_kit/assets/fonts/Inconsolata-Medium.ttf` | Inconsolata, Copyright 2006 The Inconsolata Project Authors | SIL OFL 1.1 | `crates/ui_kit/assets/fonts/Inconsolata-OFL.txt` |
| `crates/ui_kit/assets/fonts/Font_Awesome_7_Free-Solid-900.otf` | Font Awesome Free 7, Fonticons, Inc. | Font: SIL OFL 1.1; icons: CC BY 4.0 | `crates/ui_kit/assets/fonts/FontAwesome-LICENSE.txt` |
| `crates/directxtex` (Rust bindings) | directxtex-rs, Copyright (c) 2024 Ryan McKenzie | MIT | `crates/directxtex/LICENSE.directxtex-rs` |
| `crates/directxtex/external/DirectXTex`, `DirectX-Headers`, `DirectXMath` (vendored) | Microsoft DirectXTex, DirectX-Headers, DirectXMath | MIT | each folder's `LICENSE` |
| `crates/mod_manager_vfs/vendor/minhook` | MinHook, Copyright (C) 2009-2017 Tsuda Kageyu | BSD-2-Clause | `crates/mod_manager_vfs/vendor/minhook/LICENSE.txt` |
| `third_party/dear-imgui-cte`, `third_party/dear-imgui-cte-sys` | dear-imgui-cte bindings | MIT or Apache-2.0 | `LICENSE-MIT`, `LICENSE-APACHE` in each folder |
| `third_party/dear-imgui-cte-sys/third-party/cimCTE/ImGuiColorTextEdit` | ImGuiColorTextEdit, Copyright (c) 2024-2026 Johan A. Goossens | MIT | its `LICENSE` |
| `third_party/dear-imgui-cte-sys/third-party/cimCTE/ImGuiColorTextEdit/dtl.h` | Diff Template Library, Copyright (c) 2015 Tatsuhiko Kubo | BSD-3-Clause | file header |
| `third_party/dear-imgui-cte-sys/third-party/cimCTE/cimCTE.{cpp,h}` | cimCTE, the C interface to ImGuiColorTextEdit (cimgui project) | No license file at the pinned revision; README kept as it is | `third-party/README.md` |
| `third_party/opus-decoder` | opus-decoder 0.1.1 (a Rust port of libopus), with a cached DFT (see its `VENDORED.md`) | MIT or Apache-2.0 | its `Cargo.toml`; `LICENSE-Apache-2.0.txt` |

The xWMA encoder (`crates/audio/src/xwma/encode.rs`) and the FUZ reader/writer are our own code; the
encoder uses the FFmpeg tables above. Microsoft's xWMAEncode and the BmlFuzEncode/BmlFuzDecode tools
are not used or included.

## Fetched at build time (not in this repository)

Cargo downloads the crates.io dependencies pinned in `Cargo.lock`; their licenses apply to the built
binaries. They are mostly MIT and/or Apache-2.0, with some BSD, ISC, zlib and Unicode-3.0 crates.
Copyleft and less common licenses in the resolve: GPL-3.0 (`esplugin`, `libloadorder`, `libloot`,
`imagequant`), MPL-2.0 (`symphonia*`, `option-ext`) and CDLA-Permissive-2.0 (`webpki-roots`). Run
`cargo metadata --format-version 1` for the full list with each crate's license.

Audio codecs are built into the binaries, with no FFmpeg executable or DLL: `symphonia` decodes WAV, MP3,
Ogg Vorbis and FLAC; `opus-decoder` (MIT or Apache-2.0) decodes Ogg Opus; `vorbis_rs` with
`aotuv_lancer_vorbis_sys` and `ogg_next_sys` (BSD-3-Clause; Xiph.Org libvorbis/libogg with the aoTuV
patches, compiled from source) encodes Ogg Vorbis; `mp3lame-encoder` with `mp3lame-sys` (LGPL-3.0; LAME
compiled from source and linked statically, used under GPL-3.0) encodes MP3 for the voice changer's MP3
effect; `oxideav-gsm` and `oxideav-core` (MIT) are the GSM 06.10 codec for its GSM effect.

## Not included

No game files, game executables or Bethesda tools: Fallout, Skyrim, Starfield and the Creation Kit are not
part of this project, and the tests build their own inputs. Some crates carry data derived from the games,
such as Papyrus declarations without their bodies, Havok class layouts and lookup tables; tests that read a
real install are opt-in and read the user's own files.
