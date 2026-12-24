use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const INDEX_REVISION: &str = "4";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrealSource {
    pub game_id: String,
    pub paks: PathBuf,
    pub usmap: PathBuf,
    pub engine: String,
    pub exporter: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SourceStamp {
    paks: PathBuf,
    usmap_sha256: String,
    exporter: PathBuf,
    archives: Vec<(String, u64, u128)>,
    reader_files: Vec<(String, u64, u128)>,
}

fn file_stamps(directory: &Path, extensions: &[&str]) -> Result<Vec<(String, u64, u128)>, String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if !path.extension().is_some_and(|ext| extensions.iter().any(|expected| ext.eq_ignore_ascii_case(expected))) { continue; }
        let metadata = entry.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() { continue; }
        let modified = metadata.modified().map_err(|e| e.to_string())?.duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
        files.push((entry.file_name().to_string_lossy().into_owned(), metadata.len(), modified));
    }
    files.sort();
    Ok(files)
}

// Every cached-export validation stamps the source; hashing the mapping once per (path, size, mtime) keeps that cheap.
fn usmap_sha256(path: &Path) -> Result<String, String> {
    static HASHES: std::sync::Mutex<Vec<((PathBuf, u64, std::time::SystemTime), String)>> = std::sync::Mutex::new(Vec::new());
    let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let key = (path.to_path_buf(), metadata.len(), metadata.modified().map_err(|e| e.to_string())?);
    if let Some((_, hash)) = HASHES.lock().unwrap().iter().find(|(cached, _)| *cached == key) { return Ok(hash.clone()); }
    let hash = format!("{:X}", Sha256::digest(source_vfs::read(path).map_err(|e| e.to_string())?));
    HASHES.lock().unwrap().push((key, hash.clone()));
    Ok(hash)
}

impl UnrealSource {
    pub fn localization_resource(&self) -> Result<String, String> {
        let content = crate::game_profiles::get_profile(&self.game_id)
            .and_then(|profile| profile.unreal_content_subpath)
            .ok_or("Source has no Unreal content layout")?;
        Ok(format!("{content}/Localization/Game/en/Game.locres"))
    }

    fn stamp(&self) -> Result<SourceStamp, String> {
        if let Some((label, path)) = self.missing_inputs().first() { return Err(format!("Missing {label}: {}", path.display())); }
        Ok(SourceStamp {
            paks: std::fs::canonicalize(&self.paks).map_err(|e| e.to_string())?,
            usmap_sha256: usmap_sha256(&self.usmap)?,
            exporter: std::fs::canonicalize(&self.exporter).map_err(|e| e.to_string())?,
            archives: file_stamps(&self.paks, &["pak", "utoc", "ucas"] )?,
            reader_files: file_stamps(self.exporter.parent().ok_or("Reader has no parent directory")?, &["exe", "dll", "json"] )?,
        })
    }

    fn validate_export(&self, manifest: &Value, operation: &str, package: &str, stamp: &SourceStamp) -> Result<(), String> {
        if manifest["schema"] != "bethesda-unreal-export-v1" || manifest["operation"] != operation
            || !manifest["source"].as_str().is_some_and(|source| source.eq_ignore_ascii_case(package)) || manifest["engine"] != self.engine || manifest["game"] != self.game_id
            || manifest["usmap_sha256"] != stamp.usmap_sha256 {
            return Err("Unreal export manifest does not match its request or mapping".into());
        }
        Ok(())
    }

