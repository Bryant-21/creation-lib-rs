mod common;
mod library_support;
mod pe_package_support;

use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::library_view::TargetState;
use mod_manager::mo2_inspection::{ImportPreview, inspect};
use mod_manager::op::CancelToken;
use mod_manager::plugin_inventory::Scope;
use mod_manager::reference_overlay::{self as overlays, OverlayInstall, Review};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;

fn quoted(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

struct Fixture {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
    base: mod_manager::library::ModRow,
    incoming: PathBuf,
    preview: ImportPreview,
    before: BTreeMap<PathBuf, Vec<u8>>,
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(path: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, into);
            } else {
                into.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut result = BTreeMap::new();
    walk(root, &mut result);
    result
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let library = create(dir.path());
        let preview = inspect(&common::make_mo2(dir.path()), &CancelToken::new(), &BTreeMap::new()).unwrap();
        library.import_mo2(&preview, None, false, &none()).unwrap();
        let profile = library.profiles().unwrap().into_iter().find(|p| p.name == "Default").unwrap().id;
        let base = library
            .rows(&profile)
            .unwrap()
            .into_iter()
            .find(|r| r.kind == "external" && r.enabled)
            .unwrap();
        let root = PathBuf::from(&base.source);
        std::fs::write(root.join("shared.txt"), "original shared").unwrap();
        std::fs::write(root.join("keep.txt"), "original unmatched").unwrap();
        let incoming = dir.path().join("incoming");
        std::fs::create_dir(&incoming).unwrap();
        std::fs::write(incoming.join("shared.txt"), "reviewed update").unwrap();
        let before = files(&root);
        Self { dir, library, profile, base, incoming, preview, before }
    }

    fn apply(&self, op: &mod_manager::op::Op) -> mod_manager::error::Result<String> {
        let scope = Scope::plain(&self.library);
        let review = overlays::capture(&scope, &self.profile, &self.base.id, &none())?;
        let package = open_package(&self.incoming);
        let plan = plain_plan(&package);
        overlays::install(&scope, &review, &package, &plan, "Owned update", &OverlayInstall::default(), op)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert_eq!(files(Path::new(&self.base.source)), self.before, "reference bytes changed");
        }
        let _ = &self.dir;
    }
}

fn row(library: &Library, profile: &str, id: &str) -> mod_manager::library::ModRow {
    library.rows(profile).unwrap().into_iter().find(|r| r.id == id).unwrap()
}

#[test]
fn overlay_keeps_reference_and_unmatched_bytes_in_place_across_imports() {
    let f = Fixture::new();
    let mod_id = f.apply(&none()).unwrap();
    let owned = f.library.root().join("mods").join(&mod_id);
    let names: Vec<_> = std::fs::read_dir(&owned).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["shared.txt"]);
    assert_eq!(std::fs::read(owned.join("shared.txt")).unwrap(), b"reviewed update");
    let patch = row(&f.library, &f.profile, &mod_id);
    assert!(patch.notes.contains(&f.base.name));
    assert_eq!(patch.priority, row(&f.library, &f.profile, &f.base.id).priority + 1);
    for _ in 0..2 {
        f.library.import_mo2(&f.preview, None, true, &none()).unwrap();
        assert!(row(&f.library, &f.profile, &mod_id).enabled);
    }
    assert_eq!(f.library.db(|db| overlays::records(db.conn())).unwrap().len(), 1);
}

#[test]
fn overlay_follows_reference_enablement_and_stays_in_its_profile() {
    let f = Fixture::new();
    let mod_id = f.apply(&none()).unwrap();
    let other = f.library.create_profile("Another", &f.profile, "", &none()).unwrap().id;
    assert!(!row(&f.library, &other, &mod_id).enabled);
    let set = |value: i64| {
        execute(
            &f.library,
            &format!("UPDATE entries SET enabled={value} WHERE profile_id='{}' AND mod_id='{}'", f.profile, f.base.id),
        )
    };
    let effective = |target: &str| {
        let rows = f.library.rows(&f.profile).unwrap();
        let rows = f.library.db(|db| overlays::effective(&rows, db.conn(), &f.profile, target)).unwrap();
        rows.into_iter().find(|r| r.id == mod_id).unwrap().enabled
    };
    set(0);
    assert!(!effective(""));
    set(1);
    assert!(effective(""));
    assert!(!effective("different-target"));
}

