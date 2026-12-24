use std::path::Path;

use crate::{bgem, bgsm};

fn normalize_path(p: &str) -> String {
    p.replace('\\', "/").trim_matches('\0').trim().to_lowercase()
}

fn o(s: &Option<String>) -> Option<&str> {
    s.as_deref()
}

fn collect(slots: &[(&str, Option<&str>)]) -> Vec<(String, String)> {
    slots
        .iter()
        .filter_map(|(slot, value)| {
            let v = (*value)?;
            (!v.trim_matches('\0').trim().is_empty()).then(|| ((*slot).to_owned(), normalize_path(v)))
        })
        .collect()
}

/// `("bgsm"|"bgem", [(slot, normalized path)])` for a material file; `None` if missing or invalid.
pub fn parse_material_textures(path: &Path) -> Option<(&'static str, Vec<(String, String)>)> {
    let bytes = source_vfs::read(path).ok()?;
    match path.extension()?.to_str()?.to_lowercase().as_str() {
        "bgsm" => {
            let m = bgsm::parse(&bytes).ok()?;
            Some((
                "bgsm",
                collect(&[
                    ("DiffuseTexture", Some(m.DiffuseTexture.as_str())),
                    ("NormalTexture", Some(m.NormalTexture.as_str())),
                    ("SmoothSpecTexture", Some(m.SmoothSpecTexture.as_str())),
                    ("GreyscaleTexture", Some(m.GreyscaleTexture.as_str())),
                    ("EnvmapTexture", o(&m.EnvmapTexture)),
                    ("GlowTexture", o(&m.GlowTexture)),
                    ("InnerLayerTexture", o(&m.InnerLayerTexture)),
                    ("WrinklesTexture", o(&m.WrinklesTexture)),
                    ("DisplacementTexture", o(&m.DisplacementTexture)),
                    ("SpecularTexture", o(&m.SpecularTexture)),
                    ("LightingTexture", o(&m.LightingTexture)),
                    ("FlowTexture", o(&m.FlowTexture)),
                    ("DistanceFieldAlphaTexture", o(&m.DistanceFieldAlphaTexture)),
                ]),
            ))
        }
        "bgem" => {
            let m = bgem::parse(&bytes).ok()?;
            Some((
                "bgem",
                collect(&[
                    ("BaseTexture", Some(m.BaseTexture.as_str())),
                    ("GrayscaleTexture", Some(m.GrayscaleTexture.as_str())),
                    ("EnvmapTexture", Some(m.EnvmapTexture.as_str())),
                    ("NormalTexture", Some(m.NormalTexture.as_str())),
                    ("EnvmapMaskTexture", Some(m.EnvmapMaskTexture.as_str())),
                    ("SpecularTexture", o(&m.SpecularTexture)),
                    ("LightingTexture", o(&m.LightingTexture)),
                    ("GlowTexture", o(&m.GlowTexture)),
                    ("GlassRoughnessScratch", o(&m.GlassRoughnessScratch)),
                    ("GlassDirtOverlay", o(&m.GlassDirtOverlay)),
                ]),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_normalized_slots_from_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bgsm");
        let mut m = crate::synthetic::synthetic_bgsm();
        m.DiffuseTexture = "Textures\\A\\X_D.dds\0".to_owned();
        m.NormalTexture = String::new();
        std::fs::write(&p, bgsm::write(&m)).unwrap();
        let (kind, slots) = parse_material_textures(&p).unwrap();
        assert_eq!(kind, "bgsm");
        assert!(slots.contains(&("DiffuseTexture".to_owned(), "textures/a/x_d.dds".to_owned())));
        assert!(!slots.iter().any(|(s, _)| s == "NormalTexture"));
        assert!(parse_material_textures(&dir.path().join("none.bgsm")).is_none());
    }
}
