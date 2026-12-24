//! Apply a pose delta to every `.hkx` animation in a folder and write the results elsewhere.

use std::path::{Path, PathBuf};

use super::PoseEdits;
use super::pose_writer::apply_pose_to_animation;
use crate::hkx::HkxFile;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileResult {
    pub filename: String,
    pub success: bool,
    pub message: String,
    pub dry_run: bool,
}

pub type ProgressFn<'a> = dyn FnMut(usize, usize, &str) + 'a;

/// `*.hkx` files under `folder`, sorted case-insensitively by full path.
pub fn discover_hkx_files(folder: &Path, recursive: bool) -> Vec<PathBuf> {
    fn walk(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if source_vfs::is_dir(&path) {
                if recursive {
                    walk(&path, recursive, out);
                }
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("hkx")) {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(folder, recursive, &mut files);
    files.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    files
}

/// Per-file errors are captured in the result and do not halt the run.
/// `progress` receives `(index starting at 1, total, relative path)`.
pub fn apply_pose_to_folder(
    pose: &PoseEdits,
    bone_names: &[String],
    animation_folder: &Path,
    output_folder: &Path,
    dry_run: bool,
    mut progress: Option<&mut ProgressFn>,
    recursive: bool,
) -> Vec<FileResult> {
    let files = discover_hkx_files(animation_folder, recursive);
    let total = files.len();
    let mut results = Vec::with_capacity(total);
    if total > 0 && !dry_run {
        let _ = std::fs::create_dir_all(output_folder);
    }
    for (i, src) in files.iter().enumerate() {
        let rel = src.strip_prefix(animation_folder).unwrap_or_else(|_| Path::new(src.file_name().unwrap_or_default()));
        let display = rel.to_string_lossy().replace('\\', "/");
        if let Some(cb) = progress.as_deref_mut() {
            cb(i + 1, total, &display);
        }
        if dry_run {
            results.push(FileResult {
                filename: display,
                success: true,
                message: "Dry run - would modify".into(),
                dry_run: true,
            });
            continue;
        }
        let outcome = process_file(src, &output_folder.join(rel), pose, bone_names);
        let (success, message) = match outcome {
            Ok(message) => (true, message),
            Err(message) => (false, message),
        };
        results.push(FileResult { filename: display, success, message, dry_run: false });
    }
    results
}

fn process_file(src: &Path, out_path: &Path, pose: &PoseEdits, bone_names: &[String]) -> Result<String, String> {
    let bytes = source_vfs::read(src).map_err(|e| e.to_string())?;
    let mut file = HkxFile::read(&bytes).map_err(|e| e.to_string())?;
    let result = apply_pose_to_animation(&mut file, pose, bone_names);
    if !result.success {
        return Err(result.message);
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(out_path, file.save()).map_err(|e| e.to_string())?;
    Ok(result.message)
}