    pub fn read_export(&self, operation: &str, package: &str, directory: &Path) -> Result<Value, String> {
        let manifest: Value = serde_json::from_slice(&source_vfs::read(directory.join("manifest.json")).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Invalid Unreal export manifest: {e}"))?;
        self.validate_cached_export(&manifest, operation, package)?;
        Ok(manifest)
    }

    pub fn validate_cached_export(&self, manifest: &Value, operation: &str, package: &str) -> Result<(), String> {
        let stamp = self.stamp()?;
        self.validate_export(&manifest, operation, package, &stamp)?;
        let cached: SourceStamp = serde_json::from_value(manifest["source_stamp"].clone())
            .map_err(|_| "Unreal cached export has no source stamp; re-export it".to_string())?;
        if cached != stamp { return Err("Unreal source archives, mapping or reader changed; re-export cached assets".into()); }
        Ok(())
    }
    pub fn for_game(game: &str, root: &Path, usmap: PathBuf, app: &crate::paths::AppPaths) -> Option<Self> {
        let profile = crate::game_profiles::get_profile(game)?;
        let content = profile.unreal_content_subpath?;
        let engine = profile.unreal_version?;
        let root = crate::path_detector::install_root_from_path(game, &root.to_string_lossy())?;
        let usmap = if usmap.as_os_str().is_empty() { app.unreal_mappings(game) } else { usmap };
        Some(Self { game_id: game.into(), paks: root.join(content).join("Paks"), usmap,
            engine: engine.into(), exporter: app.unreal_exporter() })
    }

    pub fn write_inventory(&self, destination: &Path, cancel: &AtomicBool) -> Result<(), String> {
        std::fs::create_dir_all(destination).map_err(|e| e.to_string())?;
        let revision = destination.join("unreal_index_revision");
        if source_vfs::exists(&revision) { std::fs::remove_file(&revision).map_err(|e| e.to_string())?; }
        let stage = tempfile::tempdir_in(destination).map_err(|e| e.to_string())?;
        let manifest = self.export("inventory", "", &stage.path().join("inventory"), cancel)?;
        if self.game_id == "oblivionremastered" {
            let localization = self.export("localization", &self.localization_resource()?, &stage.path().join("localization"), cancel)?;
            let mut file = tempfile::NamedTempFile::new_in(destination).map_err(|e| e.to_string())?;
            serde_json::to_writer(&mut file, &localization).map_err(|e| e.to_string())?;
            file.persist(destination.join("unreal_localization.json")).map_err(|e| e.to_string())?;
            let bindings = self.export("oblivion-forms", "", &stage.path().join("bindings"), cancel)?;
            let mut file = tempfile::NamedTempFile::new_in(destination).map_err(|e| e.to_string())?;
            serde_json::to_writer(&mut file, &bindings).map_err(|e| e.to_string())?;
            file.persist(destination.join("unreal_bindings.json")).map_err(|e| e.to_string())?;
        }
        let mut file = tempfile::NamedTempFile::new_in(destination).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut file, &manifest).map_err(|e| e.to_string())?;
        file.persist(destination.join("unreal_inventory.json")).map_err(|e| e.to_string())?;
        std::fs::write(revision, INDEX_REVISION).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn missing_inputs(&self) -> Vec<(&'static str, &Path)> {
        let mut missing = Vec::new();
        if !source_vfs::is_dir(&self.paks) { missing.push(("Unreal archive directory", self.paks.as_path())); }
        if !source_vfs::is_file(&self.usmap) { missing.push(("Unreal .usmap mapping", self.usmap.as_path())); }
        if !source_vfs::is_file(&self.exporter) { missing.push(("BACUP Unreal exporter", self.exporter.as_path())); }
        missing
    }

    pub fn export(&self, operation: &str, package: &str, output: &Path, cancel: &AtomicBool) -> Result<Value, String> {
        if let Some((label, path)) = self.missing_inputs().first() {
            return Err(format!("Missing {label}: {}", path.display()));
        }
        if cancel.load(Ordering::Relaxed) { return Err("cancelled".into()); }
        let stamp = self.stamp()?;
        let parent = output.parent().ok_or("Export output needs a parent directory")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut request = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut request, &json!({
            "schema": 1, "paks": self.paks, "usmap": self.usmap, "engine": self.engine, "game": self.game_id,
            "operation": operation, "package": package, "output": output,
        })).map_err(|e| e.to_string())?;
        let request = request.into_temp_path();
        let log = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        let stdout = log.reopen().map_err(|e| e.to_string())?;
        let stderr = stdout.try_clone().map_err(|e| e.to_string())?;
        let mut command = crate::process::command(&self.exporter);
        command.arg(request.as_os_str())
            .stdout(stdout)
            .stderr(stderr);
        let mut child = command.spawn().map_err(|e| format!("Unreal exporter failed to start: {e}"))?;
        let status = loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.to_string());
                }
            }
        };
        if !status.success() {
            let message = source_vfs::read_to_string(log.path()).unwrap_or_default();
            return Err(format!("Unreal export failed for {package}: {status}\n{}", message.chars().take(4000).collect::<String>()));
        }
        let mut manifest: Value = serde_json::from_slice(&source_vfs::read(output.join("manifest.json")).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Invalid Unreal export manifest: {e}"))?;
        self.validate_export(&manifest, operation, package, &stamp)?;
        if self.stamp()? != stamp { return Err("Unreal source changed during export; retry with stable inputs".into()); }
        manifest["source_stamp"] = serde_json::to_value(stamp).map_err(|e| e.to_string())?;
        let mut stamped = tempfile::NamedTempFile::new_in(output).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut stamped, &manifest).map_err(|e| e.to_string())?;
        stamped.persist(output.join("manifest.json")).map_err(|e| e.to_string())?;
        Ok(manifest)
    }
}

