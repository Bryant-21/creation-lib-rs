//! Raw-block reader and writer for the parts of the Fallout 4 NIF format the cut needs. Shapes keep the source's vertex
//! bytes untouched.

use super::{M4, V, eye};

const MAGIC: &[u8] = b"Gamebryo File Format, Version 20.2.0.7\n";
pub(super) const SHAPES: [&str; 4] = ["BSTriShape", "BSMeshLODTriShape", "BSSubIndexTriShape", "BSDynamicTriShape"];
const VF_FULL_PRECISION: u64 = 1 << 54;
const VF_SKINNED: u64 = 1 << 50;
const SKINNED_SHADER: u32 = 2;

pub(super) struct Reader<'a> {
    data: &'a [u8],
    pub at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], at: usize) -> Self {
        Self { data, at }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let bytes = self.data.get(self.at..self.at + n).ok_or("NIF ends early")?;
        self.at += n;
        Ok(bytes)
    }

    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f32(&mut self) -> Result<f64, String> {
        Ok(f64::from(f32::from_le_bytes(self.take(4)?.try_into().unwrap())))
    }
    fn floats<const N: usize>(&mut self) -> Result<[f64; N], String> {
        let mut out = [0.0; N];
        for value in &mut out {
            *value = self.f32()?;
        }
        Ok(out)
    }
    fn text(&mut self, short: bool) -> Result<Vec<u8>, String> {
        let n = if short { usize::from(self.u8()?) } else { self.u32()? as usize };
        Ok(self.take(n)?.to_vec())
    }
}

pub(super) struct Nif {
    pub types: Vec<String>,
    pub blocks: Vec<Vec<u8>>,
    strings: Vec<Vec<u8>>,
    pub roots: Vec<usize>,
}

pub(super) struct Object {
    pub name: Vec<u8>,
    pub flags: u32,
    pub local: M4,
}

impl Nif {
    pub fn read(data: &[u8]) -> Result<Self, String> {
        if !data.starts_with(MAGIC) {
            return Err("not a Fallout 4 NIF".into());
        }
        let mut r = Reader::new(data, MAGIC.len());
        r.u32()?;
        r.u8()?;
        r.u32()?;
        let count = r.u32()? as usize;
        let stream = r.u32()?;
        if stream != 130 {
            return Err(format!("stream {stream}, not Fallout 4's 130"));
        }
        for _ in 0..4 {
            r.text(true)?;
        }
        let kinds = (0..r.u16()?).map(|_| r.text(false).map(|t| String::from_utf8_lossy(&t).into_owned())).collect::<Result<Vec<_>, _>>()?;
        let types = (0..count)
            .map(|_| r.u16().and_then(|k| kinds.get(usize::from(k & 0x7FFF)).cloned().ok_or_else(|| "bad block type".to_string())))
            .collect::<Result<Vec<_>, _>>()?;
        let sizes = (0..count).map(|_| r.u32()).collect::<Result<Vec<_>, _>>()?;
        let strings = r.u32()?;
        r.u32()?;
        let strings = (0..strings).map(|_| r.text(false)).collect::<Result<Vec<_>, _>>()?;
        for _ in 0..r.u32()? {
            r.u32()?;
        }
        let blocks = sizes.iter().map(|&size| r.take(size as usize).map(<[u8]>::to_vec)).collect::<Result<Vec<_>, _>>()?;
        let roots = (0..r.u32()?).map(|_| r.u32().map(|v| v as usize)).collect::<Result<Vec<_>, _>>()?;
        if roots.first().is_none_or(|&root| root >= blocks.len()) {
            return Err("no root block".into());
        }
        Ok(Self { types, blocks, strings, roots })
    }

    pub fn string(&self, index: i32) -> Vec<u8> {
        usize::try_from(index).ok().and_then(|i| self.strings.get(i)).cloned().unwrap_or_default()
    }

