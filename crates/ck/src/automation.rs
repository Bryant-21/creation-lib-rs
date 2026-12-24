//! Creation Kit command-line automation: the DLL safety dance and the CK
//! operations built on it (dialogue export, AnimTextData, previs).
//!
//! The CK process is behind [`CkRunner`] so tests never launch it. FO4 only.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const DLL_BLOCKLIST: [&str; 8] = [
    "d3d11.dll",
    "d3d10.dll",
    "d3d9.dll",
    "dxgi.dll",
    "enbimgui.dll",
    "d3dcompiler_46e.dll",
    "IpHlpAPI.dll",
    "f4se_loader.exe",
];
const CK_TEMP_SUFFIX: &str = "_CK_TEMP";

#[derive(Debug, thiserror::Error)]
pub enum CkError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found. Build the mod first.")]
    PluginMissing(PathBuf),
    #[error("CreationKit.exe not found at {0}")]
    CkMissing(PathBuf),
    #[error("Cannot rename {dll}: {source}")]
    Rename { dll: String, source: io::Error },
    #[error("{0}")]
    Step(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, CkError>;

pub struct CkRun {
    pub code: Option<i32>,
    pub stderr: String,
}

pub trait CkRunner {
    fn run(&mut self, ck_exe: &Path, args: &[String], cwd: &Path) -> io::Result<CkRun>;
}

pub struct ProcessRunner;

impl CkRunner for ProcessRunner {
    fn run(&mut self, ck_exe: &Path, args: &[String], cwd: &Path) -> io::Result<CkRun> {
        let out = Command::new(ck_exe).args(args).current_dir(cwd).output()?;
        Ok(CkRun {
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Renames the DLLs that crash CK to `<name>_CK_TEMP` and restores them on drop.
pub struct CkSafeEnv {
    game_dir: PathBuf,
    renamed: Vec<String>,
    pub ck_exe: PathBuf,
}

fn temp_name(game_dir: &Path, dll: &str) -> PathBuf {
    game_dir.join(format!("{dll}{CK_TEMP_SUFFIX}"))
}

impl CkSafeEnv {
    pub fn enter(game_dir: &Path) -> Result<Self> {
        let ck_exe = game_dir.join("CreationKit.exe");
        if !source_vfs::is_file(&ck_exe) {
            return Err(CkError::CkMissing(ck_exe));
        }
        let mut dlls: Vec<String> = DLL_BLOCKLIST.iter().map(|s| s.to_string()).collect();
        for entry in fs::read_dir(game_dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("f4se") && lower.ends_with(".dll") {
                dlls.push(name);
            }
        }
        let mut env = CkSafeEnv { game_dir: game_dir.to_path_buf(), renamed: Vec::new(), ck_exe };
        for dll in dlls {
            let src = game_dir.join(&dll);
            if !source_vfs::is_file(&src) {
                continue;
            }
            // On failure `env` drops here and restores what was already renamed.
            fs::rename(&src, temp_name(game_dir, &dll))
                .map_err(|source| CkError::Rename { dll: dll.clone(), source })?;
            env.renamed.push(dll);
        }
        Ok(env)
    }

    pub fn renamed_count(&self) -> usize {
        self.renamed.len()
    }
}

impl Drop for CkSafeEnv {
    fn drop(&mut self) {
        for dll in &self.renamed {
            let tmp = temp_name(&self.game_dir, dll);
            if source_vfs::is_file(&tmp) {
                let _ = fs::rename(&tmp, self.game_dir.join(dll));
            }
        }
    }
}

/// `plugin_ext` is resolved by the caller (from the mod's `plugin.yaml`); it belongs to the ESP
/// authoring layer.
pub struct CkJob<'a> {
    pub mod_name: &'a str,
    pub game: &'a str,
    pub game_dir: &'a Path,
    pub game_data_dir: &'a Path,
    pub mod_dir: &'a Path,
    pub plugin_ext: &'a str,
}

fn validate_fo4_only(game: &str, operation: &str) -> Result<()> {
    if game != "fo4" {
        return Err(CkError::Invalid(format!(
            "{operation} is only supported for Fallout 4 (got: {game})"
        )));
    }
    Ok(())
}

fn ck_plugin(job: &CkJob) -> Result<(String, PathBuf)> {
    let name = format!("{}.{}", job.mod_name, job.plugin_ext);
    let esp = job.mod_dir.join(&name);
    if !source_vfs::is_file(&esp) {
        return Err(CkError::PluginMissing(esp));
    }
    Ok((name, esp))
}

pub fn export_dialogue(
    job: &CkJob,
    runner: &mut dyn CkRunner,
    on_progress: &mut dyn FnMut(&str),
) -> Result<Option<PathBuf>> {
    validate_fo4_only(job.game, "Dialogue export")?;
    let (plugin_name, esp) = ck_plugin(job)?;
    let deployed = job.game_data_dir.join(&plugin_name);
    let in_data = matches!((fs::canonicalize(&esp), fs::canonicalize(&deployed)), (Ok(a), Ok(b)) if a == b);
    // A plugin that already lives in Data must not get the export file written beside it.
    let output_file = if in_data { job.game_dir } else { job.mod_dir }.join("dialogue_export.txt");

    // Only a copy made here is deleted afterwards; an existing Data file is never touched.
    let copied = if in_data {
        false
    } else if source_vfs::is_file(&deployed) {
        if source_vfs::read(&esp)? != source_vfs::read(&deployed)? {
            return Err(CkError::Invalid(format!(
                "{} already exists in {} and differs from the picked plugin. Move it aside or pick that copy.",
                plugin_name,
                job.game_data_dir.display()
            )));
        }
        false
    } else {
        on_progress(&format!("[1/3] Deploying {plugin_name} to {}...", job.game_data_dir.display()));
        source_vfs::copy(&esp, &deployed)?;
        true
    };

    let result = (|| -> Result<()> {
        on_progress("[2/3] Renaming interfering DLLs...");
        let env = CkSafeEnv::enter(job.game_dir)?;
        on_progress("[3/3] Exporting dialogue...");
        let args = [format!("-ExportDialogue:{}", output_file.display())];
        runner.run(&env.ck_exe, &args, job.game_dir)?;
        Ok(())
    })();
    if copied {
        let _ = fs::remove_file(&deployed);
    }
    result?;

    match fs::metadata(&output_file) {
        Ok(m) if m.len() > 0 => {
            on_progress(&format!("Dialogue export complete: {}", output_file.display()));
            Ok(Some(output_file))
        }
        Ok(_) => {
            on_progress("Dialogue export file is empty — mod may have no dialogue records");
            Ok(Some(output_file))
        }
        Err(_) => {
            on_progress("No dialogue produced — mod may have no dialogue records");
            Ok(None)
        }
    }
}

#[derive(Debug)]
pub struct DeploymentRecord {
    pub path: PathBuf,
    pub backup_path: Option<PathBuf>,
}

fn deploy_file(src: &Path, dst: &Path) -> io::Result<Option<DeploymentRecord>> {
    let mut backup_path = None;
    if source_vfs::is_file(&dst) {
        if fs::metadata(src)?.len() == fs::metadata(dst)?.len() && source_vfs::read(src)? == source_vfs::read(dst)? {
            return Ok(None);
        }
        let backup = tempfile::NamedTempFile::new()?
            .into_temp_path()
            .keep()
            .map_err(io::Error::other)?;
        source_vfs::copy(dst, &backup)?;
        backup_path = Some(backup);
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    source_vfs::copy(src, dst)?;
    Ok(Some(DeploymentRecord { path: dst.to_path_buf(), backup_path }))
}

fn normalize_loose_root(root: &str) -> String {
    root.replace('\\', "/").trim_matches('/').to_lowercase()
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if source_vfs::is_dir(&p) {
                walk_files(&p, out);
            } else if source_vfs::is_file(&p) {
                out.push(p);
            }
        }
    }
}

pub fn deploy_loose_data(
    mod_dir: &Path,
    game_data_dir: &Path,
    roots: Option<&[&str]>,
) -> io::Result<Vec<DeploymentRecord>> {
    let data_dir = mod_dir.join("data");
    let mut deployed = Vec::new();
    if !source_vfs::is_dir(&data_dir) {
        return Ok(deployed);
    }
    let roots: Option<Vec<String>> = roots.map(|r| {
        r.iter()
            .map(|x| normalize_loose_root(x))
            .filter(|x| !x.is_empty())
            .collect()
    });
    let mut files = Vec::new();
    walk_files(&data_dir, &mut files);
    for src in files {
        let rel = src.strip_prefix(&data_dir).unwrap();
        let rel_norm = rel.to_string_lossy().replace('\\', "/").to_lowercase();
        if let Some(roots) = &roots {
            if !roots.iter().any(|r| rel_norm == *r || rel_norm.starts_with(&format!("{r}/"))) {
                continue;
            }
        }
        if let Some(rec) = deploy_file(&src, &game_data_dir.join(rel))? {
            deployed.push(rec);
        }
    }
    Ok(deployed)
}

pub fn cleanup_loose_data(deployed: &[DeploymentRecord]) {
    for rec in deployed.iter().rev() {
        let _ = (|| -> io::Result<()> {
            match &rec.backup_path {
                Some(backup) => {
                    if source_vfs::is_file(&rec.path) {
                        fs::remove_file(&rec.path)?;
                    }
                    if fs::rename(backup, &rec.path).is_err() {
                        source_vfs::copy(backup, &rec.path)?;
                        fs::remove_file(backup)?;
                    }
                }
                None if source_vfs::is_file(&rec.path) => fs::remove_file(&rec.path)?,
                None => {}
            }
            Ok(())
        })();
    }
}

/// Moves `path` aside, and puts it back (discarding anything created there) on drop.
struct ClearedDirectory {
    path: PathBuf,
    backup: Option<(tempfile::TempDir, PathBuf)>,
}

impl ClearedDirectory {
    fn new(path: &Path) -> io::Result<Self> {
        let mut backup = None;
        if source_vfs::exists(&path) {
            let dir = tempfile::Builder::new().prefix("modkit_ck_backup_").tempdir()?;
            let dest = dir.path().join(path.file_name().unwrap());
            // rename fails across volumes; CK dirs share the game drive.
            fs::rename(path, &dest)?;
            backup = Some((dir, dest));
        }
        Ok(Self { path: path.to_path_buf(), backup })
    }
}

impl Drop for ClearedDirectory {
    fn drop(&mut self) {
        if source_vfs::exists(&self.path) {
            let _ = fs::remove_dir_all(&self.path);
        }
        if let Some((_dir, dest)) = self.backup.take() {
            if source_vfs::exists(&dest) {
                if let Some(parent) = self.path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::rename(&dest, &self.path);
            }
        }
    }
}

pub struct AnimDataOptions<'a> {
    pub plugin_name: Option<&'a str>,
    pub deploy_loose_data: bool,
    pub loose_data_roots: Option<&'a [&'a str]>,
}

impl Default for AnimDataOptions<'_> {
    fn default() -> Self {
        Self { plugin_name: None, deploy_loose_data: true, loose_data_roots: None }
    }
}