struct ServeWorker {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    replies: std::sync::mpsc::Receiver<String>,
    log: tempfile::NamedTempFile,
}

impl ServeWorker {
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Exports many packages through long-lived `--serve` exporter processes (each mounts the archives once) into a
/// persistent cache keyed by operation and package; entries stamped with the current source are reused.
pub struct ExportPool {
    source: UnrealSource,
    stamp: SourceStamp,
    cache: PathBuf,
    idle: std::sync::Mutex<Vec<ServeWorker>>,
}

impl ExportPool {
    pub fn new(source: &UnrealSource, cache: &Path) -> Result<Self, String> {
        let stamp = source.stamp()?;
        let current = serde_json::to_vec(&stamp).map_err(|e| e.to_string())?;
        let marker = cache.join("source_stamp.json");
        // A changed source invalidates every entry; drop them all at once instead of leaving gigabytes of stale exports.
        if source_vfs::read(&marker).ok().as_deref() != Some(current.as_slice()) {
            for owned in ["mesh", "material", "mesh-metadata", "material-metadata", "textures"] {
                let directory = cache.join(owned);
                if source_vfs::exists(&directory) { std::fs::remove_dir_all(&directory).map_err(|e| e.to_string())?; }
            }
        }
        std::fs::create_dir_all(cache).map_err(|e| e.to_string())?;
        std::fs::write(&marker, current).map_err(|e| e.to_string())?;
        Ok(Self { source: source.clone(), stamp, cache: cache.to_path_buf(), idle: Default::default() })
    }

    pub fn cache_path(&self, kind: &str, package: &str) -> PathBuf {
        let hash = Sha256::digest(package.to_ascii_lowercase().as_bytes());
        self.cache.join(kind).join(format!("{:X}", hash)[..24].to_string())
    }

    /// The manifest and directory of `package`, exported now unless a current cache entry exists.
    pub fn export(&self, operation: &str, package: &str, cancel: &AtomicBool) -> Result<(Value, PathBuf), String> {
        self.export_kind(operation, operation, package, false, cancel)
    }

    /// A planning export: material textures carry descriptors without pixel files and meshes carry their slots and
    /// sections without geometry. Enough to plan an asset, not to convert it.
    pub fn export_metadata(&self, operation: &str, package: &str, cancel: &AtomicBool) -> Result<(Value, PathBuf), String> {
        self.export_kind(&format!("{operation}-metadata"), operation, package, true, cancel)
    }

    fn export_kind(&self, kind: &str, operation: &str, package: &str, metadata: bool, cancel: &AtomicBool) -> Result<(Value, PathBuf), String> {
        if cancel.load(Ordering::Relaxed) { return Err("cancelled".into()); }
        let directory = self.cache_path(kind, package);
        if let Ok(manifest) = self.read_current(operation, package, &directory) { return Ok((manifest, directory)); }
        let parent = directory.parent().ok_or("Export cache has no parent")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let stage = tempfile::Builder::new().prefix(".stage-").tempdir_in(parent).map_err(|e| e.to_string())?;
        let output = stage.path().join("export");
        self.request(&json!({
            "schema": 1, "paks": self.source.paks, "usmap": self.source.usmap, "engine": self.source.engine, "game": self.source.game_id,
            "operation": operation, "package": package, "output": output, "source_stamp": self.stamp,
            "texture_store": self.cache.join("textures"), "metadata": metadata,
        }), cancel)?;
        let manifest = self.read_current(operation, package, &output)?;
        if source_vfs::exists(&directory) { std::fs::remove_dir_all(&directory).map_err(|e| e.to_string())?; }
        std::fs::rename(&output, &directory).map_err(|e| e.to_string())?;
        Ok((manifest, directory))
    }

