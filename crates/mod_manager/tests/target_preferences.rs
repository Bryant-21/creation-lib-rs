#[path = "db_support/mod.rs"]
mod support;

mod encoding {
    pub fn parse_json(text: &str) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::from_str(text)
    }
}
use mod_manager::error::{Error, Result};
use mod_manager::library_view::{LIBRARY_MARKER, LibraryBase, LibraryView, TargetState};
use mod_manager::op::{Checkpoint, Op};
use mod_manager::profile_backup::ProfileHooks;
use mod_manager::profile_state::{self, IniAction};
use mod_manager::{reference_sources, target_profiles, target_settings, target_sources};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use support::{add_mod, atomically, enlist};

const TARGET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PROFILE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NO_HOOKS: ProfileHooks<'static> = ProfileHooks {
    target: "",
    profile_files: None,
    write_profile_fields: None,
};

struct Base {
    root: PathBuf,
    guards: Cell<u32>,
}

impl LibraryBase for Base {
    fn root(&self) -> &Path {
        &self.root
    }
    fn id(&self) -> &str {
        "library-id"
    }
    fn runtime_write_guard(&self) -> Result<()> {
        self.guards.set(self.guards.get() + 1);
        Ok(())
    }
}

struct FailAt(&'static str);
impl Checkpoint for FailAt {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            Err(Error::invalid("injected"))
        } else {
            Ok(())
        }
    }
}

fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

struct World {
    _dir: tempfile::TempDir,
    db: mod_manager::db::Db,
    base: Base,
    game: PathBuf,
}

/// A library database with one FO4 profile, one target and a fake game folder.
fn world() -> World {
    let (dir, db) = support::library();
    let game = dir.path().join("game");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    std::fs::write(game.join("Fallout4.exe"), b"MZ game").unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let conn = db.conn();
    conn.execute_batch(
        "CREATE TABLE launch_targets(id TEXT PRIMARY KEY,name TEXT NOT NULL,record TEXT NOT NULL);
         CREATE TABLE launch_target_profiles(target_id TEXT NOT NULL,profile_id TEXT NOT NULL,files TEXT NOT NULL,PRIMARY KEY(target_id,profile_id));",
    )
    .unwrap();
    let record = json!({"id":TARGET,"name":"Second","game_root":game,"binary":game.join("Fallout4.exe"),
        "working_directory":game,"arguments":"-v","defaults":{"_modbox_minimal_inis":"[\"Fallout4.ini\"]","plugins.txt":""},"f4se":{}});
    conn.execute(
        "INSERT INTO launch_targets VALUES (?,?,?)",
        rusqlite::params![TARGET, "Second", record.to_string()],
    )
    .unwrap();
    let files = json!({"_modbox_game":"Fallout 4","Fallout4.ini":"[General]\nsLanguage=EN\n","plugins.txt":"*A.esp\n"});
    conn.execute(
        "INSERT INTO profiles(id,name,source,files) VALUES (?,?,'',?)",
        rusqlite::params![PROFILE, "Main", files.to_string()],
    )
    .unwrap();
    World {
        _dir: dir,
        db,
        base: Base {
            root: library,
            guards: Cell::new(0),
        },
        game,
    }
}

fn set_preferences(conn: &Connection, ini: &str, saves: &str) {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS launch_target_preferences(target_id TEXT PRIMARY KEY,record TEXT NOT NULL)").unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO launch_target_preferences VALUES (?,?)",
        rusqlite::params![TARGET, json!({"ini":ini,"saves":saves}).to_string()],
    )
    .unwrap();
}

#[test]
fn ini_validation_names_sections_and_test_files() {
    assert_eq!(
        profile_state::validate_ini("Fallout4.ini", "[General]\na=1\n").unwrap(),
        "Fallout4.ini"
    );
    for (name, text, expected) in [
        ("sub/x.ini", "[a]\n", "root-level"),
        ("x.txt", "[a]\n", "root-level"),
        ("x.ini", "[a]\n[A]\n", "unique"),
        ("x.ini", "[a]\nsTestFile1=Mod.esp\n", "sTestFile"),
        ("x.ini", "no section\n", "Invalid profile INI"),
    ] {
        assert!(
            message(profile_state::validate_ini(name, text)).contains(expected),
            "{name} {text:?}"
        );
    }
    profile_state::validate_ini("x.ini", "[a]\nsTestFile1=\n").unwrap();
}

