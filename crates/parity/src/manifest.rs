//! File-tree manifests in the `$MK_PARITY_DIR/regen/*/manifests/*.tsv` format: one line per file,
//! `relative/path<TAB>size<TAB>blake3-hex`, `/` separators, sorted by path. Extra columns
//! (the deploy manifests carry an mtime) are ignored when reading.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::ParityError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub path: String,
    pub size: u64,
    pub blake3: String,
}

pub fn build_manifest(root: &Path) -> Result<Vec<ManifestEntry>, ParityError> {
    let mut entries = Vec::new();
    collect(root, root, &mut entries)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<ManifestEntry>) -> Result<(), ParityError> {
    for entry in std::fs::read_dir(dir).map_err(|source| io_err(dir, source))? {
        let entry = entry.map_err(|source| io_err(dir, source))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| io_err(&path, source))?;
        if file_type.is_dir() {
            collect(root, &path, out)?;
        } else if file_type.is_file() {
            out.push(hash_file(root, &path)?);
        }
    }
    Ok(())
}

fn hash_file(root: &Path, path: &Path) -> Result<ManifestEntry, ParityError> {
    let file = File::open(path).map_err(|source| io_err(path, source))?;
    let mut hasher = blake3::Hasher::new();
    hasher
        .update_reader(&file)
        .map_err(|source| io_err(path, source))?;
    let size = file.metadata().map_err(|source| io_err(path, source))?.len();
    let relative = path.strip_prefix(root).unwrap_or(path);
    let relative = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(ManifestEntry {
        path: relative,
        size,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

pub fn write_manifest(entries: &[ManifestEntry], path: &Path) -> Result<(), ParityError> {
    let mut file = File::create(path).map_err(|source| io_err(path, source))?;
    for entry in entries {
        writeln!(file, "{}\t{}\t{}", entry.path, entry.size, entry.blake3)
            .map_err(|source| io_err(path, source))?;
    }
    Ok(())
}

pub fn read_manifest(path: &Path) -> Result<Vec<ManifestEntry>, ParityError> {
    let text = std::fs::read_to_string(path).map_err(|source| io_err(path, source))?;
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let malformed = |reason: &str| ParityError::Manifest {
            path: path.to_path_buf(),
            line: index + 1,
            reason: reason.to_string(),
        };
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 3 {
            return Err(malformed("expected path, size and blake3 columns"));
        }
        let size = fields[1]
            .parse()
            .map_err(|_| malformed("size is not an integer"))?;
        entries.push(ManifestEntry {
            path: fields[0].to_string(),
            size,
            blake3: fields[2].to_string(),
        });
    }
    Ok(entries)
}

/// Differences between two manifests: files missing from `actual`, extra in `actual`, and
/// files whose size or hash changed.
pub fn compare_manifests(expected: &[ManifestEntry], actual: &[ManifestEntry]) -> Vec<String> {
    let exp: BTreeMap<&str, &ManifestEntry> = expected.iter().map(|e| (e.path.as_str(), e)).collect();
    let act: BTreeMap<&str, &ManifestEntry> = actual.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut out = Vec::new();
    for (path, exp_entry) in &exp {
        match act.get(path) {
            None => out.push(format!("missing in actual: {path}")),
            Some(act_entry) => {
                if exp_entry.size != act_entry.size {
                    out.push(format!(
                        "size differs: {path} expected {}, got {}",
                        exp_entry.size, act_entry.size
                    ));
                }
                if exp_entry.blake3 != act_entry.blake3 {
                    out.push(format!(
                        "blake3 differs: {path} expected {}, got {}",
                        exp_entry.blake3, act_entry.blake3
                    ));
                }
            }
        }
    }
    for path in act.keys().filter(|path| !exp.contains_key(*path)) {
        out.push(format!("extra in actual: {path}"));
    }
    out
}

pub fn compare_tree(root: &Path, golden: &Path) -> Result<Vec<String>, ParityError> {
    let expected = read_manifest(golden)?;
    let actual = build_manifest(root)?;
    Ok(compare_manifests(&expected, &actual))
}

fn io_err(path: &Path, source: std::io::Error) -> ParityError {
    ParityError::Io {
        path: PathBuf::from(path),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tree(root: &Path) {
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::write(root.join("b.txt"), b"bravo").unwrap();
        std::fs::write(root.join("sub/deep/a.bin"), b"alpha").unwrap();
    }

    fn entry(path: &str, size: u64, hash: &str) -> ManifestEntry {
        ManifestEntry {
            path: path.to_string(),
            size,
            blake3: hash.to_string(),
        }
    }

    #[test]
    fn build_manifest_is_sorted_with_slash_paths_and_blake3() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let entries = build_manifest(dir.path()).unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["b.txt", "sub/deep/a.bin"]);
        assert_eq!(entries[0].size, 5);
        assert_eq!(entries[0].blake3, blake3::hash(b"bravo").to_hex().to_string());
    }

    #[test]
    fn read_manifest_ignores_extra_columns_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let tsv = dir.path().join("deploy.tsv");
        std::fs::write(&tsv, "a.esp\t12\tabc123\t1700000000\r\n\r\nb.nif\t3\tdef456\r\n").unwrap();
        assert_eq!(
            read_manifest(&tsv).unwrap(),
            vec![entry("a.esp", 12, "abc123"), entry("b.nif", 3, "def456")]
        );
    }

    #[test]
    fn read_manifest_rejects_short_and_non_numeric_lines() {
        let dir = tempfile::tempdir().unwrap();
        let tsv = dir.path().join("bad.tsv");
        std::fs::write(&tsv, "ok\t1\thash\nonly-path\n").unwrap();
        let err = read_manifest(&tsv).unwrap_err();
        assert!(matches!(err, ParityError::Manifest { line: 2, .. }), "{err}");

        std::fs::write(&tsv, "x\tbig\thash\n").unwrap();
        let err = read_manifest(&tsv).unwrap_err();
        assert!(matches!(err, ParityError::Manifest { line: 1, .. }), "{err}");
    }

    #[test]
    fn compare_manifests_reports_missing_extra_size_and_hash() {
        let expected = vec![
            entry("gone.txt", 1, "h1"),
            entry("same.txt", 2, "h2"),
            entry("resized.txt", 3, "h3"),
            entry("rehashed.txt", 4, "h4"),
        ];
        let actual = vec![
            entry("same.txt", 2, "h2"),
            entry("resized.txt", 9, "h3"),
            entry("rehashed.txt", 4, "zz"),
            entry("new.txt", 5, "h5"),
        ];
        assert_eq!(
            compare_manifests(&expected, &actual),
            vec![
                "missing in actual: gone.txt",
                "blake3 differs: rehashed.txt expected h4, got zz",
                "size differs: resized.txt expected 3, got 9",
                "extra in actual: new.txt",
            ]
        );
    }

    #[test]
    fn compare_tree_checks_a_directory_against_golden() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let golden_dir = tempfile::tempdir().unwrap();
        let golden = golden_dir.path().join("golden.tsv");
        write_manifest(&build_manifest(dir.path()).unwrap(), &golden).unwrap();
        assert!(compare_tree(dir.path(), &golden).unwrap().is_empty());

        std::fs::write(dir.path().join("b.txt"), b"changed!").unwrap();
        let diffs = compare_tree(dir.path(), &golden).unwrap();
        assert_eq!(diffs.len(), 2, "{diffs:?}");
        assert!(diffs[0].starts_with("size differs: b.txt"), "{diffs:?}");
        assert!(diffs[1].starts_with("blake3 differs: b.txt"), "{diffs:?}");
    }
}
