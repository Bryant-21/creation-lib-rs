//! FO4 `BSDistantObjectInstanceDataBlock`, written as a raw NIF block: nif.xml has no entry and must not
//! change. Layout: u32 object, u32 count, `count` 32-byte instances, `count` u32 ids.
use nif_core_native::model::NifFile;

pub const BLOCK_TYPE: &str = "BSDistantObjectInstanceDataBlock";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Instance {
    pub pos: [f32; 3],
    pub scale: f32,
    /// Quaternion x, y, z, w; identity is `[0, 0, 0, 1]`.
    pub rot: [f32; 4],
}

impl Instance {
    /// A model-space bounding sphere placed the way the instance vertex shader places vertices
    /// (rotate, scale, translate).
    pub fn world_sphere(&self, center: [f32; 3], radius: f32) -> ([f32; 3], f32) {
        let cross = |a: [f32; 3], b: [f32; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
        let q = [self.rot[0], self.rot[1], self.rot[2]];
        let t = cross(q, center).map(|c| 2.0 * c);
        let u = cross(q, t);
        let world = std::array::from_fn(|i| self.pos[i] + (center[i] + self.rot[3] * t[i] + u[i]) * self.scale);
        (world, radius * self.scale)
    }
}

pub fn encode(object: u32, instances: &[Instance], ids: &[u32]) -> Vec<u8> {
    assert_eq!(instances.len(), ids.len(), "one id per instance");
    let mut out = Vec::with_capacity(8 + instances.len() * 36);
    out.extend_from_slice(&object.to_le_bytes());
    out.extend_from_slice(&(instances.len() as u32).to_le_bytes());
    for i in instances {
        for v in i.pos.iter().chain(std::iter::once(&i.scale)).chain(i.rot.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    for id in ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

pub fn decode(bytes: &[u8]) -> anyhow::Result<(u32, Vec<Instance>, Vec<u32>)> {
    let u32_at = |o: usize| -> anyhow::Result<u32> {
        let slice = bytes.get(o..o + 4).ok_or_else(|| anyhow::anyhow!("short block"))?;
        Ok(u32::from_le_bytes(slice.try_into()?))
    };
    let f32_at = |o: usize| -> anyhow::Result<f32> { Ok(f32::from_bits(u32_at(o)?)) };
    let object = u32_at(0)?;
    let count = u32_at(4)? as usize;
    let mut instances = Vec::with_capacity(count.min(bytes.len() / 36));
    for n in 0..count {
        let b = 8 + n * 32;
        instances.push(Instance {
            pos: [f32_at(b)?, f32_at(b + 4)?, f32_at(b + 8)?],
            scale: f32_at(b + 12)?,
            rot: [f32_at(b + 16)?, f32_at(b + 20)?, f32_at(b + 24)?, f32_at(b + 28)?],
        });
    }
    let ids_at = 8 + count * 32;
    let ids = (0..count).map(|n| u32_at(ids_at + n * 4)).collect::<anyhow::Result<Vec<_>>>()?;
    Ok((object, instances, ids))
}

pub fn add_to_nif(nif: &mut NifFile, object: u32, instances: &[Instance], ids: &[u32]) -> usize {
    let index = nif.add_block(BLOCK_TYPE, None);
    nif.blocks[index].remainder = encode(object, instances, ids);
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (u32, Vec<Instance>, Vec<u32>) {
        let instances = vec![
            Instance { pos: [1.0, 2.0, 3.0], scale: 1.0, rot: [1.0, 0.0, 0.0, 0.0] },
            Instance { pos: [-4.0, 5.5, 0.0], scale: 2.5, rot: [0.0, 0.0, 0.0, 1.0] },
        ];
        (7, instances, vec![0x0010_0001, 0x0010_0002])
    }

    #[test]
    fn byte_layout_matches_q8() {
        let (object, instances, ids) = sample();
        let bytes = encode(object, &instances, &ids);
        assert_eq!(bytes.len(), 4 + 4 + 2 * 32 + 2 * 4);
        assert_eq!(&bytes[0..4], &7u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &2u32.to_le_bytes());
    }

    #[test]
    fn world_sphere_applies_the_instance_vertex_shader_transform() {
        // A quarter turn about z maps model +x to world +y, then scale, then position.
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let i = Instance { pos: [100.0, 0.0, 5.0], scale: 2.0, rot: [0.0, 0.0, half, half] };
        let (center, radius) = i.world_sphere([10.0, 0.0, 0.0], 3.0);
        assert!((center[0] - 100.0).abs() < 1e-3 && (center[1] - 20.0).abs() < 1e-3 && (center[2] - 5.0).abs() < 1e-3);
        assert_eq!(radius, 6.0);
    }

    #[test]
    fn nif_round_trip_keeps_the_raw_block() {
        let (object, instances, ids) = sample();
        let mut nif = nif_core_native::model::NifFile::new("FO4");
        let root = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        let index = add_to_nif(&mut nif, object, &instances, &ids);
        let bytes = nif.to_bytes().unwrap();
        let back = nif_core_native::model::NifFile::from_bytes(&bytes, None).unwrap();
        assert_eq!(back.blocks[index].type_name, "BSDistantObjectInstanceDataBlock");
        assert_eq!(decode(&back.blocks[index].remainder).unwrap(), (object, instances, ids));
    }
}

