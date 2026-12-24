use std::path::Path;

/// Normalize any asset path to a lowercase, forward-slash, data-relative key.
pub fn normalize_rel(path: &str) -> String {
    let p = path.trim().trim_matches('\0').replace('\\', "/");
    let p = p.trim_start_matches('/').to_ascii_lowercase();
    if let Some((_, rest)) = p.split_once("/data/") {
        rest.to_string()
    } else {
        p.strip_prefix("data/").map(str::to_string).unwrap_or(p)
    }
}

pub fn normalize_texture_member(path: &str) -> String {
    let n = normalize_rel(path);
    if n.is_empty() || n.starts_with("textures/") {
        n
    } else {
        format!("textures/{n}")
    }
}

/// Unparseable or missing files yield an empty vec (the caller logs).
pub fn read_material_texture_paths(material_abs: &Path) -> Vec<String> {
    let Ok(bytes) = source_vfs::read(material_abs) else {
        return Vec::new();
    };
    let ext = material_abs
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut raw: Vec<String> = Vec::new();
    if ext == "bgem" {
        if let Ok(d) = crate::bgem::parse(&bytes) {
            raw.push(d.BaseTexture);
            raw.push(d.GrayscaleTexture);
            raw.push(d.EnvmapTexture);
            raw.push(d.NormalTexture);
            raw.push(d.EnvmapMaskTexture);
            raw.extend(
                [d.SpecularTexture, d.LightingTexture, d.GlowTexture]
                    .into_iter()
                    .flatten(),
            );
        }
    } else if let Ok(d) = crate::bgsm::parse(&bytes) {
        raw.push(d.DiffuseTexture);
        raw.push(d.NormalTexture);
        raw.push(d.SmoothSpecTexture);
        raw.push(d.GreyscaleTexture);
        raw.extend(
            [
                d.EnvmapTexture,
                d.GlowTexture,
                d.SpecularTexture,
                d.LightingTexture,
            ]
            .into_iter()
            .flatten(),
        );
    }
    let mut out: Vec<String> = Vec::new();
    for s in raw {
        let n = normalize_texture_member(&s);
        if !n.is_empty() && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}
