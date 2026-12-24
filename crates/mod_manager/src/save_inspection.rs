use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::installer_preview::thumbnail;
use crate::op::CancelToken;
use crate::saves::{Header, Reader, Save, Stamp, fold, header, stamp};
use crate::text::field;
use image::RgbImage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SCREENSHOT_LIMIT: u64 = 64 * 1024 * 1024;
const PREVIEW_LIMIT: u64 = 16 * 1024 * 1024;
const PLUGIN_TABLE_LIMIT: u32 = 8 * 1024 * 1024;

const INSPECTED_COVERAGE: &str = "FO4 header and bounded regular/light plugin tables. Save body, extender companion and runtime compatibility remain unverified.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspection {
    pub path: String,
    pub stamp: Stamp,
    pub basic: Header,
    pub form_version: u8,
    pub game_version: String,
    pub width: u32,
    pub height: u32,
    pub regular: Vec<String>,
    pub light: Vec<String>,
    #[serde(default)]
    pub notices: Vec<String>,
    #[serde(default)]
    pub image_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub target: String,
    pub missing: Vec<String>,
    pub disabled: Vec<String>,
    pub added: Vec<String>,
    pub moved: Vec<(String, String, String)>,
    pub type_changed: Vec<String>,
    pub unknown: Vec<String>,
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default)]
    pub same_plugins: bool,
}

fn plugin(name: &str) -> Result<String> {
    let name = relative_path(name, false)?;
    if name.contains('/')
        || ![".esp", ".esm", ".esl"]
            .iter()
            .any(|suffix| fold(&name).ends_with(suffix))
    {
        return Err(Error::invalid(
            "Plugin names must be root-level ESP, ESM or ESL filenames.",
        ));
    }
    Ok(name)
}

pub fn validate(inspection: &Inspection, cancel: &CancelToken) -> Result<()> {
    cancel.check()?;
    let path = PathBuf::from(&inspection.path);
    reject_links(&path)?;
    if stamp(&path)? != inspection.stamp {
        return Err(Error::invalid(
            "Save changed after plugin inspection. Refresh and inspect it again.",
        ));
    }
    Ok(())
}

pub fn inspect(save: &Save, cancel: &CancelToken) -> Result<Inspection> {
    let mut basic = header(save, cancel)?;
    let path = PathBuf::from(&save.path);
    reject_links(&path)?;
    let before = stamp(&path)?;
    if (before.2, before.3) != (save.size, save.modified)
        || save
            .identity
            .is_some_and(|identity| identity != (before.0, before.1))
    {
        return Err(Error::invalid("Save changed after inventory. Refresh it."));
    }
    let mut file = File::open(&path)?;
    if stamp(&path)? != before {
        return Err(Error::invalid("Save identity changed before plugin inspection."));
    }
    let mut reader = Reader {
        stream: &mut file,
        cancel,
        boundary: before.2,
        basic: false,
        notices: Vec::new(),
    };
    reader.read(12)?;
    reader.boundary = 16 + reader.u32()? as u64;
    if reader.boundary > before.2.min(65536) {
        return Err(Error::invalid("Save basic header exceeds its inspection limit."));
    }
    let version = reader.u32()?;
    if ![11, 12, 13, 15].contains(&version) {
        return Err(Error::invalid(format!(
            "FO4 save header version {version} has no supported plugin-table layout."
        )));
    }
    reader.read(4)?;
    reader.text()?;
    reader.read(4)?;
    for _ in 0..3 {
        reader.text()?;
    }
    reader.read(18)?;
    let width = reader.u32()?;
    let height = reader.u32()?;
    if reader.position()? != reader.boundary {
        return Err(Error::invalid(
            "Save header length does not match the supported FO4 layout.",
        ));
    }
    let image_size = width as u64 * height as u64 * 4;
    let image_offset = reader.position()?;
    if width == 0 || width > 8192 || height == 0 || height > 8192 || image_size > SCREENSHOT_LIMIT
    {
        return Err(Error::invalid(
            "Save screenshot dimensions exceed the supported 64 MiB limit.",
        ));
    }
    reader.boundary = before.2;
    if reader.position()? + image_size > reader.boundary {
        return Err(Error::invalid("Save screenshot is truncated."));
    }
    reader.skip(image_size)?;
    let form_version = reader.u8()?;
    let game_version = reader.text()?;
    if form_version >= 68 && version != 15 {
        return Err(Error::invalid(
            "This header/form-version combination has an unverified FO4 light-plugin layout.",
        ));
    }
    let block_size = reader.u32()?;
    if !(1..=PLUGIN_TABLE_LIMIT).contains(&block_size) {
        return Err(Error::invalid("Save plugin table exceeds its 8 MiB limit."));
    }
    reader.boundary = reader.position()? + block_size as u64;
    if reader.boundary > before.2 {
        return Err(Error::invalid("Save plugin table is truncated."));
    }
    let mut regular = Vec::new();
    for _ in 0..reader.u8()? {
        regular.push(plugin(&reader.text()?)?);
    }
    let light_count = if version == 15 && form_version >= 68 {
        reader.u16()?
    } else {
        0
    };
    if light_count > 4096 {
        return Err(Error::invalid("Save declares more than 4,096 light plugins."));
    }
    let mut light = Vec::new();
    for _ in 0..light_count {
        light.push(plugin(&reader.text()?)?);
    }
    if reader.position()? != reader.boundary {
        return Err(Error::invalid(
            "Save plugin-table length does not match the supported FO4 layout.",
        ));
    }
    if regular
        .iter()
        .chain(&light)
        .map(|v| fold(v))
        .collect::<BTreeSet<_>>()
        .len()
        != regular.len() + light.len()
    {
        return Err(Error::invalid("Save has duplicate plugin names ignoring case."));
    }
    cancel.check()?;
    reject_links(&path)?;
    if stamp(&path)? != before {
        return Err(Error::invalid("Save changed during plugin inspection. Refresh it."));
    }
    let notices = reader.notices;
    basic.coverage = INSPECTED_COVERAGE.into();
    Ok(Inspection {
        path: path.to_string_lossy().into_owned(),
        stamp: before,
        basic,
        form_version,
        game_version,
        width,
        height,
        regular,
        light,
        notices,
        image_offset,
    })
}

