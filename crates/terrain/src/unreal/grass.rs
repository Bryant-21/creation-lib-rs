use super::{Affine, compose};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_CANDIDATES: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshBinding {
    pub grass_type: String,
    pub variety_index: usize,
    pub model: String,
    pub mesh_scale: [f32; 3],
}

pub fn validate_bindings(bindings: &[MeshBinding]) -> Result<(), String> {
    let mut identities = std::collections::BTreeSet::new();
    for binding in bindings {
        if binding.grass_type.is_empty() || !identities.insert((&binding.grass_type, binding.variety_index))
            || binding.model.contains(['\\', ':', '\0']) || !binding.model.to_ascii_lowercase().ends_with(".nif")
            || binding.model.split('/').any(|p| p.is_empty() || p == "." || p == "..")
            || binding.mesh_scale.iter().any(|v| !v.is_finite() || v.abs() < 1e-6) {
            return Err("Invalid or duplicate Unreal grass mesh binding".into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Deserialize)]
struct Range {
    #[serde(rename = "Min")]
    min: f32,
    #[serde(rename = "Max")]
    max: f32,
}

#[derive(Clone, Copy, Deserialize)]
struct Vector {
    #[serde(rename = "X")]
    x: f64,
    #[serde(rename = "Y")]
    y: f64,
    #[serde(rename = "Z")]
    z: f64,
}

#[derive(Deserialize)]
struct Frame {
    component_name: String,
    proxy_root_draw_scale: Vector,
    proxy_root_to_unreal_no_scaling: Affine,
    landscape_section_offset: Point,
}

#[derive(Deserialize)]
struct Point {
    #[serde(rename = "X")]
    x: i32,
    #[serde(rename = "Y")]
    y: i32,
}

struct Random(u32);
impl Random {
    fn fraction(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(196314165).wrapping_add(907633515);
        f32::from_bits(0x3f800000 | (self.0 >> 9)) - 1.0
    }
}

fn seed(name: &str) -> u32 {
    let mut crc = !0u32;
    for byte in name.bytes().flat_map(|b| [b, 0, 0, 0]) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    let crc = !crc;
    if crc == 0 { 1 } else { crc }
}

fn halton(mut index: u32, base: u32) -> f32 {
    let mut result = 0.0f32;
    let mut fraction = 1.0f32;
    while index > 0 {
        fraction /= base as f32;
        result += fraction * (index % base) as f32;
        index /= base;
    }
    result
}

fn boolean(value: &Value, key: &str, default: bool) -> Result<bool, String> {
    match value.get(key) {
        None => Ok(default),
        Some(v) => v.as_bool().ok_or_else(|| format!("Invalid grass {key}")),
    }
}

fn number(value: &Value, key: &str, default: f32) -> Result<f32, String> {
    let v = match value.get(key) {
        None => default,
        Some(v) => v.as_f64().ok_or_else(|| format!("Invalid grass {key}"))? as f32,
    };
    if !v.is_finite() { return Err(format!("Non-finite grass {key}")); }
    Ok(v)
}

fn platform(value: &Value, key: &str, default: f32) -> Result<f32, String> {
    let Some(property) = value.get(key) else { return Ok(default) };
    if property["bCooked"] != true { return Err(format!("Grass {key} requires a cooked platform value")); }
    number(property, if property.get("Value").is_some() { "Value" } else { "Default" }, default)
}

pub fn active_density(variety: &Value) -> Result<f32, String> {
    let density = platform(variety, "GrassDensity", 400.0)?;
    let cull = platform(variety, "EndCullDistance", 10000.0)?;
    Ok(if variety["GrassMesh"].is_null() || cull <= 0.0 { 0.0 } else { density.max(0.0) })
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] { std::array::from_fn(|i| a[i] - b[i]) }
fn normal(a: [f64; 3]) -> [f64; 3] {
    let square = a.iter().map(|v| v * v).sum::<f64>();
    if square < 1e-8 { [0.0; 3] } else { a.map(|v| v / square.sqrt()) }
}

pub struct GrassGrid<'a> {
    pub component: &'a Value,
    pub heights: &'a [u16],
    pub weights: &'a [u8],
}

struct Grid<'a> {
    heights: &'a [u16],
    weights: &'a [u8],
    quads: usize,
    section: [i32; 2],
    frame: Frame,
}