#[test]
fn overlay_failure_and_cancel_roll_back_payload_and_association() {
    for checkpoint in ["transactions.prepared", "transactions.placed", "transactions.before-commit"] {
        for outcome in ["failed", "cancelled"] {
            let f = Fixture::new();
            let cancel = CancelToken::new();
            let result = if outcome == "failed" {
                f.apply(&op(&cancel, &FailAt(checkpoint)))
            } else {
                f.apply(&op(&cancel, &CancelAt(checkpoint, &cancel)))
            };
            let error = result.err().unwrap_or_else(|| panic!("{checkpoint} {outcome}: installed"));
            assert_eq!(error.is_cancelled(), outcome == "cancelled", "{checkpoint} {outcome}: {error}");
            let (reopened, _) = reopen(&f.library);
            assert!(reopened.db(|db| overlays::records(db.conn())).unwrap().is_empty());
            assert_eq!(std::fs::read_dir(f.library.root().join("mods")).unwrap().count(), 0);
            assert_eq!(std::fs::read_dir(f.library.root().join(".staging")).unwrap().count(), 0);
        }
    }
}

#[test]
fn overlay_stale_base_review_is_rejected_without_source_writes() {
    for change in ["enable", "remove", "source"] {
        let f = Fixture::new();
        let scope = Scope::plain(&f.library);
        let review = overlays::capture(&scope, &f.profile, &f.base.id, &none()).unwrap();
        let sql = match change {
            "enable" => format!("UPDATE entries SET enabled=0 WHERE profile_id='{}' AND mod_id='{}'", f.profile, f.base.id),
            "remove" => format!("DELETE FROM entries WHERE profile_id='{}' AND mod_id='{}'", f.profile, f.base.id),
            _ => format!("UPDATE mods SET source='{}' WHERE id='{}'", quoted(&f.incoming), f.base.id),
        };
        execute(&f.library, &sql);
        let package = open_package(&f.incoming);
        let plan = plain_plan(&package);
        let result = overlays::install(&scope, &review, &package, &plan, "Blocked", &OverlayInstall::default(), &none());
        assert!(matches!(result, Err(Error::Invalid(_))), "{change}");
        assert_eq!(std::fs::read_dir(f.library.root().join("mods")).unwrap().count(), 0, "{change}");
    }
}

struct Targets {
    world: pe_package_support::World,
    ids: [String; 2],
    reference: PathBuf,
}

fn targets() -> Targets {
    let world = pe_package_support::world([1, 10, 163, 0]);
    let second = pe_package_support::make_game(world.root(), "second game", [1, 10, 163, 0]);
    let ids = [world.id.clone(), pe_package_support::add_target(&world.library, "Second", &second)];
    let reference = world.root().join("referenced base");
    std::fs::create_dir(&reference).unwrap();
    std::fs::write(reference.join("base.txt"), "original").unwrap();
    execute(
        &world.library,
        &format!("INSERT INTO mods(id,name,source,kind) VALUES ('reference','Referenced base','{}','external')", quoted(&reference)),
    );
    execute(&world.library, &format!("INSERT INTO entries VALUES ('{}','reference',0,1,'')", world.profile));
    Targets { world, ids, reference }
}

fn target_scope<'a>(library: &'a Library, id: &str) -> Scope<'a> {
    Scope::targeted(library, library.db(|db| TargetState::open(db.conn(), library, id)).unwrap())
}

fn enabled_in(scope: &Scope, profile: &str, id: &str) -> bool {
    scope.snapshot(profile, false).unwrap().rows.into_iter().find(|r| r.id == id).unwrap().enabled
}

#[test]
fn target_views_route_patch_only_to_selected_target() {
    let t = targets();
    let library = &t.world.library;
    let profile = &t.world.profile;
    let incoming = t.world.root().join("patch");
    std::fs::create_dir(&incoming).unwrap();
    std::fs::write(incoming.join("patch.txt"), "owned").unwrap();
    let (a, b) = (target_scope(library, &t.ids[0]), target_scope(library, &t.ids[1]));
    let review: Review = overlays::capture(&a, profile, "reference", &none()).unwrap();
    let package = open_package(&incoming);
    let plan = plain_plan(&package);
    let mod_id = overlays::install(&a, &review, &package, &plan, "Target patch", &OverlayInstall::default(), &none()).unwrap();
    assert!(enabled_in(&a, profile, &mod_id));
    assert!(!enabled_in(&b, profile, &mod_id));
    assert!(!row(library, profile, &mod_id).enabled);
    assert_eq!(std::fs::read(t.reference.join("base.txt")).unwrap(), b"original");
}