#[test]
fn runtime_ini_pins_the_general_section_and_save_path() {
    let named =
        profile_state::runtime_ini("Fallout4.ini", "[general]\nsLanguage=EN\n", "p").unwrap();
    assert_eq!(
        named,
        "[General]\nsLanguage = EN\nSLocalSavePath = __ModBox21Saves_p\\\n\n"
    );
    let kept = profile_state::runtime_ini("Fallout4.ini", "[General]\nSLocalSavePath=Mine\\\n", "")
        .unwrap();
    assert_eq!(kept, "[General]\nSLocalSavePath = Mine\\\n\n");
    let reset = profile_state::runtime_ini(
        "Fallout4.ini",
        "[General]\nSLocalSavePath=__ModBox21Saves_old\\\n",
        "",
    )
    .unwrap();
    assert_eq!(reset, "[General]\nSLocalSavePath = Saves\\\n\n");
    assert_eq!(
        profile_state::runtime_ini("a.ini", "", "").unwrap(),
        "[General]\nSLocalSavePath = Saves\\\n\n"
    );
    assert!(
        message(profile_state::runtime_ini(
            "a.ini",
            "[General]\n[general]\n",
            ""
        ))
        .contains("Ambiguous")
    );
    assert!(
        message(profile_state::runtime_ini(
            "a.ini",
            "[x]\nstestfile1=a.esp\n",
            ""
        ))
        .contains("bypass")
    );
}

#[test]
fn effective_ini_prefers_the_runtime_copy_only_while_its_baseline_matches() {
    let dir = tempfile::tempdir().unwrap();
    let original = "[General]\nsLanguage=EN\n";
    let files = json!({"Fallout4.ini": original, "Other.ini": "x"});
    let effective = |files: &Value| {
        profile_state::effective_ini(dir.path(), PROFILE, "", "Fallout4.ini", files).unwrap()
    };
    assert_eq!(effective(&files), original);
    let runtime = dir.path().join("runtime/profiles").join(PROFILE);
    std::fs::create_dir_all(runtime.join("ini")).unwrap();
    std::fs::write(runtime.join("ini/Fallout4.ini"), "RUNTIME").unwrap();
    let digest = {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(
                profile_state::runtime_ini("Fallout4.ini", original, PROFILE)
                    .unwrap()
                    .as_bytes()
            )
        )
    };
    std::fs::write(
        runtime.join("ini_baseline.json"),
        json!({"fallout4.ini": digest}).to_string(),
    )
    .unwrap();
    assert_eq!(effective(&files), "RUNTIME");
    assert_eq!(
        effective(&json!({"Fallout4.ini": "[General]\nsLanguage=FR\n"})),
        "[General]\nsLanguage=FR\n"
    );
    assert_eq!(
        profile_state::effective_ini(dir.path(), PROFILE, "", "Other.ini", &files).unwrap(),
        "x"
    );
    std::fs::write(runtime.join("ini_baseline.json"), "[]").unwrap();
    assert!(
        message(profile_state::effective_ini(
            dir.path(),
            PROFILE,
            "",
            "Fallout4.ini",
            &files
        ))
        .contains("name-to-digest")
    );
}

