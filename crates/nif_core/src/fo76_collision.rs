use havok_native::math::cross as vec_cross;
use havok_native::collision::compressed_mesh::MaterialEntry;
use havok_native::collision::{
    CompoundChild, CompoundChildKind, MultiBodyShape, PreviewMesh, RawCompressedMeshData,
    compressed_triangle_is_safe, is_supported_fo4_collision_material,
    remap_fo76_collision_material_for_fo4, vertex_is_finite,
};
use havok_native::collision::{SourceConvexShape, SourcePolytopeShape, SourcePrimitiveShape};
use serde_json::Value;

mod context;
pub(crate) use context::SourceCollisionContext;

pub(crate) const ROUTE_SOURCE_POLYTOPE: &str = "source-polytope";
pub(crate) const ROUTE_SOURCE_SPHERE: &str = "source-sphere";
pub(crate) const ROUTE_SOURCE_CAPSULE: &str = "source-capsule";
pub(crate) const ROUTE_SOURCE_CONVEX: &str = "source-convex";
pub(crate) const ROUTE_SOURCE_COMPOUND: &str = "source-compound";
pub(crate) const ROUTE_SOURCE_COMPRESSED_MESH: &str = "source-compressed-mesh";
pub(crate) const ROUTE_CLUTTER_CONVEX: &str = "clutter-convex";
pub(crate) const ROUTE_AABB_FALLBACK: &str = "visible-mesh-aabb-fallback";
pub(crate) const ROUTE_STRIPPED: &str = "stripped-unrecoverable";

pub(crate) const HAVOK_SCALE: f32 = 69.99125;
pub(crate) const MIN_SOURCE_VERTICES: usize = 3;

/// FO4 CLUTTER layer (4): loose, gravity-driven items. The game turns the placed REFR into a dynamic rigid body, which
/// needs a convex shape: a concave `hknpCompressedMeshShape` NaNs FO4's solver on attach and freezes the cell.
pub(crate) const FO4_CLUTTER_LAYER: u8 = 4;

/// FO4 STATIC layer (1). A baked-static clutter child of an assembly is demoted to it so the multi-body builder does not
/// give it clutter mass and motion from `layer == 4`.
pub(crate) const FO4_STATIC_LAYER: u8 = 1;

/// Trigger volumes must stay volume-like: as triangle surfaces they behave like invisible platforms in FO4.
pub(crate) const FO4_TRIGGER_LAYER: u8 = 12;

/// Other FO4 non-physical volume layers that, like `L_TRIGGER`, must stay convex phantoms: the engine treats a
/// triangle-surface `hknpCompressedMeshShape` as solid world geometry regardless of layer, so rebuilding one makes an
/// invisible platform. Values are from the FO4 `COL_LAYER` enum.
const FO4_TRAP_LAYER: u8 = 14;
const FO4_NONCOLLIDABLE_LAYER: u8 = 15;
const FO4_CLOUDTRAP_LAYER: u8 = 16;
const FO4_PORTAL_LAYER: u8 = 18;
const FO4_ACOUSTIC_SPACE_LAYER: u8 = 21;
const FO4_ACTORZONE_LAYER: u8 = 22;
const FO4_PROJECTILEZONE_LAYER: u8 = 23;
const FO4_GASTRAP_LAYER: u8 = 24;
const FO4_AVOIDBOX_LAYER: u8 = 34;
const FO4_CAMERASPHERE_LAYER: u8 = 36;
const FO4_DOORDETECTION_LAYER: u8 = 37;
const FO4_CAMERA_LAYER: u8 = 39;
const FO4_DEADACTORZONE_LAYER: u8 = 47;
const FO4_NAVCUT_LAYER: u8 = 49;

/// A skeleton's `CharacterController` body. FO4 builds the actor's hknpCharacterRigidBody on its shape, which must be
/// convex: FO76's compressed-mesh ones make the controller go NaN and warp the actor onto the nearest navmesh every frame.
const FO4_CHARCONTROLLER_LAYER: u8 = 30;

/// Whether a collision layer is a non-physical volume that must stay a convex volume instead of being rebuilt into a solid
/// triangle-surface shape. `L_INVISIBLE_WALL` (27) is excluded on purpose: it is a real solid wall.
pub(crate) fn is_non_physical_volume_layer(layer: u8) -> bool {
    matches!(
        layer,
        FO4_TRIGGER_LAYER
            | FO4_TRAP_LAYER
            | FO4_NONCOLLIDABLE_LAYER
            | FO4_CLOUDTRAP_LAYER
            | FO4_PORTAL_LAYER
            | FO4_ACOUSTIC_SPACE_LAYER
            | FO4_ACTORZONE_LAYER
            | FO4_PROJECTILEZONE_LAYER
            | FO4_GASTRAP_LAYER
            | FO4_AVOIDBOX_LAYER
            | FO4_CAMERASPHERE_LAYER
            | FO4_DOORDETECTION_LAYER
            | FO4_CAMERA_LAYER
            | FO4_DEADACTORZONE_LAYER
            | FO4_NAVCUT_LAYER
    )
}

/// Minimum per-axis extent (Havok units) for a clutter convex shape, about 7 game units (10 cm). A flat item has a
/// near-zero thin axis whose convex hull degenerates; padding it to this thickness gives a valid box hull.
const CLUTTER_MIN_EXTENT: f32 = 0.1;

/// Static source hulls can be very thin but intentional. Inflate only exact or near-zero static axes enough
/// for Quickhull, not to gameplay thickness.
const STATIC_MIN_EXTENT: f32 = 0.001;

