pub mod af;
pub mod afx;
pub mod agx;
pub mod rig;

/// Every file with `extension` under the extracted Starfield `meshes` tree, for corpus tests.
#[cfg(test)]
pub(crate) fn corpus_files(extension: &str) -> Vec<std::path::PathBuf> {
    let root = std::env::var_os("MODKIT_STARFIELD_MESH_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../extracted/starfield/meshes")
        });
    let mut pending = vec![root];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if source_vfs::is_dir(&path) {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}