    fn read_current(&self, operation: &str, package: &str, directory: &Path) -> Result<Value, String> {
        let manifest: Value = serde_json::from_slice(&source_vfs::read(directory.join("manifest.json")).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Invalid Unreal export manifest: {e}"))?;
        self.source.validate_export(&manifest, operation, package, &self.stamp)?;
        if serde_json::from_value::<SourceStamp>(manifest["source_stamp"].clone()).ok().as_ref() != Some(&self.stamp) {
            return Err("Unreal export was stamped by another source, mapping or reader".into());
        }
        Ok(manifest)
    }

    fn spawn(&self) -> Result<ServeWorker, String> {
        use std::io::BufRead;
        let log = tempfile::NamedTempFile::new_in(&self.cache).map_err(|e| e.to_string())?;
        let mut child = crate::process::command(&self.source.exporter).arg("--serve")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(log.reopen().map_err(|e| e.to_string())?)
            .spawn().map_err(|e| format!("Unreal exporter failed to start: {e}"))?;
        let stdin = child.stdin.take().ok_or("Exporter has no stdin")?;
        let stdout = child.stdout.take().ok_or("Exporter has no stdout")?;
        let (send, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() { break; }
            }
        });
        Ok(ServeWorker { child, stdin, replies, log })
    }

    fn request(&self, request: &Value, cancel: &AtomicBool) -> Result<(), String> {
        use std::io::Write;
        let idle = self.idle.lock().unwrap().pop();
        let mut worker = match idle { Some(worker) => worker, None => self.spawn()? };
        let mut line = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        line.push(b'\n');
        if let Err(error) = worker.stdin.write_all(&line).and_then(|_| worker.stdin.flush()) {
            worker.kill();
            return Err(format!("Unreal exporter stopped accepting requests: {error}"));
        }
        let reply = loop {
            if cancel.load(Ordering::Relaxed) { worker.kill(); return Err("cancelled".into()); }
            match worker.replies.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => break reply,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = worker.child.wait();
                    let log = source_vfs::read_to_string(worker.log.path()).unwrap_or_default();
                    let tail: String = log.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
                    worker.kill();
                    return Err(format!("Unreal exporter exited during {}\n{tail}", request["package"]));
                }
            }
        };
        let reply: Value = match serde_json::from_str(&reply) {
            Ok(reply) => reply,
            Err(error) => { worker.kill(); return Err(format!("Invalid exporter reply: {error}")); }
        };
        self.idle.lock().unwrap().push(worker);
        if reply["ok"] == true { Ok(()) } else {
            Err(format!("Unreal export failed for {}: {}", request["package"].as_str().unwrap_or_default(), reply["error"].as_str().unwrap_or("unknown error")))
        }
    }
}

