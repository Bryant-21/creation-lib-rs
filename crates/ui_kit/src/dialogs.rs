// Native file and folder dialogs (rfd). Each call blocks until the dialog closes.
use std::path::{Path, PathBuf};

use rfd::FileDialog;

/// `(name, patterns)` where patterns are glob extensions separated by `;` or spaces, e.g. `("Archives", "*.ba2;*.bsa")`.
pub type FileFilter<'a> = (&'a str, &'a str);

fn extensions(patterns: &str) -> Vec<String> {
    patterns
        .split([';', ' ', ','])
        .filter_map(|p| p.trim().strip_prefix("*.").map(str::to_owned))
        .filter(|ext| ext != "*")
        .collect()
}

fn dialog(title: &str, filters: &[FileFilter], default_path: &str) -> FileDialog {
    let mut dialog = FileDialog::new().set_title(title);
    for (name, patterns) in filters {
        let exts = extensions(patterns);
        if !exts.is_empty() {
            dialog = dialog.add_filter(*name, &exts);
        }
    }
    let start = Path::new(default_path);
    if !default_path.is_empty() {
        dialog = dialog.set_directory(if start.is_file() { start.parent().unwrap_or(start) } else { start });
    }
    dialog
}

pub fn pick_folder(title: &str, default_path: &str) -> Option<PathBuf> {
    dialog(title, &[], default_path).pick_folder()
}

pub fn pick_file(title: &str, filters: &[FileFilter], default_path: &str) -> Option<PathBuf> {
    dialog(title, filters, default_path).pick_file()
}

pub fn pick_save_file(
    title: &str,
    filters: &[FileFilter],
    default_ext: &str,
    initial_file: &str,
    default_path: &str,
) -> Option<PathBuf> {
    let mut dialog = dialog(title, filters, default_path);
    if !initial_file.is_empty() {
        dialog = dialog.set_file_name(initial_file);
    }
    dialog.save_file().map(|path| with_default_extension(path, default_ext))
}

fn with_default_extension(path: PathBuf, default_ext: &str) -> PathBuf {
    if default_ext.is_empty() || path.extension().is_some() {
        return path;
    }
    path.with_extension(default_ext.trim_start_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_become_extensions() {
        assert_eq!(extensions("*.ba2;*.bsa"), ["ba2", "bsa"]);
        assert_eq!(extensions("*.zip *.7z"), ["zip", "7z"]);
        assert!(extensions("*.*").is_empty());
    }

    #[test]
    fn default_extension_only_added_when_missing() {
        assert_eq!(with_default_extension("a/b".into(), ".json"), PathBuf::from("a/b.json"));
        assert_eq!(with_default_extension("a/b.txt".into(), "json"), PathBuf::from("a/b.txt"));
    }
}
