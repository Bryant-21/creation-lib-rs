use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchTarget {
    pub workspace_id: &'static str,
    pub path: String,
}

/// `nxm:` links keep their raw text.
pub fn resolve_launch_target(path: &str) -> Option<LaunchTarget> {
    if path.is_empty() {
        return None;
    }
    if path.to_lowercase().starts_with("nxm:") {
        return Some(LaunchTarget { workspace_id: "mod_manager", path: path.to_string() });
    }
    let resolved = std::path::absolute(path).map_or_else(|_| path.to_string(), |p| p.to_string_lossy().into_owned());
    let file = Path::new(&resolved);
    let extension = file.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_lowercase();
    let workspace_id = match extension.as_str() {
        "zip" | "7z" | "rar" | "fomod" => "mod_manager",
        "nif" => "nif",
        "bgsm" | "bgem" => "materials",
        "psc" | "pex" => "papyrus",
        "hkx" if file.file_name().is_some_and(|name| name.eq_ignore_ascii_case("behavior.hkx")) => "behavior",
        "hkx" => "hkx_viewer",
        "bsa" | "ba2" => "bsa_viewer",
        "esp" | "esm" | "esl" => "esp_editor",
        _ => return None,
    };
    Some(LaunchTarget { workspace_id, path: resolved })
}
