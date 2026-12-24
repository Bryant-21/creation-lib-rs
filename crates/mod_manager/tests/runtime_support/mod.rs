#![allow(dead_code)]

use mod_manager::library::Library;
use mod_manager::mo2_inspection::{ImportPreview, inspect};
use mod_manager::op::CancelToken;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn pe(path: &Path, machine: u16) -> PathBuf {
    let mut content = vec![0u8; 128];
    content[..2].copy_from_slice(b"MZ");
    content[60..64].copy_from_slice(&64u32.to_le_bytes());
    content[64..68].copy_from_slice(b"PE\0\0");
    content[68..70].copy_from_slice(&machine.to_le_bytes());
    std::fs::write(path, content).unwrap();
    path.to_path_buf()
}

pub fn preview(source: &Path) -> ImportPreview {
    inspect(source, &CancelToken::new(), &BTreeMap::new()).unwrap()
}

/// A running session whose helper is this test process, so the library counts it as active.
pub fn running_session(library_root: &Path, name: &str) -> PathBuf {
    let session = library_root.join("runtime/sessions").join(name);
    std::fs::create_dir_all(&session).unwrap();
    let identity = mod_manager::process_identity::current_process_identity().unwrap();
    std::fs::write(
        session.join("status.json"),
        json!({"state": "running", "helper_pid": identity.pid, "helper_identity": identity,
               "pid": identity.pid, "process_identity": identity, "children": [],
               "child_identities": []})
        .to_string(),
    )
    .unwrap();
    session
}

pub fn first_profile(library: &Library) -> String {
    library.profiles().unwrap().remove(0).id
}
