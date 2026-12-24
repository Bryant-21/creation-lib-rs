use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Clone, Deserialize)]
pub struct ComponentRef {
    pub file: String,
    pub sha256: String,
    pub bounds: [f64; 4],
}

pub struct Index {
    pub metadata: Value,
    pub components: Vec<ComponentRef>,
    directory: PathBuf,
    geometry_hash: [u8; 32],
}

pub struct Component {
    pub metadata: Value,
    data: Vec<u8>,
}

fn read(
    path: &Path,
    geometry_hash: &[u8; 32],
    expected: Option<&str>,
) -> Result<Component, String> {
    let size = path.metadata().map_err(|e| e.to_string())?.len();
    if !(88..=256 * 1024 * 1024).contains(&size) {
        return Err("Invalid terrain companion size".into());
    }
    let bytes = source_vfs::read(path).map_err(|e| e.to_string())?;
    if !(88..=256 * 1024 * 1024).contains(&bytes.len()) {
        return Err("Terrain companion size changed while reading".into());
    }
    if expected.is_some_and(|hash| hash != format!("{:x}", Sha256::digest(&bytes))) {
        return Err("Terrain component SHA256 mismatch".into());
    }
    let u32_at = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
    let u64_at = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
    if &bytes[..8] != b"UTRN\x01\0\0\0"
        || u64_at(8) != bytes.len() as u64
        || &bytes[16..48] != geometry_hash
        || bytes[52..64].iter().any(|&b| b != 0)
    {
        return Err("Terrain companion header or geometry digest mismatch".into());
    }
    let count = u32_at(48);
    if !(1..=2).contains(&count) || 64 + count * 24 > bytes.len() {
        return Err("Invalid terrain companion chunk count".into());
    }
    let mut metadata = None;
    let mut data = None;
    let mut end = 64 + count * 24;
    for i in 0..count {
        let at = 64 + i * 24;
        let offset =
            usize::try_from(u64_at(at + 8)).map_err(|_| "Terrain chunk offset overflow")?;
        let length =
            usize::try_from(u64_at(at + 16)).map_err(|_| "Terrain chunk length overflow")?;
        if u32_at(at + 4) != 0 || offset != end || length > bytes.len().saturating_sub(offset) {
            return Err("Invalid terrain companion chunk range".into());
        }
        end = offset + length;
        match &bytes[at..at + 4] {
            b"META" if metadata.is_none() && length <= 2 << 20 => {
                metadata = Some(
                    serde_json::from_slice(&bytes[offset..end])
                        .map_err(|e| format!("Terrain metadata: {e}"))?,
                );
            }
            b"DATA" if data.is_none() => data = Some(bytes[offset..end].to_vec()),
            _ => return Err("Unexpected terrain companion chunk".into()),
        }
    }
    if end != bytes.len() {
        return Err("Trailing terrain companion data".into());
    }
    Ok(Component {
        metadata: metadata.ok_or("Missing terrain metadata")?,
        data: data.unwrap_or_default(),
    })
}

pub fn checked_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty()
        || relative.contains(['\\', ':'])
        || relative
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err("Invalid terrain asset path".into());
    }
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !path.starts_with(root.canonicalize().map_err(|e| e.to_string())?) {
        return Err("Terrain asset escapes its directory".into());
    }
    Ok(path)
}

impl Index {
    pub fn bind_grass_forms(&self, geometry: &Path, forms: &Value) -> Result<(), String> {
        let models = self.metadata["grass_models"].as_object().ok_or("Terrain lacks grass models")?;
        let supplied = forms.as_object().ok_or("Invalid grass form bindings")?;
        if models.len() != supplied.len() || models.keys().any(|key| !supplied.contains_key(key)) {
            return Err("Grass form bindings do not cover every terrain model batch".into());
        }
        let mut identities = std::collections::BTreeSet::new();
        for form in supplied.values() {
            let plugin = form["plugin"].as_str().ok_or("Missing grass plugin")?;
            if plugin.is_empty() || plugin.contains(['/', '\\', ':', '\0'])
                || !["esm", "esp", "esl"].iter().any(|ext| plugin.to_ascii_lowercase().ends_with(&format!(".{ext}")))
                || !form["object_id"].as_u64().is_some_and(|id| (1..=0xffffff).contains(&id)) {
                return Err("Invalid grass form identity".into());
            }
            if !identities.insert((plugin.to_ascii_lowercase(), form["object_id"].as_u64().unwrap())) {
                return Err("Grass model batches must use distinct form identities".into());
            }
        }
        if super::output::hash_file(geometry)? != self.geometry_hash { return Err("Terrain geometry changed before grass binding".into()); }
        let mut metadata = self.metadata.clone();
        metadata["grass_forms"] = forms.clone();
        std::fs::write(geometry.with_extension("uterrain"), super::output::envelope(metadata, None, self.geometry_hash)?).map_err(|e| e.to_string())
    }