#[test]
fn ini_save_restore_rename_and_documents_flag() {
    let w = world();
    let conn = w.db.conn();
    let op = Op::none();
    let before = json!("[General]\nsLanguage=EN\n");
    atomically(conn, |c| {
        profile_state::edit(
            c,
            &NO_HOOKS,
            IniAction::Save,
            PROFILE,
            "Fallout4.ini",
            "[General]\nsLanguage=FR\n",
            &before,
            &op,
        )
    })
    .unwrap();
    let files = |conn: &Connection| -> Value {
        let text: String = conn
            .query_row("SELECT files FROM profiles WHERE id=?", [PROFILE], |r| {
                r.get(0)
            })
            .unwrap();
        encoding::parse_json(&text).unwrap()
    };
    assert_eq!(files(conn)["Fallout4.ini"], "[General]\nsLanguage=FR\n");
    let stale = atomically(conn, |c| {
        profile_state::edit(
            c,
            &NO_HOOKS,
            IniAction::Save,
            PROFILE,
            "Fallout4.ini",
            "[General]\n",
            &before,
            &op,
        )
    });
    assert!(message(stale).contains("changed after editing began"));
    atomically(conn, |c| {
        profile_state::edit(
            c,
            &NO_HOOKS,
            IniAction::Restore,
            PROFILE,
            "Fallout4.ini",
            "",
            &json!("[General]\nsLanguage=FR\n"),
            &op,
        )
    })
    .unwrap();
    assert_eq!(files(conn)["Fallout4.ini"], "[General]\nsLanguage=EN\n");
    let none = atomically(conn, |c| {
        profile_state::edit(
            c,
            &NO_HOOKS,
            IniAction::Restore,
            PROFILE,
            "Fallout4Prefs.ini",
            "",
            &Value::Null,
            &op,
        )
    });
    assert!(message(none).contains("no previous local snapshot"));

    atomically(conn, |c| {
        profile_state::rename(c, PROFILE, "  Renamed ", &op)
    })
    .unwrap();
    let name: String = conn
        .query_row("SELECT name FROM profiles WHERE id=?", [PROFILE], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(name, "Renamed");
    assert!(message(profile_state::rename(conn, PROFILE, "", &op)).contains("short name"));

    assert!(!profile_state::isolate_documents(conn, PROFILE, None).unwrap());
    atomically(conn, |c| {
        profile_state::isolate_documents(c, PROFILE, Some(true))
    })
    .unwrap();
    assert!(profile_state::isolate_documents(conn, PROFILE, None).unwrap());
}

#[test]
fn launch_arguments_follow_the_bounded_grammar() {
    for ok in [
        "",
        "-v",
        "-waitforclose -v",
        "-priority HIGH",
        "-affinity 0x3",
        "-affinity 12",
        "-affinity 0b101",
        "-affinity 1_0",
    ] {
        assert_eq!(target_settings::validate_arguments(ok).unwrap(), ok, "{ok}");
    }
    for (bad, expected) in [
        ("-v -V", "at most once"),
        ("-priority turbo", "Supported target options"),
        ("-bootstrap", "Supported target options"),
        ("-affinity zero", "positive decimal"),
        ("-affinity 0", "positive signed 64-bit"),
        ("-affinity 0x8000000000000000", "positive signed 64-bit"),
        ("-affinity 010", "positive decimal"),
    ] {
        assert!(
            message(target_settings::validate_arguments(bad)).contains(expected),
            "{bad}"
        );
    }
}

#[test]
fn preferences_review_apply_detects_stale_state_and_rolls_back() {
    let w = world();
    let conn = w.db.conn();
    let record = json!({"ini":"shared","saves":"shared"});
    assert!(
        message(target_settings::review_preferences(
            conn,
            &w.base,
            TARGET,
            PROFILE,
            &json!({"ini":"x"}),
            &Op::none()
        ))
        .contains("target-local or manager-shared")
    );
    let review =
        target_settings::review_preferences(conn, &w.base, TARGET, PROFILE, &record, &Op::none())
            .unwrap();
    assert_eq!(
        (review.library_id.as_str(), review.target_id.as_str()),
        ("library-id", TARGET)
    );

    let failing = FailAt("target_settings.apply");
    let op = Op {
        checkpoint: &failing,
        ..Op::none()
    };
    assert!(
        atomically(conn, |c| target_settings::apply_preferences(
            c, &w.base, &review, &op
        ))
        .is_err()
    );
    assert_eq!(
        target_settings::preferences(conn, TARGET).unwrap(),
        json!({"ini":"target","saves":"target"})
    );

    let applied = atomically(conn, |c| {
        target_settings::apply_preferences(c, &w.base, &review, &Op::none())
    })
    .unwrap();
    assert_eq!(applied, TARGET);
    assert_eq!(target_settings::preferences(conn, TARGET).unwrap(), record);
    assert!(w.base.guards.get() >= 2);
    let again = atomically(conn, |c| {
        target_settings::apply_preferences(c, &w.base, &review, &Op::none())
    });
    assert!(message(again).contains("changed after review"));
    let mut other = review.clone();
    other.library_id = "elsewhere".into();
    assert!(
        message(target_settings::apply_preferences(
            conn,
            &w.base,
            &other,
            &Op::none()
        ))
        .contains("Library changed")
    );
}

#[test]
fn options_review_apply_pins_the_executable_files() {
    let w = world();
    let conn = w.db.conn();
    let review =
        target_settings::review_options(conn, &w.base, TARGET, "-v -waitforclose", &Op::none())
            .unwrap();
    assert_eq!(review.inputs.len(), 1);
    assert!(
        message(target_settings::review_options(
            conn,
            &w.base,
            TARGET,
            "-nope",
            &Op::none()
        ))
        .contains("Supported target options")
    );
    atomically(conn, |c| {
        target_settings::apply_options(c, &w.base, &review, &Op::none())
    })
    .unwrap();
    assert_eq!(
        target_settings::options(conn, TARGET).unwrap()["arguments"],
        "-v -waitforclose"
    );

    let second = target_settings::review_options(conn, &w.base, TARGET, "-v", &Op::none()).unwrap();
    std::fs::write(w.game.join("Fallout4.exe"), b"MZ patched game").unwrap();
    let changed = atomically(conn, |c| {
        target_settings::apply_options(c, &w.base, &second, &Op::none())
    });
    assert!(message(changed).contains("changed after arguments review"));
    assert_eq!(
        target_settings::options(conn, TARGET).unwrap()["arguments"],
        "-v -waitforclose"
    );
}

#[test]
fn target_files_follow_the_ini_scope() {
    let w = world();
    let conn = w.db.conn();
    let base = encoding::parse_json(
        &conn
            .query_row::<String, _, _>("SELECT files FROM profiles WHERE id=?", [PROFILE], |r| {
                r.get(0)
            })
            .unwrap(),
    )
    .unwrap();
    let local = target_profiles::files(conn, TARGET, PROFILE, &base).unwrap();
    assert_eq!(local["_modbox_target_id"], TARGET);
    assert!(
        local.get("Fallout4.ini").is_none(),
        "target-local INIs start empty"
    );
    assert_eq!(local["plugins.txt"], "");
    assert_eq!(
        local["_modbox_target_options"]
            .as_str()
            .map(|s| encoding::parse_json(s).unwrap()["arguments"].clone()),
        Some(json!("-v"))
    );

    set_preferences(conn, "shared", "shared");
    let shared = target_profiles::files(conn, TARGET, PROFILE, &base).unwrap();
    assert_eq!(shared["Fallout4.ini"], base["Fallout4.ini"]);
    let write = target_profiles::write_files(
        conn,
        TARGET,
        PROFILE,
        &json!({"Fallout4.ini":"[General]\nX=1\n"}),
    );
    assert!(message(write).contains("read-only in target view"));
    target_profiles::write_files(conn, TARGET, PROFILE, &shared).unwrap();

    assert_eq!(
        target_profiles::save_namespace(conn, TARGET, PROFILE).unwrap(),
        PROFILE
    );
    let root = target_profiles::save_root(
        conn,
        TARGET,
        PROFILE,
        Path::new("owner"),
        Path::new("state"),
    )
    .unwrap();
    assert_eq!(
        root,
        Path::new("owner/runtime/profiles")
            .join(PROFILE)
            .join("saves")
    );
    set_preferences(conn, "target", "target");
    assert_eq!(
        target_profiles::save_namespace(conn, TARGET, PROFILE).unwrap(),
        format!("{PROFILE}_{TARGET}")
    );

    conn.execute(
        "UPDATE profiles SET files=?",
        [json!({"_modbox_game":"Skyrim"}).to_string()],
    )
    .unwrap();
    let other = json!({"_modbox_game":"Skyrim"});
    assert!(
        message(target_profiles::files(conn, TARGET, PROFILE, &other))
            .contains("Fallout 4 logical profile")
    );
}

#[test]
fn target_local_ini_save_keeps_a_backup_and_checks_the_review() {
    let w = world();
    let conn = w.db.conn();
    let current =
        target_profiles::files(conn, TARGET, PROFILE, &json!({"_modbox_game":"Fallout 4"}))
            .unwrap();
    let expected = current["Fallout4Prefs.ini"].clone();
    let saved = atomically(conn, |c| {
        target_profiles::save_ini(
            c,
            &w.base,
            TARGET,
            PROFILE,
            "fallout4prefs.ini",
            "[Display]\niSize=1\n",
            &expected,
            &Op::none(),
        )
    })
    .unwrap();
    assert_eq!(saved, "[Display]\niSize=1\n");
    let stored: String = conn
        .query_row("SELECT files FROM launch_target_profiles", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        encoding::parse_json(&stored).unwrap()["Fallout4Prefs.ini"],
        "[Display]\niSize=1\n"
    );
    let stale = atomically(conn, |c| {
        target_profiles::save_ini(
            c,
            &w.base,
            TARGET,
            PROFILE,
            "Fallout4Prefs.ini",
            "[Display]\n",
            &expected,
            &Op::none(),
        )
    });
    assert!(message(stale).contains("changed after review"));
    let unsupported = target_profiles::save_ini(
        conn,
        &w.base,
        TARGET,
        PROFILE,
        "Other.ini",
        "[a]\n",
        &Value::Null,
        &Op::none(),
    );
    assert!(message(unsupported).contains("supported target-local FO4 INI"));
}

#[test]
fn target_state_folder_is_owned_and_adopted_only_when_marked() {
    let w = world();
    let conn = w.db.conn();
    let state = TargetState::open(conn, &w.base, TARGET).unwrap();
    assert!(state.root.join(LIBRARY_MARKER).is_file() && state.root.join("exports").is_dir());
    assert_eq!(TargetState::open(conn, &w.base, TARGET).unwrap(), state);
    let view = LibraryView::targeted(conn, &w.base, TARGET).unwrap();
    assert_eq!(view.root(), state.root);
    assert_eq!(view.library_id(), state.library_id);
    let owned = LibraryView::targeted(conn, &w.base, TARGET)
        .unwrap()
        .save_view();
    assert_eq!(
        (owned.root(), owned.library_id()),
        (w.base.root(), "library-id")
    );
    std::fs::write(state.root.join(LIBRARY_MARKER), "{}").unwrap();
    assert!(message(TargetState::open(conn, &w.base, TARGET)).contains("ownership marker differs"));
    assert!(
        message(TargetState::open(
            conn,
            &w.base,
            "dddddddddddddddddddddddddddddddd"
        ))
        .contains("no longer exists")
    );

    let stray = w
        .base
        .root()
        .join(".launch-targets")
        .join("cccccccccccccccccccccccccccccccc");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("note.txt"), "x").unwrap();
    conn.execute(
        "UPDATE launch_targets SET id=?,record=json_set(record,'$.id',?)",
        [
            "cccccccccccccccccccccccccccccccc",
            "cccccccccccccccccccccccccccccccc",
        ],
    )
    .unwrap();
    assert!(
        message(TargetState::open(
            conn,
            &w.base,
            "cccccccccccccccccccccccccccccccc"
        ))
        .contains("unowned content")
    );
}

