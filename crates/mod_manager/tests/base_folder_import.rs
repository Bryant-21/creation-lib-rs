use mod_manager::error::Result;
use mod_manager::mo2_inspection::{ImportPreview, inspect_with};
use mod_manager::op::CancelToken;
use std::path::{Path, PathBuf};

fn write(path: PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn base_layout(base: &Path) {
    write(base.join("profiles/Default/modlist.txt"), "+Mod\n");
    write(base.join("mods/Mod/meta.ini"), "[General]\n");
}

fn instance(appdata: &Path, name: &str, base: &Path) {
    write(
        appdata.join(name).join("ModOrganizer.ini"),
        &format!(
            "[General]\ngamePath=C:/Game\n[Settings]\nbase_directory={}\n",
            base.display().to_string().replace('\\', "/")
        ),
    );
    write(appdata.join(name).join("categories.dat"), "1|Visuals||0\n");
}

fn run(base: &Path, appdata: &Path) -> Result<ImportPreview> {
    let appdata = appdata.to_owned();
    inspect_with(base, &CancelToken::new(), &Default::default(), &move || Ok(appdata.clone()))
}

#[test]
fn base_folder_resolves_to_global_instance() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("N/Fallout 4 - VC");
    base_layout(&base);
    let appdata = dir.path().join("appdata");
    instance(&appdata, "Fallout 4 - VC", &base);
    let preview = run(&base, &appdata).unwrap();
    assert_eq!(preview.configuration["game"]["gamepath"], "C:/Game");
    assert_eq!(preview.profiles.len(), 1);
}

#[test]
fn shared_base_prefers_matching_name_else_errors() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("N/Fallout 4 - OG");
    base_layout(&base);
    let appdata = dir.path().join("appdata");
    instance(&appdata, "Fallout 4 - OG", &base);
    instance(&appdata, "Other", &base);
    assert!(run(&base, &appdata).is_ok());
    let shared = dir.path().join("N/Shared");
    base_layout(&shared);
    instance(&appdata, "A", &shared);
    instance(&appdata, "B", &shared);
    let error = run(&shared, &appdata).unwrap_err().to_string();
    assert!(error.contains("A, B"), "{error}");
}