pub fn generate_anim_data(
    job: &CkJob,
    options: &AnimDataOptions,
    runner: &mut dyn CkRunner,
    on_progress: &mut dyn FnMut(&str),
) -> Result<Option<PathBuf>> {
    validate_fo4_only(job.game, "Anim data generation")?;
    let (plugin_name, esp) = match options.plugin_name {
        Some(given) => {
            let name = Path::new(given)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let ext = Path::new(&name)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !["esp", "esm", "esl"].contains(&ext.as_str()) {
                return Err(CkError::Invalid(format!(
                    "Invalid plugin_name for AnimTextData generation: {name:?}"
                )));
            }
            let esp = job.mod_dir.join(&name);
            if !source_vfs::is_file(&esp) {
                return Err(CkError::PluginMissing(esp));
            }
            (name, esp)
        }
        None => ck_plugin(job)?,
    };

    let data_out = job.mod_dir.join("data");
    fs::create_dir_all(&data_out)?;
    let animtext_dest = data_out.join("meshes").join("AnimTextData");
    let game_animtext_dir = job.game_data_dir.join("meshes").join("AnimTextData");

    if source_vfs::exists(&animtext_dest) {
        fs::remove_dir_all(&animtext_dest)?;
        on_progress(&format!("Cleared stale AnimTextData output: {}", animtext_dest.display()));
    }

    let plugin_deployment = deploy_file(&esp, &job.game_data_dir.join(&plugin_name))?;
    match &plugin_deployment {
        None => on_progress(&format!("[1/4] {plugin_name} already in game Data — skipping plugin deploy")),
        Some(r) if r.backup_path.is_some() => on_progress(&format!(
            "[1/4] Temporarily replacing stale {plugin_name} in {}...",
            job.game_data_dir.display()
        )),
        Some(_) => on_progress(&format!("[1/4] Deploying {plugin_name} to {}...", job.game_data_dir.display())),
    }

    let mut deployed_files = Vec::new();
    if options.deploy_loose_data {
        on_progress("[2/4] Deploying loose data assets...");
        deployed_files = deploy_loose_data(job.mod_dir, job.game_data_dir, options.loose_data_roots)?;
        on_progress(&format!("  Deployed {} file(s)", deployed_files.len()));
    } else {
        on_progress("[2/4] Using already deployed archives — skipping loose assets");
    }

    let run = (|| -> Result<()> {
        let _cleared = ClearedDirectory::new(&game_animtext_dir)?;
        on_progress("[3/4] Renaming interfering DLLs...");
        let env = CkSafeEnv::enter(job.game_dir)?;
        on_progress("[4/4] Generating anim data (CK -GenerateAnimInfo)...");
        let args = [
            format!("-GenerateAnimInfo:{plugin_name}"),
            job.game_data_dir.display().to_string(),
            data_out.display().to_string(),
            "--speed".to_string(),
            "--stance".to_string(),
        ];
        runner.run(&env.ck_exe, &args, job.game_dir)?;
        Ok(())
    })();
    if let Some(rec) = plugin_deployment {
        cleanup_loose_data(&[rec]);
    }
    cleanup_loose_data(&deployed_files);
    run?;

    if source_vfs::is_dir(&animtext_dest) {
        let mut files = Vec::new();
        walk_files(&animtext_dest, &mut files);
        on_progress(&format!("AnimTextData generated: {} file(s) in {}", files.len(), animtext_dest.display()));
        Ok(Some(animtext_dest))
    } else {
        on_progress("No AnimTextData was generated by CK");
        Ok(None)
    }
}

