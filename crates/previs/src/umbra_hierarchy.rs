//! Hierarchy (LOD) tiles for a tome that only has leaf tiles.
//!
//! FO4 queries exterior tomes through a runtime `TomeCollection`. Its start-cell
//! walk (`TileTraverseTree`, at most 4096 entries) always descends through an
//! inner top-tree node that has no tile, so a tome of leaf tiles only is walked
//! in full. Four such exterior tomes overflow it and every query fails with
//! Umbra error 2. An inner node with a tile stops the descent once the camera is
//! farther than its LOD distance, which keeps CK and retail walks small.
//!
//! Inner nodes get a coarse tile by CK's placement rule (`place_lod_tiles`; never
//! the root). Its cells are clusters of the leaf cells below it
//! (`umbra_coarse`), and list every object and cluster of those leaf cells. Portals
//! link tiles that touch without overlapping, at every tiled level: regular
//! portals into leaf tiles, hierarchy portals into inner tiles, across tiles only
//! where CK links them (`lod_links`). A door does not join cells: each coarse tile
//! whose cells it parts gets a copy of its gate portal, as retail's do. Within a
//! tile the coarse graph is a quotient of the leaf graph with merged portal
//! rects, and a shut door blocks it as it blocks the leaf cells.

use std::collections::{BTreeMap, BTreeSet};

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::error::{PrevisError, Result};
use crate::umbra_build::{ObjectRuns, bit_width, pack_box, quantize};
use crate::umbra_coarse::{CellPortal, cluster_cells};
use crate::umbra_query::{KdView, cell_bounds, cell_objects, list_run, lod_level, portal_quad, write_bits};
use crate::umbra_tome::{CellNode, Portal, Tile, Tome, Tree};

/// CK clusters a tile's leaf cells at a quarter of its size, the cube root of its volume (HOW_PREVIS_WORKS §11.2).
const CLUSTERS_PER_EDGE: f32 = 4.0;
/// CK clusters leaf cells at its smallest-occluder size.
const LEAF_CLUSTER: f32 = 128.0;

#[derive(Default)]
struct CoarseCell {
    lo: [f32; 3],
    hi: [f32; 3],
    objects: Vec<u32>,
    clusters: Vec<u32>,
}

/// Merged portal, keyed by `(source node, source cell, face, target node, target
/// cell, plane)`. Across tiles every leaf portal of a key lies on the shared
/// boundary and the plane field is 0. Inside a coarse tile it is the quantised
/// leaf plane: the runtime clips sight lines to the quad on its plane, so a
/// portal moved to another plane hides lines the leaf portal passes.
type PortalKey = (u32, u32, u32, u32, u32, u32);
type PortalQuad = (f32, [f32; 2], [f32; 2]);
pub(crate) type Rect = ([f32; 2], [f32; 2]);
type TileBox = ([f32; 3], [f32; 3]);
const OUTSIDE: u32 = u32::MAX;

fn portal_expand(lo: [f32; 3], hi: [f32; 3]) -> f32 {
    let extent = (0..3).map(|a| hi[a] - lo[a]).fold(0.0f32, f32::max) / 64.0;
    let mut expand = 16.0f32;
    while expand * 2.0 <= extent && expand < 256.0 {
        expand *= 2.0;
    }
    expand
}

/// CK's rects for the leaf portals one coarse link stands for (`0x18cb3f0`): the box around them all, or, where it is
/// worth it, one box per quadrant around a corner of theirs. Each extra rect must save more than `cost` of area. Of
/// more than 128 rects it only takes the box. A box covers every rect in it, so a merge never hides anything.
pub(crate) fn reduce_rects(rects: &[Rect], cost: f32) -> Vec<Rect> {
    const NOTHING: Rect = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
    let grow = |(lo, hi): Rect, r: &Rect| -> Rect { (std::array::from_fn(|k| lo[k].min(r.0[k])), std::array::from_fn(|k| hi[k].max(r.1[k]))) };
    let area = |r: &Rect| (r.1[0] - r.0[0]) * (r.1[1] - r.0[1]);
    let whole = rects.iter().fold(NOTHING, grow);
    if rects.len() == 1 || rects.len() > 128 {
        return vec![whole];
    }
    // Quantised planes put a tie on either side of the line; a tie keeps the fewer rects.
    let slack = cost * 0.01;
    // A split has two rects or more, which together cover the largest of `rects`.
    if area(&whole) - rects.iter().map(area).fold(0.0, f32::max) <= cost {
        return vec![whole];
    }
    let mut best = ([whole, NOTHING, NOTHING, NOTHING], 1);
    let mut best_price = area(&whole) + cost;
    for r in rects {
        for corner in [[r.0[0], r.0[1]], [r.0[0], r.1[1]], [r.1[0], r.0[1]], r.1] {
            let mut split = [NOTHING; 4];
            for r in rects {
                for (q, quadrant) in split.iter_mut().enumerate() {
                    let high = [q & 1 == 1, q & 2 == 2];
                    let lo: [f32; 2] = std::array::from_fn(|k| if high[k] { r.0[k].max(corner[k]) } else { r.0[k] });
                    let hi: [f32; 2] = std::array::from_fn(|k| if high[k] { r.1[k] } else { r.1[k].min(corner[k]) });
                    if lo[0] < hi[0] && lo[1] < hi[1] {
                        *quadrant = grow(*quadrant, &(lo, hi));
                    }
                }
            }
            let mut used = 0;
            for q in 0..4 {
                if split[q].0[0] < split[q].1[0] {
                    split[used] = split[q];
                    used += 1;
                }
            }
            let split_price = split[..used].iter().map(area).sum::<f32>() + cost * used as f32;
            if split_price < best_price - slack {
                (best, best_price) = ((split, used), split_price);
            }
        }
    }
    best.0[..best.1].to_vec()
}

