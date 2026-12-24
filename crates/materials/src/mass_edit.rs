use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::bgem::{self, BGEM_SIGNATURE, BgemData};
use crate::bgsm::{self, BGSM_SIGNATURE, BgsmData};
use crate::error::{MaterialError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterialType {
    Bgsm,
    Bgem,
}

impl MaterialType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bgsm => "BGSM",
            Self::Bgem => "BGEM",
        }
    }
}

/// JSON object that keeps its top-level key order (nested objects are not order-preserved).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsonObject(pub Vec<(String, Value)>);

impl JsonObject {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

impl Serialize for JsonObject {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for JsonObject {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = JsonObject;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> std::result::Result<JsonObject, A::Error> {
                let mut out: Vec<(String, Value)> = Vec::new();
                while let Some((k, v)) = m.next_entry::<String, Value>()? {
                    // Matches json.load: the last duplicate wins, at the first position.
                    match out.iter_mut().find(|(ek, _)| *ek == k) {
                        Some(slot) => slot.1 = v,
                        None => out.push((k, v)),
                    }
                }
                Ok(JsonObject(out))
            }
        }
        d.deserialize_map(V)
    }
}

pub fn detect_material_type_from_json(obj: &JsonObject) -> MaterialType {
    if obj.contains_key("sDiffuseTexture") || obj.contains_key("sSmoothSpecTexture") {
        MaterialType::Bgsm
    } else if obj.contains_key("sBaseTexture") {
        MaterialType::Bgem
    } else {
        MaterialType::Bgsm
    }
}

pub fn load_json(path: &Path) -> Result<(MaterialType, JsonObject)> {
    let text = source_vfs::read_to_string(path)
        .map_err(|e| MaterialError::runtime(format!("{}: {e}", path.display())))?;
    let obj: JsonObject = serde_json::from_str(&text)?;
    Ok((detect_material_type_from_json(&obj), obj))
}

pub fn save_json(path: &Path, obj: &JsonObject) -> Result<()> {
    let text = serde_json::to_string_pretty(obj)?;
    fs::write(path, text).map_err(|e| MaterialError::runtime(format!("{}: {e}", path.display())))
}

pub fn prefix_texture(path: &str, folder: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let q = path.replace('\\', "/");
    let (dir, file) = match q.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", q.as_str()),
    };
    if !dir.is_empty() && dir.ends_with(&format!("/{folder}")) {
        return q;
    }
    if dir.is_empty() && q.starts_with(&format!("{folder}/")) {
        return q;
    }
    if dir.is_empty() {
        format!("{folder}/{file}")
    } else {
        format!("{dir}/{folder}/{file}")
    }
}

const BGSM_JSON_KEYS: [(&str, &str); 8] = [
    ("DiffuseTexture", "sDiffuseTexture"),
    ("NormalTexture", "sNormalTexture"),
    ("SmoothSpecTexture", "sSmoothSpecTexture"),
    ("GreyscaleTexture", "sGreyscaleTexture"),
    ("EnvmapTexture", "sEnvmapTexture"),
    ("GlowTexture", "sGlowTexture"),
    ("InnerLayerTexture", "sInnerLayerTexture"),
    ("WrinklesTexture", "sWrinklesTexture"),
];

const BGEM_JSON_KEYS: [(&str, &str); 6] = [
    ("DiffuseTexture", "sBaseTexture"),
    ("NormalTexture", "sNormalTexture"),
    ("SmoothSpecTexture", "sSpecularTexture"),
    ("GreyscaleTexture", "sGrayscaleTexture"),
    ("EnvmapTexture", "sEnvmapTexture"),
    ("GlowTexture", "sGlowTexture"),
];

/// `selected` limits the update to the given logical slot names (empty = all).
pub fn update_textures_json(
    obj: &JsonObject,
    material_type: MaterialType,
    folder: &str,
    selected: &BTreeSet<String>,
) -> JsonObject {
    let mut out = obj.clone();
    let map: &[(&str, &str)] = match material_type {
        MaterialType::Bgsm => &BGSM_JSON_KEYS,
        MaterialType::Bgem => &BGEM_JSON_KEYS,
    };
    for (logical, json_key) in map {
        if !selected.is_empty() && !selected.contains(*logical) {
            continue;
        }
        if let Some(Value::String(s)) = out.get_mut(json_key)
            && !s.is_empty()
        {
            *s = prefix_texture(s, folder);
        }
    }
    out
}