    pub fn texture(&self, descriptor: &Value) -> Result<PathBuf, String> {
        let path = checked_path(
            &self.directory,
            descriptor["path"]
                .as_str()
                .ok_or("Missing terrain texture path")?,
        )?;
        let size = path.metadata().map_err(|e| e.to_string())?.len();
        if !(128..=64 * 1024 * 1024).contains(&size) {
            return Err("Invalid terrain texture size".into());
        }
        let digest: String = super::output::hash_file(&path)?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if descriptor["sha256"] != digest {
            return Err("Terrain texture size or digest mismatch".into());
        }
        Ok(path)
    }

    pub fn open(geometry: &Path) -> Result<Self, String> {
        let geometry_hash = super::output::hash_file(geometry)?;
        let archive = read(&geometry.with_extension("uterrain"), &geometry_hash, None)?;
        if archive.metadata["schema"] != "bethesda-unreal-terrain-index-v1"
            || !archive.data.is_empty()
        {
            return Err("Invalid terrain index schema".into());
        }
        let components: Vec<ComponentRef> =
            serde_json::from_value(archive.metadata["components"].clone())
                .map_err(|e| e.to_string())?;
        if components.is_empty()
            || components.len() > 4096
            || components.iter().any(|c| {
                c.bounds.iter().any(|v| !v.is_finite())
                    || c.bounds[0] >= c.bounds[2]
                    || c.bounds[1] >= c.bounds[3]
            })
        {
            return Err("Invalid terrain component bounds".into());
        }
        Ok(Self {
            metadata: archive.metadata,
            components,
            directory: geometry.parent().ok_or("Terrain has no directory")?.into(),
            geometry_hash,
        })
    }

    pub fn component(&self, index: usize) -> Result<Component, String> {
        let entry = self
            .components
            .get(index)
            .ok_or("Unknown terrain component")?;
        let component = read(
            &checked_path(&self.directory, &entry.file)?,
            &self.geometry_hash,
            Some(&entry.sha256),
        )?;
        if component.metadata["schema"] != "bethesda-unreal-terrain-component-v1" {
            return Err("Invalid terrain component schema".into());
        }
        Ok(component)
    }
}

impl Component {
    pub fn grid(
        &self,
        description: &Value,
        encoding: &str,
        stride: usize,
    ) -> Result<&[u8], String> {
        let number = |name: &str| {
            description[name]
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("Invalid terrain grid field")
        };
        let (offset, length, side) = (number("offset")?, number("length")?, number("side")?);
        if description["encoding"] != encoding
            || !(2..=2049).contains(&side)
            || length != side * side * stride
            || length > self.data.len().saturating_sub(offset)
            || offset > self.data.len()
        {
            return Err("Invalid terrain grid range or encoding".into());
        }
        Ok(&self.data[offset..offset + length])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_archive_authenticates_geometry_and_checks_grid_ranges() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tile.uterrain");
        let meta = serde_json::json!({"grid":{"offset":0,"length":4,"side":2,"encoding":"unorm8"}});
        let bytes = super::super::output::envelope(meta, Some(vec![1, 2, 3, 4]), [7; 32]).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let mut component = read(&path, &[7; 32], Some(&hash)).unwrap();
        assert_eq!(
            component
                .grid(&component.metadata["grid"], "unorm8", 1)
                .unwrap(),
            &[1, 2, 3, 4]
        );
        component.metadata["grid"]["offset"] = serde_json::json!(u64::MAX);
        assert!(
            component
                .grid(&component.metadata["grid"], "unorm8", 1)
                .is_err()
        );
        assert!(read(&path, &[8; 32], Some(&hash)).is_err());
        assert!(read(&path, &[7; 32], Some("bad")).is_err());
        assert!(checked_path(directory.path(), "../tile.uterrain").is_err());
        let mut damaged = bytes;
        damaged[72..80].copy_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&path, damaged).unwrap();
        assert!(read(&path, &[7; 32], None).is_err());
    }
}