impl Grid<'_> {
    fn sample(&self, location: [f64; 2]) -> ([f64; 3], f32, [f64; 3]) {
        let scale = self.frame.proxy_root_draw_scale;
        let x = (location[0] / scale.x - f64::from(self.section[0])) as f32;
        let y = (location[1] / scale.y - f64::from(self.section[1])) as f32;
        let xs = [x.floor(), x.ceil()];
        let ys = [y.floor(), y.ceil()];
        let indices = [0, 1, 2, 3].map(|i| xs[i % 2].clamp(0.0, self.quads as f32) as usize
            + ys[i / 2].clamp(0.0, self.quads as f32) as usize * (self.quads + 1));
        let heights = indices.map(|i| (f32::from(self.heights[i]) - 32768.0) / 128.0);
        let weights = indices.map(|i| f32::from(self.weights[i]) / 255.0);
        let lerp = |a: f32, b: f32, t: f32| a + t * (b - a);
        let sample = |v: [f32; 4]| lerp(lerp(v[0], v[1], x.fract()), lerp(v[2], v[3], x.fract()), y.fract());
        let point = |i: usize| [f64::from(xs[i % 2]), f64::from(ys[i / 2]), f64::from(heights[i])];
        let n = if x.fract() > y.fract() { cross(sub(point(3), point(1)), sub(point(0), point(1))) }
            else { cross(sub(point(0), point(2)), sub(point(3), point(2))) };
        ([location[0] - scale.x * f64::from(self.frame.landscape_section_offset.x),
            location[1] - scale.y * f64::from(self.frame.landscape_section_offset.y), scale.z * f64::from(sample(heights))],
            sample(weights), normal(n))
    }
}

struct Variety {
    grid: bool,
    jitter: f32,
    rotate: bool,
    align: bool,
    scaling: String,
    ranges: [Range; 3],
}

impl Variety {
    fn read(value: &Value) -> Result<Self, String> {
        if value.get("GrassControlPoints").is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty())) {
            return Err("Custom grass footprint control points require a source-specific placement adapter".into());
        }
        let ranges = ["ScaleX", "ScaleY", "ScaleZ"].map(|name| {
            value.get(name).map_or(Ok(Range { min: 1.0, max: 1.0 }), |v| serde_json::from_value(v.clone()).map_err(|e| e.to_string()))
        });
        let [x, y, z] = ranges;
        let ranges = [x?, y?, z?];
        if ranges.iter().any(|r| !r.min.is_finite() || !r.max.is_finite() || r.min <= 0.0 || r.max < r.min) {
            return Err("Grass scale ranges must be finite, positive and ordered".into());
        }
        let scaling = value.get("Scaling").map_or(Some("EGrassScaling::Uniform"), Value::as_str).ok_or("Invalid grass scaling")?;
        if !matches!(scaling, "EGrassScaling::Uniform" | "EGrassScaling::Free" | "EGrassScaling::LockXY") {
            return Err(format!("Unsupported grass scaling: {scaling}"));
        }
        Ok(Self { grid: boolean(value, "bUseGrid", true)?, jitter: number(value, "PlacementJitter", 1.0)?.clamp(0.0, 0.99),
            rotate: boolean(value, "RandomRotation", true)?, align: boolean(value, "AlignToSurface", true)?, scaling: scaling.into(), ranges })
    }

    fn transform(&self, rng: &mut Random, position: [f64; 3], n: [f64; 3], root: Affine) -> Affine {
        let used: &[usize] = match self.scaling.as_str() { "EGrassScaling::Uniform" => &[0], "EGrassScaling::Free" => &[0, 1, 2], _ => &[0, 2] };
        let random = used.iter().any(|&i| self.ranges[i].max > self.ranges[i].min);
        let mut scale = [1.0; 3];
        for &i in used {
            let r = self.ranges[i];
            scale[i] = f64::from(if random { r.min + (r.max - r.min) * rng.fraction() } else { r.min });
        }
        if used.len() != 3 { scale[1] = scale[0]; }
        if used.len() == 1 { scale[2] = scale[0]; }
        let yaw = if self.rotate { rng.fraction() * 360.0 } else { 0.0 };
        let (sin, cos) = f64::from(yaw).to_radians().sin_cos();
        let mut transform = [[cos * scale[0], -sin * scale[1], 0.0, 0.0], [sin * scale[0], cos * scale[1], 0.0, 0.0], [0.0, 0.0, scale[2], 0.0]];
        if self.align && n != [0.0; 3] {
            let z = n.map(|v| v * n[2].signum());
            let x = normal(cross([0.0, -1.0, 0.0], z));
            let y = cross(z, x);
            transform = compose(std::array::from_fn(|r| [x[r], y[r], z[r], 0.0]), transform);
        }
        for r in 0..3 { transform[r][3] = position[r]; }
        compose(root, transform)
    }
}