/// Minimum slab thickness for a coplanar convex body. FO76 ships stair helpers and similar walkable planes as
/// zero-thickness convex quads (convex radius gives them skin there); as compressed-mesh triangles they tunnel the
/// character controller. Vanilla FO4 stair helper slabs are about 0.094 m thick, so flat convex sources are padded to match.
const WALKABLE_SLAB_MIN_EXTENT: f32 = 0.09;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollisionRoute {
    SourceSphere,
    SourceCapsule,
    SourceConvex,
    SourcePolytope,
    SourceCompound,
    SourceCompressedMesh,
    ClutterConvex,
    VisibleMeshAabbFallback,
    StrippedUnrecoverable,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RouteCounts {
    pub source_sphere: usize,
    pub source_capsule: usize,
    pub source_convex: usize,
    pub source_polytope: usize,
    pub source_compound: usize,
    pub source_compressed_mesh: usize,
    pub clutter_convex: usize,
    pub visible_mesh_aabb_fallback: usize,
    pub stripped_unrecoverable: usize,
}

impl RouteCounts {
    pub(crate) fn bump(&mut self, route: CollisionRoute) {
        match route {
            CollisionRoute::SourceSphere => self.source_sphere += 1,
            CollisionRoute::SourceCapsule => self.source_capsule += 1,
            CollisionRoute::SourceConvex => self.source_convex += 1,
            CollisionRoute::SourcePolytope => self.source_polytope += 1,
            CollisionRoute::SourceCompound => self.source_compound += 1,
            CollisionRoute::SourceCompressedMesh => self.source_compressed_mesh += 1,
            CollisionRoute::ClutterConvex => self.clutter_convex += 1,
            CollisionRoute::VisibleMeshAabbFallback => self.visible_mesh_aabb_fallback += 1,
            CollisionRoute::StrippedUnrecoverable => self.stripped_unrecoverable += 1,
        }
    }

    pub(crate) fn report_fragment(&self) -> String {
        format!(
            "{ROUTE_SOURCE_POLYTOPE}={}, {ROUTE_SOURCE_COMPOUND}={}, {ROUTE_SOURCE_COMPRESSED_MESH}={}, {ROUTE_CLUTTER_CONVEX}={}, {ROUTE_AABB_FALLBACK}={}, {ROUTE_STRIPPED}={}, {ROUTE_SOURCE_SPHERE}={}, {ROUTE_SOURCE_CAPSULE}={}, {ROUTE_SOURCE_CONVEX}={}",
            self.source_polytope,
            self.source_compound,
            self.source_compressed_mesh,
            self.clutter_convex,
            self.visible_mesh_aabb_fallback,
            self.stripped_unrecoverable,
            self.source_sphere,
            self.source_capsule,
            self.source_convex,
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExtractedCollisionBody {
    pub body_id: usize,
    pub meshes: Vec<PreviewMesh>,
    pub source_polytopes: Vec<SourcePolytopeShape>,
    pub source_compound_children: Vec<CompoundChild>,
    pub source_compressed_mesh: Option<RawCompressedMeshData>,
    pub source_primitive: Option<(SourcePrimitiveShape, usize)>,
    pub layer: Option<u8>,
    pub material_crc: Option<u32>,
    /// The source body is movable according to its own Havok body info
    /// (`motionType == dynamic`, or a decoded `hknpRefMassDistribution`).
    pub is_dynamic: bool,
}

pub(crate) struct PlannedCollisionBody {
    pub source_body_id: usize,
    pub route: CollisionRoute,
    pub layer: u8,
    pub material_crc: Option<u32>,
    pub shape: MultiBodyShape,
}

#[cfg(test)]
pub(crate) fn extract_source_collision_body(
    blob: &[u8],
    body_id: usize,
) -> Result<ExtractedCollisionBody, String> {
    SourceCollisionContext::new(blob).extract_body(body_id)
}

pub(crate) fn classify_source_body(
    body: ExtractedCollisionBody,
    in_multi_body_assembly: bool,
) -> Result<PlannedCollisionBody, String> {
    let raw_layer = body.layer.unwrap_or(1);
    // FO76 uses layer 4 on some ordinary static set dressing. Only a source dynamic signal means movable. A
    // bare layer-4 static drops to STATIC(1), or the FO4 builder gives it clutter motion and mass.
    let layer = if raw_layer == FO4_CLUTTER_LAYER && (in_multi_body_assembly || !body.is_dynamic) {
        FO4_STATIC_LAYER
    } else {
        raw_layer
    };
    let material_crc = body.material_crc;
    let source_polytopes = body.source_polytopes;
    let source_compound_children = body.source_compound_children;
    let source_compressed_mesh = body.source_compressed_mesh;
    let source_primitive = body.source_primitive;
    let meshes = body
        .meshes
        .into_iter()
        .filter(usable_source_preview_mesh)
        .collect::<Vec<_>>();
    if !in_multi_body_assembly
        || layer == FO4_CHARCONTROLLER_LAYER
        || matches!(source_primitive, Some((SourcePrimitiveShape::Triangle(_), _)))
    {
        if let Some((primitive, source_system_body_count)) = source_primitive {
            let primitive_layer = if body.is_dynamic && !in_multi_body_assembly {
                FO4_CLUTTER_LAYER
            } else {
                layer
            };
            match primitive {
                SourcePrimitiveShape::Triangle(shape) => {
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourcePolytope,
                        layer: primitive_layer,
                        material_crc,
                        shape: MultiBodyShape::Triangle { shape },
                    });
                }
                SourcePrimitiveShape::Sphere { center, radius }
                    if source_system_body_count == 1 =>
                {
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourceSphere,
                        layer: primitive_layer,
                        material_crc,
                        shape: MultiBodyShape::Sphere {
                            radius,
                            position: center,
                        },
                    });
                }
                SourcePrimitiveShape::Capsule(shape) => {
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourceCapsule,
                        layer: primitive_layer,
                        material_crc,
                        shape: MultiBodyShape::Capsule { shape },
                    });
                }
                SourcePrimitiveShape::Convex(shape) => {
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourceConvex,
                        layer: primitive_layer,
                        material_crc,
                        shape: MultiBodyShape::SourceConvex { shape },
                    });
                }
                SourcePrimitiveShape::Sphere { center, radius } => {
                    // Multi-body extraction retains the local center in the convex support point.
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourceSphere,
                        layer: primitive_layer,
                        material_crc,
                        shape: MultiBodyShape::SourceConvex {
                            shape: SourceConvexShape {
                                vertices: vec![[center[0], center[1], center[2], 0.5]],
                                convex_radius: radius,
                                mass_properties: None,
                            },
                        },
                    });
                }
            }
        }
    }

    if layer == FO4_CHARCONTROLLER_LAYER {
        if meshes.is_empty() {
            return Err(format!("body {} has no usable source collision geometry", body.body_id));
        }
        let (route, shape) = if source_polytopes.len() == 1 && meshes.len() == 1 {
            let shape = source_polytopes.into_iter().next().expect("single source polytope");
            (CollisionRoute::SourcePolytope, MultiBodyShape::SourcePolytope { shape })
        } else {
            (CollisionRoute::ClutterConvex, clutter_convex_shape(&meshes))
        };
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route,
            layer,
            material_crc,
            shape,
        });
    }

    // Loose, gravity-driven items must be convex, on the FO4 CLUTTER layer, with mass; the signal is the source body's intent
    // (`motionType == dynamic` or an `hknpRefMassDistribution`), not its layer. In a static assembly (SCOL, or any NIF with
    // several bhkNPCollisionObjects) FO4 never simulates a child and promoting one would livelock the solver, so all are static.
    if !in_multi_body_assembly && body.is_dynamic {
        if source_polytopes.len() == 1 && meshes.len() == 1 {
            return Ok(PlannedCollisionBody {
                source_body_id: body.body_id,
                route: CollisionRoute::SourcePolytope,
                layer: FO4_CLUTTER_LAYER,
                material_crc,
                shape: MultiBodyShape::SourcePolytope {
                    shape: source_polytopes
                        .into_iter()
                        .next()
                        .expect("single source polytope"),
                },
            });
        }
        if meshes.is_empty() {
            return Err(format!(
                "body {} has no usable source collision geometry",
                body.body_id
            ));
        }
        if source_compound_children.len() == meshes.len() && !source_compound_children.is_empty() {
            let mut children = source_compound_children;
            for child in &mut children {
                if let CompoundChildKind::SourcePolytope { shape } = &mut child.kind
                    && let Some(properties) = &mut shape.mass_properties
                    && let Some(target) = properties.at_unit_density()
                {
                    *properties = target;
                }
            }
            return Ok(PlannedCollisionBody {
                source_body_id: body.body_id,
                route: CollisionRoute::SourceCompound,
                layer: FO4_CLUTTER_LAYER,
                material_crc,
                shape: MultiBodyShape::Compound { children },
            });
        }
        // A single-mesh source is one convex hull. A multi-mesh source (toys, weapons, chems, multi-piece props) stays a dynamic
        // compound of per-child convex hulls (hknpDynamicCompoundShape): merging the children into one hull fills the gaps
        // between parts and, for flat panels, degenerates to a coplanar face set that NaNs the solver.
        let shape = if meshes.len() == 1 {
            clutter_convex_shape(&meshes)
        } else {
            let children = meshes
                .iter()
                .map(|mesh| CompoundChild {
                    transform: CompoundChild::identity_transform(),
                    kind: CompoundChildKind::Polytope {
                        vertices: padded_convex_vertices(
                            nif_vertices_to_havok(&mesh.vertices),
                            CLUTTER_MIN_EXTENT,
                        ),
                    },
                })
                .collect::<Vec<_>>();
            MultiBodyShape::Compound { children }
        };
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::ClutterConvex,
            layer: FO4_CLUTTER_LAYER,
            material_crc,
            shape,
        });
    }

    if is_non_physical_volume_layer(layer) && source_polytopes.len() == 1 {
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::SourcePolytope,
            layer,
            material_crc,
            shape: MultiBodyShape::SourcePolytope {
                shape: source_polytopes
                    .into_iter()
                    .next()
                    .expect("single source polytope"),
            },
        });
    }

    if source_polytopes.len() == 1
        && meshes.len() == 1
        && (!in_multi_body_assembly
            || coplanar_padding_normal(&source_polytopes[0].vertices, WALKABLE_SLAB_MIN_EXTENT)
                .is_none())
    {
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::SourcePolytope,
            layer,
            material_crc,
            shape: MultiBodyShape::SourcePolytope {
                shape: source_polytopes
                    .into_iter()
                    .next()
                    .expect("single source polytope"),
            },
        });
    }

    if meshes.is_empty() {
        return Err(format!(
            "body {} has no usable source collision geometry",
            body.body_id
        ));
    }

    if meshes.len() == 1 {
        if let Some(mut data) = source_compressed_mesh {
            normalize_raw_compressed_mesh_materials_for_fo4(
                &mut data.user_data,
                &mut data.materials,
                material_crc,
            );
            return Ok(PlannedCollisionBody {
                source_body_id: body.body_id,
                route: CollisionRoute::SourceCompressedMesh,
                layer,
                material_crc,
                shape: MultiBodyShape::RawCompressedMesh { data },
            });
        }
        let raw_mesh = meshes.into_iter().next().expect("single mesh");
        if let Some(mesh) = sanitized_compressed_mesh_preview(&raw_mesh) {
            return Ok(PlannedCollisionBody {
                source_body_id: body.body_id,
                route: CollisionRoute::SourceCompressedMesh,
                layer,
                material_crc,
                shape: MultiBodyShape::CompressedMesh {
                    vertices: nif_vertices_to_havok(&mesh.vertices),
                    triangles: mesh.triangles,
                },
            });
        }

        if raw_mesh.shape_type == "convex_hull" {
            // A coplanar convex source (stair helper ramp, flat pane) must not become compressed-mesh triangles: the character
            // controller tunnels through a zero-thickness plane. Vanilla FO4 keeps these as convex slabs with real thickness, so emit
            // the same, padded along the plane normal.
            let havok_vertices = nif_vertices_to_havok(&raw_mesh.vertices);
            if !havok_vertices.is_empty()
                && havok_vertices.iter().all(vertex_is_finite)
                && coplanar_padding_normal(&havok_vertices, WALKABLE_SLAB_MIN_EXTENT).is_some()
            {
                let padded = padded_convex_vertices(havok_vertices, WALKABLE_SLAB_MIN_EXTENT);
                if !padded.is_empty() {
                    return Ok(PlannedCollisionBody {
                        source_body_id: body.body_id,
                        route: CollisionRoute::SourcePolytope,
                        layer,
                        material_crc,
                        shape: MultiBodyShape::Polytope { vertices: padded },
                    });
                }
            }
            if let Some((vertices, triangles)) = usable_triangle_mesh(&raw_mesh) {
                return Ok(PlannedCollisionBody {
                    source_body_id: body.body_id,
                    route: CollisionRoute::SourceCompressedMesh,
                    layer,
                    material_crc,
                    shape: MultiBodyShape::CompressedMesh {
                        vertices: nif_vertices_to_havok(&vertices),
                        triangles,
                    },
                });
            }
        }

        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::SourcePolytope,
            layer,
            material_crc,
            shape: MultiBodyShape::Polytope {
                vertices: padded_convex_vertices(
                    nif_vertices_to_havok(&raw_mesh.vertices),
                    STATIC_MIN_EXTENT,
                ),
            },
        });
    }

    // Static multi-child bodies whose children are all exact source convex polytopes keep the source hknpDynamicCompoundShape
    // representation, vanilla FO4's convention for intact vehicles. A compound that seems not to block usually carries
    // MaterialMetalStairs (0xC0EB623D), which the character controller climbs: the material is at fault, not the shape.
    if !in_multi_body_assembly
        && source_compound_children.len() == meshes.len()
        && !source_compound_children.is_empty()
    {
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::SourceCompound,
            layer,
            material_crc,
            shape: MultiBodyShape::Compound {
                children: source_compound_children,
            },
        });
    }

    // Merge multi-child static/keyframed bodies into one multi-section hknpCompressedMeshShape when the children are not all
    // exact convex polytopes and every decoded child carries usable triangles: convex hulls would fill in concave children,
    // and flat ones have no 3D hull. The section-splitting builder (<=128 triangles per section, 5-byte master tree) is required.
    let triangle_meshes: Vec<Option<(Vec<[f32; 3]>, Vec<[u32; 3]>)>> =
        meshes.iter().map(usable_triangle_mesh).collect();

    if triangle_meshes.iter().all(Option::is_some) {
        let mut vertices: Vec<[f32; 3]> = Vec::new();
        let mut triangles: Vec<[u32; 3]> = Vec::new();
        for (child_vertices, child_triangles) in triangle_meshes.into_iter().flatten() {
            let base = vertices.len() as u32;
            vertices.extend(nif_vertices_to_havok(&child_vertices));
            triangles.extend(
                child_triangles
                    .iter()
                    .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
            );
        }
        return Ok(PlannedCollisionBody {
            source_body_id: body.body_id,
            route: CollisionRoute::SourceCompressedMesh,
            layer,
            material_crc,
            shape: MultiBodyShape::CompressedMesh {
                vertices,
                triangles,
            },
        });
    }

    // Fallback: a child carried vertices but no usable triangles. Do not emit a static Compound: the FO4 builder serializes it
    // as hknpDynamicCompoundShape, and a static body with that shape crashes in hknp narrowphase.
    let merged_vertices = meshes
        .into_iter()
        .flat_map(|mesh| mesh.vertices)
        .collect::<Vec<_>>();

    Ok(PlannedCollisionBody {
        source_body_id: body.body_id,
        route: CollisionRoute::SourcePolytope,
        layer,
        material_crc,
        shape: MultiBodyShape::Polytope {
            vertices: padded_convex_vertices(
                nif_vertices_to_havok(&merged_vertices),
                STATIC_MIN_EXTENT,
            ),
        },
    })
}