fn variant_folder(world: &World, name: &str) -> PathBuf {
    let folder = world._dir.path().join(name);
    std::fs::create_dir_all(folder.join("Data")).unwrap();
    std::fs::write(folder.join("Data/a.txt"), name).unwrap();
    folder
}

#[test]
fn source_overrides_review_apply_and_effective_rows() {
    let w = world();
    let conn = w.db.conn();
    add_mod(conn, "m1", "Mod One", "external");
    enlist(conn, PROFILE, "m1", 0, "");
    let variant = variant_folder(&w, "variant");
    let request = json!({"source": variant, "version": "2.0", "enabled": null});
    let review =
        target_sources::review(conn, &w.base, TARGET, PROFILE, "m1", &request, &Op::none())
            .unwrap();
    assert_eq!((review.files, review.identity.len()), (1, 2));
    assert!(
        message(target_sources::apply(
            conn,
            &w.base,
            &review,
            false,
            &Op::none()
        ))
        .contains("Confirm")
    );
    let applied = atomically(conn, |c| {
        target_sources::apply(c, &w.base, &review, true, &Op::none())
    })
    .unwrap();
    assert_eq!(applied, "m1");

    let sources = target_sources::sources(conn, TARGET).unwrap();
    assert_eq!(sources["m1"]["version"], "2.0");
    let row = json!({"id":"m1","enabled":true,"source":"","kind":"external","version":"1.0","nexus_game":"","nexus_mod_id":0,"nexus_file_id":7});
    let effective = target_sources::effective(&row, &sources["m1"]);
    assert_eq!(effective["kind"], "reference");
    assert_eq!(effective["version"], "2.0");
    assert_eq!(effective["nexus_file_id"], 0);
    assert_eq!(target_sources::effective(&row, &Value::Null), row);

    std::fs::write(variant.join("Data/b.txt"), "late").unwrap();
    let late = atomically(conn, |c| {
        target_sources::apply(c, &w.base, &review, true, &Op::none())
    });
    assert!(message(late).contains("changed after review"));

    atomically(conn, |c| {
        target_sources::set_enabled(
            c,
            &w.base,
            TARGET,
            PROFILE,
            &["m1".to_string()],
            false,
            &Op::none(),
        )
    })
    .unwrap();
    assert_eq!(
        target_sources::sources(conn, TARGET).unwrap()["m1"]["enabled"],
        false
    );
    let outside = atomically(conn, |c| {
        target_sources::set_enabled(
            c,
            &w.base,
            TARGET,
            PROFILE,
            &["nope".to_string()],
            true,
            &Op::none(),
        )
    });
    assert!(message(outside).contains("mods changed"));
}