pub fn is_json_file(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 1];
    match source_vfs::open(path).and_then(|mut f| f.read(&mut head)) {
        Ok(1) => head[0] == b'{' || head[0] == b'[',
        _ => false,
    }
}

pub fn detect_binary_type(path: &Path) -> Option<MaterialType> {
    use std::io::Read;
    let mut head = [0u8; 4];
    source_vfs::open(path).ok()?.read_exact(&mut head).ok()?;
    match u32::from_le_bytes(head) {
        BGSM_SIGNATURE => Some(MaterialType::Bgsm),
        BGEM_SIGNATURE => Some(MaterialType::Bgem),
        _ => None,
    }
}

/// Skips directories named in `skip_dirnames` and anything whose absolute path starts with one of `skip_roots`.
pub fn each_material_file(
    root: &Path,
    skip_dirnames: &BTreeSet<String>,
    skip_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let skip_roots: Vec<String> = skip_roots
        .iter()
        .map(|p| abs(p).to_string_lossy().into_owned())
        .collect();
    let mut out = Vec::new();
    walk(root, skip_dirnames, &skip_roots, &mut out);
    out
}

fn abs(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn walk(dir: &Path, skip_names: &BTreeSet<String>, skip_roots: &[String], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut subdirs = Vec::new();
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if source_vfs::is_dir(&path) {
            if skip_names.contains(&name) {
                continue;
            }
            let full = abs(&path).to_string_lossy().into_owned();
            if skip_roots.iter().any(|r| full.starts_with(r.as_str())) {
                continue;
            }
            subdirs.push(path);
        } else {
            let lower = name.to_lowercase();
            if lower.ends_with(".bgsm") || lower.ends_with(".bgem") || lower.ends_with(".json") {
                out.push(path);
            }
        }
    }
    // Files first, then subdirectories, as os.walk does.
    for sub in subdirs {
        walk(&sub, skip_names, skip_roots, out);
    }
}

pub type Logger<'a> = &'a mut dyn FnMut(&str);

fn output_path(src: &Path, out_root: Option<&Path>, folder: &str) -> Result<PathBuf> {
    let base = out_root
        .map(Path::to_path_buf)
        .or_else(|| src.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let dir = base.join(folder);
    fs::create_dir_all(&dir)
        .map_err(|e| MaterialError::runtime(format!("{}: {e}", dir.display())))?;
    Ok(dir.join(src.file_name().unwrap_or_default()))
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).map_err(|e| MaterialError::runtime(format!("{}: {e}", path.display())))
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    source_vfs::read(path).map_err(|e| MaterialError::runtime(format!("{}: {e}", path.display())))
}

pub fn process_binary_bgsm(
    src: &Path,
    folders: &[String],
    out_root: Option<&Path>,
    logger: Logger,
) -> Result<()> {
    logger(&format!("Reading BGSM: {}", src.display()));
    let bgsm = bgsm::parse(&read_file(src)?)?;
    for folder in folders {
        let mut next = bgsm.clone();
        next.DiffuseTexture = prefix_texture(&next.DiffuseTexture, folder);
        next.NormalTexture = prefix_texture(&next.NormalTexture, folder);
        next.SmoothSpecTexture = prefix_texture(&next.SmoothSpecTexture, folder);
        let out = output_path(src, out_root, folder)?;
        write_file(&out, &bgsm::write(&next))?;
        logger(&format!("Wrote BGSM: {} (folder={folder})", out.display()));
    }
    Ok(())
}

pub fn process_binary_bgem(
    src: &Path,
    folders: &[String],
    out_root: Option<&Path>,
    logger: Logger,
) -> Result<()> {
    logger(&format!("Reading BGEM: {}", src.display()));
    let bgem = bgem::parse(&read_file(src)?)?;
    for folder in folders {
        let mut next: BgemData = bgem.clone();
        next.BaseTexture = prefix_texture(&next.BaseTexture, folder);
        next.NormalTexture = prefix_texture(&next.NormalTexture, folder);
        if let Some(s) = next.SpecularTexture.as_mut() {
            *s = prefix_texture(s, folder);
        }
        let out = output_path(src, out_root, folder)?;
        write_file(&out, &bgem::write(&next))?;
        logger(&format!("Wrote BGEM: {} (folder={folder})", out.display()));
    }
    Ok(())
}