pub(crate) fn nif_vertices_to_havok(vertices: &[[f32; 3]]) -> Vec<[f32; 3]> {
    vertices
        .iter()
        .map(|[x, y, z]| [x / HAVOK_SCALE, y / HAVOK_SCALE, z / HAVOK_SCALE])
        .collect()
}

/// Convex point cloud for one vertex set: the raw cloud, or a thickness-padded box when an axis is too thin.
pub(crate) fn padded_convex_vertices(vertices: Vec<[f32; 3]>, min_extent: f32) -> Vec<[f32; 3]> {
    if vertices.is_empty() || vertices.iter().any(|vertex| !vertex_is_finite(vertex)) {
        return Vec::new();
    }
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for v in &vertices {
        for axis in 0..3 {
            lo[axis] = lo[axis].min(v[axis]);
            hi[axis] = hi[axis].max(v[axis]);
        }
    }

    let degenerate = (0..3).any(|axis| (hi[axis] - lo[axis]) < min_extent);
    if !degenerate {
        if let Some(normal) = coplanar_padding_normal(&vertices, min_extent) {
            let half = min_extent / 2.0;
            let mut padded = Vec::with_capacity(vertices.len() * 2);
            for v in &vertices {
                padded.push([
                    v[0] - normal[0] * half,
                    v[1] - normal[1] * half,
                    v[2] - normal[2] * half,
                ]);
            }
            for v in &vertices {
                padded.push([
                    v[0] + normal[0] * half,
                    v[1] + normal[1] * half,
                    v[2] + normal[2] * half,
                ]);
            }
            return padded;
        }
        if has_non_collinear_basis(&vertices) {
            return vertices;
        }
    }

    for axis in 0..3 {
        let extent = hi[axis] - lo[axis];
        if extent < min_extent {
            let pad = (min_extent - extent) / 2.0;
            lo[axis] -= pad;
            hi[axis] += pad;
        }
    }
    box_corners(lo, hi)
}

fn coplanar_padding_normal(vertices: &[[f32; 3]], min_extent: f32) -> Option<[f32; 3]> {
    let origin = vertices[0];
    let mut best = [0.0; 3];
    let mut best_len_sq = 0.0;
    for i in 1..vertices.len() {
        let a = vec_sub(vertices[i], origin);
        for b_vertex in vertices.iter().skip(i + 1) {
            let b = vec_sub(*b_vertex, origin);
            let cross = vec_cross(a, b);
            let len_sq = vec_dot(cross, cross);
            if len_sq > best_len_sq {
                best = cross;
                best_len_sq = len_sq;
            }
        }
    }
    if best_len_sq <= 1e-12 {
        return None;
    }
    let inv_len = 1.0 / best_len_sq.sqrt();
    let normal = [best[0] * inv_len, best[1] * inv_len, best[2] * inv_len];
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for v in vertices {
        let dist = vec_dot(vec_sub(*v, origin), normal);
        lo = lo.min(dist);
        hi = hi.max(dist);
    }
    (hi - lo < min_extent).then_some(normal)
}

fn has_non_collinear_basis(vertices: &[[f32; 3]]) -> bool {
    let origin = vertices[0];
    for i in 1..vertices.len() {
        let a = vec_sub(vertices[i], origin);
        for b_vertex in vertices.iter().skip(i + 1) {
            let b = vec_sub(*b_vertex, origin);
            if vec_dot(vec_cross(a, b), vec_cross(a, b)) > 1e-12 {
                return true;
            }
        }
    }
    false
}

fn vec_sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn vec_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn clutter_convex_shape(meshes: &[PreviewMesh]) -> MultiBodyShape {
    let vertices: Vec<[f32; 3]> = meshes
        .iter()
        .flat_map(|mesh| nif_vertices_to_havok(&mesh.vertices))
        .collect();
    MultiBodyShape::Polytope {
        vertices: padded_convex_vertices(vertices, CLUTTER_MIN_EXTENT),
    }
}

fn box_corners(lo: [f32; 3], hi: [f32; 3]) -> Vec<[f32; 3]> {
    vec![
        [lo[0], lo[1], lo[2]],
        [hi[0], lo[1], lo[2]],
        [lo[0], hi[1], lo[2]],
        [hi[0], hi[1], lo[2]],
        [lo[0], lo[1], hi[2]],
        [hi[0], lo[1], hi[2]],
        [lo[0], hi[1], hi[2]],
        [hi[0], hi[1], hi[2]],
    ]
}

fn sanitized_compressed_mesh_preview(mesh: &PreviewMesh) -> Option<PreviewMesh> {
    if mesh.shape_type != "compressed_mesh" {
        return None;
    }
    let havok_vertices = nif_vertices_to_havok(&mesh.vertices);
    let triangles = mesh
        .triangles
        .iter()
        .copied()
        .filter(|tri| compressed_triangle_is_valid(&havok_vertices, tri))
        .collect::<Vec<_>>();
    if triangles.is_empty() {
        return None;
    }
    Some(PreviewMesh {
        shape_type: mesh.shape_type.clone(),
        vertices: mesh.vertices.clone(),
        triangles,
    })
}

/// A child preview that can join a merged compressed mesh: its in-bounds triangles plus the vertices they index. `None` for
/// a vertices-only child, which forces the convex-hull compound fallback.
fn usable_triangle_mesh(mesh: &PreviewMesh) -> Option<(Vec<[f32; 3]>, Vec<[u32; 3]>)> {
    let havok_vertices = nif_vertices_to_havok(&mesh.vertices);
    let triangles = mesh
        .triangles
        .iter()
        .copied()
        .filter(|tri| compressed_triangle_is_valid(&havok_vertices, tri))
        .collect::<Vec<_>>();
    if triangles.is_empty() {
        return None;
    }
    Some((mesh.vertices.clone(), triangles))
}

fn usable_source_preview_mesh(mesh: &PreviewMesh) -> bool {
    mesh.vertices.len() >= MIN_SOURCE_VERTICES && mesh.vertices.iter().all(vertex_is_finite)
}

fn compressed_triangle_is_valid(vertices: &[[f32; 3]], tri: &[u32; 3]) -> bool {
    compressed_triangle_is_safe(vertices, tri)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct SourceBodyMetadata {
    pub layer: Option<u8>,
    /// Full source `collisionFilterInfo` (layer byte + group/system high bytes), kept so a constrained assembly preserves the
    /// per-body group bits its constraints rely on; other bodies write `layer` alone.
    pub collision_filter_info: Option<u32>,
    pub body_flags: Option<i64>,
    pub material_flags: Option<i64>,
    pub material_trigger_type: Option<u8>,
    pub contact_material: Option<havok_native::collision::compressed_mesh::ContactMaterial>,
    pub source_motion: Option<havok_native::collision::SourceMotion>,
    pub material_crc: Option<u32>,
    pub body_mass: Option<f32>,
    pub motion_type: Option<u8>,
    pub position: Option<[f32; 4]>,
    pub orientation: Option<[f32; 4]>,
    pub has_ref_mass_distribution: bool,
    pub is_dynamic: bool,
}

/// Label for the raw `hknpMotionType::Enum`: STATIC=0, KEYFRAMED=1, DYNAMIC=2. Anything unrecognized is `"static"`.
pub(crate) fn motion_type_label(motion_type: i64) -> &'static str {
    match motion_type {
        1 => "keyframed",
        2 => "dynamic",
        _ => "static",
    }
}

/// Whether a source body reads as movable before NIF-level intent is known. Broader than conversion routing: FO76 bodies
/// can report a dynamic motion type on non-dynamic NIFs, so `is_dynamic_from_nif_signals` gates it with BSX intent.
pub(crate) fn is_dynamic_from_signals(has_mass_dist: bool, motion_type: &str) -> bool {
    has_mass_dist || motion_type_is_movable(motion_type)
}

pub(crate) fn is_dynamic_from_nif_signals(
    has_mass_dist: bool,
    motion_type: Option<u8>,
    has_dynamic_bsx: bool,
    has_complex_bsx: bool,
) -> bool {
    if motion_type
        .map(|value| motion_type_label(i64::from(value)) == "keyframed")
        .unwrap_or(false)
    {
        return false;
    }
    let motion_is_dynamic = motion_type
        .map(|value| motion_type_is_movable(motion_type_label(i64::from(value))))
        .unwrap_or(false);
    (motion_is_dynamic && has_dynamic_bsx) || (has_mass_dist && has_dynamic_bsx && has_complex_bsx)
}

