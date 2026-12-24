//! Fits a LAND quadrant's texture layers to what FO4 draws, so that the quadrants around it draw the same along
//! their shared edges.
//!
//! FO4 adds layers up: the engine writes the BTXT weight of a vertex as `255 - sum(ATXT)`, clamped at 0, and the
//! shader sums the weighted textures. A VTXT opacity is therefore a layer's final weight.

pub const FO4_LAND_VERTS: usize = 289;
/// BTXT plus ATXT slots 0..=2. `BSLightingShaderProperty::SetLandscapeTextureSet` binds no texture for an index over
/// 3, so the weight of a later ATXT draws nothing: the ground darkens there and the patch ends in a straight line at
/// the quadrant edge. Vanilla Commonwealth quadrants stay within four texture sets (15372 of 15382).
pub const FO4_MAX_LAND_TEXTURES: usize = 4;

/// One texture of a quadrant (`head` names it) and its weight at each of the 17x17 vertices.
pub struct LandLayer<H> {
    pub head: H,
    pub weights: Vec<f32>,
}

/// How much more a texture that grows grass counts: its grass goes with it, while the ground under a dropped
/// texture is only drawn as one of the others.
const GRASS_RANK: f32 = 3.0;

/// A vertex on the shared edge counts twice: a neighbouring quadrant that keeps a dropped texture shows it as a straight seam.
pub fn retain_fo4_land_layers<H>(layers: &mut Vec<LandLayer<H>>, grows_grass: impl Fn(&H) -> bool) {
    if layers.len() <= FO4_MAX_LAND_TEXTURES {
        return;
    }
    let score = |layer: &LandLayer<H>| {
        let edge: f32 = layer.weights.iter().enumerate().filter(|(v, _)| land_rim_slot(v / 17, v % 17).is_some()).map(|(_, w)| w).sum();
        (edge + layer.weights.iter().sum::<f32>()) * if grows_grass(&layer.head) { GRASS_RANK } else { 1.0 }
    };
    let mut ranked: Vec<usize> = (0..layers.len()).collect();
    ranked.sort_by(|&a, &b| score(&layers[b]).total_cmp(&score(&layers[a])));
    ranked.truncate(FO4_MAX_LAND_TEXTURES);
    let mut index = 0;
    layers.retain(|_| {
        index += 1;
        ranked.contains(&(index - 1))
    });
    normalize_land_layers(layers);
}

/// Scales the weights of every vertex that has any to a sum of 1.
pub(crate) fn normalize_land_layers<H>(layers: &mut [LandLayer<H>]) {
    for vertex in 0..FO4_LAND_VERTS {
        let total: f32 = layers.iter().map(|layer| layer.weights[vertex]).sum();
        if total > 0.0 {
            layers.iter_mut().for_each(|layer| layer.weights[vertex] /= total);
        }
    }
}

/// Moves the layer at `at` to the front as the quadrant's BTXT, which FO4 draws with whatever weight the others leave.
pub fn put_land_base_first<H>(layers: &mut Vec<LandLayer<H>>, at: usize) {
    let base = layers.remove(at);
    layers.insert(0, base);
    for vertex in 0..FO4_LAND_VERTS {
        let others: f32 = layers[1..].iter().map(|layer| layer.weights[vertex]).sum();
        layers[0].weights[vertex] = (1.0 - others).max(0.0);
    }
}

/// VTXT rows of an ATXT layer: vertex, two unused bytes, weight.
pub fn land_vtxt(weights: &[f32]) -> Vec<u8> {
    let mut rows = Vec::new();
    for (vertex, weight) in weights.iter().enumerate().filter(|(_, w)| **w > 0.0) {
        rows.extend_from_slice(&(vertex as u16).to_le_bytes());
        rows.extend_from_slice(&[0, 0]);
        rows.extend_from_slice(&weight.to_le_bytes());
    }
    rows
}

const LAND_RIM_VERTS: usize = 64;

/// A quadrant vertex's place on the rim: the south and north rows, then the west and east columns between.
fn land_rim_slot(row: usize, col: usize) -> Option<usize> {
    match (row, col) {
        (0, col) if col < 17 => Some(col),
        (16, col) if col < 17 => Some(17 + col),
        (row, 0) if row < 17 => Some(33 + row),
        (row, 16) if row < 17 => Some(48 + row),
        _ => None,
    }
}

/// What a fitted quadrant draws along its rim, where it shares vertices with the quadrants around it.
pub struct LandRim<T> {
    textures: Vec<T>,
    weights: Vec<[f32; FO4_MAX_LAND_TEXTURES]>,
}

impl<T: Copy + Ord> LandRim<T> {
    pub fn of<H>(layers: &[LandLayer<H>], texture: impl Fn(&H) -> T) -> Self {
        let mut weights = vec![[0.0; FO4_MAX_LAND_TEXTURES]; LAND_RIM_VERTS];
        for vertex in 0..FO4_LAND_VERTS {
            if let Some(slot) = land_rim_slot(vertex / 17, vertex % 17) {
                for (at, layer) in layers.iter().enumerate() {
                    weights[slot][at] = layer.weights[vertex];
                }
            }
        }
        LandRim { textures: layers.iter().map(|layer| texture(&layer.head)).collect(), weights }
    }