/// The save screenshot as an RGB thumbnail of at most 1024x1024.
pub fn screenshot(inspection: &Inspection, cancel: &CancelToken) -> Result<RgbImage> {
    validate(inspection, cancel)?;
    let (width, height) = (inspection.width as u64, inspection.height as u64);
    let size = width.saturating_mul(height).saturating_mul(4);
    if !(1..=8192).contains(&width)
        || !(1..=8192).contains(&height)
        || !(1..=PREVIEW_LIMIT).contains(&size)
    {
        return Err(Error::invalid(
            "Save screenshot preview exceeds its 16 MiB / four-megapixel limit. Plugin inspection remains available.",
        ));
    }
    let offset = inspection.image_offset;
    if !(24..=65536).contains(&offset) || offset + size > inspection.stamp.2 {
        return Err(Error::invalid(
            "Save screenshot range does not match the inspected metadata.",
        ));
    }
    let path = Path::new(&inspection.path);
    let mut file = File::open(path)?;
    if stamp(path)? != inspection.stamp {
        return Err(Error::invalid("Save identity changed before screenshot preview."));
    }
    let mut signature = [0u8; 12];
    if file.read_exact(&mut signature).is_err() || &signature != b"FO4_SAVEGAME" {
        return Err(Error::invalid("Save screenshot has an unsupported signature."));
    }
    let mut length = [0u8; 4];
    if file.read_exact(&mut length).is_err() || 16 + u32::from_le_bytes(length) as u64 != offset {
        return Err(Error::invalid("Save screenshot offset changed after inspection."));
    }
    file.seek(SeekFrom::Start(offset - 8))?;
    let mut expected = inspection.width.to_le_bytes().to_vec();
    expected.extend(inspection.height.to_le_bytes());
    let mut dimensions = [0u8; 8];
    if file.read_exact(&mut dimensions).is_err() || dimensions[..] != expected[..] {
        return Err(Error::invalid(
            "Save screenshot dimensions changed after inspection.",
        ));
    }
    let mut pixels = Vec::with_capacity(size as usize);
    while (pixels.len() as u64) < size {
        cancel.check()?;
        let wanted = (256 * 1024).min(size - pixels.len() as u64);
        let before = pixels.len();
        (&mut file).take(wanted).read_to_end(&mut pixels)?;
        if pixels.len() == before {
            return Err(Error::invalid("Save screenshot is truncated."));
        }
    }
    if stamp(path)? != inspection.stamp {
        return Err(Error::invalid("Save changed during screenshot preview."));
    }
    drop(file);
    validate(inspection, cancel)?;
    let mut rgb = Vec::with_capacity(pixels.len() / 4 * 3);
    for pixel in pixels.chunks_exact(4) {
        let alpha = pixel[3] as u32;
        for &channel in &pixel[..3] {
            // PIL's premultiplied RGBa -> RGBA: alpha 0 and 255 pass through.
            let value = if alpha == 0 || alpha == 255 {
                channel as u32
            } else {
                (255 * channel as u32 / alpha).min(255)
            };
            rgb.push(value as u8);
        }
    }
    let image = RgbImage::from_raw(inspection.width, inspection.height, rgb)
        .ok_or_else(|| Error::invalid("Save screenshot could not be decoded."))?;
    let image = thumbnail(image);
    validate(inspection, cancel)?;
    Ok(image)
}

