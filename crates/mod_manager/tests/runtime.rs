//! The helper runs against a fake filespace; no game or DLL is ever loaded.

mod common;
mod runtime_support;
mod library_support;

use mod_manager::error::{Error, Result};
use mod_manager::executables::Executable;
use mod_manager::library::{Library, ModChange, ModRow};
use mod_manager::native_builder::Builder;
use mod_manager::op::Op;
use mod_manager::plugin_inventory::{self, Scope};
use mod_manager::process_identity::{ProcessIdentity, current_process_identity};
use mod_manager::profile_state::{isolate_documents, runtime_ini};
use mod_manager::runtime::{
    HelperProcess, RuntimePlan, Spawn, StartOptions, start,
};
use mod_manager::runtime_helper::{Adapter, BeforeResume, HelperEnv, run, validate_files, write_status_with};
use mod_manager::runtime_plan::{PrepareOptions, prepare};
use mod_manager::sessions::active_sessions;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use library_support::*;
use runtime_support::*;

struct Fixture {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
    executable: Executable,
    game: PathBuf,
    builder: Builder,
    targets: (PathBuf, PathBuf),
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let source = common::make_mo2(dir.path());
    library
        .import_mo2(&preview(&source), None, false, &none())
        .unwrap();
    let profile = first_profile(&library);
    let game = dir.path().join("game");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    let binary = pe(&game.join("f4se_loader.exe"), 0x8664);
    pe(&game.join("Fallout4.exe"), 0x8664);
    let builder = builder_in(dir.path());
    let user = dir.path().join("game-user");
    std::fs::create_dir_all(user.join("plugins")).unwrap();
    std::fs::create_dir_all(user.join("ini")).unwrap();
    let executable = Executable {
        id: "fixture-exe".into(),
        title: "F4SE fixture".into(),
        binary: binary.to_string_lossy().into_owned(),
        ..Executable::default()
    };
    let targets = (user.join("plugins"), user.join("ini"));
    Fixture {
        dir,
        library,
        profile,
        executable,
        game,
        builder,
        targets,
    }
}

/// A standalone Starfield instance with `sfse_loader.exe` and one owned mod of loose files.
fn starfield_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let game = dir.path().join("Starfield");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    pe(&game.join("Starfield.exe"), 0x8664);
    let binary = pe(&game.join("sfse_loader.exe"), 0x8664);
    let profile = library
        .db(|db| {
            let id = mod_manager::instances::create(db.conn(), library.root(), "starfield", &game, "Default", &none())?;
            db.conn().execute_batch("COMMIT")?;
            Ok(id)
        })
        .unwrap();
    let source = write_folder(&dir.path().join("Converted"), &[("materials/converted.mat", "{}")]);
    install_folder(&library, &source, "Converted", &profile);
    let builder = builder_in(dir.path());
    let user = dir.path().join("game-user");
    std::fs::create_dir_all(user.join("plugins")).unwrap();
    std::fs::create_dir_all(user.join("ini")).unwrap();
    let executable = Executable {
        id: "sfse".into(),
        title: "SFSE".into(),
        binary: text(&binary),
        ..Executable::default()
    };
    Fixture {
        targets: (user.join("plugins"), user.join("ini")),
        dir,
        library,
        profile,
        executable,
        game,
        builder,
    }
}

impl Fixture {
    fn scope(&self) -> Scope<'_> {
        Scope::plain(&self.library)
    }

    fn options(&self) -> PrepareOptions<'_> {
        PrepareOptions {
            user_targets: Some(self.targets.clone()),
            builder: Some(&self.builder),
            build_runner: Some(&fake_build),
            ..PrepareOptions::default()
        }
    }

    fn prepare_with(
        &self,
        executable: &Executable,
        options: &PrepareOptions<'_>,
        op: &Op,
    ) -> Result<RuntimePlan> {
        prepare(
            &self.scope(),
            &self.profile,
            executable,
            &self.game.to_string_lossy(),
            options,
            op,
        )
    }

    fn plan(&self) -> RuntimePlan {
        self.prepare_with(&self.executable, &self.options(), &none())
            .unwrap()
    }

    fn plan_isolated(&self, isolated: bool) -> RuntimePlan {
        let options = PrepareOptions {
            isolate_documents: Some(isolated),
            ..self.options()
        };
        self.prepare_with(&self.executable, &options, &none())
            .unwrap()
    }

    fn rows(&self) -> Vec<ModRow> {
        self.library.rows(&self.profile).unwrap()
    }

    fn row(&self, name: &str) -> ModRow {
        self.rows().into_iter().find(|r| r.name == name).unwrap()
    }

    fn disable(&self, name: &str) {
        let change = ModChange {
            enabled: Some(false),
            ..ModChange::default()
        };
        self.library
            .customize(&self.profile, &self.row(name).id, &change)
            .unwrap();
    }

    fn set_files(&self, files: &Value) {
        execute_with(&self.library, files, &self.profile);
    }

    fn files(&self) -> Value {
        self.library.profiles().unwrap().remove(0).files
    }

    /// `request.json` plus the manager's owner acknowledgement, as `start` would leave them.
    fn request(&self, plan: &RuntimePlan) -> PathBuf {
        let session = self
            .library
            .root()
            .join("runtime/sessions")
            .join(&plan.session_id);
        std::fs::create_dir_all(&session).unwrap();
        let path = session.join("request.json");
        std::fs::write(&path, plan.record().to_string()).unwrap();
        let identity = current_process_identity().unwrap();
        std::fs::write(
            session.join("owner.json"),
            json!({"helper_pid": identity.pid, "helper_identity": identity,
                   "profile_id": plan.launch.profile_id})
            .to_string(),
        )
        .unwrap();
        path
    }

}

