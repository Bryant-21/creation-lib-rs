//! Golden load/compare helpers shared by parity tests. Goldens live under `$MK_PARITY_DIR`;
//! tests skip (not fail) when it is unset.

mod error;
mod esp;
mod image_diff;
mod json;
mod manifest;

use std::path::PathBuf;

pub use error::ParityError;
pub use esp::{RecordDiff, RecordDiffKind, diff_parsed, diff_plugins};
pub use image_diff::{ImageDiff, diff_png};
pub use json::{compare_json_files, json_diff};
pub use manifest::{ManifestEntry, build_manifest, compare_manifests, compare_tree, read_manifest, write_manifest};

/// `$MK_PARITY_DIR` with `/` turned into `\` on Windows: the recorded baselines hold absolute paths in
/// backslash form, so joined paths must match that spelling.
pub fn parity_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("MK_PARITY_DIR")?;
    Some(PathBuf::from(normalize_dir(&raw.to_string_lossy())))
}

fn normalize_dir(raw: &str) -> String {
    if cfg!(windows) {
        raw.replace('/', "\\")
    } else {
        raw.to_string()
    }
}

/// Binds the parity directory in a test, or returns early (skipped) when `MK_PARITY_DIR` is unset.
#[macro_export]
macro_rules! skip_unless_parity {
    () => {
        match $crate::parity_dir() {
            Some(dir) => dir,
            None => {
                eprintln!("skipped {}: MK_PARITY_DIR is not set", module_path!());
                return;
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::normalize_dir;

    #[test]
    fn normalize_dir_uses_backslashes_only_on_windows() {
        let got = normalize_dir("D:/parity/data");
        if cfg!(windows) {
            assert_eq!(got, "D:\\parity\\data");
        } else {
            assert_eq!(got, "D:/parity/data");
        }
    }
}
