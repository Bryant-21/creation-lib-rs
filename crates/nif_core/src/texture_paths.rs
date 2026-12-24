//! Cuts absolute `BSShaderTextureSet` texture paths back to Data-relative form on save
//! (port of `_normalize_texture_paths` in `nif_file.py`).
use crate::model::{NifFile, NifValue};

const DATA_ROOTS: [&str; 12] = [
    "textures", "materials", "meshes", "sound", "music", "video", "programs", "interface", "scripts", "strings",
    "lodsettings", "grass",
];
const TERRAIN_ROOT: &str = "terrain";
const BACKSLASH: char = '\u{5c}';

fn is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    let is_sep = |c: u8| c == b'/' || c == BACKSLASH as u8;
    b.first().is_some_and(|&c| is_sep(c)) || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && is_sep(b[2]))
}

/// Strips an absolute prefix off an asset path; relative paths are returned unchanged. Absolute
/// paths with no Data root keep their full text with `/` turned into `\`.
pub fn normalize_texture_path(path: &str) -> String {
    if !is_absolute(path) {
        return path.to_owned();
    }
    let candidate = path.replace('/', "\\");
    // `.` does not cross a newline, so the match and the rest of the path stop there.
    let line = candidate.split('\n').next().unwrap_or("");
    let lower = line.to_ascii_lowercase();
    let start = (0..lower.len()).filter(|&i| lower.is_char_boundary(i)).find(|&i| {
        DATA_ROOTS.iter().chain(std::iter::once(&TERRAIN_ROOT)).any(|root| {
            lower[i..].strip_prefix(root).is_some_and(|rest| rest.starts_with(BACKSLASH))
        })
    });
    match start {
        Some(i) => line[i..].to_owned(),
        None => candidate,
    }
}

impl NifFile {
    pub fn normalize_texture_paths(&mut self) {
        for block in self.blocks.iter_mut().filter(|b| b.type_name == "BSShaderTextureSet") {
            let Some(NifValue::Array(textures)) = block.get_field_mut("Textures") else { continue };
            for texture in textures {
                if let NifValue::String(text) = texture {
                    *text = normalize_texture_path(text);
                }
            }
        }
    }
}