    pub fn object(&self, b: usize) -> Result<(Object, Reader<'_>), String> {
        let mut r = Reader::new(&self.blocks[b], 0);
        let name = self.string(r.i32()?);
        for _ in 0..r.u32()? {
            r.i32()?;
        }
        r.i32()?;
        let flags = r.u32()?;
        let mut m = eye();
        let t: [f64; 3] = r.floats()?;
        let rot: [f64; 9] = r.floats()?;
        let scale = r.f32()?;
        // Row vectors (p @ m): the file's rows are the matrix for column ones.
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] = rot[j * 3 + i] * scale;
            }
            m[3][i] = t[i];
        }
        r.i32()?;
        Ok((Object { name, flags, local: m }, r))
    }

    pub fn children(&self, b: usize) -> Result<Vec<usize>, String> {
        let (_, mut r) = self.object(b)?;
        let n = r.u32()?;
        let mut out = Vec::new();
        for _ in 0..n {
            if let Ok(child) = usize::try_from(r.i32()?)
                && child < self.blocks.len()
            {
                out.push(child);
            }
        }
        Ok(out)
    }

    pub fn shape(&self, b: usize) -> Result<Shape, String> {
        let (object, mut r) = self.object(b)?;
        let _: [f64; 4] = r.floats()?;
        let (skin, shader, alpha) = (r.i32()?, r.i32()?, r.i32()?);
        let desc = r.u64()?;
        let (triangles, vertices, size) = (r.u32()? as usize, usize::from(r.u16()?), r.u32()?);
        let stride = (desc & 0xF) as usize * 4;
        let (vertex, tris) = if size > 0 {
            let vertex = r.take(vertices * stride)?.to_vec();
            let mut tris = Vec::with_capacity(triangles);
            for _ in 0..triangles {
                tris.push([usize::from(r.u16()?), usize::from(r.u16()?), usize::from(r.u16()?)]);
            }
            (vertex, tris)
        } else {
            (Vec::new(), Vec::new())
        };
        if tris.iter().flatten().any(|&v| v >= vertices) {
            return Err(format!("{}: a triangle beyond its vertices", String::from_utf8_lossy(&object.name)));
        }
        let lods = if self.types[b] == "BSMeshLODTriShape" { [r.u32()? as usize, r.u32()? as usize, r.u32()? as usize] } else { [triangles, 0, 0] };
        let shader_type = usize::try_from(shader).ok().and_then(|s| self.types.get(s)).cloned().unwrap_or_default();
        let blended_alpha = usize::try_from(alpha)
            .ok()
            .and_then(|a| self.blocks.get(a))
            .is_some_and(|block| block.len() >= 3 && u16::from_le_bytes([block[block.len() - 3], block[block.len() - 2]]) & 1 == 1);
        Ok(Shape { name: object.name, shader, alpha, skin, desc, stride, vertex, tris, lods, shader_type, blended_alpha, world: eye(), points: Vec::new() })
    }
}

#[derive(Clone)]
pub(super) struct Shape {
    pub name: Vec<u8>,
    pub shader: i32,
    pub alpha: i32,
    pub skin: i32,
    pub desc: u64,
    pub stride: usize,
    pub vertex: Vec<u8>,
    pub tris: Vec<[usize; 3]>,
    pub lods: [usize; 3],
    pub shader_type: String,
    blended_alpha: bool,
    pub world: M4,
    /// The vertices in the model's frame, by [`Shape::place`].
    pub points: Vec<V>,
}

impl Shape {
    pub fn lit(&self) -> bool {
        self.shader_type == "BSLightingShaderProperty"
    }

    /// Drawn over something else (dirt skirts, edge trims, glows): no body of its own.
    pub fn blended(&self) -> bool {
        !self.lit() || self.blended_alpha
    }

    pub fn vertices(&self) -> usize {
        self.vertex.len().checked_div(self.stride).unwrap_or(0)
    }

    pub fn place(&mut self, world: M4) {
        self.world = world;
        self.points = positions(&self.vertex, self.stride, self.desc).iter().map(|&p| super::apply(&world, p)).collect();
    }
}

pub(super) fn half(bits: u16) -> f64 {
    let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
    let (exponent, mantissa) = ((bits >> 10) & 0x1F, f64::from(bits & 0x3FF));
    match exponent {
        0 => sign * mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => sign * f64::INFINITY,
        31 => f64::NAN,
        _ => sign * (1.0 + mantissa / 1024.0) * 2f64.powi(i32::from(exponent) - 15),
    }
}

fn positions(vertex: &[u8], stride: usize, desc: u64) -> Vec<V> {
    if stride == 0 {
        return Vec::new();
    }
    vertex
        .chunks_exact(stride)
        .map(|row| {
            if desc & VF_FULL_PRECISION != 0 {
                std::array::from_fn(|k| f64::from(f32::from_le_bytes(row[4 * k..4 * k + 4].try_into().unwrap())))
            } else {
                std::array::from_fn(|k| half(u16::from_le_bytes([row[2 * k], row[2 * k + 1]])))
            }
        })
        .collect()
}

fn transform(r: &mut Reader<'_>) -> Result<M4, String> {
    let mut m = eye();
    let rot: [f64; 9] = r.floats()?;
    let t: [f64; 3] = r.floats()?;
    let scale = r.f32()?;
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = rot[j * 3 + i] * scale;
        }
        m[3][i] = t[i];
    }
    Ok(m)
}