fn motion_type_is_movable(motion_type: &str) -> bool {
    // Only DYNAMIC is movable. A keyframed body (animated door or platform) must stay non-movable: routing it
    // to ClutterConvex would remap it to CLUTTER(4) and strip its keyframed motion.
    motion_type == "dynamic"
}

#[cfg(test)]
pub(crate) fn source_body_metadata(blob: &[u8], body_id: usize) -> SourceBodyMetadata {
    SourceCollisionContext::new(blob).body_metadata(body_id)
}

fn source_body_metadata_from_parts(
    source_transform: Option<havok_native::collision::SourceBodyTransform>,
    has_mass_dist: bool,
    value: &Value,
    body_id: usize,
) -> SourceBodyMetadata {
    let Some(body) = value
        .get("bodies")
        .and_then(Value::as_array)
        .and_then(|bodies| {
            bodies.iter().find(|body| {
                body.get("body_id")
                    .and_then(Value::as_u64)
                    .map(|id| id == body_id as u64)
                    .unwrap_or(false)
            })
        })
    else {
        return SourceBodyMetadata {
            position: source_transform.map(|value| value.position),
            orientation: source_transform.map(|value| value.orientation),
            has_ref_mass_distribution: has_mass_dist,
            is_dynamic: has_mass_dist,
            ..SourceBodyMetadata::default()
        };
    };

    let motion_label = body
        .get("motion_type")
        .and_then(Value::as_i64)
        .map(motion_type_label)
        .unwrap_or("static");
    let is_dynamic = is_dynamic_from_signals(has_mass_dist, motion_label);

    let layer = body
        .get("layer")
        .and_then(Value::as_u64)
        .filter(|value| *value <= u8::MAX as u64)
        .map(|value| value as u8);
    let collision_filter_info = body
        .get("collision_filter_info")
        .and_then(Value::as_u64)
        .filter(|value| *value <= u32::MAX as u64)
        .map(|value| value as u32);
    let body_flags = body
        .get("flags")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0 && *value <= u32::MAX as i64);
    let material_flags = body
        .get("material_flags")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0 && *value <= u32::MAX as i64);
    let material_trigger_type = body
        .get("material_trigger_type")
        .and_then(Value::as_u64)
        .filter(|value| *value <= u8::MAX as u64)
        .map(|value| value as u8);
    let body_mass = body
        .get("mass")
        .and_then(Value::as_f64)
        .map(|value| value as f32)
        .filter(|value| value.is_finite() && *value > 0.0);
    let motion_type = body
        .get("motion_type")
        .and_then(Value::as_u64)
        .filter(|value| *value <= u8::MAX as u64)
        .map(|value| value as u8);
    SourceBodyMetadata {
        layer,
        collision_filter_info,
        body_flags,
        material_flags,
        material_trigger_type,
        contact_material: None,
        source_motion: None,
        material_crc: material_crc_from_summary_body(body),
        body_mass,
        motion_type,
        position: source_transform.map(|value| value.position),
        orientation: source_transform.map(|value| value.orientation),
        has_ref_mass_distribution: has_mass_dist,
        is_dynamic,
    }
}

/// FO4 footstep and impact sound is keyed off the shape's physics material, the `hknpBSMaterialProperties.MaterialA` CRC,
/// not the shape `userData`, which FO76 often fills with values absent from FO4's material table. Order: the first BS
/// material FO4 supports, else the first BS material (remapped to the default), else the userData value.
fn material_crc_from_summary_body(body: &Value) -> Option<u32> {
    let as_material = |value: &Value| -> Option<u32> {
        value
            .as_u64()
            .filter(|v| *v != 0 && *v <= u32::MAX as u64)
            .map(|v| v as u32)
    };
    let bs_materials = || {
        body.get("bs_materials")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|material| material.get("material_crc").and_then(as_material))
    };
    let supported = bs_materials().find(|crc| is_supported_fo4_collision_material(*crc));
    let user_data = || {
        body.get("material_crc")
            .and_then(Value::as_u64)
            .filter(|value| *value <= u32::MAX as u64)
            .map(|value| value as u32)
    };
    supported
        .or_else(|| bs_materials().next())
        .or_else(user_data)
        .map(remap_fo76_collision_material_for_fo4)
}

/// FO4's engine-resolvable collision-material vocabulary: the distinct `hknpBSMaterialProperties.MaterialA` CRCs found
/// across the vanilla FO4 meshes, plus every material with a MATT record in Fallout4.esm and DLC. A source CRC outside
/// this set goes through [`FO76_ONLY_MATERIAL_MAP`], then the hard-surface default.
#[cfg(test)]
const FO4_COLLISION_MATERIALS: [u32; 172] = [
    0x0198AC25, 0x04280084, 0x043E188C, 0x064003D4, 0x07D13747, 0x086D3D2D, 0x0A49D8C1, 0x0B237EAD,
    0x0E3D261F, 0x1183C024, 0x11F2215B, 0x1383E6FD, 0x1402606B, 0x14560422, 0x15881C70, 0x17C77AAF,
    0x18D524E1, 0x198BBA58, 0x1AE0B5C1, 0x1D6B08F6, 0x1DD9C611, 0x1E151923, 0x233DB702, 0x2597884C,
    0x26067D15, 0x2733FD4A, 0x27D71C46, 0x2810DB21, 0x29676A2A, 0x2A1A6690, 0x2C8F951F, 0x2C992CF3,
    0x2E2C54E9, 0x3057FDEE, 0x340E5D1C, 0x34C446FB, 0x359D733D, 0x3657B01A, 0x38A65A44, 0x3A363A56,
    0x3D11E3C7, 0x3DB20A5B, 0x3F8A92B1, 0x4301AF5D, 0x43DDF46D, 0x46A891A2, 0x479F2744, 0x4BAEB094,
    0x4CCACC3B, 0x4E85DE57, 0x4ECD8A4D, 0x4FE3937B, 0x532E0B01, 0x543E8379, 0x54D67FA5, 0x55CBE58B,
    0x55DFAB90, 0x5647AF5A, 0x58987081, 0x595D700D, 0x597E18B1, 0x5AF5B832, 0x5BCFAAAA, 0x5BFA2907,
    0x5DA0D740, 0x5F8E706E, 0x680D0E62, 0x6A3830DF, 0x6CCAF7B5, 0x6E2F68EE, 0x6F2F6CF0, 0x6F5D5172,
    0x7000682E, 0x70796311, 0x71971A7B, 0x71B18589, 0x72A964B2, 0x742D4841, 0x759D63FA, 0x76DB7B9F,
    0x7720EFD7, 0x77572546, 0x78FA2E50, 0x7A359672, 0x7A565E6C, 0x7DFA6E05, 0x813E4D0D, 0x84115EBF,
    0x8420148B, 0x84454330, 0x84E226A3, 0x86593A46, 0x86D8076E, 0x87AB4C9C, 0x8838970B, 0x8DB4BA3F,
    0x904580BD, 0x92950590, 0x9384F1D8, 0x95480672, 0x956F001D, 0x962AECF5, 0x970ECC3C, 0x9B4E1A61,
    0x9B78FC38, 0x9F660BFB, 0xA1E75858, 0xAA1835C0, 0xAA87B0BA, 0xAB858F31, 0xACDEC9D6, 0xAD3E9DA2,
    0xAD5ACB92, 0xAE5B0FC9, 0xAE697D67, 0xB0A4E0C0, 0xB139C58D, 0xB151ADDB, 0xB21D96A4, 0xB26A0490,
    0xB26A84C5, 0xB485CA91, 0xB8FF14A8, 0xB9207C44, 0xB9233EAA, 0xB9A18FF2, 0xBD6CDB8B, 0xBDD69D70,
    0xBF2C6882, 0xBF702961, 0xBFCF56BF, 0xC0EB623D, 0xC1CF2BBB, 0xC3C8B87D, 0xC7F82142, 0xC9601F3F,
    0xCADE9C61, 0xCF81E009, 0xCFC6E5AC, 0xD0DE9ABD, 0xD822C827, 0xD8F10645, 0xD9F982EB, 0xDC82FA46,
    0xDEAAC6A1, 0xDEB5E98A, 0xDEE94842, 0xDF02F237, 0xE2218D18, 0xE3EF5389, 0xE4D39CA3, 0xE538F7DB,
    0xE718F52D, 0xE82B8707, 0xE868B7B9, 0xEA88E143, 0xEAA17C2D, 0xEEBAD018, 0xEF371F70, 0xF0170989,
    0xF1723C21, 0xF262004E, 0xF413D173, 0xF50FC457, 0xF5F68F1C, 0xF7272B39, 0xF81771FE, 0xFA43D6C2,
    0xFACCA15B, 0xFCB37EA0, 0xFF9AE74C, 0xFFF2AF4E,
];