/// Reconstructs UE 5.3 placement using cooked platform density, density scale 1 and 65,536 instances per subsection.
pub fn generate(grid: GrassGrid<'_>, grass_type: &str, varieties: &[Value]) -> Result<Vec<Vec<Affine>>, String> {
    let frame: Frame = serde_json::from_value(grid.component["grass_placement"].clone()).map_err(|e| format!("Invalid grass placement frame: {e}"))?;
    let quads = grid.component["size_quads"].as_u64().filter(|&q| (1..=2048).contains(&q)).ok_or("Invalid grass grid size")? as usize;
    let section: [i32; 2] = serde_json::from_value(grid.component["section_base"].clone()).map_err(|e| e.to_string())?;
    if grid.heights.len() != (quads + 1).pow(2) || grid.weights.len() != grid.heights.len() {
        return Err("Grass heights and weights must match the component grid".into());
    }
    let scale = frame.proxy_root_draw_scale;
    if [scale.x, scale.y, scale.z].iter().any(|v| !v.is_finite() || v.abs() < 1e-12)
        || frame.proxy_root_to_unreal_no_scaling.iter().flatten().any(|v| !v.is_finite())
        || frame.component_name.is_empty() || !frame.component_name.is_ascii() || !grass_type.is_ascii() {
        return Err("Unsupported grass placement frame or seed name".into());
    }
    for r in 0..3 {
        for c in 0..3 {
            let dot: f64 = (0..3).map(|i| frame.proxy_root_to_unreal_no_scaling[r][i] * frame.proxy_root_to_unreal_no_scaling[c][i]).sum();
            if (dot - if r == c { 1.0 } else { 0.0 }).abs() > 1e-5 {
                return Err("Grass proxy frame must preserve an orthonormal rotation".into());
            }
        }
    }
    let grass_name = grass_type.rsplit('.').next().unwrap_or(grass_type).rsplit('/').next().unwrap_or(grass_type);
    let grid = Grid { heights: grid.heights, weights: grid.weights, quads, section, frame };
    let mut result = Vec::new();
    let mut halton_base = 1u32;
    let mut total = 0usize;
    for (variety_index, value) in varieties.iter().enumerate() {
        let mut transforms = Vec::new();
        let density = active_density(value)?;
        if density <= 0.0 || !grid.weights.iter().any(|&v| v != 0) {
            result.push(transforms);
            continue;
        }
        let variety = Variety::read(value)?;
        let extent = [scale.x * quads as f64, scale.y * quads as f64];
        let root_count = (extent[0] * extent[1] * f64::from(density) / 1000.0 / 1000.0).abs().sqrt().ceil();
        if !root_count.is_finite() || root_count > MAX_CANDIDATES.isqrt() as f64 {
            return Err("Grass candidate count exceeds component limit".into());
        }
        let subdivisions = (root_count / 256.0).ceil().clamp(1.0, 16.0) as usize;
        let count = root_count as usize / subdivisions;
        total = total.checked_add((count * subdivisions).pow(2)).ok_or("Grass candidate count overflow")?;
        if total > MAX_CANDIDATES { return Err("Grass candidate count exceeds component limit".into()); }
        if count == 0 { result.push(transforms); continue; }
        let div = 1.0 / count as f32;
        for sx in 0..subdivisions {
            for sy in 0..subdivisions {
                let extent = extent.map(|v| v / subdivisions as f64);
                let origin = [scale.x * f64::from(section[0]) + extent[0] * sx as f64,
                    scale.y * f64::from(section[1]) + extent[1] * sy as f64];
                let name = format!("{}{}{} {} {}", grass_name.to_ascii_lowercase(), grid.frame.component_name.to_ascii_lowercase(), sx, sy, variety_index);
                let mut rng = Random(seed(&name));
                if variety.grid {
                    let jitter = extent.map(|v| v * f64::from(variety.jitter * div * 0.5));
                    let mut points = Vec::with_capacity(count * count);
                    for x in 0..count {
                        for y in 0..count {
                            let random = [rng.fraction(), rng.fraction()];
                            let location = [x, y].map(|i| i as f32 * div);
                            let location = std::array::from_fn(|i| origin[i] + extent[i] * f64::from(div * 0.5)
                                + extent[i] * f64::from(location[i]) + f64::from(random[i] * 2.0 - 1.0) * jitter[i]);
                            let (position, weight, _) = grid.sample(location);
                            let keep = weight > 0.0 && weight >= rng.fraction();
                            points.push((position, keep));
                        }
                    }
                    for x in 0..count {
                        for y in 0..count {
                            let i = x * count + y;
                            if !points[i].1 { continue; }
                            let west = points[if x > 0 { i - count } else { i }].0;
                            let east = points[if x + 1 < count { i + count } else { i }].0;
                            let south = points[if y > 0 { i - 1 } else { i }].0;
                            let north = points[if y + 1 < count { i + 1 } else { i }].0;
                            transforms.push(variety.transform(&mut rng, points[i].0, normal(cross(sub(west, east), sub(south, north))), grid.frame.proxy_root_to_unreal_no_scaling));
                            // UE consumes one unused argument and one per-instance random value here.
                            rng.fraction(); rng.fraction();
                        }
                    }
                } else {
                    let origin = std::array::from_fn::<_, 2, _>(|i| origin[i] + extent[i].min(0.0));
                    let extent = extent.map(f64::abs);
                    for i in 0..count * count {
                        let location = [halton(halton_base + i as u32, 2), halton(halton_base + i as u32, 3)];
                        let (position, weight, n) = grid.sample(std::array::from_fn(|i| origin[i] + extent[i] * f64::from(location[i])));
                        if weight > 0.0 && weight >= rng.fraction() {
                            transforms.push(variety.transform(&mut rng, position, n, grid.frame.proxy_root_to_unreal_no_scaling));
                        }
                    }
                    halton_base += (count * count) as u32;
                }
            }
        }
        if transforms.iter().flatten().flatten().any(|v| !v.is_finite()) { return Err("Grass transform overflow".into()); }
        result.push(transforms);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn component() -> Value {
        json!({"size_quads":4,"section_base":[8,-4],"grass_placement":{
            "component_name":"LandscapeComponent_0","proxy_root_draw_scale":{"X":100,"Y":100,"Z":100},
            "landscape_section_offset":{"X":8,"Y":-4},
            "proxy_root_to_unreal_no_scaling":[[1,0,0,1000],[0,1,0,2000],[0,0,1,3000]]}})
    }

    fn variety() -> Value {
        json!({"GrassMesh":{"ObjectPath":"/Game/Grass.0"},"GrassDensity":{"bCooked":true,"Value":100},
            "PlacementJitter":0,"RandomRotation":false,"AlignToSurface":false})
    }

    #[test]
    fn grid_preserves_height_origin_and_fixed_anisotropic_scale() {
        let component = component();
        let heights = vec![32896;25];
        let weights = vec![255;25];
        let mut v = variety();
        v["Scaling"] = json!("EGrassScaling::Free");
        v["ScaleX"] = json!({"Min":2,"Max":2});
        v["ScaleY"] = json!({"Min":3,"Max":3});
        v["ScaleZ"] = json!({"Min":4,"Max":4});
        let placed = generate(GrassGrid { component:&component, heights:&heights, weights:&weights }, "LGT_Test", &[v]).unwrap();
        assert_eq!(placed[0].len(),16);
        assert_eq!(placed[0][0], [[2.0,0.0,0.0,1050.0],[0.0,3.0,0.0,2050.0],[0.0,0.0,4.0,3100.0]]);
        assert_eq!(placed[0][15][0][3],1350.0);
        assert_eq!(placed[0][15][1][3],2350.0);
    }

    #[test]
    fn halton_sequence_continues_across_varieties_and_reflected_roots() {
        let mut c = component();
        c["grass_placement"]["proxy_root_draw_scale"]["X"] = json!(-100);
        let heights = vec![32768;25];
        let weights = vec![255;25];
        let mut v = variety();
        v["bUseGrid"] = json!(false);
        v["GrassDensity"]["Value"] = json!(25);
        let result = generate(GrassGrid { component:&c, heights:&heights, weights:&weights }, "LGT_Test", &[v.clone(),v]).unwrap();
        assert_eq!(result.iter().map(Vec::len).collect::<Vec<_>>(),[4,4]);
        assert_eq!(result[0][0][0][3],800.0);
        assert!((result[0][0][1][3] - (2000.0 + 400.0/3.0)).abs() < 0.0001);
        assert_eq!(result[1][0][0][3],850.0);
        assert!((result[1][0][1][3] - (2000.0 + 400.0*7.0/9.0)).abs() < 0.0001);
    }

    #[test]
    fn surface_alignment_follows_source_grid_neighbours() {
        let c = component();
        let heights:Vec<_> = (0..25).map(|i|32768+(i%5)*128).collect();
        let weights = vec![255;25];
        let mut v = variety();
        v["AlignToSurface"] = json!(true);
        let result = generate(GrassGrid { component:&c, heights:&heights, weights:&weights }, "LGT_Test", &[v]).unwrap();
        let transform = result[0][5];
        let n = 0.5f64.sqrt();
        assert!((transform[0][2] + n).abs() < 1e-12);
        assert!((transform[2][2] - n).abs() < 1e-12);
        assert!((transform[2][3] - 3150.0).abs() < 1e-8);
    }

    #[test]
    fn rejects_unimplemented_footprints_invalid_grids_and_excessive_density() {
        let c = component();
        let heights = vec![32768;25];
        let weights = vec![255;25];
        let mut v = variety();
        v["GrassControlPoints"] = json!([{"X":10,"Y":0,"Z":-5}]);
        assert!(generate(GrassGrid { component:&c, heights:&heights, weights:&weights }, "LGT_Test", &[v.clone()]).unwrap_err().contains("footprint"));
        v["GrassControlPoints"] = json!([]);
        assert!(generate(GrassGrid { component:&c, heights:&heights[..24], weights:&weights }, "LGT_Test", &[v.clone()]).is_err());
        v["GrassDensity"]["Value"] = json!(1e12);
        assert!(generate(GrassGrid { component:&c, heights:&heights, weights:&weights }, "LGT_Test", &[v]).is_err());
    }

}