pub fn process_json(
    src: &Path,
    folders: &[String],
    out_root: Option<&Path>,
    include_bgsm: bool,
    include_bgem: bool,
    logger: Logger,
) -> Result<()> {
    let (kind, obj) = load_json(src)?;
    if (kind == MaterialType::Bgsm && !include_bgsm) || (kind == MaterialType::Bgem && !include_bgem) {
        logger(&format!("Skipping JSON ({}) due to filter: {}", kind.label(), src.display()));
        return Ok(());
    }
    for folder in folders {
        let updated = update_textures_json(&obj, kind, folder, &BTreeSet::new());
        let out = output_path(src, out_root, folder)?;
        save_json(&out, &updated)?;
        logger(&format!("Wrote JSON {}: {} (folder={folder})", kind.label(), out.display()));
    }
    Ok(())
}

/// Set one BGSM field in place. A leading `b` is tolerated (`bPBR` -> `PBR`).
pub fn apply_field_override(bgsm_path: &Path, field: &str, value: Value) -> Result<()> {
    let bgsm = bgsm::parse(&read_file(bgsm_path)?)?;
    let Value::Object(mut map) = serde_json::to_value(&bgsm)? else {
        return Err(MaterialError::invalid("BGSM did not serialize to an object"));
    };
    let target = if map.contains_key(field) {
        field.to_owned()
    } else {
        match field.strip_prefix('b') {
            Some(rest) if !rest.is_empty() && map.contains_key(rest) => rest.to_owned(),
            _ => return Err(MaterialError::invalid(format!("BGSM has no field '{field}'"))),
        }
    };
    map.insert(target, value);
    let edited: BgsmData = serde_json::from_value(Value::Object(map))?;
    write_file(bgsm_path, &bgsm::write(&edited))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub scanned: u32,
    pub processed_bgsm_binary: u32,
    pub processed_bgem_binary: u32,
    pub processed_json_bgsm: u32,
    pub processed_json_bgem: u32,
    pub skipped_filtered: u32,
    pub skipped_unknown: u32,
    pub errors: u32,
}

pub fn run(
    input_dir: &Path,
    folders: &[String],
    out_root: Option<&Path>,
    include_bgsm: bool,
    include_bgem: bool,
    logger: Logger,
) -> RunSummary {
    let input_dir = abs(input_dir);
    let out_root = out_root.map(abs);
    logger(&format!(
            "Run params:\n  input_dir={}\n  out_root={}\n  folders={:?}\n  include_bgsm={} include_bgem={}",
            input_dir.display(),
            out_root.as_ref().map_or("(same as input)".to_owned(), |p| p.display().to_string()),
            folders,
            include_bgsm,
            include_bgem
        ),
    );

    let mut skip_names = BTreeSet::new();
    let mut skip_roots = Vec::new();
    match &out_root {
        None => skip_names = folders.iter().cloned().collect(),
        Some(root) => {
            let norm = |p: &Path| p.to_string_lossy().to_lowercase();
            if norm(root).starts_with(&norm(&input_dir)) {
                skip_roots = folders.iter().map(|f| root.join(f)).collect();
            }
        }
    }

    let mut s = RunSummary::default();
    for path in each_material_file(&input_dir, &skip_names, &skip_roots) {
        s.scanned += 1;
        let result = process_one(&path, folders, out_root.as_deref(), include_bgsm, include_bgem, &mut s, &mut *logger);
        if let Err(e) = result {
            s.errors += 1;
            logger(&format!("Error processing {}: {e}", path.display()));
        }
    }
    logger(&format!(
            "Summary:\n  scanned={}\n  processed_bgsm_binary={}\n  processed_bgem_binary={}\n  processed_json_bgsm={}\n  processed_json_bgem={}\n  skipped_filtered={}\n  skipped_unknown={}\n  errors={}",
            s.scanned, s.processed_bgsm_binary, s.processed_bgem_binary, s.processed_json_bgsm,
            s.processed_json_bgem, s.skipped_filtered, s.skipped_unknown, s.errors
        ),
    );
    s
}