fn indices(regular: &[String], light: &[String]) -> BTreeMap<String, String> {
    regular
        .iter()
        .enumerate()
        .map(|(index, name)| (fold(name), format!("{index:02X}")))
        .chain(
            light
                .iter()
                .enumerate()
                .map(|(index, name)| (fold(name), format!("FE:{index:03X}"))),
        )
        .collect()
}

fn finish(mut result: Comparison) -> Comparison {
    result.same_plugins = [
        &result.missing,
        &result.disabled,
        &result.added,
        &result.type_changed,
        &result.unknown,
    ]
    .iter()
    .all(|list| list.is_empty())
        && result.moved.is_empty();
    result
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub fn compare_saved(
    left: &Inspection,
    right: &Inspection,
    cancel: &CancelToken,
) -> Result<Comparison> {
    validate(left, cancel)?;
    validate(right, cancel)?;
    let old = indices(&left.regular, &left.light);
    let new = indices(&right.regular, &right.light);
    let mut changed = Vec::new();
    let mut moved = Vec::new();
    let mut missing = Vec::new();
    for name in left.regular.iter().chain(&left.light) {
        let key = fold(name);
        if let Some(index) = new.get(&key) {
            if old[&key].starts_with("FE:") != index.starts_with("FE:") {
                changed.push(name.clone());
            }
            if &old[&key] != index {
                moved.push((name.clone(), old[&key].clone(), index.clone()));
            }
        } else {
            missing.push(name.clone());
        }
    }
    let added = right
        .regular
        .iter()
        .chain(&right.light)
        .filter(|name| !old.contains_key(&fold(name)))
        .cloned()
        .collect();
    let mut issues = vec![
        "Matching plugin names/indices do not establish save-body or runtime compatibility."
            .to_string(),
    ];
    if left.game_version != right.game_version {
        issues.push(format!(
            "Recorded game versions differ: {} / {}.",
            left.game_version, right.game_version
        ));
    }
    Ok(finish(Comparison {
        target: Path::new(&right.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        missing,
        disabled: Vec::new(),
        added,
        moved,
        type_changed: changed,
        unknown: Vec::new(),
        issues,
        same_plugins: false,
    }))
}

/// `catalog` is the plugin inventory (`game`, `plugins`, `issues`) as JSON.
pub fn compare_profile(
    inspection: &Inspection,
    catalog: &Value,
    cancel: &CancelToken,
) -> Result<Comparison> {
    validate(inspection, cancel)?;
    if catalog["game"] != "fo4" {
        return Err(Error::invalid(
            "FO4 save comparison requires a Fallout 4 plugin inventory.",
        ));
    }
    let plugins = catalog["plugins"]
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid plugin inventory."))?;
    let installed = plugins
        .iter()
        .map(|v| (fold(field(v, "name")), v))
        .collect::<BTreeMap<_, _>>();
    let mut active = plugins
        .iter()
        .filter(|v| v["enabled"] == true && !field(v, "path").is_empty())
        .collect::<Vec<_>>();
    active.sort_by_key(|v| v["priority"].as_i64().unwrap_or(0));
    let is_light = |v: &Value| {
        v["header"]["flags"]["esl"] == true || fold(field(v, "name")).ends_with(".esl")
    };
    let mut regular = Vec::new();
    let mut light = Vec::new();
    let mut unknown = Vec::new();
    for item in &active {
        let name = field(item, "name").to_string();
        if item["header"].is_null() {
            unknown.push(name);
        } else if is_light(item) {
            light.push(name);
        } else {
            regular.push(name);
        }
    }
    let old = indices(&inspection.regular, &inspection.light);
    let new = indices(&regular, &light);
    let mut missing = Vec::new();
    let mut disabled = Vec::new();
    let mut changed = Vec::new();
    let mut moved = Vec::new();
    for name in inspection.regular.iter().chain(&inspection.light) {
        let key = fold(name);
        match installed.get(&key) {
            None => missing.push(name.clone()),
            Some(item) if field(item, "path").is_empty() => missing.push(name.clone()),
            Some(item) if item["enabled"] != true => disabled.push(name.clone()),
            _ => {}
        }
        if let Some(index) = new.get(&key) {
            if old[&key].starts_with("FE:") != index.starts_with("FE:") {
                changed.push(name.clone());
            }
            if unknown.is_empty() && &old[&key] != index {
                moved.push((name.clone(), old[&key].clone(), index.clone()));
            }
        }
    }
    let added = active
        .iter()
        .filter(|v| !old.contains_key(&fold(field(v, "name"))))
        .map(|v| field(v, "name").to_string())
        .collect();
    let mut issues = strings(&catalog["issues"]);
    issues.push("Names, enablement and indices are metadata warnings; they do not establish runtime compatibility.".into());
    Ok(finish(Comparison {
        target: "Current local profile".into(),
        missing,
        disabled,
        added,
        moved,
        type_changed: changed,
        unknown,
        issues,
        same_plugins: false,
    }))
}
