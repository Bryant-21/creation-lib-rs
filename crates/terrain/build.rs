#![expect(clippy::disallowed_methods, reason = "build script: reads the crate's own files")]
// Keys the reusable .btd4 sidecar: any change to this crate's code invalidates it.
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.push(path);
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src");
    let mut files = Vec::new();
    collect(Path::new("src"), &mut files);
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for file in files {
        file.to_string_lossy().replace('\\', "/").hash(&mut hasher);
        // CRLF/LF checkouts of the same source must agree.
        String::from_utf8_lossy(&std::fs::read(&file).unwrap()).replace("\r\n", "\n").hash(&mut hasher);
    }
    println!("cargo:rustc-env=TERRAIN_SOURCE_HASH={:016x}", hasher.finish());
}