/// The two plugin merges the previs pipeline performs live in the NIF/previs layer.
pub trait PrevisMerger {
    fn merge_precombined(&mut self) -> Result<()>;
    fn merge_previs(&mut self) -> Result<()>;
}

type Snapshot = HashMap<PathBuf, (u64, std::time::SystemTime)>;

fn snapshot_tree(root: &Path) -> Snapshot {
    let mut files = Vec::new();
    walk_files(root, &mut files);
    files
        .into_iter()
        .filter_map(|f| {
            let m = fs::metadata(&f).ok()?;
            Some((f, (m.len(), m.modified().ok()?)))
        })
        .collect()
}

fn changed_files(root: &Path, snap: &Snapshot) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk_files(root, &mut files);
    files.retain(|f| {
        let Ok(m) = fs::metadata(f) else { return false };
        snap.get(f) != m.modified().ok().map(|t| (m.len(), t)).as_ref()
    });
    files
}

fn remove_file_if_present(p: &Path) {
    if source_vfs::is_file(&p) {
        let _ = fs::remove_file(p);
    }
}

fn collect_changed(src_root: &Path, snap: &Snapshot, dest_root: &Path) -> io::Result<usize> {
    fs::create_dir_all(dest_root)?;
    let mut count = 0;
    for f in changed_files(src_root, snap) {
        let dest = dest_root.join(f.strip_prefix(src_root).unwrap());
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        source_vfs::copy(&f, &dest)?;
        count += 1;
    }
    Ok(count)
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn run_previs(
    job: &CkJob,
    clean_output: bool,
    runner: &mut dyn CkRunner,
    merger: &mut dyn PrevisMerger,
    on_progress: &mut dyn FnMut(&str),
) -> Result<()> {
    validate_fo4_only(job.game, "PreVis generation")?;
    let (plugin_name, esp) = ck_plugin(job)?;
    let mod_name = job.mod_name;
    let data = job.game_data_dir;
    let deployed_plugin = data.join(&plugin_name);
    let combined_esp = data.join("CombinedObjects.esp");
    let previs_esp = data.join("PreVis.esp");
    let cdx_file = data.join(format!("{mod_name}.cdx"));
    let geometry_psg = data.join(format!("{mod_name} - Geometry.psg"));
    let geometry_csg = data.join(format!("{mod_name} - Geometry.csg"));
    let previs_tmp = job.mod_dir.join("previs_tmp");
    let mod_data = job.mod_dir.join("data");

    on_progress(&format!("[1/10] Deploying {plugin_name} to {}...", data.display()));
    source_vfs::copy(&esp, &deployed_plugin)?;

    on_progress("[2/10] Snapshotting existing PreCombined/Vis files...");
    let precomb_dir = data.join("Meshes").join("PreCombined");
    let vis_dir = data.join("Vis");
    let precomb_snapshot = snapshot_tree(&precomb_dir);
    let vis_snapshot = snapshot_tree(&vis_dir);

    let result = (|| -> Result<()> {
        on_progress("[3/10] Clearing stale CK previs outputs...");
        for g in [&combined_esp, &previs_esp, &cdx_file, &geometry_psg, &geometry_csg] {
            remove_file_if_present(g);
        }
        if source_vfs::is_dir(&previs_tmp) {
            fs::remove_dir_all(&previs_tmp)?;
        }
        fs::create_dir_all(&previs_tmp)?;

        on_progress("[4/10] Renaming interfering DLLs...");
        {
            let env = CkSafeEnv::enter(job.game_dir)?;

            on_progress("[5/10] Generating PreCombines (this may take a while)...");
            let args = [format!("-GeneratePrecombined:{plugin_name}"), "clean".into(), "all".into()];
            runner.run(&env.ck_exe, &args, job.game_dir)?;
            if !source_vfs::is_file(&combined_esp) {
                return Err(CkError::Step("CK did not produce CombinedObjects.esp".into()));
            }
            if !source_vfs::is_file(&geometry_psg) {
                return Err(CkError::Step(format!("CK did not produce {}", file_name(&geometry_psg))));
            }
            on_progress("  CombinedObjects.esp generated");
            on_progress(&format!("  {} generated", file_name(&geometry_psg)));

            source_vfs::copy(&combined_esp, previs_tmp.join("CombinedObjects.esp"))?;
            on_progress("[6/10] Merging precombine data into plugin...");
            merger.merge_precombined()?;
            source_vfs::copy(&esp, &deployed_plugin)?;
            on_progress("  Updated deployed plugin after precombine merge");

            on_progress("[7/10] Compressing PSG...");
            runner.run(&env.ck_exe, &[format!("-CompressPSG:{plugin_name}")], job.game_dir)?;
            if !source_vfs::is_file(&geometry_csg) {
                return Err(CkError::Step(format!("CK did not produce {}", file_name(&geometry_csg))));
            }
            remove_file_if_present(&geometry_psg);
            on_progress(&format!("  {} generated", file_name(&geometry_csg)));

            on_progress("[8/10] Building CDX...");
            runner.run(&env.ck_exe, &[format!("-BuildCDX:{plugin_name}")], job.game_dir)?;
            if !source_vfs::is_file(&cdx_file) {
                return Err(CkError::Step(format!("CK did not produce {}", file_name(&cdx_file))));
            }
            on_progress(&format!("  {} generated", file_name(&cdx_file)));

            on_progress("[9/10] Generating PreVis data (this may take a while)...");
            let args = [format!("-GeneratePreVisData:{plugin_name}"), "clean".into(), "all".into()];
            runner.run(&env.ck_exe, &args, job.game_dir)?;
            if !source_vfs::is_file(&previs_esp) {
                return Err(CkError::Step("CK did not produce PreVis.esp".into()));
            }
            on_progress("  PreVis.esp generated");
        }

        on_progress("[10/10] Collecting generated files...");
        if clean_output {
            for p in [mod_data.join("Meshes").join("PreCombined"), mod_data.join("Vis")] {
                if source_vfs::is_dir(&p) {
                    fs::remove_dir_all(p)?;
                }
            }
            for p in [
                job.mod_dir.join(format!("{mod_name}.cdx")),
                job.mod_dir.join(format!("{mod_name} - Geometry.psg")),
                job.mod_dir.join(format!("{mod_name} - Geometry.csg")),
            ] {
                remove_file_if_present(&p);
            }
            on_progress("  Cleaned existing mod previs outputs");
        }

        let n = collect_changed(&precomb_dir, &precomb_snapshot, &mod_data.join("Meshes").join("PreCombined"))?;
        on_progress(&format!("  Collected {n} precombined mesh(es)"));
        let n = collect_changed(&vis_dir, &vis_snapshot, &mod_data.join("Vis"))?;
        on_progress(&format!("  Collected {n} vis file(s)"));

        if source_vfs::is_file(&cdx_file) {
            source_vfs::copy(&cdx_file, job.mod_dir.join(format!("{mod_name}.cdx")))?;
            on_progress(&format!("  Collected {mod_name}.cdx"));
        }
        if source_vfs::is_file(&geometry_csg) {
            source_vfs::copy(&geometry_csg, job.mod_dir.join(file_name(&geometry_csg)))?;
            on_progress(&format!("  Collected {}", file_name(&geometry_csg)));
        }

        source_vfs::copy(&previs_esp, previs_tmp.join("PreVis.esp"))?;
        on_progress("  Collected PreVis.esp to previs_tmp/");

        on_progress("Merging previs data into plugin...");
        merger.merge_previs()?;

        if source_vfs::is_dir(&previs_tmp) {
            fs::remove_dir_all(&previs_tmp)?;
            on_progress("Cleaned previs_tmp/");
        }
        Ok(())
    })();

    for name in [
        "CombinedObjects.esp".to_string(),
        "PreVis.esp".to_string(),
        plugin_name.clone(),
        format!("{mod_name}.cdx"),
        format!("{mod_name} - Geometry.psg"),
        format!("{mod_name} - Geometry.csg"),
    ] {
        remove_file_if_present(&data.join(name));
    }
    for f in changed_files(&precomb_dir, &precomb_snapshot) {
        let _ = fs::remove_file(f);
    }
    for f in changed_files(&vis_dir, &vis_snapshot) {
        let _ = fs::remove_file(f);
    }
    result?;
    on_progress("PreVis generation complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRunner<F: FnMut(&[String])>(F);
    impl<F: FnMut(&[String])> CkRunner for FakeRunner<F> {
        fn run(&mut self, _exe: &Path, args: &[String], _cwd: &Path) -> io::Result<CkRun> {
            (self.0)(args);
            Ok(CkRun { code: Some(0), stderr: String::new() })
        }
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    fn read(p: &Path) -> String {
        source_vfs::read_to_string(p).unwrap()
    }

    #[test]
    fn loose_data_deploy_overwrites_stale_files_and_restores_them() {
        let tmp = tempfile::tempdir().unwrap();
        let mod_dir = tmp.path().join("mod");
        let data = tmp.path().join("Data");
        write(&mod_dir.join("data/meshes/same.hkx"), "new");
        write(&mod_dir.join("data/meshes/missing.hkx"), "new");
        write(&data.join("meshes/same.hkx"), "old");

        let deployed = deploy_loose_data(&mod_dir, &data, None).unwrap();
        assert_eq!(read(&data.join("meshes/same.hkx")), "new");
        assert_eq!(read(&data.join("meshes/missing.hkx")), "new");

        cleanup_loose_data(&deployed);
        assert_eq!(read(&data.join("meshes/same.hkx")), "old");
        assert!(!data.join("meshes/missing.hkx").exists());
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        mod_dir: PathBuf,
        game_dir: PathBuf,
        data_dir: PathBuf,
    }

    fn fixture(plugin: &str) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let mod_dir = tmp.path().join("mods/B21_Test");
        let game_dir = tmp.path().join("Fallout 4");
        let data_dir = game_dir.join("Data");
        fs::create_dir_all(&mod_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        write(&game_dir.join("CreationKit.exe"), "ck");
        write(&mod_dir.join(plugin), "new plugin");
        Fixture { _tmp: tmp, mod_dir, game_dir, data_dir }
    }

    #[test]
    fn generate_anim_data_uses_current_plugin_and_restores_stale_copy() {
        let fx = fixture("B21_Test.esp");
        let deployed = fx.data_dir.join("B21_Test.esp");
        write(&deployed, "old plugin");
        let job = CkJob {
            mod_name: "B21_Test",
            game: "fo4",
            game_dir: &fx.game_dir,
            game_data_dir: &fx.data_dir,
            mod_dir: &fx.mod_dir,
            plugin_ext: "esp",
        };
        let out = fx.mod_dir.join("data/meshes/AnimTextData");
        let mut runner = FakeRunner(|_args: &[String]| {
            assert_eq!(read(&deployed), "new plugin");
            write(&out.join("generated.txt"), "ok");
        });
        let got = generate_anim_data(&job, &AnimDataOptions::default(), &mut runner, &mut |_| {}).unwrap();
        assert_eq!(got, Some(out));
        assert_eq!(read(&deployed), "old plugin");
    }

    #[test]
    fn generate_anim_data_accepts_explicit_esm_plugin_name_and_rejects_others() {
        let fx = fixture("SeventySix.esm");
        let job = CkJob {
            mod_name: "WrongName",
            game: "fo4",
            game_dir: &fx.game_dir,
            game_data_dir: &fx.data_dir,
            mod_dir: &fx.mod_dir,
            plugin_ext: "esp",
        };
        let out = fx.mod_dir.join("data/meshes/AnimTextData");
        let seen = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let mut runner = FakeRunner(|args: &[String]| {
            seen.borrow_mut().push(args.to_vec());
            write(&out.join("generated.txt"), "ok");
        });
        let opts = AnimDataOptions {
            plugin_name: Some("SeventySix.esm"),
            deploy_loose_data: false,
            ..Default::default()
        };
        generate_anim_data(&job, &opts, &mut runner, &mut |_| {}).unwrap();
        assert_eq!(seen.borrow()[0][0], "-GenerateAnimInfo:SeventySix.esm");
        assert_eq!(&seen.borrow()[0][3..], ["--speed", "--stance"]);
        assert!(!fx.data_dir.join("SeventySix.esm").exists());

        let bad = AnimDataOptions { plugin_name: Some("x.txt"), ..Default::default() };
        let err = generate_anim_data(&job, &bad, &mut runner, &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("Invalid plugin_name"));
    }

    fn dialogue_job(fx: &Fixture) -> CkJob<'_> {
        CkJob { mod_name: "B21_Test", game: "fo4", game_dir: &fx.game_dir, game_data_dir: &fx.data_dir, mod_dir: &fx.mod_dir, plugin_ext: "esp" }
    }

    #[test]
    fn dialogue_export_refuses_to_replace_a_different_data_file() {
        let fx = fixture("B21_Test.esp");
        write(&fx.data_dir.join("B21_Test.esp"), "installed copy");
        let mut ran = false;
        let mut runner = FakeRunner(|_: &[String]| ran = true);
        assert!(export_dialogue(&dialogue_job(&fx), &mut runner, &mut |_| {}).is_err());
        drop(runner);
        assert!(!ran);
        assert_eq!(read(&fx.data_dir.join("B21_Test.esp")), "installed copy");
    }

    #[test]
    fn dialogue_export_keeps_an_identical_data_copy_and_a_plugin_picked_from_data() {
        let fx = fixture("B21_Test.esp");
        write(&fx.data_dir.join("B21_Test.esp"), "new plugin");
        let out = fx.mod_dir.join("dialogue_export.txt");
        let mut runner = FakeRunner(|_: &[String]| write(&out, "rows"));
        assert!(export_dialogue(&dialogue_job(&fx), &mut runner, &mut |_| {}).unwrap().is_some());
        assert_eq!(read(&fx.data_dir.join("B21_Test.esp")), "new plugin");

        // Picked from Data itself: nothing is copied or deleted, and the export lands in the game dir.
        let job = CkJob { mod_dir: &fx.data_dir, ..dialogue_job(&fx) };
        let game_out = fx.game_dir.join("dialogue_export.txt");
        let mut runner = FakeRunner(|_: &[String]| write(&game_out, "rows"));
        assert_eq!(export_dialogue(&job, &mut runner, &mut |_| {}).unwrap(), Some(game_out.clone()));
        assert_eq!(read(&fx.data_dir.join("B21_Test.esp")), "new plugin");
        assert!(!fx.data_dir.join("dialogue_export.txt").exists());
    }

    #[test]
    fn dialogue_export_removes_only_its_own_copy() {
        let fx = fixture("B21_Test.esp");
        let mut runner = FakeRunner(|_: &[String]| {});
        export_dialogue(&dialogue_job(&fx), &mut runner, &mut |_| {}).unwrap();
        assert!(!fx.data_dir.join("B21_Test.esp").exists());
    }

    #[test]
    fn safe_env_renames_and_restores_dlls() {
        let fx = fixture("B21_Test.esp");
        for dll in ["d3d11.dll", "f4se_1_10_163.dll", "keep.dll"] {
            write(&fx.game_dir.join(dll), "x");
        }
        {
            let env = CkSafeEnv::enter(&fx.game_dir).unwrap();
            assert_eq!(env.renamed_count(), 2);
            assert!(!fx.game_dir.join("d3d11.dll").exists());
            assert!(fx.game_dir.join("d3d11.dll_CK_TEMP").is_file());
            assert!(fx.game_dir.join("keep.dll").is_file());
        }
        assert!(fx.game_dir.join("d3d11.dll").is_file());
        assert!(fx.game_dir.join("f4se_1_10_163.dll").is_file());
    }
}
