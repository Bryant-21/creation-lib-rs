# Unreal landscape import

`devtools/bethesda_unreal` operation `landscape` reads only native LandscapeComponent exports in
one cooked map. It preserves mip-zero RG heights, BA normal XY, painted weight channels, cooked
grass height/density grids, layer definitions and complete LandscapeGrassType varieties.
Subsection duplicate texels are removed; atlas offsets and BGRA channel order are validated.
XY-displaced landscapes and visibility holes currently fail conversion.

`terrain_native::unreal::Landscape` composes each component's full local transform with a supplied,
verified source-to-target affine matrix. It resamples the actual source heights onto BTD4's 129×129
grid per 4096-unit cell. Requested cells with uncovered samples or conflicting component edges fail;
the converter does not fill gaps with zero or claim that upscaled legacy LAND preserves source detail.

For the inspected Oblivion Remastered installation, 160 unchanged placed references across Anvil,
Bruma, Tamriel and an interior support `diag(1/1.42875, -1/1.42875, 1/1.42875)` with zero translation.
The largest axis residual was 0.02454 Bethesda units. Source terrain spacing of 100 Unreal units
therefore becomes 69.9912511 Bethesda units, versus native LAND spacing of 128. This calibration is
specific to this adapter; it is not a default for other remasters.

The reader also preserves the geometric normal frame, primitive bounds center and original layer
UV coordinates. Layer UV is component lattice XY plus SectionBase, independently of world position.
The normal frame removes scaling from the composed component basis. Primitive bounds transform
CachedLocalBox and then apply component/proxy world-Z bounds extensions. These values are needed
by the compiled landscape material, including its camera-dependent cliff coverage.

## Conversion phase

`convert_unreal_terrain` accepts:

```json
{
  "source": {"game_id":"oblivionremastered","paks":"...","usmap":"...","engine":"GAME_UE5_3","exporter":"..."},
  "worlds": [{
    "worldspace":"Tamriel",
    "packages":["/Game/Maps/World/L_Tamriel/_Generated_/..."],
    "cells":[[14,-4]],
    "unreal_to_target":[[0.699912510936133,0,0,0],[0,-0.699912510936133,0,0],[0,0,0.699912510936133,0]]
  }],
  "exports": {}
}
```

Imports need verified compiled material recipes and converted DDS bindings from the source exports.
Each component keeps its own recipe's texture bindings; different components can use different
albedo, packed normal/roughness and macro textures. Identical DDS files are shared by content hash.
Conflicting exports of the same material identity still fail conversion. Fusion binds up to four
component banks per quadrant, loads them on demand within its 256 MiB cache budget, and preserves
the shared OpenPBR BRDF slots. The verified dry, unburnt baseline does not sample burnt surfaces.
Texture derivatives use the continuous target-space frame across component boundaries.
The `installed_landscape_distinct_material_banks` fixture varies four source components' ground
textures. Its nine GPU probes include five boundaries/junctions; 36 far samples agree with the
CPU baker, which also emits BTR and diffuse/normal/RMAOS DDS files at LOD4/8/16/32. This fixture
tests component binding and sampling, not additional source shader families.

`exports` optionally maps lowercase package paths to stamped reader
export directories. The phase writes `Terrain/<World>.btd4`, a `.uterrain` index and bounded
component files. Source masks remain source masks, not final BTD4 blend weights.

The full-world planner must supply the complete package inventory, verified world identity, target
cell coverage and usable material recipes. A valid geometry file alone does not make a world playable.
The existing full-conversion blocker remains in force.

## Exact-source companion transport

Both index and component files use this little-endian envelope:

```
0   char[4] UTRN
4   u16 version=1, u16 flags=0
8   u64 total file bytes
16  u8[32] SHA-256 of the associated complete BTD4 file
48  u32 chunk count (1 or 2), u32 reserved=0, u8[8] reserved=0
64  chunk_count × { char[4] tag, u32 flags=0, u64 offset, u64 length }
    META JSON, optionally DATA bytes
```

META is at most 2 MiB. Each file is at most 256 MiB. The world index holds at most 4096 components;
larger worlds require explicit sharding support rather than silent truncation. Component file paths
are relative to the index directory, under `<World>/terrain_<sha256>.uterrain`. Each index entry
contains the component source identity, target XY bounds and SHA-256 of its file. Runtime attachment
requires all hashes, schema versions, texture bindings and material recipes to validate.