impl Drop for ExportPool {
    fn drop(&mut self) {
        // Closing stdin ends each server's read loop; wait so its log file can be removed.
        for worker in self.idle.get_mut().unwrap().drain(..) {
            let ServeWorker { mut child, stdin, .. } = worker;
            drop(stdin);
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_exports_reject_changed_archive_mapping_and_reader() {
        let temp = tempfile::tempdir().unwrap();
        let paks = temp.path().join("Paks");
        let reader = temp.path().join("reader");
        let output = temp.path().join("export");
        for dir in [&paks, &reader, &output] { std::fs::create_dir(dir).unwrap(); }
        std::fs::write(paks.join("data.ucas"), "archive").unwrap();
        std::fs::write(reader.join("reader.exe"), "reader").unwrap();
        std::fs::write(reader.join("reader.dll"), "library").unwrap();
        let source = UnrealSource { game_id: "oblivionremastered".into(), paks: paks.clone(), usmap: temp.path().join("map.usmap"),
            engine: "GAME_UE5_3".into(), exporter: reader.join("reader.exe") };
        std::fs::write(&source.usmap, "mapping").unwrap();
        let stamp = source.stamp().unwrap();
        let manifest = json!({ "schema":"bethesda-unreal-export-v1", "operation":"mesh", "source":"/Game/Test", "engine":source.engine,
            "game":source.game_id, "usmap_sha256":stamp.usmap_sha256, "source_stamp":stamp });
        std::fs::write(output.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(source.read_export("mesh", "/Game/Test", &output).is_ok());
        assert!(source.read_export("mesh", "/game/TEST", &output).is_ok());
        assert!(source.read_export("material", "/Game/Test", &output).is_err());
        for (path, original) in [(paks.join("data.ucas"), "archive"), (source.usmap.clone(), "mapping"), (reader.join("reader.dll"), "library")] {
            std::fs::write(&path, "changed contents").unwrap();
            assert!(source.read_export("mesh", "/Game/Test", &output).is_err(), "{}", path.display());
            std::fs::write(&path, original).unwrap();
            let stamp = source.stamp().unwrap();
            let mut updated = manifest.clone();
            updated["source_stamp"] = serde_json::to_value(&stamp).unwrap();
            updated["usmap_sha256"] = json!(stamp.usmap_sha256);
            std::fs::write(output.join("manifest.json"), serde_json::to_vec(&updated).unwrap()).unwrap();
            assert!(source.read_export("mesh", "/Game/Test", &output).is_ok());
        }
    }

    #[test]
    fn export_pool_reuses_only_entries_stamped_by_the_current_source() {
        let temp = tempfile::tempdir().unwrap();
        let paks = temp.path().join("Paks");
        std::fs::create_dir(&paks).unwrap();
        std::fs::write(paks.join("data.ucas"), "archive").unwrap();
        // Not a runnable reader: any cache miss fails, so a successful export proves the cache hit.
        std::fs::write(temp.path().join("reader.exe"), "reader").unwrap();
        std::fs::write(temp.path().join("map.usmap"), "mapping").unwrap();
        let source = UnrealSource { game_id: "oblivionremastered".into(), paks, usmap: temp.path().join("map.usmap"),
            engine: "GAME_UE5_3".into(), exporter: temp.path().join("reader.exe") };
        let cache = temp.path().join("cache");
        let pool = ExportPool::new(&source, &cache).unwrap();
        let entry = pool.cache_path("mesh", "/Game/Test");
        assert_eq!(entry, pool.cache_path("mesh", "/game/TEST"));
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("manifest.json"), serde_json::to_vec(&json!({ "schema":"bethesda-unreal-export-v1", "operation":"mesh",
            "source":"/Game/Test", "engine":source.engine, "game":source.game_id, "usmap_sha256":pool.stamp.usmap_sha256, "source_stamp":pool.stamp }))
            .unwrap()).unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(pool.export("mesh", "/Game/Test", &cancel).unwrap().1, entry);
        assert!(pool.export("material", "/Game/Test", &cancel).is_err());
        drop(pool);
        std::fs::write(&source.usmap, "changed mapping").unwrap();
        assert!(ExportPool::new(&source, &cache).unwrap().export("mesh", "/Game/Test", &cancel).is_err());
        assert!(!entry.exists(), "a changed source drops stale entries");
    }

    #[test]
    fn an_unset_mapping_falls_back_to_the_shipped_one_and_a_picked_one_is_kept() {
        let app = crate::paths::AppPaths::new("C:/BACUP");
        let usmap = |picked: &str| UnrealSource::for_game("oblivionremastered", Path::new("C:/Oblivion"), picked.into(), &app).unwrap().usmap;
        assert_eq!(usmap(""), app.unreal_exporter().with_file_name("oblivionremastered.usmap"));
        assert_eq!(usmap("D:/gone.usmap"), PathBuf::from("D:/gone.usmap"));
    }

    #[test]
    fn missing_mapping_and_reader_cannot_pass_preflight() {
        let temp = tempfile::tempdir().unwrap();
        let source = UnrealSource { game_id: "test".into(), paks: temp.path().into(),
            usmap: temp.path().join("missing.usmap"), engine: "GAME_UE5_3".into(), exporter: temp.path().join("reader.exe") };
        let missing = source.missing_inputs();
        assert_eq!(missing.iter().map(|(label, _)| *label).collect::<Vec<_>>(), ["Unreal .usmap mapping", "BACUP Unreal exporter"]);
        assert!(source.export("mesh", "/Game/test", &temp.path().join("out"), &AtomicBool::new(false)).is_err());
        assert!(!temp.path().join("out").exists());
        let index = temp.path().join("index");
        std::fs::create_dir(&index).unwrap();
        std::fs::write(index.join("unreal_index_revision"), INDEX_REVISION).unwrap();
        assert!(source.write_inventory(&index, &AtomicBool::new(false)).is_err());
        assert!(!index.join("unreal_index_revision").exists());
    }
}