/// FO76-only to FO4 material mappings, applied before the corpus check: every FO76 material CRC with no FO4 MATT record,
/// mapped to the closest FO4 surface by name and usage. Targets must be corpus members and must not be stairs materials.
#[cfg(test)]
const FO76_ONLY_MATERIAL_MAP: [(u32, u32); 25] = [
    (0x05502709, 0xB9A18FF2), // MaterialSoccerBall -> MaterialRubberBall
    (0x2877AE1C, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril2 -> Material_Organic
    (0x297268A5, 0x1383E6FD), // foodpaste_enclave tray -> MaterialMetalTray
    (0x2F1A6A05, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril6 -> Material_Organic
    (0x3569D3DD, 0x2C8F951F), // ATX construction barrier -> MaterialPlasticTrafficCone
    (0x4D901DFC, 0xB26A0490), // cop car hulk -> MaterialMetalAuto
    (0x5C36ACD3, 0x6F2F6CF0), // cat skeleton -> MaterialActorSkinSmall
    (0x5DD8A028, 0x54D67FA5), // alien skeleton -> MaterialActorSkin
    (0x5ED4DFD3, 0x064003D4), // translating platform -> Material_Metal
    (0x5F709E8A, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril3 -> Material_Organic
    (0x5FB7F3C0, 0xAA1835C0), // MaterialWorkshopDestructionWoodA -> MaterialWoodBoard
    (0x6EC710FA, 0x15881C70), // ATX combat dagger -> MaterialWeaponMetalBlade1HandSmall
    (0x7D0E71E9, 0x064003D4), // MaterialWorkshopDestructionMetalA -> Material_Metal
    (0x7E86F62D, 0xF7272B39), // ATX alien blaster -> MaterialWeaponPistol
    (0x84543E72, 0x3657B01A), // MaterialWorkshopDestructionConcA -> MaterialStoneConcrete
    (0xAE486D87, 0x064003D4), // MaterialWindChimes -> Material_Metal
    (0xB17EFFA6, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril1 -> Material_Organic
    (0xB3E07D39, 0x7DFA6E05), // MaterialPlasticPartyCup -> Material_Plastic
    (0xB6133BBF, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril5 -> Material_Organic
    (0xB8FA7643, 0x4301AF5D), // yaoguai gib -> MaterialActorSkinLarge
    (0xC1140B29, 0xB151ADDB), // MaterialOrganicCranberrySundewTendril4 -> Material_Organic
    (0xC30A4C50, 0xBDD69D70), // MaterialTrash -> MaterialGroundDirtLeaves
    (0xCCC79284, 0x7A565E6C), // MaterialTableTennisBall -> MaterialBaseball
    (0xF957E4EE, 0xB9A18FF2), // MaterialRubberBalloon -> MaterialRubberBall
    (0xFB6F3F0F, 0xC3C8B87D), // MaterialWeaponTomahawk -> MaterialWeaponMetalBlade1Hand
];

/// Hard-surface fallback for FO76-only materials: `Material_Metal` (0x064003D4), a corpus member and the material vanilla
/// FO4 vehicles carry. It must not be a stairs material such as `MaterialMetalStairs` (0xC0EB623D): the character
/// controller climbs stair-material collision instead of being blocked.
#[cfg(test)]
const FO4_MATERIAL_DEFAULT: u32 = 0x064003D4;

fn remap_unsupported_fo4_material(crc: u32) -> u32 {
    remap_fo76_collision_material_for_fo4(crc)
}

fn normalize_raw_compressed_mesh_materials_for_fo4(
    user_data: &mut u64,
    materials: &mut [MaterialEntry],
    selected_material_crc: Option<u32>,
) {
    for material in materials {
        material.material_crc = remap_unsupported_fo4_material(material.material_crc);
    }

    if let Some(material_crc) = selected_material_crc {
        *user_data = u64::from(material_crc);
    } else if let Ok(material_crc) = u32::try_from(*user_data) {
        if material_crc != 0 {
            *user_data = u64::from(remap_unsupported_fo4_material(material_crc));
        }
    }
}

pub(crate) fn summary_has_degenerate_collision_shape(summary: &str) -> bool {
    summary.split('{').any(|object| {
        (object.contains("\"class_name\":\"hknpDynamicCompoundShape\"")
            && object.contains("\"n_instances\":0"))
            || (object.contains("\"class_name\":\"hknpConvexPolytopeShape\"")
                && object.contains("\"n_vertices\":0"))
    })
}

/// `hknpBodyCinfo.flags` bit the FO4 rebuild path sets only on a body the solver simulates dynamically (loose clutter);
/// static and keyframed bodies carry `flags = 0`. It is the only reliable "movable, must have finite non-zero inertia"
/// signal in the rebuilt blob, because `motion_type` is never written.
const BODY_FLAGS_DYNAMIC: i64 = 128;
/// `HK_INVALID_OBJECT_INDEX`: no motion linked. Normal on a STATIC body, fatal on a DYNAMIC one.
const MOTION_ID_INVALID: i64 = 0x7FFF_FFFF;

/// Rejects a rebuilt FO4 collision summary that is unambiguously broken, so the caller can fall back to the AABB/stripped
/// path. Ambiguous input passes. Rejects when the degenerate-shape check fires, or when a dynamic body (flag bit set)
/// carries zero, NaN or missing inverse inertia or an invalid `motion_id`; static and keyframed bodies carry no inertia.
pub(crate) fn collision_summary_is_invalid(summary: &str) -> bool {
    if summary_has_degenerate_collision_shape(summary) {
        return true;
    }
    let Ok(value) = serde_json::from_str::<Value>(summary) else {
        return false;
    };
    let Some(bodies) = value.get("bodies").and_then(Value::as_array) else {
        return false;
    };
    bodies.iter().any(dynamic_body_is_invalid)
}

fn dynamic_body_is_invalid(body: &Value) -> bool {
    let Some(flags) = body.get("flags").and_then(Value::as_i64) else {
        return false;
    };
    if flags & BODY_FLAGS_DYNAMIC == 0 {
        return false;
    }
    if body
        .get("motion_id")
        .and_then(Value::as_i64)
        .is_some_and(|id| id == MOTION_ID_INVALID)
    {
        return true;
    }
    match body.get("inverse_inertia").and_then(Value::as_array) {
        None => true,
        Some(inertia) => {
            let components: Vec<f64> = inertia.iter().filter_map(Value::as_f64).collect();
            components.is_empty()
                || components
                    .iter()
                    .all(|component| *component == 0.0 || component.is_nan())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fo76_material_remap_table() {
        let body = serde_json::json!({
            "body_id": 0,
            "material_crc": 0,
            "bs_materials": [{"filter_info": 0x0D, "material_crc": 0xC30A4C50u32}],
            "layer": 0x0D,
        });
        assert_eq!(material_crc_from_summary_body(&body), Some(0xBDD69D70));

        let body = serde_json::json!({
            "body_id": 0,
            "material_crc": 0,
            "bs_materials": [{"filter_info": 0x0D, "material_crc": 0xEE1A3728u32}],
            "layer": 0x0D,
        });
        assert_eq!(
            material_crc_from_summary_body(&body),
            Some(FO4_MATERIAL_DEFAULT)
        );

        assert!(!FO4_STAIRS_MATERIALS.contains(&FO4_MATERIAL_DEFAULT));
        for (source, target) in FO76_ONLY_MATERIAL_MAP {
            assert!(
                FO4_COLLISION_MATERIALS.contains(&target),
                "map target 0x{target:08X} must be FO4-resolvable"
            );
            assert!(
                !FO4_STAIRS_MATERIALS.contains(&target),
                "map target 0x{target:08X} must not be a stairs material"
            );
            assert!(
                !FO4_COLLISION_MATERIALS.contains(&source),
                "map source 0x{source:08X} is already resolvable — dead entry"
            );
            assert_eq!(remap_unsupported_fo4_material(source), target);
        }

        assert!(FO4_COLLISION_MATERIALS.contains(&FO4_MATERIAL_DEFAULT));
        assert!(FO4_COLLISION_MATERIALS.contains(&0xF1723C21));
        assert_eq!(remap_unsupported_fo4_material(0xF1723C21), 0xF1723C21);

        let mut user_data = u64::from(0xC30A4C50u32);
        let mut materials = vec![
            MaterialEntry {
                filter_info: 0x101,
                material_crc: 0xC30A4C50,
            },
            MaterialEntry {
                filter_info: 0x201,
                material_crc: 0x1DD9C611,
            },
        ];

        normalize_raw_compressed_mesh_materials_for_fo4(
            &mut user_data,
            &mut materials,
            Some(0x1DD9C611),
        );

        assert_eq!(user_data, u64::from(0x1DD9C611u32));
        assert_eq!(
            materials
                .iter()
                .map(|material| (material.filter_info, material.material_crc))
                .collect::<Vec<_>>(),
            vec![(0x101, 0xBDD69D70), (0x201, 0x1DD9C611)]
        );
    }

    /// Every FO4 stairs-material CRC (nifskope Fallout4HavokMaterial names containing "Stairs"). No remap may choose one,
    /// since the character controller climbs stair-material collision; a source that carries one passes through untouched.
    const FO4_STAIRS_MATERIALS: [u32; 12] = [
        0x3057FDEE, 0x38A65A44, 0x4FE3937B, 0x55CBE58B, 0x6A3830DF, 0x7000682E, 0x962AECF5,
        0x970ECC3C, 0xAE697D67, 0xB21D96A4, 0xC0EB623D, 0xE2218D18,
    ];

    #[test]
    fn semantic_primitives_route_without_preview_geometry() {
        let body = |primitive, source_body_count, is_dynamic| ExtractedCollisionBody {
            body_id: 7,
            meshes: Vec::new(),
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: Some((primitive, source_body_count)),
            layer: Some(FO4_STATIC_LAYER),
            material_crc: Some(FO4_MATERIAL_DEFAULT),
            is_dynamic,
        };

        let static_sphere = classify_source_body(
            body(
                SourcePrimitiveShape::Sphere {
                    center: [1.0, 2.0, 3.0],
                    radius: 0.25,
                },
                1,
                false,
            ),
            false,
        )
        .expect("static sphere route");
        assert_eq!(static_sphere.route, CollisionRoute::SourceSphere);
        assert!(matches!(
            static_sphere.shape,
            MultiBodyShape::Sphere {
                radius: 0.25,
                position: [1.0, 2.0, 3.0]
            }
        ));

        let dynamic_sphere = classify_source_body(
            body(
                SourcePrimitiveShape::Sphere {
                    center: [0.0, 0.0, 0.0],
                    radius: 0.5,
                },
                1,
                true,
            ),
            false,
        )
        .expect("dynamic sphere route");
        assert_eq!(dynamic_sphere.route, CollisionRoute::SourceSphere);
        assert!(matches!(
            dynamic_sphere.shape,
            MultiBodyShape::Sphere { position: [0.0, 0.0, 0.0], radius: 0.5 }
        ));

        let source_convex = SourceConvexShape {
            vertices: vec![[0.0, 0.0, 0.0, 0.5], [1.0, 0.0, 0.0, 0.5]],
            convex_radius: 0.01,
            mass_properties: None,
        };
        let convex = classify_source_body(
            body(
                SourcePrimitiveShape::Convex(source_convex.clone()),
                1,
                false,
            ),
            false,
        )
        .expect("source convex route");
        assert_eq!(convex.route, CollisionRoute::SourceConvex);
        assert!(matches!(
            convex.shape,
            MultiBodyShape::SourceConvex { shape } if shape == source_convex
        ));
    }

    // Summaries mirror the rebuilt FO4 blob from `havok_collision_summary`: dynamic clutter has flags:128, a valid motion_id
    // and non-zero inverse mass/inertia; static has flags:0, motion_id INVALID and no inertia; keyframed has flags:0, a valid
    // motion_id and zero inertia.

    #[test]
    fn body_gate_accepts_valid_and_rejects_invalid_bodies() {
        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":128,"motion_id":0,"motion_type":null,"inverse_mass":0.1,"inverse_inertia":[0.0,0.0,0.0]}]}"#;
        assert!(
            collision_summary_is_invalid(summary),
            "zero inertia on a dynamic clutter body must be rejected"
        );

        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":128,"motion_id":0,"motion_type":null,"inverse_mass":0.1,"inverse_inertia":[null,null,null]}]}"#;
        assert!(
            collision_summary_is_invalid(summary),
            "NaN/non-finite inertia on a dynamic clutter body must be rejected"
        );

        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":128,"motion_id":2147483647,"motion_type":null}]}"#;
        assert!(
            collision_summary_is_invalid(summary),
            "dynamic body with INVALID motionId must be rejected"
        );

        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":0,"motion_id":2147483647,"motion_type":null,"inverse_mass":null,"inverse_inertia":null}]}"#;
        assert!(
            !collision_summary_is_invalid(summary),
            "a valid static body (flags 0, INVALID motionId is normal) is fine"
        );

        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":0,"motion_id":0,"motion_type":null,"inverse_mass":0.0,"inverse_inertia":[0.0,0.0,0.0]}]}"#;
        assert!(
            !collision_summary_is_invalid(summary),
            "a keyframed body (flags 0) with zero inverse inertia is legitimate"
        );

        let summary = r#"{"objects":[],"bodies":[{"body_id":0,"flags":128,"motion_id":0,"motion_type":null,"inverse_mass":0.1,"inverse_inertia":[0.15,0.15,0.15]}]}"#;
        assert!(
            !collision_summary_is_invalid(summary),
            "a valid dynamic clutter body (finite non-zero inertia) must pass"
        );

        let summary = r#"{"objects":[{"class_name":"hknpConvexPolytopeShape","n_vertices":0}],"bodies":[{"body_id":0,"flags":0,"motion_id":2147483647}]}"#;
        assert!(
            collision_summary_is_invalid(summary),
            "the existing degenerate-shape rejection must still fire"
        );
    }

    #[test]
    fn character_controller_mesh_becomes_convex_hull() {
        // A CharacterController body that is a static layer-30 compressed mesh inside a multi-collision skeleton must come out
        // convex on layer 30.
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "compressed_mesh".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CHARCONTROLLER_LAYER),
            material_crc: Some(FO4_MATERIAL_DEFAULT),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::ClutterConvex);
        assert_eq!(planned.layer, FO4_CHARCONTROLLER_LAYER);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => assert_eq!(vertices.len(), 8),
            _ => panic!("a controller mesh must become a convex hull"),
        }
    }

    #[test]
    fn clutter_body_shape_routing() {
        let body = ExtractedCollisionBody {
            body_id: 9,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [200.0, 0.0, 0.0],
                    [200.0, 200.0, 0.0],
                    [0.0, 200.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: Some(0xC0EB623D),
            is_dynamic: true,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::ClutterConvex);
        assert_eq!(planned.layer, FO4_CLUTTER_LAYER);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8, "flat clutter must be a padded box");
                let z_lo = vertices.iter().map(|v| v[2]).fold(f32::INFINITY, f32::min);
                let z_hi = vertices
                    .iter()
                    .map(|v| v[2])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (z_hi - z_lo - CLUTTER_MIN_EXTENT).abs() < 1e-4,
                    "thin axis must be padded to the minimum extent, got {}",
                    z_hi - z_lo
                );
            }
            _ => panic!("clutter must route to a convex polytope, not a mesh"),
        }

        let body = ExtractedCollisionBody {
            body_id: 10,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::ClutterConvex);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8);
            }
            _ => panic!("solid clutter must route to a convex polytope"),
        }

        let source_shape = thin_source_box_polytope(0.01);
        let body = ExtractedCollisionBody {
            body_id: 10,
            source_polytopes: vec![source_shape.clone()],
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, FO4_CLUTTER_LAYER);
        match planned.shape {
            MultiBodyShape::SourcePolytope { ref shape } => {
                assert_eq!(shape.vertices, source_shape.vertices);
                let z_lo = shape
                    .vertices
                    .iter()
                    .map(|v| v[2])
                    .fold(f32::INFINITY, f32::min);
                let z_hi = shape
                    .vertices
                    .iter()
                    .map(|v| v[2])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!((z_hi - z_lo - 0.01).abs() < 1e-6);
                assert!(
                    z_hi - z_lo < CLUTTER_MIN_EXTENT,
                    "source topology must not be inflated by preview padding"
                );
            }
            _ => panic!("decoded source polytope must bypass preview hull rebuild"),
        }

        let body = ExtractedCollisionBody {
            body_id: 21,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_ne!(
            planned.route,
            CollisionRoute::ClutterConvex,
            "a static source body must not become dynamic clutter from layer 4 alone"
        );
        assert_eq!(planned.layer, FO4_STATIC_LAYER);

        let body = ExtractedCollisionBody {
            body_id: 12,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
            ],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.layer, FO4_CLUTTER_LAYER);
        match planned.shape {
            MultiBodyShape::Compound { ref children } => {
                assert_eq!(
                    children.len(),
                    2,
                    "each source part is its own convex child"
                );
                for child in children {
                    assert!(matches!(child.kind, CompoundChildKind::Polytope { .. }));
                }
            }
            _ => panic!("multi-part dynamic clutter must route to a per-child convex compound"),
        }
    }

    #[test]
    fn static_assembly_body_shape_routing() {
        let body = ExtractedCollisionBody {
            body_id: 33,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [180.0, 0.0, 0.0],
                    [180.0, 20.0, 0.0],
                    [0.0, 20.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            }],
            layer: Some(19),
            material_crc: Some(0xC0EB623D),
            is_dynamic: true,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, 19);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8, "quad padded to both sides");
                let z_lo = vertices.iter().map(|v| v[2]).fold(f32::INFINITY, f32::min);
                let z_hi = vertices
                    .iter()
                    .map(|v| v[2])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (z_hi - z_lo - WALKABLE_SLAB_MIN_EXTENT).abs() < 1e-3,
                    "flat convex must gain walkable slab thickness, got {}",
                    z_hi - z_lo
                );
            }
            _ => panic!("flat static assembly convex must become a padded slab"),
        }

        let source_shape = thin_source_box_polytope(0.01);
        let body = ExtractedCollisionBody {
            body_id: 34,
            source_polytopes: vec![source_shape.clone()],
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [180.0, 0.0, 0.0],
                    [180.0, 20.0, 0.0],
                    [0.0, 20.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            }],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, FO4_STATIC_LAYER);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8, "quad padded to both sides");
            }
            _ => panic!("flat static assembly convex must become a padded slab"),
        }

        let source_shape = thin_source_box_polytope(1.0);
        let body = ExtractedCollisionBody {
            body_id: 34,
            source_polytopes: vec![source_shape.clone()],
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(31),
            material_crc: Some(FO4_MATERIAL_DEFAULT),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, 31);
        match planned.shape {
            MultiBodyShape::SourcePolytope { shape } => assert_eq!(shape, source_shape),
            other => panic!("solid source polytope must stay convex, got {other:?}"),
        }

        let body = ExtractedCollisionBody {
            body_id: 20,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_ne!(
            planned.route,
            CollisionRoute::ClutterConvex,
            "a baked-static clutter child of an assembly must not become dynamic clutter"
        );
        assert_eq!(
            planned.layer, FO4_STATIC_LAYER,
            "a suppressed clutter child must drop off layer 4 so the builder keeps it static"
        );

        let body = ExtractedCollisionBody {
            body_id: 20,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_CLUTTER_LAYER),
            material_crc: None,
            is_dynamic: true,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_ne!(
            planned.route,
            CollisionRoute::ClutterConvex,
            "no child of a static assembly may be a dynamic clutter body"
        );
        assert_eq!(planned.layer, FO4_STATIC_LAYER);
    }

    #[test]
    fn nif_movability_requires_matching_bsx() {
        assert!(
            !is_dynamic_from_nif_signals(true, Some(0), true, false),
            "Whitespring wall-lamp style BSX=194 carries refmass but lacks Complex"
        );

        assert!(
            is_dynamic_from_nif_signals(true, Some(0), true, true),
            "Nuka/Miner loose clutter style BSX must stay movable"
        );

        assert!(
            !is_dynamic_from_nif_signals(true, Some(1), true, true),
            "TireSwing-style keyframed bodies carry refmass for inertia; that must not make them dynamic clutter"
        );

        assert!(
            !is_dynamic_from_nif_signals(false, Some(2), false, false),
            "OffRoadVehicle-style source motionType=dynamic is not enough without BSX Dynamic"
        );

        assert!(is_dynamic_from_nif_signals(false, Some(2), true, false));

        assert!(
            !is_dynamic_from_nif_signals(true, Some(0), false, true),
            "the NIF must opt into Dynamic as well as Complex"
        );
    }

    #[test]
    fn layer_routing_for_clutter_and_non_physical_volumes() {
        let body = ExtractedCollisionBody {
            body_id: 11,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(29),
            material_crc: Some(0xC0EB623D),
            is_dynamic: true,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::ClutterConvex);
        assert_eq!(
            planned.layer, FO4_CLUTTER_LAYER,
            "a dynamic body must be remapped to CLUTTER(4) so it gets mass"
        );
        assert!(matches!(planned.shape, MultiBodyShape::Polytope { .. }));

        let body = ExtractedCollisionBody {
            body_id: 12,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(29),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        assert_eq!(planned.layer, 29, "a static layer-29 body keeps its layer");

        for layer in [12, 14, 15, 16, 18, 21, 22, 23, 24, 34, 36, 37, 39, 47, 49] {
            assert!(
                is_non_physical_volume_layer(layer),
                "layer {layer} must be treated as a non-physical volume"
            );
        }
        for layer in [1, 2, 4, 9, 10, 13, 17, 19, 20, 27, 29] {
            assert!(
                !is_non_physical_volume_layer(layer),
                "layer {layer} is physical and must stay a solid shape"
            );
        }

        let source_shape = thin_source_box_polytope(0.5);
        let body = ExtractedCollisionBody {
            body_id: 13,
            source_polytopes: vec![source_shape.clone()],
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_TRIGGER_LAYER),
            material_crc: Some(0x0B_23_D2_AD),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, FO4_TRIGGER_LAYER);
        match planned.shape {
            MultiBodyShape::SourcePolytope { ref shape } => {
                assert_eq!(shape.vertices, source_shape.vertices);
            }
            _ => panic!("trigger volume must preserve the source polytope"),
        }

        // An ACTORZONE (22) / NAVCUT (49) helper body inside a multi-body assembly must not be rebuilt as a solid
        // hknpCompressedMeshShape (an invisible platform). It keeps the source convex volume so its layer makes it a phantom.
        for layer in [
            FO4_TRAP_LAYER,
            FO4_NONCOLLIDABLE_LAYER,
            FO4_ACTORZONE_LAYER,
            FO4_NAVCUT_LAYER,
        ] {
            let source_shape = thin_source_box_polytope(0.5);
            let body = ExtractedCollisionBody {
                body_id: 1,
                source_polytopes: vec![source_shape.clone()],
                source_compound_children: Vec::new(),
                source_compressed_mesh: None,
                source_primitive: None,
                meshes: vec![PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                }],
                layer: Some(layer),
                material_crc: Some(0x0B_23_D2_AD),
                is_dynamic: false,
            };

            let planned = classify_source_body(body, true).expect("planned body");

            assert_eq!(
                planned.route,
                CollisionRoute::SourcePolytope,
                "layer {layer}"
            );
            assert_eq!(planned.layer, layer);
            match planned.shape {
                MultiBodyShape::SourcePolytope { ref shape } => {
                    assert_eq!(shape.vertices, source_shape.vertices);
                }
                _ => {
                    panic!("non-physical volume on layer {layer} must preserve the source polytope")
                }
            }
        }
    }

    #[test]
    fn extracts_body_preview_and_trigger_metadata_from_havok_blob() {
        {
            use havok_native::collision::{
                BuildOptions, MultiBodyShape, build_fo4_multi_body_collision,
            };

            let blob = build_fo4_multi_body_collision(
                &[MultiBodyShape::Polytope {
                    vertices: unit_cube_havok_vertices(),
                }],
                &BuildOptions::default(),
                None,
                None,
            )
            .expect("test blob");

            let body = extract_source_collision_body(&blob, 0).expect("source body");

            assert_eq!(body.body_id, 0);
            assert_eq!(body.meshes.len(), 1);
            assert_eq!(body.meshes[0].vertices.len(), 8);
            assert!(!body.meshes[0].triangles.is_empty());
            assert_eq!(body.layer, Some(1));
        }

        {
            use havok_native::collision::multi_body::BodyMeta;
            use havok_native::collision::{
                BuildOptions, MultiBodyShape, build_fo4_multi_body_collision,
            };

            let metas = [BodyMeta {
                layer: FO4_ACTORZONE_LAYER,
                body_flags: Some(1 << 4),
                material_flags: Some(1 << 21),
                material_trigger_type: Some(2),
                position: [1.0, 2.0, 3.0, 4.0],
                orientation: [0.1, 0.2, 0.3, 0.9],
                ..BodyMeta::default()
            }];
            let blob = build_fo4_multi_body_collision(
                &[MultiBodyShape::Polytope {
                    vertices: unit_cube_havok_vertices(),
                }],
                &BuildOptions::default(),
                None,
                Some(&metas),
            )
            .expect("trigger test blob");

            let metadata = source_body_metadata(&blob, 0);

            assert_eq!(metadata.layer, Some(FO4_ACTORZONE_LAYER));
            assert_eq!(metadata.body_flags, Some(1 << 4));
            assert_eq!(metadata.material_flags, Some(1 << 21));
            assert_eq!(metadata.material_trigger_type, Some(2));
            assert_eq!(metadata.position, Some([1.0, 2.0, 3.0, 4.0]));
            assert_eq!(metadata.orientation, Some([0.1, 0.2, 0.3, 0.9]));
        }
    }

    #[test]
    fn classifies_single_source_previews() {
        let body = ExtractedCollisionBody {
            body_id: 7,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(2),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.source_body_id, 7);
        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        assert_eq!(planned.layer, 2);
        assert_eq!(planned.material_crc, Some(0xC0EB623D));
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 8);
                assert_eq!(triangles.len(), 12);
                assert!((vertices[0][0] + 0.5).abs() < 0.001);
            }
            _ => panic!("expected compressed mesh"),
        }

        let body = ExtractedCollisionBody {
            body_id: 7,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: Vec::new(),
            }],
            layer: Some(2),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.source_body_id, 7);
        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, 2);
        assert_eq!(planned.material_crc, Some(0xC0EB623D));
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8);
                assert!((vertices[0][0] + 0.5).abs() < 0.001);
            }
            _ => panic!("expected polytope"),
        }

        let body = ExtractedCollisionBody {
            body_id: 2,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "compressed_mesh".to_string(),
                vertices: unit_cube_nif_vertices(),
                triangles: unit_cube_triangles(),
            }],
            layer: Some(1),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 8);
                assert_eq!(triangles.len(), 12);
            }
            _ => panic!("expected compressed mesh"),
        }

        let mut vertices = Vec::new();
        vertices.push([0.0, 0.0, 0.0]);
        for idx in 1..132 {
            let angle = idx as f32 * 0.13;
            vertices.push([
                angle.cos() * HAVOK_SCALE,
                angle.sin() * HAVOK_SCALE,
                ((idx % 3) as f32) * HAVOK_SCALE * 0.1,
            ]);
        }
        let mut triangles = (0..130)
            .map(|idx| [0, idx + 1, idx + 2])
            .collect::<Vec<_>>();
        triangles.push([0, 1, 999]);
        let body = ExtractedCollisionBody {
            body_id: 3,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "compressed_mesh".to_string(),
                vertices,
                triangles,
            }],
            layer: Some(1),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 132);
                assert_eq!(triangles.len(), 130);
            }
            _ => panic!("expected compressed mesh"),
        }

        let body = ExtractedCollisionBody {
            body_id: 3,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "compressed_mesh".to_string(),
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [HAVOK_SCALE, 0.0, 0.0],
                    [0.0, HAVOK_SCALE, 0.0],
                    [2.0 * HAVOK_SCALE, 0.0, 0.0],
                ],
                triangles: vec![[0, 1, 2], [0, 0, 2], [0, 1, 3]],
            }],
            layer: Some(1),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        match planned.shape {
            MultiBodyShape::CompressedMesh { ref triangles, .. } => {
                assert_eq!(triangles, &vec![[0, 1, 2]]);
            }
            _ => panic!("expected compressed mesh"),
        }

        let body = ExtractedCollisionBody {
            body_id: 1,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: Vec::new(),
                triangles: Vec::new(),
            }],
            layer: None,
            material_crc: None,
            is_dynamic: false,
        };

        let error = match classify_source_body(body, false) {
            Err(error) => error,
            Ok(_) => panic!("expected fallback reason"),
        };
        assert!(error.contains("no usable source collision geometry"));
    }

    #[test]
    fn flat_source_previews_are_padded() {
        let quad = vec![
            [0.0, 0.0, 0.0],
            [3.7 * HAVOK_SCALE, 0.0, 3.7 * HAVOK_SCALE],
            [0.0, 1.1 * HAVOK_SCALE, 0.0],
            [3.7 * HAVOK_SCALE, 1.1 * HAVOK_SCALE, 3.7 * HAVOK_SCALE],
        ];
        let body = ExtractedCollisionBody {
            body_id: 9,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: quad,
                triangles: vec![[0, 1, 2], [1, 3, 2]],
            }],
            layer: Some(31),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, true).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, 31);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8, "4 quad corners padded to both sides");
                let normal = {
                    let n = [-1.0f32 / 2.0f32.sqrt(), 0.0, 1.0 / 2.0f32.sqrt()];
                    n
                };
                let dots: Vec<f32> = vertices
                    .iter()
                    .map(|v| v[0] * normal[0] + v[1] * normal[1] + v[2] * normal[2])
                    .collect();
                let lo = dots.iter().cloned().fold(f32::INFINITY, f32::min);
                let hi = dots.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (hi - lo - WALKABLE_SLAB_MIN_EXTENT).abs() < 1e-3,
                    "slab thickness {} must be ~{WALKABLE_SLAB_MIN_EXTENT}",
                    hi - lo
                );
            }
            _ => panic!("coplanar convex must become a padded polytope slab"),
        }

        let y_min = -0.56985486;
        let y_max = 0.10741507;
        let body = ExtractedCollisionBody {
            body_id: 0,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![
                    [48.4525, y_max, -0.15480103],
                    [48.4525, y_min, -0.15480103],
                    [48.4525, y_max, -38.35154],
                    [-48.45249, y_max, -0.15480103],
                    [48.4525, y_min, -38.35154],
                    [-48.45249, y_max, -38.35154],
                    [-48.45249, y_min, -0.15480103],
                    [-48.45249, y_min, -38.35154],
                ],
                triangles: unit_cube_triangles(),
            }],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(
                    vertices.len(),
                    8,
                    "axis-thin box pads its thin axis in place"
                );
                let y_lo = vertices.iter().map(|v| v[1]).fold(f32::INFINITY, f32::min);
                let y_hi = vertices
                    .iter()
                    .map(|v| v[1])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (y_hi - y_lo - WALKABLE_SLAB_MIN_EXTENT).abs() < 1e-3,
                    "thin shell must gain walkable slab thickness: got {}",
                    y_hi - y_lo
                );
            }
            _ => panic!("near-flat static convex must become a padded slab"),
        }

        let body = ExtractedCollisionBody {
            body_id: 1,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![PreviewMesh {
                shape_type: "convex_hull".to_string(),
                vertices: vec![
                    [0.0, 0.0, 0.0],
                    [100.0, 0.0, 100.0],
                    [100.0, 100.0, 200.0],
                    [0.0, 100.0, 100.0],
                ],
                triangles: Vec::new(),
            }],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: None,
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(
                    vertices.len(),
                    8,
                    "sloped flat polytope must be thickened without AABB fallback"
                );
            }
            _ => panic!("expected polytope"),
        }

        let body = ExtractedCollisionBody {
            body_id: 4,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: Vec::new(),
                },
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: Vec::new(),
                },
            ],
            layer: Some(2),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        assert_eq!(planned.layer, 2);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 16);
            }
            _ => panic!("expected merged polytope"),
        }

        let body = ExtractedCollisionBody {
            body_id: 4,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![
                        [0.0, 0.0, 0.0],
                        [10.0, 0.0, 0.0],
                        [10.0, 10.0, 0.0],
                        [0.0, 10.0, 0.0],
                    ],
                    triangles: Vec::new(),
                },
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: vec![
                        [20.0, 0.0, 0.0],
                        [30.0, 0.0, 0.0],
                        [30.0, 10.0, 0.0],
                        [20.0, 10.0, 0.0],
                    ],
                    triangles: Vec::new(),
                },
            ],
            layer: Some(2),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourcePolytope);
        match planned.shape {
            MultiBodyShape::Polytope { ref vertices } => {
                assert_eq!(vertices.len(), 8, "flat merged polytope must be padded");
                let z_lo = vertices.iter().map(|v| v[2]).fold(f32::INFINITY, f32::min);
                let z_hi = vertices
                    .iter()
                    .map(|v| v[2])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    (z_hi - z_lo - STATIC_MIN_EXTENT).abs() < 1e-4,
                    "thin axis must be padded to the minimum extent, got {}",
                    z_hi - z_lo
                );
            }
            _ => panic!("expected merged polytope"),
        }
    }

    #[test]
    fn classifies_static_compound_previews() {
        let body = ExtractedCollisionBody {
            body_id: 5,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
            ],
            layer: Some(1),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 16);
                assert_eq!(triangles.len(), 24);
            }
            _ => panic!("all-convex static compound with triangles must become compressed mesh"),
        }

        let source_shape = thin_source_box_polytope(1.0);
        let mut second_vertices = unit_cube_nif_vertices();
        for vertex in &mut second_vertices {
            vertex[0] += HAVOK_SCALE * 2.0;
        }
        let body = ExtractedCollisionBody {
            body_id: 5,
            source_polytopes: vec![source_shape.clone()],
            source_compound_children: vec![CompoundChild {
                transform: CompoundChild::identity_transform(),
                kind: CompoundChildKind::SourcePolytope {
                    shape: source_shape,
                },
            }],
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
                PreviewMesh {
                    shape_type: "compressed_mesh".to_string(),
                    vertices: second_vertices,
                    triangles: unit_cube_triangles(),
                },
            ],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: Some(FO4_MATERIAL_DEFAULT),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompressedMesh);
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 16);
                assert_eq!(triangles.len(), 24);
            }
            other => panic!("expected all mixed children in one compressed mesh, got {other:?}"),
        }

        let first = thin_source_box_polytope(0.25);
        let mut second = thin_source_box_polytope(0.5);
        for vertex in &mut second.vertices {
            vertex[0] += 2.0;
        }
        for plane in &mut second.planes {
            plane[3] -= plane[0] * 2.0;
        }
        let body = ExtractedCollisionBody {
            body_id: 5,
            source_polytopes: vec![first.clone(), second.clone()],
            source_compound_children: vec![
                CompoundChild {
                    transform: CompoundChild::identity_transform(),
                    kind: CompoundChildKind::SourcePolytope {
                        shape: first.clone(),
                    },
                },
                CompoundChild {
                    transform: CompoundChild::identity_transform(),
                    kind: CompoundChildKind::SourcePolytope {
                        shape: second.clone(),
                    },
                },
            ],
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
                PreviewMesh {
                    shape_type: "convex_hull".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
            ],
            layer: Some(FO4_STATIC_LAYER),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(planned.route, CollisionRoute::SourceCompound);
        assert_eq!(planned.layer, FO4_STATIC_LAYER);
        match planned.shape {
            MultiBodyShape::Compound { ref children } => {
                assert_eq!(children.len(), 2);
                assert!(
                    children.iter().all(|child| matches!(
                        child.kind,
                        CompoundChildKind::SourcePolytope { .. }
                    ))
                );
            }
            _ => panic!("exact static convex children must stay a source compound"),
        }

        // A compressed-mesh child plus a flat (coplanar) convex panel: the panel has no 3D hull, but both children carry surface
        // triangles, so the body merges into one compressed mesh that keeps the panel as real triangles.
        let flat_panel = PreviewMesh {
            shape_type: "convex_hull".to_string(),
            vertices: vec![
                [0.0, 0.0, 0.0],
                [10.0, 0.0, 0.0],
                [10.0, 10.0, 0.0],
                [0.0, 10.0, 0.0],
            ],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let body = ExtractedCollisionBody {
            body_id: 5,
            source_polytopes: Vec::new(),
            source_compound_children: Vec::new(),
            source_compressed_mesh: None,
            source_primitive: None,
            meshes: vec![
                PreviewMesh {
                    shape_type: "compressed_mesh".to_string(),
                    vertices: unit_cube_nif_vertices(),
                    triangles: unit_cube_triangles(),
                },
                flat_panel,
            ],
            layer: Some(1),
            material_crc: Some(0xC0EB623D),
            is_dynamic: false,
        };

        let planned = classify_source_body(body, false).expect("planned body");

        assert_eq!(
            planned.route,
            CollisionRoute::SourceCompressedMesh,
            "a mixed compound with a flat panel must merge to a compressed mesh, not a hull compound"
        );
        match planned.shape {
            MultiBodyShape::CompressedMesh {
                ref vertices,
                ref triangles,
            } => {
                assert_eq!(vertices.len(), 12);
                assert_eq!(triangles.len(), 14);
                assert!(triangles.contains(&[8, 9, 10]));
                assert!(triangles.contains(&[8, 10, 11]));
            }
            _ => panic!("expected merged compressed mesh"),
        }
    }

    fn unit_cube_havok_vertices() -> Vec<[f32; 3]> {
        vec![
            [-0.5, -0.5, -0.5],
            [0.5, -0.5, -0.5],
            [-0.5, 0.5, -0.5],
            [0.5, 0.5, -0.5],
            [-0.5, -0.5, 0.5],
            [0.5, -0.5, 0.5],
            [-0.5, 0.5, 0.5],
            [0.5, 0.5, 0.5],
        ]
    }

    fn unit_cube_nif_vertices() -> Vec<[f32; 3]> {
        unit_cube_havok_vertices()
            .into_iter()
            .map(|[x, y, z]| [x * HAVOK_SCALE, y * HAVOK_SCALE, z * HAVOK_SCALE])
            .collect()
    }

    fn unit_cube_triangles() -> Vec<[u32; 3]> {
        vec![
            [0, 1, 3],
            [0, 3, 2],
            [4, 7, 5],
            [4, 6, 7],
            [0, 4, 5],
            [0, 5, 1],
            [1, 5, 7],
            [1, 7, 3],
            [3, 7, 6],
            [3, 6, 2],
            [2, 6, 4],
            [2, 4, 0],
        ]
    }

    fn thin_source_box_polytope(thickness: f32) -> SourcePolytopeShape {
        let hx = 0.5;
        let hy = 0.5;
        let hz = thickness * 0.5;
        SourcePolytopeShape {
            material_crc: None,
            vertices: vec![
                [-hx, -hy, -hz],
                [hx, -hy, -hz],
                [hx, hy, -hz],
                [-hx, hy, -hz],
                [-hx, -hy, hz],
                [hx, -hy, hz],
                [hx, hy, hz],
                [-hx, hy, hz],
            ],
            planes: vec![
                [-1.0, 0.0, 0.0, -hx],
                [1.0, 0.0, 0.0, -hx],
                [0.0, -1.0, 0.0, -hy],
                [0.0, 1.0, 0.0, -hy],
                [0.0, 0.0, -1.0, -hz],
                [0.0, 0.0, 1.0, -hz],
            ],
            faces: vec![
                (0, 4, 128),
                (4, 4, 128),
                (8, 4, 128),
                (12, 4, 128),
                (16, 4, 128),
                (20, 4, 128),
            ],
            indices: vec![
                0, 4, 7, 3, 1, 2, 6, 5, 0, 1, 5, 4, 3, 7, 6, 2, 0, 3, 2, 1, 4, 5, 6, 7,
            ],
            convex_radius: 0.02,
            mass_properties: None,
        }
    }
}