fn encode_portal(key: &PortalKey, (plane, lo, hi): PortalQuad, box_lo: [f32; 3], box_hi: [f32; 3], leaf_target: bool) -> Portal {
    let &(_, _, face, target, target_cell, _) = key;
    let axis = (face >> 1) as usize;
    let rect = |k: usize| {
        let b = (axis + 1 + k) % 3;
        let (mut q0, mut q1) = (quantize(box_lo[b], box_hi[b], lo[k], false), quantize(box_lo[b], box_hi[b], hi[k], true));
        if q1 <= q0 {
            (q0, q1) = if q0 == u16::MAX { (q0 - 1, q0) } else { (q0, q0 + 1) };
        }
        (q0 as u32) << 16 | q1 as u32
    };
    let link = if target == OUTSIDE {
        face << 29 | 1 << 28 | Portal::NO_TARGET
    } else {
        face << 29 | u32::from(!leaf_target) << 26 | target
    };
    Portal {
        link,
        z: quantize(box_lo[axis], box_hi[axis], plane, face & 1 == 1),
        target_index: if target == OUTSIDE { 0 } else { target_cell as u16 },
        rect_a: rect(0),
        rect_b: rect(1),
    }
}

/// The links CK makes across one leaf portal on `axis` (`0x187e580`), as index pairs into `from` and `to`: the portal's
/// two leaf tiles, each followed by its tiled ancestors that hold only its own side. `above` is the next tiled ancestor
/// of both. It is exact on every link of 210 shipped tomes.
///
/// A coarse tile links to the largest tile whose side toward it lies inside its own and that is no larger than it, and
/// to that tile's ancestors. No link leads to a coarse tile much larger than the next one up on its own side, which
/// carries that sight line instead.
fn lod_links(from: &[TileBox], to: &[TileBox], above: Option<TileBox>, axis: usize) -> Vec<(usize, usize)> {
    let size = |b: &TileBox| lod_level(b.0, b.1, 1.0);
    let mut out = Vec::new();
    for (i, s) in from.iter().enumerate() {
        let inside = |t: &TileBox| (0..3).all(|a| a == axis || s.0[a] <= t.0[a] && t.1[a] <= s.1[a]);
        let first = if i == 0 { 0 } else { to[1..].iter().take_while(|t| inside(t) && size(t) <= size(s)).count() };
        let limit = from.get(i + 1).or(above.as_ref()).map_or(f32::INFINITY, |up| {
            size(up) + (0..3).map(|a| up.1[a] - up.0[a]).fold(0.0, f32::max)
        });
        out.extend((first..to.len()).take_while(|&j| j == 0 || size(&to[j]) <= limit).map(|j| (i, j)));
    }
    out
}

/// Which top-tree nodes (level order, root 0) get a tile: CK's LOD placement
/// (HOW_PREVIS_WORKS §11.1), bottom up over (count, cells, fresh). A node tries
/// a tile at count >= 5, or >= 2 while fresh, and keeps it with at most 2047
/// cells when fresh or when they are at most 0.7 of the cells below; a kept tile
/// then counts as one leaf of its own cells. The root never has one. `cells` is
/// a leaf's cell count, or an inner node's coarse cell count.
fn place_lod_tiles(n: usize, children: impl Fn(usize) -> Option<(usize, usize)>, cells: impl Fn(usize) -> u32) -> Vec<bool> {
    let mut tiled = vec![false; n];
    let mut state = vec![(0u32, 0u32, false); n];
    for node in (0..n).rev() {
        let Some((a, b)) = children(node) else {
            tiled[node] = true;
            state[node] = (1, cells(node), true);
            continue;
        };
        let (sa, sb) = (state[a], state[b]);
        let (mut count, mut below, mut fresh) = (sa.0 + sb.0, sa.1 + sb.1, sa.2 || sb.2);
        if node != 0 && (count >= 5 || count >= 2 && fresh) {
            let out = cells(node);
            if out <= 2047 && (fresh || out as f32 <= 0.7 * below as f32) {
                tiled[node] = true;
                (count, below) = (1, out);
            }
            fresh = false;
        }
        state[node] = (count, below, fresh);
    }
    tiled
}