/// A skinned shape as the plain one it is at rest (a container's lid, a hanging banner); `worlds`: node to its place.
/// None when its bones stand out of their bind pose, as one transform can't say that.
pub(super) fn unskin(nif: &Nif, shape: &mut Shape, worlds: &std::collections::HashMap<usize, M4>) -> Result<bool, String> {
    let skin = usize::try_from(shape.skin).map_err(|_| "no skin")?;
    let mut r = Reader::new(nif.blocks.get(skin).ok_or("bad skin")?, 0);
    let (_, data, count) = (r.i32()?, r.i32()?, r.u32()?);
    let bones = (0..count).map(|_| r.i32()).collect::<Result<Vec<_>, _>>()?;
    let data = usize::try_from(data).ok().and_then(|d| nif.blocks.get(d)).ok_or("bad skin data")?;
    let mut r = Reader::new(data, 4);
    let mut places = Vec::new();
    for bone in bones {
        let _: [f64; 4] = r.floats()?;
        let bind = transform(&mut r)?;
        let Some(world) = usize::try_from(bone).ok().and_then(|b| worlds.get(&b)) else { return Ok(false) };
        places.push(super::mul(&bind, world));
    }
    let at = ((shape.desc >> 28) & 0xF) as usize * 4;
    if at + 12 > shape.stride {
        return Ok(false);
    }
    let mut used = std::collections::BTreeSet::new();
    for row in shape.vertex.chunks_exact(shape.stride) {
        for k in 0..4 {
            if half(u16::from_le_bytes([row[at + 2 * k], row[at + 2 * k + 1]])) > 0.0 {
                used.insert(usize::from(row[at + 8 + k]));
            }
        }
    }
    let Some(&first) = used.iter().next() else { return Ok(false) };
    if used.iter().any(|&k| k >= places.len()) {
        return Ok(false);
    }
    for &k in &used {
        let rotation = (0..3).flat_map(|i| (0..4).map(move |j| (i, j))).map(|(i, j)| (places[k][i][j] - places[first][i][j]).abs()).fold(0.0, f64::max);
        let shift = (0..4).map(|j| (places[k][3][j] - places[first][3][j]).abs()).fold(0.0, f64::max);
        if rotation > 0.005 || shift > 0.1 {
            return Ok(false);
        }
    }
    shape.vertex = shape.vertex.chunks_exact(shape.stride).flat_map(|row| [&row[..at], &row[at + 12..]].concat()).collect();
    shape.stride -= 12;
    shape.desc = (shape.desc & !(VF_SKINNED | (0xF << 28))) - 3;
    shape.world = places[first];
    shape.skin = -1;
    Ok(true)
}

/// Blocks are appended parents first, the order the game's own files keep; references may be patched in later.
#[derive(Default)]
pub(super) struct Writer {
    types: Vec<String>,
    pub blocks: Vec<Vec<u8>>,
    strings: Vec<Vec<u8>>,
}

fn pack_i32(out: &mut Vec<u8>, values: &[i32]) {
    values.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
}

fn pack_f32(out: &mut Vec<u8>, values: &[f64]) {
    values.iter().for_each(|&v| out.extend_from_slice(&(v as f32).to_le_bytes()));
}

impl Writer {
    pub fn string(&mut self, text: &[u8]) -> i32 {
        if text.is_empty() {
            return -1;
        }
        let at = self.strings.iter().position(|s| s == text).unwrap_or_else(|| {
            self.strings.push(text.to_vec());
            self.strings.len() - 1
        });
        at as i32
    }

    pub fn add(&mut self, kind: &str, data: Vec<u8>) -> usize {
        self.types.push(kind.to_string());
        self.blocks.push(data);
        self.blocks.len() - 1
    }

    pub fn av(&mut self, name: &[u8], m: &M4, extras: &[i32], collision: i32) -> Vec<u8> {
        let det = super::det3(m);
        let scale = det.cbrt();
        let mut out = Vec::new();
        pack_i32(&mut out, &[self.string(name)]);
        out.extend_from_slice(&(extras.len() as u32).to_le_bytes());
        pack_i32(&mut out, extras);
        pack_i32(&mut out, &[-1]);
        out.extend_from_slice(&14u32.to_le_bytes());
        pack_f32(&mut out, &m[3][..3]);
        let rotation: Vec<f64> = (0..3).flat_map(|j| (0..3).map(move |i| (i, j))).map(|(i, j)| m[i][j] / scale).collect();
        pack_f32(&mut out, &rotation);
        pack_f32(&mut out, &[scale]);
        pack_i32(&mut out, &[collision]);
        out
    }

