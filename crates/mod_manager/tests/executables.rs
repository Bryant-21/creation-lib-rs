#[path = "db_support/mod.rs"]
mod support;

use mod_manager::executables::{
    Executable, definition, identity, import_into, imported, launch_local_path, migrate, records,
    remove, review, save, start, validate_launch,
};
use serde_json::json;
use std::path::Path;

fn direct(binary: &Path) -> Executable {
    Executable {
        title: "Game".into(),
        binary: binary.to_string_lossy().into(),
        mode: "direct".into(),
        ..Default::default()
    }
}

fn message<T>(result: mod_manager::error::Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

#[test]
fn definition_validates_and_normalizes() {
    let value = definition(Executable {
        title: "  Padded ".into(),
        binary: " C:\\a.exe ".into(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        (value.title.as_str(), value.binary.as_str()),
        ("Padded", "C:\\a.exe")
    );
    assert_eq!(value.id.len(), 32);
    assert!(
        message(definition(Executable {
            title: "bad\u{1}".into(),
            ..Default::default()
        }))
        .contains("short title")
    );
    assert!(
        message(definition(Executable {
            title: "t".into(),
            mode: "shell".into(),
            ..Default::default()
        }))
        .contains("launch mode")
    );
    assert!(
        message(definition(Executable {
            title: "t".into(),
            steam_app_id: "0123".into(),
            ..Default::default()
        }))
        .contains("Steam")
    );
    assert!(
        message(definition(Executable {
            title: "t".into(),
            arguments: "a\nb".into(),
            ..Default::default()
        }))
        .contains("command line")
    );
    for secret in [
        "--api-key secret",
        "--PASSWORD x",
        "nxm://fallout4/mods/1/files/2",
    ] {
        let arguments = secret.to_string();
        assert!(
            message(definition(Executable {
                title: "t".into(),
                arguments,
                ..Default::default()
            }))
            .contains("Credential")
        );
    }
}

#[test]
fn imported_definitions_skip_private_entries_and_are_stable() {
    let configuration = json!({"executables": [
        {"title": "F4SE", "binary": "C:/Fixture/f4se_loader.exe", "workingdirectory": "C:/Fixture", "hide": "true", "steamappid": "377160"},
        {"title": "Private", "arguments": "[credential-bearing arguments hidden]"},
        {"title": ""},
        {"title": "Leaky", "arguments": "--password secret"},
    ]});
    let first = imported(&configuration, "inst");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, identity("inst/executable/f4se"));
    assert!(first[0].hidden && first[0].mode == "profile");
    assert_eq!(first, imported(&configuration, "inst"));
}

#[test]
fn import_edit_remove_and_repeat_import_stay_local() {
    let (_dir, db) = support::library();
    let conn = db.conn();
    let configuration =
        json!({"executables": [{"title": "F4SE", "binary": "C:/Fixture/f4se_loader.exe"}]});
    conn.execute(
        "INSERT INTO instances VALUES ('inst','',?)",
        [configuration.to_string()],
    )
    .unwrap();
    migrate(conn).unwrap();
    let mut entries = records(conn, "inst").unwrap();
    assert_eq!(entries.len(), 1);
    let mut edited = entries.remove(0);
    edited.title = "My F4SE".into();
    edited.arguments = "\"two words\"".into();
    let edited = save(conn, edited).unwrap();
    import_into(conn, &configuration, "inst").unwrap();
    assert_eq!(records(conn, "inst").unwrap(), vec![edited.clone()]);
    remove(conn, &edited.id).unwrap();
    import_into(conn, &configuration, "inst").unwrap();
    assert!(records(conn, "inst").unwrap().is_empty());
}

#[test]
fn import_adds_the_game_and_loader_mo2_did_not_list() {
    let (_dir, db) = support::library();
    let conn = db.conn();
    let game = tempfile::tempdir().unwrap();
    for name in ["Fallout4.exe", "f4se_loader.exe"] {
        std::fs::write(game.path().join(name), b"MZ").unwrap();
    }
    let loader = game.path().join("f4se_loader.exe").to_string_lossy().replace('\\', "/");
    let gamepath = game.path().to_string_lossy().into_owned();
    let configuration = json!({
        "game": {"gamename": "Fallout 4", "gamepath": gamepath},
        "executables": [{"title": "Script Extender", "binary": loader}, {"title": "xEdit", "binary": "C:/Tools/FO4Edit.exe"}],
    });
    import_into(conn, &configuration, "inst").unwrap();
    let titles = || records(conn, "inst").unwrap().into_iter().map(|e| e.title).collect::<Vec<_>>();
    assert_eq!(titles(), ["Fallout 4", "Script Extender", "xEdit"], "the loader MO2 listed is not duplicated");
    let game_exe = records(conn, "inst").unwrap().remove(0);
    assert_eq!(game_exe.working_directory, gamepath);
    remove(conn, &game_exe.id).unwrap();
    import_into(conn, &configuration, "inst").unwrap();
    assert_eq!(titles(), ["Script Extender", "xEdit"], "a removed detection stays removed");
}

#[test]
fn direct_launch_is_revalidated_and_has_no_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("game.exe");
    std::fs::write(&binary, b"MZ original").unwrap();
    let plan = review(direct(&binary), "", "").unwrap();
    assert_eq!(plan.argv, vec![binary.to_string_lossy().to_string()]);
    assert_eq!(plan.runtime, "direct");
    validate_launch(&plan).unwrap();

    let refused = std::cell::Cell::new(false);
    let failing = |_: &mut std::process::Command| {
        refused.set(true);
        Err(std::io::Error::other("denied"))
    };
    let error = message(start(&plan, &failing, false));
    assert!(
        refused.get() && error.contains("Could not start Game: denied"),
        "{error}"
    );

    std::fs::write(&binary, b"MZ changed!!").unwrap();
    assert!(message(validate_launch(&plan)).contains("changed after review"));
    assert!(message(start(&plan, &failing, false)).contains("changed after review"));
}

#[test]
fn profile_mode_fails_closed_and_scripts_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("game.exe");
    std::fs::write(&binary, b"MZ").unwrap();
    let profile = Executable {
        mode: "profile".into(),
        ..direct(&binary)
    };
    assert!(message(review(profile.clone(), "", "")).contains("Select a mod profile"));
    assert!(message(review(profile, "p", "P")).contains("VFS runtime"));
    let script = directory.path().join("run.bat");
    std::fs::write(&script, b"echo").unwrap();
    assert!(message(review(direct(&script), "", "")).contains("Select an .exe"));
    assert!(
        message(review(
            direct(&directory.path().join("missing.exe")),
            "",
            ""
        ))
        .contains("missing")
    );
    assert!(
        message(launch_local_path("relative.exe", "Executable", false)).contains("absolute path")
    );
}
