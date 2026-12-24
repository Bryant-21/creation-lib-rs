/// Port of `py_creation_lib/python/creation_lib/havok/discovery.py`.
use serde::Serialize;
use std::path::{Path, PathBuf};

// Checked in order; first match wins.

/// Backslashes are normalised to forward slashes before matching.
pub fn classify_category(rel_path: &str) -> &'static str {
    let norm = rel_path.replace('\\', "/");
    let lc = norm.to_lowercase();

    if lc.starts_with("uniquebehaviors/") || lc.contains("/uniquebehaviors/") {
        return "Weapon";
    }
    if lc.contains("/behaviorsunique/") || lc.starts_with("behaviorsunique/") {
        return "Weapon";
    }
    if lc.starts_with("genericbehaviors/") || lc.contains("/genericbehaviors/") {
        return "Generic";
    }
    if lc.starts_with("actors/character/") || lc.contains("/actors/character/") {
        return "Character";
    }
    if lc.starts_with("actors/shared/") || lc.contains("/actors/shared/") {
        return "ActorShared";
    }
    if lc.starts_with("actors/turret/") || lc.contains("/actors/turret/") {
        return "Turret";
    }
    if lc.starts_with("actors/powerarmor/") || lc.contains("/actors/powerarmor/") {
        return "PowerArmor";
    }
    // Catch-all for other actors.
    if lc.starts_with("actors/") || lc.contains("/actors/") {
        return "Creature";
    }
    if lc.starts_with("setdressing/") || lc.contains("/setdressing/") {
        return "SetDressing";
    }
    if lc.contains("effects/effectbehaviors/") {
        return "Effect";
    }
    if lc.starts_with("furniture/") || lc.contains("/furniture/") {
        return "Furniture";
    }
    // Interface / Pipboy / Note01
    if lc.starts_with("interface/")
        || lc.contains("/interface/")
        || lc.starts_with("pipboy/")
        || lc.contains("/pipboy/")
        || lc.starts_with("note01/")
        || lc.contains("/note01/")
    {
        return "Interface";
    }
    // Architecture / Interiors
    if lc.starts_with("architecture/")
        || lc.contains("/architecture/")
        || lc.starts_with("interiors/")
        || lc.contains("/interiors/")
    {
        return "Architecture";
    }
    if lc.starts_with("animtextdata/") || lc.contains("/animtextdata/") {
        return "AnimGraph";
    }
    // Markers / Lights / Landscape
    if lc.starts_with("markers/")
        || lc.contains("/markers/")
        || lc.starts_with("lights/")
        || lc.contains("/lights/")
        || lc.starts_with("landscape/")
        || lc.contains("/landscape/")
    {
        return "Misc";
    }

    "Misc"
}

/// `meshes_dir` is needed for the project-detection sibling check. Pass `None` to skip it (project
/// then falls through to `"unknown"`).
pub fn classify_role(rel_path: &str, meshes_dir: Option<&Path>) -> &'static str {
    let norm = rel_path.replace('\\', "/");
    let lc = norm.to_lowercase();

    // Extension-based classification for Starfield native formats
    if lc.ends_with(".rig") {
        return "skeleton";
    }
    if lc.ends_with(".af") {
        return "animation";
    }
    if lc.ends_with(".agx") {
        return "behavior";
    }

    if lc.ends_with(".nif")
        || lc.ends_with(".dds")
        || lc.ends_with(".bgsm")
        || lc.ends_with(".bgem")
    {
        return "asset";
    }

    if lc.ends_with(".hkt") {
        return "skeleton";
    }

    // Skeleton HKX/XML: the path must contain "characterassets/" and the basename "skeleton".
    if lc.contains("/characterassets/") {
        let basename = norm.rsplit('/').next().unwrap_or("").to_lowercase();
        if basename.contains("skeleton") {
            return "skeleton";
        }
    }

    if lc.contains("/characters/") {
        return "character";
    }

    if lc.contains("/behaviors/") {
        return "behavior";
    }

    if lc.contains("/animations/") {
        return "animation";
    }

    // Project file: HKX/XML at same level as a Characters/ or Behaviors/ sibling dir
    let is_xml_or_hkx = lc.ends_with(".xml") || lc.ends_with(".hkx");
    if is_xml_or_hkx {
        if let Some(dir) = meshes_dir {
            let parent_rel = norm.rfind('/').map_or("", |i| &norm[..i]);
            let abs_parent = if parent_rel.is_empty() {
                dir.to_path_buf()
            } else {
                dir.join(parent_rel)
            };
            if source_vfs::is_dir(&abs_parent) {
                if let Ok(entries) = std::fs::read_dir(&abs_parent) {
                    for entry in entries.flatten() {
                        let name_lc = entry.file_name().to_string_lossy().to_lowercase();
                        if source_vfs::is_dir(&entry.path())
                            && (name_lc == "characters" || name_lc == "behaviors")
                        {
                            return "project";
                        }
                    }
                }
            }
        }
    }

    if lc.ends_with(".txt") {
        return "asset";
    }

    "unknown"
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    #[serde(skip)]
    pub abs_path: PathBuf,
    /// Forward-slash relative path under meshes_dir.
    pub rel_path: String,
    /// project, character, skeleton, behavior, animation, asset
    pub role: String,
    /// Weapon, Generic, Character, Creature, etc.
    pub category: String,
    /// Extension without dot: xml, hkx, hkt, nif, dds, etc.
    pub file_type: String,
    /// True if .xml or .agx (no unpacking needed).
    pub is_xml: bool,
}

const HAVOK_EXTENSIONS: &[&str] = &[".xml", ".hkx", ".hkt", ".af", ".rig", ".agx"];
const ASSET_EXTENSIONS: &[&str] = &[".nif", ".dds", ".bgsm", ".bgem", ".txt"];

fn is_known_extension(lc_name: &str) -> bool {
    HAVOK_EXTENSIONS
        .iter()
        .chain(ASSET_EXTENSIONS.iter())
        .any(|ext| lc_name.ends_with(ext))
}

/// Returns entries sorted by `rel_path`.
pub fn walk_meshes_dir(meshes_dir: &Path) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    walk_recursive(meshes_dir, meshes_dir, &mut entries);
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    entries
}

fn walk_recursive(meshes_dir: &Path, current: &Path, entries: &mut Vec<FileEntry>) {
    let Ok(read_dir) = std::fs::read_dir(current) else {
        return;
    };
    for item in read_dir.flatten() {
        let path = item.path();
        if source_vfs::is_dir(&path) {
            walk_recursive(meshes_dir, &path, entries);
        } else if source_vfs::is_file(&path) {
            let lc_name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !is_known_extension(&lc_name) {
                continue;
            }
            let rel = path
                .strip_prefix(meshes_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();

            let role = classify_role(&rel, Some(meshes_dir));
            if role == "unknown" {
                continue;
            }

            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();

            let category = classify_category(&rel).to_string();
            entries.push(FileEntry {
                abs_path: path,
                rel_path: rel.clone(),
                role: role.to_string(),
                category,
                file_type: ext.to_string(),
                is_xml: rel.ends_with(".xml") || rel.ends_with(".agx"),
            });
        }
    }
}