fn process_one(
    path: &Path,
    folders: &[String],
    out_root: Option<&Path>,
    include_bgsm: bool,
    include_bgem: bool,
    s: &mut RunSummary,
    logger: Logger,
) -> Result<()> {
    if is_json_file(path) {
        let kind = load_json(path).map(|(k, _)| k).ok();
        let label = kind.map_or("JSON", MaterialType::label);
        logger(&format!("Found JSON ({label}): {}", path.display()));
        let filtered = (kind == Some(MaterialType::Bgsm) && !include_bgsm)
            || (kind == Some(MaterialType::Bgem) && !include_bgem);
        if filtered {
            s.skipped_filtered += 1;
            logger("  -> Skipped by type filter");
            return Ok(());
        }
        process_json(path, folders, out_root, include_bgsm, include_bgem, &mut *logger)?;
        match kind {
            Some(MaterialType::Bgsm) => s.processed_json_bgsm += 1,
            Some(MaterialType::Bgem) => s.processed_json_bgem += 1,
            None => {}
        }
        return Ok(());
    }
    match detect_binary_type(path) {
        Some(MaterialType::Bgsm) if !include_bgsm => {
            s.skipped_filtered += 1;
            logger(&format!("Found BGSM (binary), skipped by filter: {}", path.display()));
        }
        Some(MaterialType::Bgsm) => {
            logger(&format!("Processing BGSM (binary): {}", path.display()));
            process_binary_bgsm(path, folders, out_root, &mut *logger)?;
            s.processed_bgsm_binary += 1;
        }
        Some(MaterialType::Bgem) if !include_bgem => {
            s.skipped_filtered += 1;
            logger(&format!("Found BGEM (binary), skipped by filter: {}", path.display()));
        }
        Some(MaterialType::Bgem) => {
            logger(&format!("Processing BGEM (binary): {}", path.display()));
            process_binary_bgem(path, folders, out_root, &mut *logger)?;
            s.processed_bgem_binary += 1;
        }
        None => {
            s.skipped_unknown += 1;
            logger(&format!("Unknown or unsupported file signature, skipped: {}", path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_update_respects_type_and_selection() {
        let obj: JsonObject = serde_json::from_str(
            r#"{"sDiffuseTexture":"t/a_d.dds","sNormalTexture":"t/a_n.dds","sBaseTexture":"b.dds","x":1}"#,
        )
        .unwrap();
        assert_eq!(detect_material_type_from_json(&obj), MaterialType::Bgsm);
        let all = update_textures_json(&obj, MaterialType::Bgsm, "f", &BTreeSet::new());
        assert_eq!(all.get("sDiffuseTexture").unwrap(), "t/f/a_d.dds");
        assert_eq!(all.get("sNormalTexture").unwrap(), "t/f/a_n.dds");
        assert_eq!(all.get("sBaseTexture").unwrap(), "b.dds");
        let some = update_textures_json(
            &obj,
            MaterialType::Bgsm,
            "f",
            &BTreeSet::from(["NormalTexture".to_owned()]),
        );
        assert_eq!(some.get("sDiffuseTexture").unwrap(), "t/a_d.dds");
        assert_eq!(some.get("sNormalTexture").unwrap(), "t/f/a_n.dds");
        let bgem = update_textures_json(&obj, MaterialType::Bgem, "f", &BTreeSet::new());
        assert_eq!(bgem.get("sNormalTexture").unwrap(), "t/f/a_n.dds");
        assert_eq!(bgem.get("sDiffuseTexture").unwrap(), "t/a_d.dds");
        let bgem_only: JsonObject = serde_json::from_str(r#"{"sBaseTexture":"b.dds"}"#).unwrap();
        assert_eq!(detect_material_type_from_json(&bgem_only), MaterialType::Bgem);
    }

    #[test]
    fn run_prefixes_binary_and_json_into_folder_and_skips_outputs() {
        let src = crate::synthetic::synthetic_bgsm_bytes();
        let src = src.as_slice();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("m.bgsm"), src).unwrap();
        fs::write(dir.path().join("j.json"), r#"{"sDiffuseTexture":"a/d.dds"}"#).unwrap();
        fs::write(dir.path().join("junk.bgsm"), b"nope").unwrap();
        let folders = vec!["out".to_owned()];
        let s = run(dir.path(), &folders, None, true, true, &mut |_| {});
        assert_eq!(
            (s.scanned, s.processed_bgsm_binary, s.processed_json_bgsm, s.skipped_unknown, s.errors),
            (3, 1, 1, 1, 0)
        );
        let written = bgsm::parse(&source_vfs::read(dir.path().join("out/m.bgsm")).unwrap()).unwrap();
        let original = bgsm::parse(src).unwrap();
        assert_eq!(written.DiffuseTexture, prefix_texture(&original.DiffuseTexture, "out"));
        // second run must not rescan the output folder
        let again = run(dir.path(), &folders, None, true, true, &mut |_| {});
        assert_eq!(again.scanned, 3);
    }

}