fn builder_in(dir: &Path) -> Builder {
    let source = dir.join("vfs-source");
    std::fs::create_dir_all(source.join("vendor/minhook")).unwrap();
    std::fs::write(source.join("filespace.cpp"), "fixture source").unwrap();
    std::fs::write(source.join("vendor/minhook/LICENSE.txt"), "notice").unwrap();
    std::fs::write(source.join("LICENSE.txt"), "project notice").unwrap();
    Builder {
        source,
        packaged: dir.join("packaged"),
        cache: dir.join("vfs-cache"),
        frozen: false,
        cmake: Some(PathBuf::from("fixture-cmake.exe")),
        search_path: None,
    }
}

fn fake_build(argv: &[String], _: &Op) -> Result<()> {
    if let Some(at) = argv.iter().position(|a| a == "--build") {
        let binary = Path::new(&argv[at + 1]).join("Release/modbox_vfs.dll");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        pe(&binary, 0x8664);
    }
    Ok(())
}

fn execute_with(library: &Library, files: &Value, profile: &str) {
    library
        .db(|db| {
            db.conn().execute(
                "UPDATE profiles SET files=? WHERE id=?",
                rusqlite::params![files.to_string(), profile],
            )?;
            Ok(())
        })
        .unwrap();
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn status(request: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(request.parent().unwrap().join("status.json")).unwrap())
        .unwrap()
}

fn same(a: &str, b: &Path) -> bool {
    Path::new(a) == b
}

#[derive(Debug, Clone, PartialEq)]
enum Operation {
    Directory(String, String, bool),
    File(String, String),
    Start(Vec<String>, String),
}

#[derive(Default, Clone)]
struct Record {
    operations: Vec<Operation>,
    closed: bool,
    polls: usize,
    environment: BTreeMap<String, String>,
    owner: Option<PathBuf>,
    config: Option<PathBuf>,
}