#[test]
fn reference_relink_apply_and_guarded_undo() {
    let w = world();
    let conn = w.db.conn();
    add_mod(conn, "ref", "Referenced", "external");
    enlist(conn, PROFILE, "ref", 0, "");
    let replacement = variant_folder(&w, "Relocated source");
    let source = replacement.to_string_lossy().to_string();

    let review =
        reference_sources::review(conn, &w.base, PROFILE, "ref", &source, &Op::none()).unwrap();
    assert_eq!((review.files, review.profiles), (1, 1));
    assert!(
        message(reference_sources::apply(
            conn,
            &w.base,
            &review,
            false,
            &Op::none()
        ))
        .contains("Confirm")
    );

    let failing = FailAt("reference_sources.apply");
    let op = Op {
        checkpoint: &failing,
        ..Op::none()
    };
    assert!(
        atomically(conn, |c| reference_sources::apply(
            c, &w.base, &review, true, &op
        ))
        .is_err()
    );
    let current: String = conn
        .query_row("SELECT source FROM mods WHERE id='ref'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(current, "", "failed apply rolls back");

    atomically(conn, |c| {
        reference_sources::apply(c, &w.base, &review, true, &Op::none())
    })
    .unwrap();
    let current: String = conn
        .query_row("SELECT source FROM mods WHERE id='ref'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(current, review.source);
    assert_eq!(
        reference_sources::undoable(conn, PROFILE).unwrap(),
        vec!["ref".to_string()]
    );

    conn.execute("UPDATE mods SET name='Renamed later' WHERE id='ref'", [])
        .unwrap();
    let blocked = atomically(conn, |c| {
        reference_sources::undo(c, &w.base, PROFILE, "ref", &Op::none())
    });
    assert!(message(blocked).contains("Undo is blocked"));
    conn.execute("UPDATE mods SET name='Referenced' WHERE id='ref'", [])
        .unwrap();
    atomically(conn, |c| {
        reference_sources::undo(c, &w.base, PROFILE, "ref", &Op::none())
    })
    .unwrap();
    let current: String = conn
        .query_row("SELECT source FROM mods WHERE id='ref'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(current, "");
    assert!(
        reference_sources::undoable(conn, PROFILE)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn reference_folders_must_be_outside_the_library_and_nonempty() {
    let w = world();
    let conn = w.db.conn();
    add_mod(conn, "ref", "Referenced", "external");
    enlist(conn, PROFILE, "ref", 0, "");
    let inside = w.base.root().join("inner");
    std::fs::create_dir_all(&inside).unwrap();
    for folder in [inside.as_path(), w.base.root()] {
        let error = reference_sources::review(
            conn,
            &w.base,
            PROFILE,
            "ref",
            &folder.to_string_lossy(),
            &Op::none(),
        );
        assert!(message(error).contains("separate from the manager-owned library"));
    }
    let empty = w._dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let error = reference_sources::review(
        conn,
        &w.base,
        PROFILE,
        "ref",
        &empty.to_string_lossy(),
        &Op::none(),
    );
    assert!(message(error).contains("containing mod files"));
    assert!(
        message(reference_sources::review(
            conn,
            &w.base,
            PROFILE,
            "ref",
            " ",
            &Op::none()
        ))
        .contains("Choose an existing source folder")
    );
    add_mod(conn, "owned", "Owned", "owned");
    enlist(conn, PROFILE, "owned", 1, "");
    let folder = variant_folder(&w, "other");
    let error = reference_sources::review(
        conn,
        &w.base,
        PROFILE,
        "owned",
        &folder.to_string_lossy(),
        &Op::none(),
    );
    assert!(message(error).contains("referenced source mod"));
}
