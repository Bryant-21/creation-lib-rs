use papyrus_core::{compiler, corpus, parser, pex_source::decompile_pex_to_source, profile::Game};
use std::{fs, path::PathBuf};

const SAMPLE: usize = 5;

fn parity_missing() -> bool {
    let missing = std::env::var_os("MK_PARITY_DIR").is_none_or(|dir| !std::path::Path::new(&dir).exists());
    if missing {
        eprintln!("skipped {}: MK_PARITY_DIR is not set", module_path!());
    }
    missing
}

fn parity_dir() -> PathBuf {
    let root = std::env::var("MK_PARITY_DIR").unwrap_or_default();
    PathBuf::from(root).join("a1/papyrus")
}

#[test]
fn decompiles_compiled_corpus_scripts_and_matches_baseline_goldens() {
    if parity_missing() { return; }
    let cache = tempfile::tempdir().unwrap();
    let root = corpus::bundled_corpus_root_in("fo4", cache.path()).unwrap().unwrap();
    let imports = vec![root.display().to_string()];
    let mut scripts: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "psc"))
        .collect();
    scripts.sort();
    let out = tempfile::tempdir().unwrap();
    let pex_dir = parity_dir().join("pex");
    let golden_dir = parity_dir().join("golden");
    let (mut done, mut compared) = (0, 0);
    for path in scripts.iter().step_by(37) {
        let text = fs::read_to_string(path).unwrap();
        let Some(bytes) = compiler::compile_source(&text, &imports, Game::Fo4, None).pex_bytes else { continue };
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        let pex_path = out.path().join(format!("{stem}.pex"));
        fs::write(&pex_path, &bytes).unwrap();
        let source = decompile_pex_to_source(&pex_path).unwrap();
        assert!(source.to_lowercase().starts_with("scriptname "), "{stem}");
        assert!(parser::parse_script(&source).errors.is_empty(), "{stem} does not re-parse");
        if std::env::var_os("MK_PARITY_CAPTURE").is_some() {
            fs::create_dir_all(&pex_dir).unwrap();
            fs::write(pex_dir.join(format!("{stem}.pex")), &bytes).unwrap();
        }
        if let Ok(golden) = fs::read_to_string(golden_dir.join(format!("{stem}.psc"))) {
            assert_eq!(source, golden, "{stem} differs from baseline");
            compared += 1;
        }
        done += 1;
    }
    let goldens = fs::read_dir(&golden_dir).map(|d| d.flatten().count()).unwrap_or(0);
    assert!(done >= SAMPLE, "only {done} scripts compiled");
    assert_eq!(compared, goldens, "every golden must be compared");
    eprintln!("decompiled {done}, compared {compared} against goldens");
}