Index schema `bethesda-unreal-terrain-index-v1` contains worldspace, unreal_to_target, components,
material_recipes, grass_types and layer_infos. Component schema `bethesda-unreal-terrain-component-v1`
contains source, landscape_guid, size_quads, local_to_unreal, local_to_target,
local_to_unreal_no_scaling, cached_local_box, primitive_bounds_center_unreal, section_base,
layer_uv_origin, layer_uv_scale, material_instances and grids.

Every grid descriptor contains DATA-relative offset, length, side and encoding. Height and grass
height grids are `u16le`; normals are interleaved `unorm8_xy`; layer/grass masks are `unorm8`.
Side is size_quads+1. Layers/grass add source identity and layer_name. Identical terrain/grass
heights may share exactly one range; other grid ranges do not overlap. Grass heights may be null
only when the component has no grass masks. Original grass varieties retain mesh/material
overrides, density, scaling, jitter, rotation and surface alignment. They are not converted into
FO76 GRSP random-number semantics.

## Grass placement and record binding

The planner supplies each world's optional `grass` array. Every binding contains `grass_type`,
`variety_index`, converted NIF `model` relative to `data/Meshes`, and its baked `mesh_scale`.
Omitting the array preserves masks only. An explicit empty array requests complete placement with
no models: it succeeds only if no active variety produces instances. This distinguishes grass-free
source terrain from an import that has not converted grass yet.

The generator follows stock UE 5.3 grid/Halton placement at cooked platform density and density scale
1, including subsection seeds, jitter, bilinear weights/heights, yaw, scaling and slope alignment.
Planning and placement share the cooked density/cull-distance check: disabled varieties require no
mesh or material conversion, and active varieties keep their original indices for deterministic seeds.
The installed catalog plans 110 mesh/material variants for 260 active bindings; 22 disabled varieties
are excluded. This is dependency coverage, not source material/rendering parity.
Nonempty custom `GrassControlPoints` on active varieties remain unsupported. They fail conversion.
The installed all-world catalog contains 27 active varieties with these custom footprints.
The original proxy rotation, draw scale, component name and section offset come from the reader's
`grass_placement` metadata. Mesh baking is removed from each instance transform before storage.

Component `grass_instances` descriptors reference DATA-relative `affine3x4_f32le` transforms and a
logical `binding` hash. Instances outside published cells are excluded. Shared models are split into
batches of at most 8,191 instances per FO4 12-cell group; group division truncates toward zero.
The index's `grass_models` maps each batch to its NIF. Record conversion reads the NIF bounds,
allocates/reuses a distinct GRAS record per batch and writes `grass_forms` plugin/object identities.
Conflicting EditorIDs or missing meshes abort that step. The native loader rejects complete
placement without record bindings. The normal terrain settings gate runtime instance injection.

Offline installed-source evidence: the four-component sample generates 1,262,565 source placements.
Its 56 complete cells retain 896,634 instances in 126 model batches alongside three verified PBR
terrain recipes. Synthetic tests cover adjacent cells, reflection, batching, empty grass, GRAS
allocation and conflicts; native host tests cover authenticated binding and shader position packing.
The converter and runtime reject transforms whose basis collapses after FO4 half-precision packing.
Authored instances use the unused final half value as a marker. Fusion's grass vertex shaders apply
the inverse transpose to normals and rebuild an orthonormal tangent frame, including reflected and
nonuniform transforms. This correction follows the external grass setting and works with collision
disabled. Offline GPU tests exercise all three engine shader variants with 256 affine transforms;
unmarked grass is also checked against the installed engine bytecode.
These checks do not establish source grass material/RVT/wind parity, custom footprint placement,
all-world coverage or complete gameplay conversion. The full-Regen gate remains enabled.

## Verified scope

The inspected four-component Tamriel tile exports 260100 height samples, 47 paint masks, 23 cooked
grass density grids and eight grass-type definitions. Its 56 fully covered FO4 cells roundtrip
through BTD4 with 97 shared edges checked and no mismatches. The maximum deviation from a 33×33
coarse interpolation is 84.83 Bethesda units. Another 34 boundary cells correctly require adjacent
source tiles. This is tile-level evidence, not full-world coverage.

Static material support must retain height blends, biome/cliff rules, tiled normal/roughness
semantics and view-dependent UV behavior. Dynamic weather and portal-burn updates are separate;
authored nonzero static burn cannot be silently replaced with zero. Dense collision, final material
rendering and UE grass placement need their own validation. No game launch is part of this work.
