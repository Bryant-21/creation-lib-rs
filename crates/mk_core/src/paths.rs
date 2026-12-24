//! Locations of the toolkit's writable and bundled directories.
//!
//! Library code takes explicit paths; only app/CLI entry points call `AppPaths::discover`.
//! A shipped exe uses `<root>/settings`, `<root>/logs` and `<root>/resource`.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The calling crate's folder for [`AppPaths::crate_resource_dir`]; empty in a shipped build (`B21_SHIP` set while
/// compiling), which may not name a folder of the machine it was built on.
#[macro_export]
macro_rules! dev_manifest_dir {
    () => {
        match option_env!("B21_SHIP") {
            Some(_) => "",
            None => env!("CARGO_MANIFEST_DIR"),
        }
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    app_root: PathBuf,
}

fn looks_like_project_root(path: &Path) -> bool {
    source_vfs::is_dir(&path.join("resource"))
        && source_vfs::read_to_string(path.join("Cargo.toml")).is_ok_and(|toml| toml.contains("[workspace]"))
}

/// `MOD_ROOT`, then `start` and its parents, then the working directory and its parents.
pub fn find_project_root(start: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = env::var_os("MOD_ROOT").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())
        && let Ok(candidate) = fs::canonicalize(&root)
            && looks_like_project_root(&candidate) {
                return Some(candidate);
            }
    let cwd = env::current_dir().ok();
    cwd.iter()
        .map(PathBuf::as_path)
        .chain(start)
        .flat_map(|seed| seed.ancestors())
        .find(|dir| looks_like_project_root(dir))
        .map(Path::to_path_buf)
}

impl AppPaths {
    pub fn new(app_root: impl Into<PathBuf>) -> Self {
        Self { app_root: app_root.into() }
    }

    /// A shipped exe (resources beside it) uses its own directory; otherwise the dev project
    /// root found from the cwd or the exe, else the exe's directory.
    pub fn discover() -> Self {
        Self::discover_from(Self::exe_dir())
    }

    fn discover_from(exe_dir: PathBuf) -> Self {
        if source_vfs::is_dir(&exe_dir.join("resource")) {
            return Self::new(exe_dir);
        }
        let root = find_project_root(Some(&exe_dir)).unwrap_or(exe_dir);
        Self::new(root)
    }

    /// Directory of the running executable; never walks up to a project-root marker.
    pub fn exe_dir() -> PathBuf {
        env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    pub fn code_root(&self) -> &Path {
        &self.app_root
    }

    pub fn resource_dir(&self) -> PathBuf {
        self.app_root.join("resource")
    }

    pub fn unreal_exporter(&self) -> PathBuf {
        let shipped = self.resource_dir().join("bethesda_unreal/BACUP.Unreal.exe");
        let dev = self.app_root.join("devtools/bethesda_unreal/bin/Debug/net10.0/BACUP.Unreal.exe");
        if !source_vfs::is_file(&shipped) && source_vfs::is_file(&dev) { dev } else { shipped }
    }

    /// The `.usmap` for `game` that ships beside the exporter; used when the player has not picked one.
    pub fn unreal_mappings(&self, game: &str) -> PathBuf {
        self.unreal_exporter().with_file_name(format!("{game}.usmap"))
    }

    /// A crate's runtime resource dir. Shipped: `<app_root>/resource/<crate_dir>/<rel>`, mirroring the
    /// checkout's `crates/<crate_dir>/<rel>`. Dev: `<manifest_dir>/<rel>` (callers pass
    /// `dev_manifest_dir!()`), then `<app_root>/crates/<crate_dir>/<rel>`, because a target dir
    /// shared between worktrees can bake in a deleted worktree's manifest dir. None found: the shipped
    /// path, so errors name where the resources belong.
    pub fn crate_resource_dir(&self, crate_dir: &str, manifest_dir: &str, rel: &str) -> PathBuf {
        let shipped = self.resource_dir().join(crate_dir).join(rel);
        let dev = [Path::new(manifest_dir).join(rel), self.app_root.join("crates").join(crate_dir).join(rel)];
        if source_vfs::is_dir(&shipped) {
            return shipped;
        }
        dev.into_iter().find(|dir| source_vfs::is_dir(&dir)).unwrap_or(shipped)
    }

    pub fn db_dir(&self) -> PathBuf {
        self.app_root.join("data")
    }

    pub fn settings_config_dir(&self) -> PathBuf {
        self.app_root.join("settings")
    }

    pub fn shared_settings_path(&self) -> PathBuf {
        self.settings_config_dir().join("shared_settings.json")
    }

    pub fn variant_settings_path(&self, variant_id: &str) -> PathBuf {
        self.settings_config_dir().join("variants").join(format!("{variant_id}.json"))
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.app_root.join("logs")
    }

    /// The settings directory, created if missing (hello_imgui `.ini` files live there).
    pub fn ini_dir(&self) -> io::Result<PathBuf> {
        let dir = self.settings_config_dir();
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_root_needs_workspace_manifest_and_resource_dir() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[workspace]
").unwrap();
        assert!(!looks_like_project_root(tmp.path()));
        fs::create_dir_all(tmp.path().join("resource")).unwrap();
        assert!(looks_like_project_root(tmp.path()));
    }

    #[test]
    fn shipped_exe_dir_with_resources_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]
").unwrap();
        fs::create_dir_all(root.join("resource")).unwrap();
        let exe_dir = root.join("dist").join("App");
        fs::create_dir_all(exe_dir.join("resource")).unwrap();
        assert_eq!(AppPaths::discover_from(exe_dir.clone()).app_root(), exe_dir);
    }

    #[test]
    fn crate_resource_dir_prefers_shipped_and_skips_missing_manifest_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let app = AppPaths::new(tmp.path().join("app"));
        let manifest = tmp.path().join("checkout/crates/havok");
        let manifest_str = manifest.to_str().unwrap();
        let shipped = tmp.path().join("app/resource/havok/resources");

        assert_eq!(app.crate_resource_dir("havok", manifest_str, "resources"), shipped);
        fs::create_dir_all(manifest.join("resources")).unwrap();
        assert_eq!(app.crate_resource_dir("havok", manifest_str, "resources"), manifest.join("resources"));
        fs::create_dir_all(&shipped).unwrap();
        assert_eq!(app.crate_resource_dir("havok", manifest_str, "resources"), shipped);

        let stale = tmp.path().join("deleted-worktree/crates/havok");
        let checkout = tmp.path().join("app/crates/havok/resources");
        fs::remove_dir_all(&shipped).unwrap();
        fs::create_dir_all(&checkout).unwrap();
        assert_eq!(app.crate_resource_dir("havok", stale.to_str().unwrap(), "resources"), checkout);
    }
}