pub fn add_hierarchy(tome: &mut Tome) -> Result<()> {
    let view_tree = tome.tree.clone();
    let kd = KdView::new(&view_tree)?;
    let n = kd.node_count as usize;
    if tome.tiles.len() != n || (0..n).any(|i| tome.tiles[i].is_some() != kd.is_leaf(i as u32)) {
        return Err(PrevisError::invalid("hierarchy tiles need a tome with exactly one tile per leaf"));
    }
    let (min, max) = (tome.tree_min, tome.tree_max);
    let mut boxes = vec![([0.0f32; 3], [0.0f32; 3]); n];
    kd.walk(min, max, |node, lo, hi, _| boxes[node as usize] = (*lo, *hi))?;
    let mut parent = vec![u32::MAX; n];
    for i in 0..n as u32 {
        if !kd.is_leaf(i) {
            let (a, b) = kd.children(i);
            parent[a as usize] = i;
            parent[b as usize] = i;
        }
    }
    let mut first_cell = vec![0u32; n + 1];
    for i in 0..n {
        first_cell[i + 1] = first_cell[i] + tome.tiles[i].as_ref().map_or(0, |t| t.num_cells() as u32);
    }
    let total = first_cell[n] as usize;
    let mut cell_leaf = vec![0u32; total];
    let mut cell_box = vec![([0.0f32; 3], [0.0f32; 3]); total];
    let mut cell_objs: Vec<Vec<u32>> = vec![Vec::new(); total];
    let mut cell_cluster = vec![0u32; total];
    for (i, tile) in tome.tiles.iter().enumerate() {
        let Some(tile) = tile else { continue };
        for c in 0..tile.num_cells() {
            let g = (first_cell[i] + c as u32) as usize;
            let (lo, hi) = cell_bounds(tile, c as u32).unwrap();
            cell_leaf[g] = i as u32;
            cell_box[g] = (lo, hi);
            cell_objects(tome, tile, c as u32, &mut cell_objs[g])
                .ok_or_else(|| PrevisError::invalid("leaf cell object runs are broken"))?;
            cell_cluster[g] = tile.cell_nodes.as_ref().unwrap()[c].cluster_index;
        }
    }
    let global = |node: u32, cell: u32| first_cell[node as usize] + cell;

    let mut leaves_below: Vec<Vec<u32>> = vec![Vec::new(); n];
    for i in (0..n as u32).filter(|&i| kd.is_leaf(i)) {
        let mut x = i;
        loop {
            leaves_below[x as usize].push(i);
            if parent[x as usize] == u32::MAX {
                break;
            }
            x = parent[x as usize];
        }
    }

    let mut members: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n];
    let mut coarse: Vec<Vec<CoarseCell>> = (0..n).map(|_| Vec::new()).collect();
    // The root never has a tile, so it needs no cells.
    let built: Vec<(usize, Vec<CoarseCell>, Vec<(u32, u32)>)> = (1..n)
        .into_par_iter()
        .filter(|&i| !kd.is_leaf(i as u32))
        .map(|node| {
            let (lo, hi) = boxes[node];
            let cells: Vec<u32> = leaves_below[node]
                .iter()
                .flat_map(|&leaf| first_cell[leaf as usize]..first_cell[leaf as usize + 1])
                .collect();
            let local: FxHashMap<u32, u32> = cells.iter().enumerate().map(|(k, &g)| (g, k as u32)).collect();
            let portals: Vec<Vec<CellPortal>> = cells
                .iter()
                .map(|&g| {
                    let leaf = cell_leaf[g as usize];
                    let tile = tome.tiles[leaf as usize].as_ref().unwrap();
                    let cell = &tile.cell_nodes.as_ref().unwrap()[(g - first_cell[leaf as usize]) as usize];
                    tile.portals.as_deref().unwrap_or(&[])[cell.portal_index as usize..(cell.portal_index + cell.portal_count) as usize]
                        .iter()
                        .filter(|p| !p.is_hierarchy() && !p.is_user())
                        .map(|p| {
                            let (plane, rect_lo, rect_hi) = portal_quad(&tile.tree_min, &tile.tree_max, p);
                            let inside = || local.get(&global(p.target(), p.target_index as u32)).copied();
                            // Whole units, so that tiles of different quantisation agree on a plane.
                            CellPortal {
                                target: if p.is_outside() { None } else { inside() },
                                face: p.face() as u8,
                                plane: plane.round(),
                                rect: (rect_lo.map(f32::round), rect_hi.map(f32::round)),
                            }
                        })
                        .collect()
                })
                .collect();
            let cluster = cluster_cells(lo, hi, lod_level(lo, hi, 1.0) / CLUSTERS_PER_EDGE, &portals);
            let count = cluster.iter().max().map_or(0, |&m| m as usize + 1);
            let mut list: Vec<CoarseCell> = (0..count)
                .map(|_| CoarseCell { lo: [f32::INFINITY; 3], hi: [f32::NEG_INFINITY; 3], ..CoarseCell::default() })
                .collect();
            for (&g, &index) in cells.iter().zip(&cluster) {
                let c = &mut list[index as usize];
                let (clo, chi) = cell_box[g as usize];
                for a in 0..3 {
                    c.lo[a] = c.lo[a].min(clo[a]).max(lo[a]);
                    c.hi[a] = c.hi[a].max(chi[a]).min(hi[a]);
                }
                c.objects.extend_from_slice(&cell_objs[g as usize]);
                c.clusters.push(cell_cluster[g as usize]);
            }
            for c in &mut list {
                c.objects.sort_unstable();
                c.objects.dedup();
                c.clusters.sort_unstable();
                c.clusters.dedup();
            }
            (node, list, cells.into_iter().zip(cluster).collect())
        })
        .collect();
    for (node, list, cells) in built {
        (coarse[node], members[node]) = (list, cells);
    }

    let tiled = place_lod_tiles(
        n,
        |i| (!kd.is_leaf(i as u32)).then(|| kd.children(i as u32)).map(|(a, b)| (a as usize, b as usize)),
        |i| if kd.is_leaf(i as u32) { first_cell[i + 1] - first_cell[i] } else { coarse[i].len() as u32 },
    );
    let chain = |leaf: u32| {
        let mut out = vec![leaf];
        let mut x = leaf;
        while parent[x as usize] != u32::MAX {
            x = parent[x as usize];
            if tiled[x as usize] {
                out.push(x);
            }
        }
        out
    };
    // Coarse cell of each leaf cell in every tiled ancestor, nearest first (parents precede children in level
    // order, so walking nodes backwards fills each chain).
    let mut up: Vec<Vec<u32>> = vec![Vec::new(); total];
    for node in (0..n).rev().filter(|&i| tiled[i] && !kd.is_leaf(i as u32)) {
        for &(g, index) in &members[node] {
            up[g as usize].push(index);
        }
    }
    let cell_at = |g: u32, level: usize| {
        if level == 0 { g - first_cell[cell_leaf[g as usize] as usize] } else { up[g as usize][level - 1] }
    };

    let mut rects: BTreeMap<PortalKey, Vec<PortalQuad>> = BTreeMap::new();
    // (coarse tile, cell, target cell, gate index range, gate vertex range).
    let mut gates: BTreeSet<(u32, u32, u32, u32, u32)> = BTreeSet::new();
    for (leaf_a, tile) in tome.tiles.iter().enumerate() {
        let Some(tile) = tile else { continue };
        let chain_a = chain(leaf_a as u32);
        for (c, cell) in tile.cell_nodes.iter().flatten().enumerate() {
            let a = global(leaf_a as u32, c as u32);
            for p in &tile.portals.as_deref().unwrap_or(&[])[cell.portal_index as usize..(cell.portal_index + cell.portal_count) as usize] {
                if p.is_hierarchy() {
                    continue;
                }
                if p.is_user() {
                    if p.target() != leaf_a as u32 {
                        return Err(PrevisError::invalid("gate portal into another tile"));
                    }
                    let b = global(leaf_a as u32, p.target_index as u32);
                    for (level, &s) in chain_a.iter().enumerate().skip(1) {
                        let (ca, cb) = (cell_at(a, level), cell_at(b, level));
                        if ca != cb {
                            gates.insert((s, ca, cb, p.rect_a, p.rect_b));
                        }
                    }
                    continue;
                }
                let quad = portal_quad(&tile.tree_min, &tile.tree_max, p);
                let face = p.face();
                let axis = (face >> 1) as usize;
                if p.is_outside() {
                    for (level, &s) in chain_a.iter().enumerate().skip(1) {
                        let (slo, shi) = boxes[s as usize];
                        let on_boundary = if face & 1 == 1 { shi[axis] == max[axis] } else { slo[axis] == min[axis] };
                        if on_boundary {
                            rects.entry((s, cell_at(a, level), face, OUTSIDE, 0, 0)).or_default().push(quad);
                        }
                    }
                    continue;
                }
                let b = global(p.target(), p.target_index as u32);
                let chain_b = chain(p.target());
                let common = chain_a.iter().rev().zip(chain_b.iter().rev()).take_while(|(x, y)| x == y).count();
                let (ka, kb) = (chain_a.len() - common, chain_b.len() - common);
                for level in ka.max(1)..chain_a.len() {
                    let (ca, cb) = (cell_at(a, level), up[b as usize][level - ka + kb - 1]);
                    if ca != cb {
                        let s = chain_a[level];
                        let (slo, shi) = boxes[s as usize];
                        let plane = quantize(slo[axis], shi[axis], quad.0, face & 1 == 1) as u32;
                        rects.entry((s, ca, face, s, cb, plane)).or_default().push(quad);
                    }
                }
                let above = chain_a.get(ka).map(|&t| boxes[t as usize]);
                let side = |chain: &[u32]| chain.iter().map(|&t| boxes[t as usize]).collect::<Vec<_>>();
                for (i, j) in lod_links(&side(&chain_a[..ka]), &side(&chain_b[..kb]), above, axis) {
                    if i + j > 0 {
                        rects.entry((chain_a[i], cell_at(a, i), face, chain_b[j], cell_at(b, j), 0)).or_default().push(quad);
                    }
                }
            }
        }
    }
    let mut outgoing: FxHashMap<(u32, u32), Vec<Portal>> = FxHashMap::default();
    for (key, quads) in &rects {
        let (slo, shi) = boxes[key.0 as usize];
        let leaf_target = key.3 != OUTSIDE && kd.is_leaf(key.3);
        let out = outgoing.entry((key.0, key.1)).or_default();
        // CK's cost per extra rect: the square of the size it clusters at, half of it inside a tile.
        let p = if kd.is_leaf(key.0) { LEAF_CLUSTER } else { lod_level(slo, shi, 1.0) / CLUSTERS_PER_EDGE };
        let cost = if key.0 == key.3 { 0.5 * p * p } else { p * p };
        let flat: Vec<Rect> = quads.iter().map(|&(_, lo, hi)| (lo, hi)).collect();
        out.extend(reduce_rects(&flat, cost).into_iter().map(|(lo, hi)| encode_portal(key, (quads[0].0, lo, hi), slo, shi, leaf_target)));
    }
    // Retail coarse gate portals: hierarchy bit, face 0, z 0, a target in the same tile.
    for &(s, ca, cb, rect_a, rect_b) in &gates {
        outgoing
            .entry((s, ca))
            .or_default()
            .push(Portal { link: 1 << 27 | 1 << 26 | s, z: 0, target_index: cb as u16, rect_a, rect_b });
    }

    let (ew, cw) = (tome.list_widths & 31, tome.list_widths >> 5 & 31);
    let entries = tome.object_lists.as_ref().map_or_else(Vec::new, |list| (0..list.count).map(|i| list_run(list, i, ew, cw)).collect());
    let mut object_runs = ObjectRuns::preloaded(entries);
    let mut cluster_runs = ObjectRuns::default();

    let lods = tome.tile_lod_levels.get_or_insert_with(|| vec![(-1.0f32).to_bits(); n]);
    for node in 0..n {
        let Some(tile) = tome.tiles[node].as_mut() else {
            if !tiled[node] {
                continue;
            }
            let (lo, hi) = boxes[node];
            let mut cell_nodes = Vec::with_capacity(coarse[node].len());
            let mut portals = Vec::new();
            for (k, c) in coarse[node].iter().enumerate() {
                let (object_index, object_count) = object_runs.add(&c.objects);
                let (cluster_index, cluster_count) = if c.clusters.len() == 1 { (c.clusters[0], 0) } else { cluster_runs.add(&c.clusters) };
                let own = outgoing.remove(&(node as u32, k as u32)).unwrap_or_default();
                cell_nodes.push(CellNode {
                    portal_index: portals.len() as u32,
                    portal_count: own.len() as u32,
                    object_index,
                    object_count,
                    cluster_index,
                    cluster_count,
                    bounds: pack_box(lo, hi, c.lo, c.hi),
                });
                portals.extend(own);
            }
            lods[node] = lod_level(lo, hi, 512.0).to_bits();
            tome.tiles[node] = Some(Tile {
                tree_min: lo,
                tree_max: hi,
                tree: Tree::default(),
                flags: 0,
                portal_expand: portal_expand(lo, hi),
                num_clusters: 0,
                cell_nodes: (!cell_nodes.is_empty()).then_some(cell_nodes),
                portals: (!portals.is_empty()).then_some(portals),
                ..Tile::default()
            });
            continue;
        };
        let old = tile.portals.take().unwrap_or_default();
        let mut portals = Vec::with_capacity(old.len());
        for (k, cell) in tile.cell_nodes.iter_mut().flatten().enumerate() {
            let start = portals.len() as u32;
            portals.extend_from_slice(&old[cell.portal_index as usize..(cell.portal_index + cell.portal_count) as usize]);
            portals.extend(outgoing.remove(&(node as u32, k as u32)).unwrap_or_default());
            cell.portal_index = start;
            cell.portal_count = portals.len() as u32 - start;
        }
        tile.portals = (!portals.is_empty()).then_some(portals);
    }
    let (object_lists, object_widths) = object_runs.finish(tome.num_objects);
    let (cluster_lists, cluster_widths) = cluster_runs.finish(tome.num_clusters() as u32);
    tome.object_lists = object_lists;
    tome.cluster_lists = cluster_lists;
    tome.list_widths = object_widths | cluster_widths << 10;

    let mut starts = vec![0u32];
    for tile in &tome.tiles {
        starts.push(starts.last().unwrap() + tile.as_ref().map_or(0, |t| t.num_cells() as u32));
    }
    tome.cell_starts = Some(starts);

    let leaves: Vec<u32> = (0..n as u32).filter(|&i| kd.is_leaf(i)).collect();
    for (&leaf, m) in leaves.iter().zip(tome.leaf_matches.iter_mut()) {
        if m.packed & 7 == 0 {
            continue;
        }
        let depth = chain(leaf).len() - 1;
        let cells = first_cell[leaf as usize]..first_cell[leaf as usize + 1];
        let widest = cells.clone().flat_map(|g| up[g as usize].iter().copied()).max().unwrap_or(0);
        m.bits_b = depth as u32;
        m.bits_a = bit_width(widest) * u32::from(widest > 0);
        m.cell_map = (m.bits_a > 0 && !cells.is_empty()).then(|| {
            let mut words = vec![0u32; (cells.len() * depth * m.bits_a as usize).div_ceil(32)];
            for (c, g) in cells.enumerate() {
                for (level, &v) in up[g as usize].iter().enumerate() {
                    write_bits(&mut words, (c * depth + level) * m.bits_a as usize, m.bits_a, v);
                }
            }
            words
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::umbra_build::{Object, build_conservative};
    use crate::umbra_query::visible_objects;
    use crate::umbra_tome::{parse, write};
    use crate::umbra_validate::validate;

    /// Every leaf portal joining two coarse cells of an inner tile has a coarse
    /// portal on its own plane whose rect contains it: the runtime clips sight
    /// lines to the portal quad, so a portal moved to another plane hides what
    /// the leaf portal shows. Coarse cells are found by box, so any containing
    /// cell counts. Returns how many leaf portals were checked.
    pub(crate) fn assert_coarse_portals_keep_leaf_planes(tome: &Tome) -> usize {
        let kd = KdView::new(&tome.tree).unwrap();
        let mut boxes = vec![([0.0f32; 3], [0.0f32; 3]); kd.node_count as usize];
        kd.walk(tome.tree_min, tome.tree_max, |node, lo, hi, _| boxes[node as usize] = (*lo, *hi)).unwrap();
        let inside = |(lo, hi): ([f32; 3], [f32; 3]), (olo, ohi): ([f32; 3], [f32; 3]), s: [f32; 3]| {
            (0..3).all(|a| olo[a] <= lo[a] + s[a] && hi[a] <= ohi[a] + s[a])
        };
        let mut checked = 0;
        for tile in tome.tiles.iter().flatten().filter(|t| t.is_leaf()) {
            for (c, node) in tile.cell_nodes.iter().flatten().enumerate() {
                let a = cell_bounds(tile, c as u32).unwrap();
                for p in &tile.portals.as_deref().unwrap_or(&[])[node.portal_index as usize..(node.portal_index + node.portal_count) as usize] {
                    if p.is_outside() || p.is_user() || p.is_hierarchy() {
                        continue;
                    }
                    let target = tome.tiles[p.target() as usize].as_ref().unwrap();
                    let b = cell_bounds(target, p.target_index as u32).unwrap();
                    let (plane, lo, hi) = portal_quad(&tile.tree_min, &tile.tree_max, p);
                    let axis = (p.face() >> 1) as usize;
                    for (s, coarse) in tome.tiles.iter().enumerate().filter_map(|(s, t)| t.as_ref().filter(|t| !t.is_leaf()).map(|t| (s, t))) {
                        let (slo, shi) = boxes[s];
                        if !inside(a, (slo, shi), [1.0; 3]) || !inside(b, (slo, shi), [1.0; 3]) {
                            continue;
                        }
                        let step: [f32; 3] = std::array::from_fn(|k| (shi[k] - slo[k]) / 65535.0 * 2.0 + 0.01);
                        let holders = |cell: ([f32; 3], [f32; 3])| -> Vec<u32> {
                            (0..coarse.num_cells() as u32).filter(|&k| inside(cell, cell_bounds(coarse, k).unwrap(), step)).collect()
                        };
                        let (from, to) = (holders(a), holders(b));
                        if from.iter().any(|k| to.contains(k)) {
                            continue;
                        }
                        checked += 1;
                        let kept = from.iter().any(|&k| {
                            let n = &coarse.cell_nodes.as_ref().unwrap()[k as usize];
                            coarse.portals.as_deref().unwrap_or(&[])[n.portal_index as usize..(n.portal_index + n.portal_count) as usize].iter().any(|q| {
                                let (qplane, qlo, qhi) = portal_quad(&coarse.tree_min, &coarse.tree_max, q);
                                q.face() == p.face()
                                    && q.target() as usize == s
                                    && to.contains(&(q.target_index as u32))
                                    && (qplane - plane).abs() <= step[axis]
                                    && (0..2).all(|k| qlo[k] <= lo[k] + step[(axis + 1 + k) % 3] && hi[k] <= qhi[k] + step[(axis + 1 + k) % 3])
                            })
                        });
                        assert!(kept, "leaf portal face {} plane {plane} {lo:?}..{hi:?} has no coarse portal on its plane in tile {s}", p.face());
                    }
                }
            }
        }
        checked
    }

    #[test]
    fn lod_tiles_follow_the_count_fresh_and_share_rule() {
        // Level order: 0 root (1, 2), 1 (3, 4), 3 (5, 6), 4 (7, 8), 7 (9, 10); the rest are leaves of 10 cells.
        let kids = |i: usize| match i {
            0 => Some((1, 2)),
            1 => Some((3, 4)),
            3 => Some((5, 6)),
            4 => Some((7, 8)),
            7 => Some((9, 10)),
            _ => None,
        };
        let place = |out: [u32; 5]| {
            let cells = |i: usize| match i {
                0 => out[0],
                1 => out[1],
                3 => out[2],
                4 => out[3],
                7 => out[4],
                _ => 10,
            };
            let tiled = place_lod_tiles(11, kids, cells);
            (0..11).filter(|&i| kids(i).is_some() && tiled[i]).collect::<Vec<_>>()
        };
        // Nodes 3, 7 and 4 try and fail (over 2047 cells). Node 1 then holds five
        // leaves, no longer fresh, and keeps a tile only at 0.7 of its 50 cells.
        assert_eq!(place([1, 35, 3000, 2200, 2500]), vec![1]);
        assert_eq!(place([1, 36, 3000, 2200, 2500]), Vec::<usize>::new());
        // Fresh, node 4 keeps 29 of its 30 cells; node 1 then counts 3, not fresh, and tries nothing.
        assert_eq!(place([1, 1, 3000, 29, 2500]), vec![4]);
    }

    #[test]
    fn coarse_links_go_to_the_largest_tile_that_fits_the_side() {
        let cube = |x: f32, y: f32, edge: f32| ([x, y, 0.0], [x + edge, y + edge, edge]);
        // Source: a 512 leaf in a 1024 tile, left of x = 0. Target: a 512 leaf in a 1024 tile, right of it.
        let from = [cube(-512.0, 0.0, 512.0), cube(-1024.0, 0.0, 1024.0)];
        let beside = [cube(0.0, 0.0, 512.0), cube(0.0, 0.0, 1024.0)];
        assert_eq!(lod_links(&from, &beside, None, 0), [(0, 0), (0, 1), (1, 1)], "the coarse tile links past the leaf");
        let shifted = [cube(0.0, 0.0, 512.0), cube(0.0, -512.0, 1024.0)];
        assert_eq!(lod_links(&from, &shifted, None, 0), [(0, 0), (0, 1), (1, 0), (1, 1)], "a tile past its side does not stand in for the leaf");
        assert_eq!(lod_links(&from, &beside[..1], None, 0), [(0, 0), (1, 0)], "nor does a missing one");
        let far = [cube(0.0, 0.0, 512.0), cube(0.0, 0.0, 8192.0)];
        assert_eq!(lod_links(&from[..1], &far, Some(cube(-1024.0, 0.0, 1024.0)), 0), [(0, 0)]);
        assert_eq!(lod_links(&from[..1], &far, None, 0), [(0, 0), (0, 1)], "with no tile above, nothing else carries the line");
    }

    #[test]
    fn coarse_portal_rects_split_only_where_a_gap_is_worth_a_portal() {
        let (left, right) = (([0.0, 0.0], [64.0, 256.0]), ([256.0, 0.0], [320.0, 256.0]));
        let gap = 192.0 * 256.0;
        assert_eq!(reduce_rects(&[left, right], gap), vec![([0.0, 0.0], [320.0, 256.0])]);
        let mut split = reduce_rects(&[left, right], gap * 0.9);
        split.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
        assert_eq!(split, vec![left, right]);
    }

    #[test]
    fn hierarchy_tiles_validate_and_keep_leaf_visibility() {
        let objects = [
            Object { user_id: 0xFD00_0000, min: [10.0, 10.0, 0.0], max: [100.0, 50.0, 30.0] },
            Object { user_id: 0xFD00_0001, min: [900.0, 1400.0, 0.0], max: [1000.0, 1500.0, 200.0] },
            Object { user_id: 0x0100_0801, min: [-128.0, 0.0, 0.0], max: [0.0, 128.0, 64.0] },
        ];
        let mut tome = build_conservative([-128.0, -256.0, -128.0], [1152.0, 1536.0, 640.0], &objects).unwrap();
        let points = [[0.0, 0.0, 0.0], [1100.0, 1500.0, 600.0], [500.0, -200.0, 300.0]];
        let before: Vec<_> = points.iter().map(|&p| visible_objects(&tome, p).unwrap()).collect();
        add_hierarchy(&mut tome).unwrap();
        validate(&tome).unwrap();
        let bytes = write(&tome);
        let parsed = parse(&bytes).unwrap();
        assert_eq!(write(&parsed), bytes);
        validate(&parsed).unwrap();
        let kd = KdView::new(&parsed.tree).unwrap();
        assert!(parsed.tiles[0].is_none(), "the root never has a tile");
        for (i, tile) in parsed.tiles.iter().enumerate() {
            let lod = f32::from_bits(parsed.tile_lod_levels.as_ref().unwrap()[i]);
            match tile {
                Some(tile) => assert!(tile.is_leaf() == kd.is_leaf(i as u32) && lod > 0.0),
                None => assert!(!kd.is_leaf(i as u32) && lod == -1.0),
            }
        }
        let after: Vec<_> = points.iter().map(|&p| visible_objects(&parsed, p).unwrap()).collect();
        assert_eq!(after, before);
    }

    /// [`reduce_rects`] with every quadrant's clipped rects listed and no early way out.
    fn reduce_rects_listed(rects: &[Rect], cost: f32) -> Vec<Rect> {
        let bounds = |list: &[Rect]| {
            list.iter().fold(([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]), |(lo, hi), r| {
                (std::array::from_fn(|k| lo[k].min(r.0[k])), std::array::from_fn(|k| hi[k].max(r.1[k])))
            })
        };
        let price = |list: &[Rect]| list.iter().map(|r| (r.1[0] - r.0[0]) * (r.1[1] - r.0[1])).sum::<f32>() + cost * list.len() as f32;
        let mut best = vec![bounds(rects)];
        for r in rects {
            for corner in [[r.0[0], r.0[1]], [r.0[0], r.1[1]], [r.1[0], r.0[1]], r.1] {
                let split: Vec<Rect> = (0..4)
                    .filter_map(|q| {
                        let side = |k: usize| if q >> k & 1 == 1 { (corner[k], f32::INFINITY) } else { (f32::NEG_INFINITY, corner[k]) };
                        let clipped: Vec<Rect> = rects
                            .iter()
                            .map(|r| (std::array::from_fn(|k| r.0[k].max(side(k).0)), std::array::from_fn(|k| r.1[k].min(side(k).1))))
                            .filter(|(lo, hi): &Rect| lo[0] < hi[0] && lo[1] < hi[1])
                            .collect();
                        (!clipped.is_empty()).then(|| bounds(&clipped))
                    })
                    .collect();
                if price(&split) < price(&best) - cost * 0.01 {
                    best = split;
                }
            }
        }
        best
    }

    #[test]
    fn reduced_rects_match_the_listed_search() {
        let mut state = 3u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) % below
        };
        let mut split = 0;
        for round in 0..400 {
            let rects: Vec<Rect> = (0..1 + random(12))
                .map(|_| {
                    let lo = [random(64) as f32 * 16.0, random(64) as f32 * 16.0];
                    (lo, [lo[0] + (1 + random(24)) as f32 * 16.0, lo[1] + (1 + random(24)) as f32 * 16.0])
                })
                .collect();
            let cost = [512.0, 8192.0, 131_072.0, 524_288.0][round % 4];
            let reduced = reduce_rects(&rects, cost);
            assert_eq!(reduced, reduce_rects_listed(&rects, cost), "{rects:?} at {cost}");
            split += usize::from(reduced.len() > 1);
        }
        assert!((50..350).contains(&split), "{split} of 400 split");
    }
}