impl Record {
    fn mounted(&self) -> Vec<String> {
        self.operations
            .iter()
            .filter_map(|o| match o {
                Operation::Directory(_, target, _) => Some(target.clone()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    StartFails,
    SupervisionFails,
}

type Hook = Arc<dyn Fn(&Record) + Send + Sync>;

struct Fake {
    record: Arc<Mutex<Record>>,
    fault: Fault,
    hook: Option<Hook>,
}

impl Adapter for Fake {
    fn configure(&mut self, owner: &Path, config: &Path, _: &[PathBuf]) -> Result<()> {
        let mut record = self.record.lock().unwrap();
        record.owner = Some(owner.to_path_buf());
        record.config = Some(config.to_path_buf());
        Ok(())
    }

    fn link_directory(&mut self, source: &Path, target: &Path, create: bool) -> Result<()> {
        self.record
            .lock()
            .unwrap()
            .operations
            .push(Operation::Directory(text(source), text(target), create));
        Ok(())
    }

    fn link_file(&mut self, source: &Path, target: &Path) -> Result<()> {
        self.record
            .lock()
            .unwrap()
            .operations
            .push(Operation::File(text(source), text(target)));
        Ok(())
    }

    fn start(
        &mut self,
        argv: &[String],
        cwd: &Path,
        before_resume: Option<BeforeResume<'_>>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<u32> {
        if self.fault == Fault::StartFails {
            return Err(Error::invalid("fixture injection failed"));
        }
        if let Some(environment) = environment {
            self.record.lock().unwrap().environment = environment.clone();
        }
        if let Some(hook) = &self.hook {
            let snapshot = self.record.lock().unwrap();
            hook(&snapshot);
        }
        if let Some(before_resume) = before_resume {
            before_resume(
                123,
                Some(&ProcessIdentity {
                    pid: 123,
                    created: "100123".into(),
                }),
            )?;
        }
        self.record
            .lock()
            .unwrap()
            .operations
            .push(Operation::Start(argv.to_vec(), text(cwd)));
        Ok(123)
    }

    fn running_processes(&mut self) -> Result<Vec<ProcessIdentity>> {
        let mut record = self.record.lock().unwrap();
        record.polls += 1;
        let child = ProcessIdentity {
            pid: 456,
            created: "100456".into(),
        };
        if self.fault == Fault::SupervisionFails {
            return if record.polls == 1 {
                Ok(vec![child])
            } else {
                Err(Error::invalid("fixture supervision failed"))
            };
        }
        Ok(if record.polls == 2 {
            vec![child]
        } else {
            Vec::new()
        })
    }

    fn exit_code(&self) -> Result<Option<u32>> {
        Ok(Some(0))
    }

    fn identity_unverified(&self) -> bool {
        false
    }

    fn close(&mut self) {
        self.record.lock().unwrap().closed = true;
    }
}

struct Filespace {
    adapters: Mutex<Vec<Arc<Mutex<Record>>>>,
    fault: Fault,
    forbidden: bool,
    hook: Option<Hook>,
}

impl Filespace {
    fn new() -> Self {
        Self {
            adapters: Mutex::new(Vec::new()),
            fault: Fault::None,
            forbidden: false,
            hook: None,
        }
    }

    fn with(fault: Fault) -> Self {
        Self {
            fault,
            ..Self::new()
        }
    }

    fn forbidden() -> Self {
        Self {
            forbidden: true,
            ..Self::new()
        }
    }

    fn build(&self, _bundle: &Path, session: &str) -> Result<Box<dyn Adapter>> {
        assert!(!self.forbidden, "the helper loaded native code");
        assert!(session.starts_with("b21_") && session != "mod_organizer_instance");
        let record = Arc::new(Mutex::new(Record::default()));
        self.adapters.lock().unwrap().push(record.clone());
        Ok(Box::new(Fake {
            record,
            fault: self.fault,
            hook: self.hook.clone(),
        }))
    }

    fn run(&self, request: &Path) -> Result<i32> {
        let factory = |bundle: &Path, session: &str| self.build(bundle, session);
        let env = HelperEnv {
            factory: Some(&factory),
            wait: &|_| {},
            ..HelperEnv::default()
        };
        run(request, &env)
    }

    fn record(&self, index: usize) -> Record {
        self.adapters.lock().unwrap()[index].lock().unwrap().clone()
    }
}

struct FakeHelper {
    events: Arc<Mutex<Vec<&'static str>>>,
    identity: Result<ProcessIdentity, String>,
}

impl HelperProcess for FakeHelper {
    fn id(&self) -> u32 {
        123
    }

    fn identity(&self) -> Result<ProcessIdentity> {
        self.identity.clone().map_err(Error::invalid)
    }

    fn exited(&mut self) -> Result<bool> {
        Ok(false)
    }

    fn terminate_owned(&mut self, _: &ProcessIdentity) -> Result<()> {
        self.events.lock().unwrap().push("terminate");
        Ok(())
    }

    fn wait(&mut self, _: Duration) -> Result<()> {
        self.events.lock().unwrap().push("reaped");
        Ok(())
    }
}

fn helper_identity() -> ProcessIdentity {
    ProcessIdentity {
        pid: 123,
        created: "100123".into(),
    }
}

fn acknowledged(builder: &Builder) -> StartOptions<'_> {
    StartOptions {
        accept_minimal_ini: true,
        steam_running: Some(&|| Ok(true)),
        builder: Some(builder),
        ..StartOptions::default()
    }
}

#[test]
fn runtime_plan_winners_hidden_paths_snapshots_and_revalidation() {
    let f = fixture();
    let enabled: Vec<ModRow> = f.rows().into_iter().filter(|r| r.enabled).collect();
    let original: Vec<_> = enabled
        .iter()
        .map(|r| digest(Path::new(&r.source)))
        .collect();
    let plan = f.plan();
    let files: BTreeMap<String, String> = plan
        .files
        .iter()
        .map(|(name, source, _)| (name.to_lowercase(), source.clone()))
        .collect();
    let winner = f.row("Override");
    assert!(same(
        &files["textures/shared.txt"],
        &Path::new(&winner.source)
            .join("textures")
            .join("shared.txt")
    ));
    assert!(!files.contains_key("hidden.mohidden") && !files.contains_key("meta.ini"));
    let kinds: std::collections::BTreeSet<_> =
        plan.snapshots.iter().map(|s| s.2.as_str()).collect();
    assert_eq!(kinds, ["ini", "plugins"].into());
    assert!(!plan.isolate_documents);
    assert!(
        plan.snapshots
            .iter()
            .filter(|s| s.2 == "ini")
            .all(|s| s.1.contains("SLocalSavePath = Saves\\"))
    );
    let after: Vec<_> = enabled
        .iter()
        .map(|r| digest(Path::new(&r.source)))
        .collect();
    assert_eq!(original, after);
    assert!(
        !f.library.root().join("runtime").exists(),
        "review makes no runtime directories"
    );
    let scope = f.scope();
    f.disable("Override");
    assert!(message(start(&scope, &plan, &acknowledged(&f.builder), &none())).contains("Profile changed"));
}

#[test]
fn a_mod_folder_swapped_for_a_link_after_review_is_refused() {
    let f = fixture();
    let plan = f.plan();
    validate_files(&plan).unwrap();
    // The same files under the same paths: only the link check can tell.
    let textures = Path::new(&f.row("Override").source).join("textures");
    let moved = f.dir.path().join("moved");
    std::fs::rename(&textures, &moved).unwrap();
    junction(&textures, &moved);
    assert!(message(validate_files(&plan)).contains("reparse points"));
}

#[test]
fn runtime_omits_unavailable_plugins_but_rejects_tools_and_cancel() {
    let f = fixture();
    for (binary, expected) in [
        (pe(&f.game.join("CreationKit.exe"), 0x14c), "32-bit tools"),
        (pe(&f.game.join("Fallout4.exe"), 0x14c), "requires an x64"),
    ] {
        let changed = Executable {
            binary: text(&binary),
            ..f.executable.clone()
        };
        let error = f.prepare_with(&changed, &f.options(), &none());
        assert!(message(error).contains(expected));
    }
    pe(&f.game.join("Fallout4.exe"), 0x8664);
    f.disable("Override");
    f.disable("Base");
    let plan = f
        .prepare_with(&f.executable, &f.options(), &none())
        .unwrap();
    let plugins = &plan
        .snapshots
        .iter()
        .find(|s| s.0.to_lowercase() == "plugins.txt")
        .unwrap()
        .1;
    assert!(!plugins.lines().any(|line| line.starts_with('*')));
    let cancel = mod_manager::op::CancelToken::new();
    cancel.cancel();
    let cancelled = Op {
        cancel: &cancel,
        ..Op::none()
    };
    assert!(matches!(
        f.prepare_with(&f.executable, &f.options(), &cancelled),
        Err(Error::Cancelled(_))
    ));
}

#[test]
fn a_tool_outside_the_game_gets_the_game_filespace_without_game_gates() {
    let f = fixture();
    let folder = f.dir.path().join("tools").join("FO4Edit");
    std::fs::create_dir_all(&folder).unwrap();
    let binary = pe(&folder.join("FO4Edit64.exe"), 0x8664);
    let tool = Executable {
        id: "fo4edit".into(),
        title: "FO4Edit".into(),
        binary: text(&binary),
        arguments: "-quickedit".into(),
        steam_app_id: "1946160".into(),
        ..Executable::default()
    };
    let plan = f
        .prepare_with(&tool, &f.options(), &none())
        .unwrap();
    assert_eq!(plan.launch.argv, [text(&binary), "-quickedit".into()]);
    assert!(same(&plan.launch.cwd, &folder));
    assert!(same(&plan.game_root, &f.game));
    assert_eq!(plan.launch.executable.id, "fo4edit");
    assert!(plan.minimal_ini.is_empty());
    assert!(!plan.experimental && plan.root_files.is_empty());
    assert!(!plan.files.is_empty());
    let base = f.row("Base").source;
    assert!(plan.protected_roots.iter().any(|root| same(root, Path::new(&base))));

    let spawn: Spawn = &|_, _| Err(std::io::Error::other("fixture helper refused"));
    let options = StartOptions {
        spawn: Some(spawn),
        accept_minimal_ini: false,
        steam_running: Some(&|| panic!("a tool launch asked for Steam")),
        ..acknowledged(&f.builder)
    };
    let error = message(start(&f.scope(), &plan, &options, &none()));
    assert!(error.contains("fixture helper refused"), "{error}");

    let x86 = Executable {
        binary: text(&pe(&folder.join("FO4Edit.exe"), 0x14c)),
        ..tool.clone()
    };
    let error = message(f.prepare_with(&x86, &f.options(), &none()));
    assert!(error.contains("32-bit tools are not supported"), "{error}");
}

#[test]
fn each_loader_directory_filters_only_its_launch_plugin_snapshots() {
    let f = fixture();
    let other = f.dir.path().join("other installation");
    std::fs::create_dir_all(other.join("Data")).unwrap();
    pe(&other.join("f4se_loader.exe"), 0x8664);
    pe(&other.join("Fallout4.exe"), 0x8664);
    std::fs::write(f.game.join("Data/OldDLC.esm"), b"inert old DLC").unwrap();
    std::fs::write(other.join("Data/NewDLC.esm"), b"inert new DLC").unwrap();
    let mut files = f.files();
    files["plugins.txt"] = json!(
        "# generated fixture\r\n*OldDLC.esm\r\n*NewDLC.esm\r\n*Fixture.esp\r\n*Absent.esp\r\nDisabled.esp\r\n"
    );
    files["loadorder.txt"] =
        json!("OldDLC.esm\nNewDLC.esm\nFixture.esp\nAbsent.esp\nDisabled.esp\n");
    files["lockedorder.txt"] = json!("OldDLC.esm|0\nNewDLC.esm|1\nFixture.esp|2\nAbsent.esp|3\n");
    f.set_files(&files);
    for (folder, present, absent) in [
        (&f.game, "OldDLC.esm", "NewDLC.esm"),
        (&other, "NewDLC.esm", "OldDLC.esm"),
        (&f.game, "OldDLC.esm", "NewDLC.esm"),
    ] {
        let chosen = Executable {
            binary: text(&folder.join("f4se_loader.exe")),
            ..f.executable.clone()
        };
        let plan = f
            .prepare_with(&chosen, &f.options(), &none())
            .unwrap();
        assert!(same(&plan.game_root, folder));
        for (name, content, kind) in &plan.snapshots {
            if kind != "plugins" {
                continue;
            }
            assert!(content.contains(present) && content.contains("Fixture.esp"));
            assert!(
                !content.contains(absent)
                    && !content.contains("Absent.esp")
                    && !content.contains("Disabled.esp")
            );
            if name == "plugins.txt" {
                assert_eq!(
                    content,
                    &format!("# generated fixture\r\n*{present}\r\n*Fixture.esp\r\n")
                );
            }
        }
    }
    assert_eq!(f.files(), files);
}

#[test]
fn starfield_profile_launches_sfse_with_its_mods_inis_and_user_folders() {
    let f = starfield_fixture();
    let plan = f.plan_isolated(true);
    assert_eq!(plan.launch.argv, [f.executable.binary.clone()]);
    assert!(same(&plan.target_signatures[0].0, &f.game.join("Starfield.exe")));
    assert!(
        plan.files
            .iter()
            .any(|(name, ..)| name.replace('\\', "/").eq_ignore_ascii_case("materials/converted.mat"))
    );
    let inis: BTreeMap<&str, &str> = plan
        .snapshots
        .iter()
        .filter(|s| s.2 == "ini")
        .map(|s| (s.0.as_str(), s.1.as_str()))
        .collect();
    assert_eq!(
        inis.keys().copied().collect::<Vec<_>>(),
        ["Starfield.ini", "StarfieldCustom.ini", "StarfieldPrefs.ini"]
    );
    let custom = inis["StarfieldCustom.ini"];
    assert!(custom.contains("bInvalidateOlderFiles") && custom.contains("sResourceDataDirsFinal"), "{custom}");
    assert_eq!(plan.minimal_ini, ["Starfield.ini", "StarfieldPrefs.ini"]);

    let filespace = Filespace::new();
    let path = f.request(&plan);
    assert_eq!(filespace.run(&path).unwrap(), 0);
    let record = filespace.record(0);
    assert!(record.mounted().contains(&text(&f.targets.0)), "Plugins.txt reaches the plugin folder");
    assert!(
        record
            .operations
            .iter()
            .any(|o| matches!(o, Operation::Start(argv, _) if argv[0] == f.executable.binary))
    );

    let other_game = Executable {
        binary: text(&pe(&f.game.join("Fallout4.exe"), 0x8664)),
        ..f.executable.clone()
    };
    assert!(message(f.prepare_with(&other_game, &f.options(), &none())).contains("another game"));
    let fo4_store = Executable {
        steam_app_id: "377160".into(),
        ..f.executable.clone()
    };
    assert!(message(f.prepare_with(&fo4_store, &f.options(), &none())).contains("1716740"));
}

#[test]
fn documents_default_and_saved_isolation_share_runtime_policy() {
    let f = fixture();
    let saved = |enabled: Option<bool>| {
        f.library
            .db(|db| {
                let value = isolate_documents(db.conn(), &f.profile, enabled)?;
                if enabled.is_some() {
                    db.conn().execute_batch("COMMIT")?;
                }
                Ok(value)
            })
            .unwrap()
    };
    assert!(!saved(None));
    assert!(
        runtime_ini(
            "Fallout4.ini",
            "[General]\nSLocalSavePath=CustomSaves\\\n",
            ""
        )
        .unwrap()
        .contains("SLocalSavePath = CustomSaves\\")
    );
    for isolated in [false, true, false] {
        saved(Some(isolated));
        assert_eq!(saved(None), isolated);
        let plan = f
            .prepare_with(&f.executable, &f.options(), &none())
            .unwrap();
        assert_eq!(plan.isolate_documents, isolated);
        let filespace = Filespace::new();
        let path = f.request(&plan);
        assert_eq!(filespace.run(&path).unwrap(), 0);
        let record = filespace.record(0);
        let mounted = record.mounted();
        let ini = text(&f.targets.1);
        assert_eq!(mounted.contains(&ini), isolated);
        assert_eq!(mounted.contains(&text(&f.targets.1.join("F4SE"))), isolated);
        assert_eq!(
            mounted.contains(&text(&f.targets.1.join(&plan.save_subpath))),
            isolated
        );
        assert_eq!(plan.main_inis, !isolated);
        if !isolated {
            let linked = text(&f.targets.1.join("Fallout4.ini"));
            assert!(
                !record
                    .operations
                    .iter()
                    .any(|o| matches!(o, Operation::File(_, target) if *target == linked)),
                "the game uses the Documents INIs in place by default"
            );
        }
        let status = status(&path);
        assert_eq!(status["isolate_documents"], isolated);
        let documents = Path::new(status["documents_root"].as_str().unwrap()).to_path_buf();
        let expected = if isolated {
            path.parent().unwrap().join("output/ini")
        } else {
            f.targets.1.clone()
        };
        assert_eq!(documents, expected);
    }
    saved(Some(true));
    let options = PrepareOptions {
        isolate_documents: Some(false),
        ..f.options()
    };
    let plan = f
        .prepare_with(&f.executable, &options, &none())
        .unwrap();
    assert!(!plan.isolate_documents);
    assert!(saved(None));
}

#[test]
fn helper_cancel_failure_child_lifetime_and_owned_outputs() {
    let f = fixture();
    let plan = f.plan();
    let path = f.request(&plan);
    let filespace = Filespace::new();
    assert_eq!(filespace.run(&path).unwrap(), 0);
    {
        let record = filespace.record(0);
        assert!(record.closed);
        assert_eq!(
            record.polls, 4,
            "no early disconnect between parent and child"
        );
    }
    let done = status(&path);
    assert_eq!(done["state"], "completed");
    assert_eq!(done["exit_code"], 0);
    assert!(
        std::fs::read_dir(f.game.join("Data"))
            .unwrap()
            .next()
            .is_none()
    );
    let cancel = path.parent().unwrap().join("cancel");
    std::fs::write(&cancel, b"").unwrap();
    assert_eq!(Filespace::forbidden().run(&path).unwrap(), 1);
    assert_eq!(status(&path)["state"], "cancelled");
    std::fs::remove_file(&cancel).unwrap();
    assert_eq!(Filespace::with(Fault::StartFails).run(&path).unwrap(), 1);
    assert_eq!(status(&path)["state"], "failed");
}

#[test]
fn failed_supervision_retains_process_guard_until_asynchronous_termination() {
    let f = fixture();
    let plan = f.plan();
    let path = f.request(&plan);
    assert_eq!(
        Filespace::with(Fault::SupervisionFails).run(&path).unwrap(),
        1
    );
    let failed = status(&path);
    assert_eq!(failed["state"], "supervision-failed");
    assert_eq!(failed["pid"], 123);
    assert_eq!(failed["children"], json!([456]));
    assert!(path.parent().unwrap().join("active.json").is_file());
    assert!(!active_sessions(f.library.root()).unwrap().is_empty());
    let (locked, _) = Library::open(f.library.root(), false).unwrap();
    assert!(
        message(locked.create_profile("Too early", "", "", &none()))
            .contains("running native runtime")
    );
    let gone = json!({"pid": 4_000_000_001u64, "created": "1"});
    let mut dead = failed.clone();
    dead["helper_pid"] = gone["pid"].clone();
    dead["helper_identity"] = gone.clone();
    dead["pid"] = gone["pid"].clone();
    dead["process_identity"] = gone.clone();
    dead["children"] = json!([4_000_000_002u64]);
    dead["child_identities"] = json!([{"pid": 4_000_000_002u64, "created": "1"}]);
    std::fs::write(path.parent().unwrap().join("status.json"), dead.to_string()).unwrap();
    assert!(active_sessions(f.library.root()).unwrap().is_empty());
    let (reopened, _) = Library::open(f.library.root(), false).unwrap();
    assert!(
        reopened
            .create_profile("After all children exit", "", "", &none())
            .is_ok()
    );
}

#[test]
fn stale_payload_and_profile_requests_fail_before_helper_spawn() {
    let f = fixture();
    let plan = f.plan();
    std::fs::write(&plan.files[0].1, b"changed fixture").unwrap();
    let spawn: Spawn = &|_, _| panic!("stale request started");
    let options = StartOptions {
        spawn: Some(spawn),
        ..acknowledged(&f.builder)
    };
    assert!(
        message(start(&f.scope(), &plan, &options, &none()))
            .contains("changed after launch review")
    );
}

#[test]
fn ini_case_save_override_testfile_and_snapshot_refresh() {
    let f = fixture();
    let mut files = f.files();
    files["Fallout4.ini"] =
        json!("[general]\nslocalsavepath=Saves\\\n[Fixture]\nvalue=lowercase\n");
    f.set_files(&files);
    let plan = f.plan_isolated(true);
    let ini = &plan
        .snapshots
        .iter()
        .find(|s| s.0 == "Fallout4.ini")
        .unwrap()
        .1;
    assert!(
        !ini.contains("[general]")
            && ini.contains("SLocalSavePath = __ModBox21Saves_")
            && !ini.contains("Saves\\")
    );
    let path = f.request(&plan);
    assert_eq!(Filespace::new().run(&path).unwrap(), 0);
    files["Fallout4.ini"] = json!("[General]\n[Fixture]\nvalue=UPDATED\n");
    f.set_files(&files);
    let changed = f.plan();
    let path = f.request(&changed);
    assert_eq!(Filespace::new().run(&path).unwrap(), 0);
    let rendered =
        std::fs::read_to_string(path.parent().unwrap().join("output/ini/Fallout4.ini")).unwrap();
    assert!(rendered.contains("UPDATED"));
    let broken = format!(
        "{}[general]\nsTestFile1=Untracked.esp\n",
        files["Fallout4.ini"].as_str().unwrap()
    );
    files["Fallout4.ini"] = json!(broken);
    f.set_files(&files);
    let error = message(f.prepare_with(&f.executable, &f.options(), &none()));
    assert!(
        error.contains("Ambiguous") || error.contains("sTestFile"),
        "{error}"
    );
}

#[test]
fn settings_the_game_writes_carry_into_the_next_launch() {
    let f = fixture();
    let game_writes: Hook = Arc::new(|record: &Record| {
        let output = record.owner.as_ref().unwrap().join("output");
        let toml = output.join("overwrite/F4SE/Plugins/Fusion.toml");
        std::fs::create_dir_all(toml.parent().unwrap()).unwrap();
        std::fs::write(toml, "hud = \"fo76\"\n").unwrap();
        let prefs = output.join("ini/Fallout4Prefs.ini");
        let edited = std::fs::read_to_string(&prefs).unwrap() + "[Interface]\niHUDColorR=255\n";
        std::fs::write(prefs, edited).unwrap();
    });
    let first = f.request(&f.plan_isolated(true));
    let filespace = Filespace { hook: Some(game_writes), ..Filespace::new() };
    assert_eq!(filespace.run(&first).unwrap(), 0);
    let second = f.request(&f.plan_isolated(true));
    assert_eq!(Filespace::new().run(&second).unwrap(), 0);
    let output = second.parent().unwrap().join("output");
    let toml = std::fs::read_to_string(output.join("overwrite/F4SE/Plugins/Fusion.toml"));
    assert_eq!(toml.ok().as_deref(), Some("hud = \"fo76\"\n"), "a mod's settings file survives the session");
    let prefs = std::fs::read_to_string(output.join("ini/Fallout4Prefs.ini")).unwrap();
    assert!(prefs.contains("iHUDColorR"), "the game's own INI edit survives the session: {prefs}");
}

#[test]
fn a_plugin_left_in_the_overwrite_still_launches_and_is_reported() {
    let f = fixture();
    let overwrite = mod_manager::overwrite::root(&f.library, &f.profile).unwrap();
    std::fs::create_dir_all(&overwrite).unwrap();
    let mut header = b"TES4".to_vec();
    header.resize(24, 0);
    std::fs::write(overwrite.join("Fixture.esp"), header).unwrap();
    let reader = |_: &Path, _: &str, _: &Op| Ok((json!({"flags": {}}), vec![]));
    let scope = f.scope();
    let catalog = plugin_inventory::inventory(&scope, &f.profile, &none()).unwrap();
    let catalog = plugin_inventory::inspect(&catalog, Some(&reader), &none()).unwrap();
    let reviewed = mod_manager::plugin_state::review(&Arc::new(catalog), None, None, None).unwrap();
    plugin_inventory::apply(&scope, &reviewed, &none()).unwrap();
    let plan = f.plan();
    assert!(plan.compatibility.iter().any(|v| v.contains("load from Overwrite: Fixture.esp")), "{:?}", plan.compatibility);
    let path = f.request(&plan);
    assert_eq!(Filespace::new().run(&path).unwrap(), 0, "{}", status(&path));
}

#[test]
fn f4se_overrides_duplicates_and_late_config_are_rejected() {
    let f = fixture();
    let overriding = Executable {
        arguments: "-altexe \"C:/Other/Fallout4.exe\"".into(),
        ..f.executable.clone()
    };
    assert!(
        message(f.prepare_with(&overriding, &f.options(), &none()))
            .contains("overrides")
    );
    let plan = f.plan();
    let configuration = f.game.join("Data/F4SE/f4se.ini");
    std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    std::fs::write(
        &configuration,
        "[Loader]\nRuntimeName=Other.exe\nRuntimeName=Fallout4.exe\n",
    )
    .unwrap();
    assert!(
        message(f.prepare_with(&f.executable, &f.options(), &none()))
            .contains("Ambiguous")
    );
    let path = f.request(&plan);
    assert_eq!(Filespace::forbidden().run(&path).unwrap(), 1);
    assert!(
        status(&path)["error"]
            .as_str()
            .unwrap()
            .contains("Ambiguous")
    );
    std::fs::write(&configuration, "[Loader]\nRuntimeName=Other.exe\n").unwrap();
    assert_eq!(Filespace::forbidden().run(&path).unwrap(), 1);
    assert!(
        status(&path)["error"]
            .as_str()
            .unwrap()
            .contains("RuntimeName")
    );
}

#[test]
fn effective_owned_ini_cannot_restore_global_saves_or_bypass_plugins() {
    let f = fixture();
    let plan = f.plan_isolated(true);
    let path = f.request(&plan);
    assert_eq!(Filespace::new().run(&path).unwrap(), 0);
    let owned = f.library.root().join("runtime/profiles").join(&f.profile);
    std::fs::create_dir_all(owned.join("ini")).unwrap();
    std::fs::copy(
        path.parent().unwrap().join("output/ini_baseline.json"),
        owned.join("ini_baseline.json"),
    )
    .unwrap();
    let owned_ini = owned.join("ini/Fallout4.ini");
    std::fs::write(
        &owned_ini,
        "[general]\nslocalsavepath=Saves\\\n[Display]\nFixtureKeep=unchanged\n",
    )
    .unwrap();
    let again = RuntimePlan {
        session_id: uuid::Uuid::new_v4().simple().to_string(),
        ..plan.clone()
    };
    let path = f.request(&again);
    assert_eq!(Filespace::new().run(&path).unwrap(), 0);
    let rendered =
        std::fs::read_to_string(path.parent().unwrap().join("output/ini/Fallout4.ini")).unwrap();
    assert!(rendered.contains(&plan.save_subpath) && rendered.contains("FixtureKeep = unchanged"));
    std::fs::write(
        &owned_ini,
        "[General]\nSLocalSavePath=Saves\\\nsTestFile1=Bypass.esp\n",
    )
    .unwrap();
    let bypass = RuntimePlan {
        session_id: uuid::Uuid::new_v4().simple().to_string(),
        ..plan
    };
    let path = f.request(&bypass);
    assert_eq!(Filespace::forbidden().run(&path).unwrap(), 1);
    assert!(
        status(&path)["error"]
            .as_str()
            .unwrap()
            .contains("sTestFile")
    );
}

#[test]
fn helper_rejects_wrong_owner_before_native_construction() {
    for owner_error in ["creation", "profile", "extra-field"] {
        let f = fixture();
        let path = f.request(&f.plan());
        let owner_path = path.parent().unwrap().join("owner.json");
        let mut owner: Value =
            serde_json::from_slice(&std::fs::read(&owner_path).unwrap()).unwrap();
        match owner_error {
            "creation" => {
                let created: u64 = owner["helper_identity"]["created"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                owner["helper_identity"]["created"] = json!((created + 1).to_string());
            }
            "profile" => owner["profile_id"] = json!("Other-profile"),
            _ => owner["helper_identity"]["unexpected"] = json!(true),
        }
        std::fs::write(&owner_path, owner.to_string()).unwrap();
        assert_eq!(Filespace::forbidden().run(&path).unwrap(), 1);
        let status = status(&path);
        assert_eq!(status["state"], "failed", "{owner_error}");
        assert!(
            status["error"]
                .as_str()
                .unwrap()
                .contains("owner acknowledgement")
        );
        assert!(status["pid"].is_null());
    }
}

#[test]
fn helper_missing_owner_cannot_create_process() {
    for ending in ["cancel", "timeout"] {
        let f = fixture();
        let path = f.request(&f.plan());
        let session = path.parent().unwrap().to_path_buf();
        std::fs::remove_file(session.join("owner.json")).unwrap();
        let filespace = Filespace::forbidden();
        let factory = |b: &Path, s: &str| filespace.build(b, s);
        let touch = |_: Duration| {
            std::fs::write(session.join("cancel"), b"").unwrap();
        };
        let env = HelperEnv {
            factory: Some(&factory),
            wait: &touch,
            owner_timeout: if ending == "timeout" {
                Duration::ZERO
            } else {
                Duration::from_secs(30)
            },
            ..HelperEnv::default()
        };
        assert_eq!(run(&path, &env).unwrap(), 1);
        let status = status(&path);
        let expected = if ending == "cancel" {
            "cancelled"
        } else {
            "failed"
        };
        assert_eq!(status["state"], expected, "{ending}");
        assert!(status["pid"].is_null());
    }
}

#[test]
fn parent_ack_must_match_spawned_handle_creation_identity() {
    for ack_matches in [true, false] {
        let f = fixture();
        let plan = f.plan();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let spawn =
            move |_: &[String], session: &Path| -> std::io::Result<Box<dyn HelperProcess>> {
                let acknowledged = if ack_matches {
                    json!(helper_identity())
                } else {
                    json!({"pid": 123, "created": "999999"})
                };
                std::fs::write(
                    session.join("status.json"),
                    json!({"state": "running", "helper_pid": 123, "helper_identity": acknowledged})
                        .to_string(),
                )?;
                Ok(Box::new(FakeHelper {
                    events: seen.clone(),
                    identity: Ok(helper_identity()),
                }))
            };
        let options = StartOptions {
            spawn: Some(&spawn),
            ..acknowledged(&f.builder)
        };
        let result = start(&f.scope(), &plan, &options, &none());
        if ack_matches {
            let started = result.ok().expect("matching acknowledgement starts");
            let owner: Value =
                serde_json::from_slice(&std::fs::read(started.session.join("owner.json")).unwrap())
                    .unwrap();
            assert_eq!(owner["helper_identity"], json!(helper_identity()));
            assert!(!started.session.join("owner.tmp").exists());
            assert!(events.lock().unwrap().is_empty());
        } else {
            assert!(message(result).contains("creation identity"));
            assert_eq!(*events.lock().unwrap(), ["terminate", "reaped"]);
        }
    }
}

fn status_replace_calls(persistent: bool) -> (Result<()>, usize, Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("status.json");
    std::fs::write(&path, r#"{"state":"previous"}"#).unwrap();
    let calls = std::cell::Cell::new(0);
    let replace = |from: &Path, to: &Path| -> std::io::Result<()> {
        calls.set(calls.get() + 1);
        if persistent || calls.get() <= 2 {
            return Err(std::io::Error::from_raw_os_error(32));
        }
        std::fs::rename(from, to)
    };
    let result = write_status_with(&path, &json!({"state": "running"}), &replace, &|| {});
    let content: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    (result, calls.get(), content)
}

#[test]
fn identity_status_atomic_publication_retries_only_bounded_sharing_errors() {
    let (result, calls, content) = status_replace_calls(false);
    result.unwrap();
    assert_eq!(calls, 3);
    assert_eq!(content["state"], "running");
    assert!(content["helper_identity"].is_object());
    let (result, calls, content) = status_replace_calls(true);
    assert!(matches!(result, Err(Error::Io(_))));
    assert_eq!(calls, 20);
    assert_eq!(content["state"], "previous");
}

#[test]
fn helper_maps_hidden_files_to_a_source_that_never_exists() {
    let f = fixture();
    let plan = RuntimePlan { hidden: vec!["F4SE/Plugins/Hidden.dll".into()], ..f.plan() };
    let target = Path::new(&plan.game_root).join("Data").join("F4SE/Plugins/Hidden.dll");
    let path = f.request(&plan);
    let filespace = Filespace::new();
    assert_eq!(filespace.run(&path).unwrap(), 0);
    let record = filespace.record(0);
    let source = record.operations.iter().find_map(|o| match o {
        Operation::File(source, linked) if Path::new(linked) == target => Some(source.clone()),
        _ => None,
    });
    let source = source.expect("hidden file was not mapped");
    assert!(!Path::new(&source).exists(), "tombstone source exists: {source}");
}

#[test]
fn overlapping_launches_of_one_profile_have_independent_outputs_and_ports() {
    let f = fixture();
    let plan = f.plan();
    let requests = [
        f.request(&plan),
        f.request(&RuntimePlan {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            ..plan.clone()
        }),
    ];
    let barrier = Arc::new(Barrier::new(2));
    let root = f.library.root().to_path_buf();
    let hook: Hook = {
        let barrier = barrier.clone();
        Arc::new(move |_| {
            barrier.wait();
            assert_eq!(active_sessions(&root).unwrap().len(), 2);
            barrier.wait();
        })
    };
    let filespace = Filespace {
        hook: Some(hook),
        ..Filespace::new()
    };
    let codes: Vec<i32> = std::thread::scope(|scope| {
        let jobs: Vec<_> = requests
            .iter()
            .map(|path| scope.spawn(|| filespace.run(path).unwrap()))
            .collect();
        jobs.into_iter().map(|job| job.join().unwrap()).collect()
    });
    assert_eq!(codes, [0, 0]);
    let statuses: Vec<Value> = requests.iter().map(|p| status(p)).collect();
    assert_ne!(statuses[0]["mcp_port"], statuses[1]["mcp_port"]);
    let adapters = filespace.adapters.lock().unwrap();
    let ports: std::collections::BTreeSet<u64> = adapters
        .iter()
        .map(|a| {
            a.lock().unwrap().environment["FUSIONMCP_PORT"]
                .parse()
                .unwrap()
        })
        .collect();
    let reported: std::collections::BTreeSet<u64> = statuses
        .iter()
        .map(|s| s["mcp_port"].as_u64().unwrap())
        .collect();
    assert_eq!(ports, reported);
    let sources: Vec<std::collections::BTreeSet<String>> = adapters
        .iter()
        .map(|a| {
            a.lock()
                .unwrap()
                .operations
                .iter()
                .filter_map(|o| match o {
                    Operation::Directory(source, _, _) => Some(source.clone()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert!(sources[0].is_disjoint(&sources[1]));
    let owners: std::collections::BTreeSet<PathBuf> = adapters
        .iter()
        .map(|a| a.lock().unwrap().owner.clone().unwrap())
        .collect();
    let expected: std::collections::BTreeSet<PathBuf> = requests
        .iter()
        .map(|p| p.parent().unwrap().to_path_buf())
        .collect();
    assert_eq!(owners, expected);
    assert!(adapters.iter().all(|a| {
        let record = a.lock().unwrap();
        record.config.as_ref().unwrap().parent() == record.owner.as_deref()
    }));
    for (path, status) in requests.iter().zip(&statuses) {
        assert_eq!(
            Path::new(status["output_root"].as_str().unwrap()),
            path.parent().unwrap().join("output")
        );
        assert!(
            path.parent()
                .unwrap()
                .join("output/ini/Fallout4.ini")
                .is_file()
        );
    }
    assert!(
        f.library
            .root()
            .join("runtime/profiles")
            .join(&f.profile)
            .join("ini/Fallout4.ini")
            .is_file(),
        "finished sessions write their output back to the profile"
    );
}