    /// A source shape's shader or alpha property and its texture set, without controllers or extra data. Each shape gets its own
    /// copy: a shader property keeps one shape's draw list, and sharing it ties the lists into a ring the renderer never leaves.
    fn property(&mut self, nif: &Nif, b: i32) -> Result<i32, String> {
        let Ok(b) = usize::try_from(b) else { return Ok(-1) };
        let (kind, data) = (nif.types.get(b).ok_or("bad property")?.clone(), &nif.blocks[b]);
        let mut r = Reader::new(data, 0);
        let lit = kind == "BSLightingShaderProperty";
        let mut out = if lit { r.take(4)?.to_vec() } else { Vec::new() };
        let name = nif.string(r.i32()?);
        for _ in 0..r.u32()? {
            r.i32()?;
        }
        r.i32()?;
        let name = self.string(&name);
        pack_i32(&mut out, &[name, 0, -1]);
        if kind != "NiAlphaProperty" {
            // Nothing here is skinned any more, whatever the source was.
            out.extend_from_slice(&(r.u32()? & !SKINNED_SHADER).to_le_bytes());
        }
        if !lit {
            out.extend_from_slice(&data[r.at..]);
            return Ok(self.add(&kind, out) as i32);
        }
        let new = self.add(&kind, Vec::new());
        out.extend_from_slice(r.take(20)?);
        let textures = r.i32()?;
        let set = match usize::try_from(textures).ok().and_then(|t| nif.blocks.get(t)) {
            Some(set) => self.add("BSShaderTextureSet", set.clone()) as i32,
            None => -1,
        };
        pack_i32(&mut out, &[set]);
        out.extend_from_slice(r.take(16)?);
        let material = nif.string(r.i32()?);
        let material = self.string(&material);
        pack_i32(&mut out, &[material]);
        out.extend_from_slice(&data[r.at..]);
        self.blocks[new] = out;
        Ok(new as i32)
    }

    pub fn shape(&mut self, nif: &Nif, name: &[u8], source: &Shape, triangles: &[[usize; 3]], local: &M4) -> Result<i32, String> {
        let used: std::collections::BTreeSet<usize> = triangles.iter().flatten().copied().collect();
        let mut remap = vec![u16::MAX; source.vertices()];
        let mut vertex = Vec::with_capacity(used.len() * source.stride);
        for (new, &old) in used.iter().enumerate() {
            remap[old] = new as u16;
            vertex.extend_from_slice(&source.vertex[old * source.stride..(old + 1) * source.stride]);
        }
        let p = positions(&vertex, source.stride, source.desc);
        let (lo, hi) = super::bounds(&p);
        let centre: V = std::array::from_fn(|k| (lo[k] + hi[k]) / 2.0);
        let radius = p.iter().map(|q| super::norm(super::sub(*q, centre))).fold(0.0, f64::max);
        let b = self.add("BSTriShape", Vec::new());
        let shader = self.property(nif, source.shader)?;
        let alpha = self.property(nif, source.alpha)?;
        let mut data = vertex;
        for t in triangles {
            t.iter().for_each(|&v| data.extend_from_slice(&remap[v].to_le_bytes()));
        }
        let mut out = self.av(name, local, &[], -1);
        pack_f32(&mut out, &[centre[0], centre[1], centre[2], radius]);
        pack_i32(&mut out, &[-1, shader, alpha]);
        out.extend_from_slice(&source.desc.to_le_bytes());
        out.extend_from_slice(&(triangles.len() as u32).to_le_bytes());
        out.extend_from_slice(&(used.len() as u16).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        self.blocks[b] = out;
        Ok(b as i32)
    }

    pub fn save(&self) -> Vec<u8> {
        let mut kinds: Vec<&str> = Vec::new();
        for kind in &self.types {
            if !kinds.contains(&kind.as_str()) {
                kinds.push(kind);
            }
        }
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&0x1402_0007u32.to_le_bytes());
        out.push(1);
        out.extend_from_slice(&12u32.to_le_bytes());
        out.extend_from_slice(&(self.blocks.len() as u32).to_le_bytes());
        out.extend_from_slice(&130u32.to_le_bytes());
        for _ in 0..4 {
            out.extend_from_slice(&[1, 0]);
        }
        out.extend_from_slice(&(kinds.len() as u16).to_le_bytes());
        for kind in &kinds {
            out.extend_from_slice(&(kind.len() as u32).to_le_bytes());
            out.extend_from_slice(kind.as_bytes());
        }
        for kind in &self.types {
            out.extend_from_slice(&(kinds.iter().position(|k| k == kind).unwrap() as u16).to_le_bytes());
        }
        for block in &self.blocks {
            out.extend_from_slice(&(block.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&(self.strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.strings.iter().map(Vec::len).max().unwrap_or(0) as u32).to_le_bytes());
        for s in &self.strings {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s);
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        self.blocks.iter().for_each(|block| out.extend_from_slice(block));
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }
}
