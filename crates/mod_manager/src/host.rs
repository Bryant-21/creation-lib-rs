//! Where the host app keeps things. The host builds one `HostPaths` and passes it to
//! `Controller::new`; every host binary also passes `HostPaths::native_builder` to
//! `runtime_helper_main`.

use crate::native_builder::Builder;
use std::path::{Path, PathBuf};

/// The apps' public repositories hold this library in a submodule.
const SOURCES: [&str; 2] = ["crates/mod_manager_vfs", "creation-lib-rs/crates/mod_manager_vfs"];

#[derive(Debug, Clone)]
pub struct HostPaths {
    pub data_dir: PathBuf,
    /// Read-only application root: the repository in development, the install folder when packaged.
    pub code_root: PathBuf,
    pub exe: PathBuf,
}

impl HostPaths {
    pub fn new(data_dir: impl Into<PathBuf>, code_root: impl Into<PathBuf>, exe: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            code_root: code_root.into(),
            exe: exe.into(),
        }
    }

    /// Resolution only: startup must never create a library.
    pub fn default_library(&self) -> PathBuf {
        self.data_dir.join("mod_manager").join("library")
    }

    /// The trimmed destination, else the current library, else the
    /// default; always absolute.
    pub fn library_path(&self, destination: &str, current: Option<&Path>) -> std::io::Result<PathBuf> {
        let destination = destination.trim();
        let chosen = if !destination.is_empty() {
            PathBuf::from(destination)
        } else if let Some(current) = current.filter(|p| !p.as_os_str().is_empty()) {
            current.to_path_buf()
        } else {
            self.default_library()
        };
        std::path::absolute(chosen)
    }

    /// Every host `main` calls this first: runs the runtime helper when argv asks for it and
    /// returns the exit code to use; `None` means start normally.
    pub fn dispatch_runtime_helper(&self) -> Option<i32> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        crate::runtime_helper::runtime_helper_main(&args, &self.native_builder())
    }

    /// The filespace source beside the code root and the payload shipped beside the exe. A
    /// checkout has the source and builds into `cache`; a packaged app has only the payload
    /// (`frozen`), so it never needs a compiler.
    pub fn native_builder(&self) -> Builder {
        let [local, submodule] = SOURCES.map(|source| self.code_root.join(source));
        let source = if submodule.is_dir() { submodule } else { local };
        Builder {
            frozen: !source.is_dir(),
            source,
            packaged: self
                .exe
                .parent()
                .unwrap_or(&self.code_root)
                .join("native")
                .join("mod_manager_vfs"),
            cache: self.data_dir.join("mod_manager").join("native_cache"),
            cmake: None,
            search_path: None,
        }
    }
}
