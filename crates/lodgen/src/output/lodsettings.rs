use std::path::{Path, PathBuf};

use anyhow::bail;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLodSettings {
    pub southwest: (i32, i32),
    pub northeast: Option<(i32, i32)>,
    pub stride: i32,
    pub levels: Option<(i32, i32)>,
    pub object_level: Option<i32>,
    pub starfield_cell_grid: bool,
}

fn i16_at(bytes: &[u8], at: usize) -> i32 {
    i16::from_le_bytes([bytes[at], bytes[at + 1]]) as i32
}

fn i32_at(bytes: &[u8], at: usize) -> i32 {
    i32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

pub fn decode_source(bytes: &[u8]) -> anyhow::Result<SourceLodSettings> {
    let bytes = if bytes.len() == 22 {
        match bytes.strip_prefix(&[0xFF, 0xFE]) {
            Some(rest) => rest,
            None => bail!("22-byte Starfield LOD settings are missing the UTF-16 BOM"),
        }
    } else {
        bytes
    };
    let settings = match bytes.len() {
        16 => SourceLodSettings {
            southwest: (i16_at(bytes, 0), i16_at(bytes, 2)),
            northeast: None,
            stride: i32_at(bytes, 4),
            levels: Some((i32_at(bytes, 8), i32_at(bytes, 12))),
            object_level: None,
            starfield_cell_grid: false,
        },
        20 => SourceLodSettings {
            southwest: (i32_at(bytes, 0), i32_at(bytes, 4)),
            northeast: None,
            stride: i32_at(bytes, 8),
            levels: None,
            object_level: None,
            starfield_cell_grid: true,
        },
        24 => SourceLodSettings {
            southwest: (i16_at(bytes, 12), i16_at(bytes, 14)),
            northeast: Some((i16_at(bytes, 16), i16_at(bytes, 18))),
            stride: i32_at(bytes, 8),
            levels: Some((i32_at(bytes, 0), i32_at(bytes, 4))),
            object_level: Some(i32_at(bytes, 20)),
            starfield_cell_grid: false,
        },
        n => bail!(
            "unsupported LOD settings length {n}; expected 16-byte FO4/Skyrim .lod, 20-byte Starfield .lod, or 24-byte .dlodsettings"
        ),
    };
    if settings.stride <= 0 {
        bail!("LOD settings stride must be positive, got {}", settings.stride);
    }
    if let Some((min, max)) = settings.levels
        && (min <= 0 || max < min)
    {
        bail!("LOD settings level range is invalid: {min}..{max}");
    }
    if let Some(ne) = settings.northeast
        && (ne.0 < settings.southwest.0 || ne.1 < settings.southwest.1)
    {
        bail!("LOD settings bounds are invalid: southwest {:?}, northeast {:?}", settings.southwest, ne);
    }
    Ok(settings)
}

fn find_entry(dir: &Path, name: &str) -> Option<PathBuf> {
    let exact = dir.join(name);
    if source_vfs::exists(&exact) {
        return Some(exact);
    }
    source_vfs::read_dir(dir).ok()?.into_iter().find(|path| {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

pub fn read_source(source_data_dir: &Path, world: &str) -> anyhow::Result<Option<SourceLodSettings>> {
    let Some(folder) = find_entry(source_data_dir, "LODSettings") else { return Ok(None) };
    let lod = find_entry(&folder, &format!("{world}.lod"));
    let dlod = find_entry(&folder, &format!("{world}.dlodsettings"));
    let (path, allowed): (PathBuf, &[usize]) = match (lod, dlod) {
        (Some(lod), Some(dlod)) => {
            bail!("ambiguous source LOD settings for {world}: {} and {}", lod.display(), dlod.display())
        }
        (None, None) => return Ok(None),
        (Some(lod), None) => (lod, &[16, 20, 22]),
        (None, Some(dlod)) => (dlod, &[24]),
    };
    let bytes = source_vfs::read(&path)?;
    if !allowed.contains(&bytes.len()) {
        let lengths: Vec<String> = allowed.iter().map(usize::to_string).collect();
        bail!("{}: expected {} bytes, got {}", path.display(), lengths.join(" or "), bytes.len());
    }
    decode_source(&bytes).map(Some).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

pub fn encode(sw: (i32, i32), stride: i32, min: i32, max: i32) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..2].copy_from_slice(&(sw.0 as i16).to_le_bytes());
    out[2..4].copy_from_slice(&(sw.1 as i16).to_le_bytes());
    out[4..8].copy_from_slice(&stride.to_le_bytes());
    out[8..12].copy_from_slice(&min.to_le_bytes());
    out[12..16].copy_from_slice(&max.to_le_bytes());
    out
}

pub fn next_stride(sw: (i32, i32), ne: (i32, i32)) -> i32 {
    let span = (ne.0.wrapping_sub(sw.0)).unsigned_abs().max((ne.1.wrapping_sub(sw.1)).unsigned_abs());
    if span == 0 { 1 } else { span.next_power_of_two() as i32 }
}

pub fn write(path: &Path, sw: (i32, i32), stride: i32, min: i32, max: i32) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, encode(sw, stride, min, max))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_known_answers() {
        assert_eq!(encode((-25, -27), 64, 4, 32), [0xE7, 0xFF, 0xE5, 0xFF, 0x40, 0, 0, 0, 4, 0, 0, 0, 0x20, 0, 0, 0]);
        let back = decode_source(&encode((-96, -96), 256, 4, 32)).unwrap();
        assert_eq!((back.southwest, back.stride, back.levels, back.northeast), ((-96, -96), 256, Some((4, 32)), None));
        let dlod = [4, 0, 0, 0, 0x20, 0, 0, 0, 0x80, 0, 0, 0, 0xC0, 0xFF, 0xC0, 0xFF, 0x3F, 0, 0x3F, 0, 4, 0, 0, 0];
        let d = decode_source(&dlod).unwrap();
        assert_eq!((d.southwest, d.northeast, d.stride, d.object_level), ((-64, -64), Some((63, 63)), 128, Some(4)));
        let sf = [0xD9, 0xFF, 0xFF, 0xFF, 0xB0, 0xFF, 0xFF, 0xFF, 0xA0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let s = decode_source(&sf).unwrap();
        assert!(s.starfield_cell_grid && s.southwest == (-39, -80) && s.stride == 160);
    }

    #[test]
    fn dlodsettings_with_lod_length_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("LODSettings")).unwrap();
        std::fs::write(dir.path().join("LODSettings/Tamriel.dlodsettings"), encode((-96, -96), 256, 4, 32)).unwrap();
        let error = read_source(dir.path(), "Tamriel").unwrap_err().to_string();
        assert!(error.contains("expected 24 bytes, got 16"), "{error}");
    }
}
