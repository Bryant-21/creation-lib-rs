# creation-lib-rs

Rust libraries for Bethesda Creation Engine modding: plugin (ESP/ESM/ESL)
records with per-game schemas, NIF meshes, Havok files, BA2/BSA archives,
materials, DDS textures, terrain, LOD, precombines and previs, Papyrus, SWF and
audio. It also holds the native UI framework the desktop apps are built on.

[modkit21](https://github.com/Bryant-21/modkit21) (`modkit.exe`, `ModBox21.exe`)
and [bacup](https://github.com/Bryant-21/bacup) (`BACUP.exe`,
`bacup-regen.exe`) use this repository as their `creation-lib-rs/` submodule.
The older Python package (`py-creation-lib`) ends at the `python-final` tag and
the releases marked "Legacy (Python)".

## Crates

| Folder | Package | What it does |
|---|---|---|
| `crates/esp` | `esp_authoring_core` | Plugin read and write, YAML authoring folders, record search and editing |
| `crates/esp_schema` | `esp_schema` | Generated record layouts for Oblivion, Fallout 3, New Vegas, Fallout 4, Skyrim SE, Fallout 76 and Starfield |
| `crates/conv_codecs` | `conv_codecs` | Byte-exact codecs for the packed subrecords tools edit by hand (VMAD, CTDA, OBTS, NVNM, MODS, PRPS) |
| `crates/nif_core` | `nif_core_native` | NIF read, write and conversion |
| `crates/havok`, `crates/havok_macros` | `havok_native` | HKX packfile and tagfile read and write, cloth, collision |
| `crates/bsarchive` | `bsarchive_native` | BA2 and BSA archives |
| `crates/source_vfs` | `source_vfs` | Reads game files in place from mounted archives, by their loose-file paths |
| `crates/directxtex` | `directxtex_native` | DDS encode and decode through Microsoft DirectXTex (C++, vendored) |
| `crates/materials`, `crates/material_upgrade` | `materials_native`, `material_upgrade_native` | BGSM and BGEM files, and the upgrade of Fallout 4 materials to the newer BGSM versions |
| `crates/terrain` | `terrain_native` | Heightmaps, LAND records, navmesh helpers, BTD terrain |
| `crates/lodgen` | `lodgen_native` | Terrain, object and tree LOD |
| `crates/previs` | `previs_native` | Precombined meshes and previs without the Creation Kit |
| `crates/world_renderer` | `world_renderer_native` | Offline worldspace renderer |
| `crates/papyrus_core` | `papyrus_core` | Papyrus lexer, parser, type checker and compiler |
| `crates/papyrus_lsp_server` | `papyrus_lsp_server` | `papyrus-lsp.exe`, a Papyrus language server |
| `crates/fnv_script` | `fnv_script_native` | Fallout 3 and New Vegas script compiler and decompiler |
| `crates/swf`, `crates/as3` | `swf_native`, `as3_native` | SWF files and an ActionScript 3 compiler and decompiler |
| `crates/audio` | `audio_native` | Audio decode, encode, XWM and FUZ files, pitch shift |
| `crates/ck` | `ck_native` | AnimTextData generation and other Creation Kit outputs |
| `crates/regen_core` | `regen_core` | Stage graph, job scheduler and memory budget used by long batch runs |
| `crates/mod_manager`, `crates/mod_manager_vfs` | `mod_manager` | Mod manager backend, and its virtual file system (C++, CMake, outside the Cargo workspace) |
| `crates/ui_kit`, `crates/tool_window`, `crates/toolkit_shell` | same names | Native UI framework: app shell, docking, tool windows, theme, DPI, crash log |
| `crates/mk_core` | `mk_core` | Shared settings, game profiles and paths |
| others | | `fbx_native`, `palette_native`, `scientific_native` (KD-tree, filters, hulls), `parity` (test helpers) |

## Build

    git clone https://github.com/Bryant-21/creation-lib-rs.git
    cd creation-lib-rs
    cargo build --release -p esp_authoring_core

Needs Windows x64, the stable Rust toolchain and the MSVC C++ build tools
(Visual Studio Build Tools with the "Desktop development with C++" workload).
The UI crates also need FreeType from vcpkg:

    vcpkg install freetype[core]:x64-windows-static

and `VCPKG_ROOT` set to your vcpkg folder. `.cargo/config.toml` links the C
runtime statically, which the C++ dependencies require.

Build only the packages you need with `-p <package>`; the workspace is large.
`papyrus-lsp.exe` comes from `cargo build --release -p papyrus_lsp_server`.

## Tests and game data

Run the tests of one package with `cargo test -p <package>`, for example
`cargo test -p esp_authoring_core`. Most tests need no game data. Tests that
compare against recorded goldens skip when `MK_PARITY_DIR` is unset (the
goldens are not distributed). Some tests read files from your own game
installs or BA2-extracted folders and skip when they are missing. The folders
are the same settings the apps use, such as `FO4_DIR` and `FO4_EXTRACTED_DIR`.

Never commit game files.

If you use an AI coding tool, point it at [AGENTS.md](AGENTS.md).

## Contributors

- absterge: previs

## License

GPL-3.0, see `LICENSE`. Vendored and ported code keeps its own licence; see
[THIRD_PARTY.md](THIRD_PARTY.md). Part of the ModBox21 family:
[modkit21](https://github.com/Bryant-21/modkit21) and
[bacup](https://github.com/Bryant-21/bacup).