    fn weight(&self, row: usize, col: usize, texture: &T) -> f32 {
        let at = self.textures.iter().position(|t| t == texture);
        at.zip(land_rim_slot(row, col)).map_or(0.0, |(at, slot)| self.weights[slot][at])
    }

    /// Weight within two vertices along the rim, then on the whole rim.
    fn presence(&self, row: usize, col: usize, texture: &T) -> (f32, f32) {
        let near = [row.wrapping_sub(2), row.wrapping_sub(1), row + 1, row + 2].into_iter().map(|r| (r, col));
        let near = near.chain([col.wrapping_sub(2), col.wrapping_sub(1), col + 1, col + 2].into_iter().map(|c| (row, c)));
        let at = self.textures.iter().position(|t| t == texture);
        (near.map(|(r, c)| self.weight(r, c, texture)).sum(), at.map_or(0.0, |at| self.weights.iter().map(|w| w[at]).sum()))
    }
}

/// A quadrant's position in its world: two a cell each way.
pub fn land_quadrant_position(x: i32, y: i32, quadrant: usize) -> (i32, i32) {
    (2 * x + (quadrant & 1) as i32, 2 * y + (quadrant >> 1) as i32)
}

/// On a rim vertex every quadrant of cell (`x`, `y`) draws the textures all quadrants holding it kept, at one common
/// weight. A texture only one of them kept would otherwise stop in a straight line along the shared edge.
/// `around` gives the rim of a quadrant outside the cell by its [`land_quadrant_position`].
pub fn agree_land_rims<'a, H, T: Copy + Ord + 'a>(
    quadrants: &mut [Vec<LandLayer<H>>; 4],
    (x, y): (i32, i32),
    texture: impl Fn(&H) -> T,
    around: impl Fn((i32, i32)) -> Option<&'a LandRim<T>>,
) {
    let own: [LandRim<T>; 4] = std::array::from_fn(|q| LandRim::of(&quadrants[q], &texture));
    // The quadrants along one axis that hold a vertex: its own, and the next one over from an end vertex.
    let across = |at: usize| [(at == 0).then_some(-1), Some(0), (at == 16).then_some(1)].into_iter().flatten();
    for q in 0..4 {
        let (qx, qy) = land_quadrant_position(x, y, q);
        for vertex in 0..FO4_LAND_VERTS {
            let (row, col) = (vertex / 17, vertex % 17);
            if land_rim_slot(row, col).is_none() {
                continue;
            }
            // Lowest quadrant position first, so every quadrant holding the vertex sums in the same order.
            let holders: Vec<(&LandRim<T>, usize, usize)> = across(row)
                .flat_map(|dy| across(col).map(move |dx| (dx, dy)))
                .filter_map(|(dx, dy)| {
                    let position = (qx + dx, qy + dy);
                    let rim = match (0..4).find(|&other| land_quadrant_position(x, y, other) == position) {
                        Some(other) => &own[other],
                        None => around(position)?,
                    };
                    let place = ((row as i32 - 16 * dy) as usize, (col as i32 - 16 * dx) as usize);
                    (!rim.textures.is_empty()).then_some((rim, place.0, place.1))
                })
                .collect();
            let common: Vec<&T> = own[q].textures.iter().filter(|texture| holders.iter().all(|(rim, _, _)| rim.textures.contains(texture))).collect();
            if holders.len() < 2 || common.is_empty() {
                continue;
            }
            let summed = |texture: &T| holders.iter().map(|(rim, row, col)| rim.weight(*row, *col, texture)).sum::<f32>();
            let total: f32 = common.iter().map(|texture| summed(texture)).sum();
            // No common texture has weight here: all take the one drawn nearest along their rims.
            let nearest = (total <= 0.0).then(|| {
                let presence = |texture: &T| {
                    holders.iter().fold((0.0, 0.0), |sum: (f32, f32), (rim, row, col)| {
                        let (near, whole) = rim.presence(*row, *col, texture);
                        (sum.0 + near, sum.1 + whole)
                    })
                };
                let by_presence = |a: &&&T, b: &&&T| {
                    let (a_at, b_at) = (presence(a), presence(b));
                    a_at.0.total_cmp(&b_at.0).then(a_at.1.total_cmp(&b_at.1)).then(b.cmp(a))
                };
                **common.iter().max_by(by_presence).expect("common is not empty")
            });
            for (layer, texture) in quadrants[q].iter_mut().zip(&own[q].textures) {
                layer.weights[vertex] = match nearest {
                    Some(nearest) => f32::from(u8::from(nearest == *texture)),
                    None if common.contains(&texture) => summed(texture) / total,
                    None => 0.0,
                };
            }
        }
    }
}
