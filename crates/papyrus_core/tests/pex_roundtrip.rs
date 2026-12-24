//! Compile a sample of the bundled FO4 corpus, then parse -> write must be byte-equal.

use papyrus_core::{compiler, corpus, pex, pex_writer, profile::Game};
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn compiled_corpus_sample_round_trips_byte_equal() {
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
    let (mut compiled, mut failed) = (0, 0);
    for path in scripts.iter().step_by(10) {
        let text = fs::read_to_string(path).unwrap();
        let result = compiler::compile_source(&text, &imports, Game::Fo4, None);
        let Some(bytes) = result.pex_bytes else {
            failed += 1;
            continue;
        };
        let payload = pex::parse_pex_bytes(&bytes).unwrap();
        let written = pex_writer::write_pex_bytes(&payload).unwrap();
        assert!(written == bytes, "{} did not round-trip", path.display());
        compiled += 1;
    }
    eprintln!("round-tripped {compiled} scripts ({failed} did not compile)");
    assert!(compiled >= 100, "only {compiled} scripts compiled");
}

fn first_json_diff(a: &serde_json::Value, b: &serde_json::Value, path: String) -> Option<String> {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => x
            .iter()
            .find_map(|(k, v)| first_json_diff(v, y.get(k).unwrap_or(&Value::Null), format!("{path}.{k}"))),
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() && !x.iter().all(Value::is_string) => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (v, w))| first_json_diff(v, w, format!("{path}[{i}]"))),
        _ if a == b => None,
        (Value::Array(x), Value::Array(y)) => {
            let only = |p: &Vec<Value>, q: &Vec<Value>| p.iter().filter(|v| !q.contains(v)).map(|v| v.to_string()).collect::<Vec<_>>().join(", ");
            let at = x.iter().zip(y).position(|(v, w)| v != w).unwrap_or(x.len().min(y.len()));
            Some(format!(
                "{path}: len {} vs {}, first difference at {at}; only ours [{}] / only official [{}]",
                x.len(),
                y.len(),
                only(x, y),
                only(y, x)
            ).chars().take(600).collect())
        }
        _ => {
            let show = |v: &Value| v.to_string().chars().take(400).collect::<String>();
            Some(format!("{path}: ours {} / official {}", show(a), show(b)))
        }
    }
}

fn lowercase_strings(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => *s = s.to_lowercase(),
        serde_json::Value::Array(a) => a.iter_mut().for_each(lowercase_strings),
        serde_json::Value::Object(o) => o.values_mut().for_each(lowercase_strings),
        _ => {}
    }
}

/// PapyrusCompiler 4.7 pools every string case-insensitively for the whole compile (imports
/// included), so an identifier keeps whichever spelling the compiler met first, even one from an
/// imported script. The VM resolves names case-insensitively, so compare with all strings folded.
fn canonical_json(bytes: &[u8]) -> serde_json::Value {
    let mut json = serde_json::to_value(pex::parse_pex_bytes(bytes).unwrap()).unwrap();
    lowercase_strings(&mut json);
    let mut payload: pex::PexFilePayload = serde_json::from_value(json).unwrap();
    papyrus_core::codegen::canonicalize(&mut payload);
    let mut json = serde_json::to_value(&payload).unwrap();
    // Case folding can merge two table entries into one.
    if let Some(table) = json["string_table"].as_array_mut() {
        table.dedup();
    }
    json
}

fn psc_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            psc_files(&path, out);
        } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("psc")) {
            out.push(path);
        }
    }
}

/// Compiles `scripts` with Starfield's PapyrusCompiler.exe into `out` (one .ppj batch).
fn compile_with_official(starfield: &Path, imports: &[PathBuf], scripts: &[PathBuf], out: &Path) {
    let source = starfield.join("Data/Scripts/Source");
    let xml_imports: String = imports.iter().map(|p| format!("<Import>{}</Import>", p.display())).collect();
    let xml_scripts: String = scripts
        .iter()
        .map(|p| imports.iter().find_map(|root| p.strip_prefix(root).ok()).unwrap_or(p))
        .map(|p| format!("<Script>{}</Script>", p.display()))
        .collect();
    let ppj = format!(
        "<?xml version='1.0'?><PapyrusProject xmlns=\"PapyrusProject.xsd\" Flags=\"{}\" Output=\"{}\" \
         Optimize=\"false\" Release=\"false\" Final=\"false\"><Imports>{xml_imports}</Imports>\
         <Scripts>{xml_scripts}</Scripts></PapyrusProject>",
        source.join("Starfield_Papyrus_Flags.flg").display(),
        out.display(),
    );
    let ppj_path = out.join("sample.ppj");
    fs::write(&ppj_path, ppj).unwrap();
    let status = std::process::Command::new(starfield.join("Tools/Papyrus Compiler/PapyrusCompiler.exe"))
        .arg(&ppj_path)
        .args(["-threadlimit=4", "-q", "-ignorecwd"])
        .status()
        .unwrap();
    eprintln!("PapyrusCompiler.exe exited with {status}");
}

fn official_pex(out: &Path, imports: &[PathBuf], script: &Path) -> Option<Vec<u8>> {
    let rel = imports.iter().find_map(|root| script.strip_prefix(root).ok())?;
    fs::read(out.join(rel).with_extension("pex"))
        .or_else(|_| fs::read(out.join(rel.file_name().unwrap()).with_extension("pex")))
        .ok()
}

/// Vanilla Starfield sources compiled by our compiler and by PapyrusCompiler 4.7.0.5 must be
/// byte-identical after the header identity fields are neutralized, or else semantically equal
/// once the Hashtable-ordered regions are canonicalized.
#[test]
#[ignore = "needs STARFIELD_DIR with Data/Scripts/Source and Tools/Papyrus Compiler"]
fn starfield_vanilla_sample_matches_papyrus_compiler() {
    let Some(starfield) = std::env::var_os("STARFIELD_DIR").map(PathBuf::from) else {
        eprintln!("skipped: STARFIELD_DIR is not set");
        return;
    };
    let source = starfield.join("Data/Scripts/Source");
    let imports = vec![source.clone()];
    let mut all = Vec::new();
    psc_files(&source, &mut all);
    all.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    let mut scripts: Vec<PathBuf> = all.iter().step_by(all.len() / 45).cloned().collect();
    // Guard/LockGuard/TryLockGuard users.
    for name in ["SQ_AlarmScript", "SQ_ParentScript", "SQ_CrewScript", "SQ_TraitsQuestScript", "RQ_DeliverScript"] {
        scripts.push(source.join(format!("{name}.psc")));
    }
    // PAPYRUS_SF_PARITY_OUT keeps the official PEX plus JSON dumps of both outputs for diffing.
    let keep = std::env::var_os("PAPYRUS_SF_PARITY_OUT").map(PathBuf::from);
    let keep_dumps = keep.is_some();
    let temp = tempfile::tempdir().unwrap();
    let out = keep.unwrap_or_else(|| temp.path().to_path_buf());
    fs::create_dir_all(&out).unwrap();
    compile_with_official(&starfield, &imports, &scripts, &out);

    let (mut identical, mut semantic, mut mismatched, mut official_failed) = (0, 0, Vec::new(), 0);
    let import_strings: Vec<String> = imports.iter().map(|p| p.display().to_string()).collect();
    for script in &scripts {
        let Some(official) = official_pex(&out, &imports, script) else {
            official_failed += 1;
            continue;
        };
        let text = fs::read_to_string(script).unwrap();
        let path = script.display().to_string();
        let ours = compiler::compile_source_with_path(&text, &import_strings, Game::Starfield, None, Some(&path));
        let Some(ours) = ours.pex_bytes else {
            let first = ours.diagnostics.first().map(|d| format!("{}:{} {}", d.line, d.col, d.message));
            mismatched.push(format!("{}: ours failed to compile: {first:?}", script.strip_prefix(&source).unwrap().display()));
            continue;
        };
        if keep_dumps {
            let stem = out.join(script.file_stem().unwrap());
            for (tag, bytes) in [("ours", &ours), ("official", &official)] {
                let json = serde_json::to_string_pretty(&pex::parse_pex_bytes(bytes).unwrap()).unwrap();
                fs::write(stem.with_extension(format!("{tag}.json")), json).unwrap();
            }
        }
        let mut official_payload = pex::parse_pex_bytes(&official).unwrap();
        if pex_writer::write_pex_bytes(&official_payload).unwrap() != official {
            mismatched.push(format!("{}: official PEX does not round-trip", script.strip_prefix(&source).unwrap().display()));
            continue;
        }
        pex_writer::neutralize_identity_fields(&mut official_payload);
        if pex_writer::write_pex_bytes(&official_payload).unwrap() == ours {
            identical += 1;
        } else if let Some(diff) = {
            // Report the structural difference first; the string table only mirrors it.
            let (mut a, mut b) = (canonical_json(&ours), canonical_json(&official));
            let (ta, tb) = (a["string_table"].take(), b["string_table"].take());
            first_json_diff(&a, &b, String::new()).or_else(|| first_json_diff(&ta, &tb, ".string_table".into()))
        } {
            mismatched.push(format!("{}: {diff}", script.strip_prefix(&source).unwrap().display()));
        } else {
            semantic += 1;
        }
    }
    eprintln!(
        "{} scripts: {identical} byte-identical, {semantic} semantically equal, {} mismatched, \
         {official_failed} rejected by PapyrusCompiler.exe",
        scripts.len(),
        mismatched.len()
    );
    for m in &mismatched {
        eprintln!("  {m}");
    }
    assert!(mismatched.is_empty());
    assert!(identical + semantic >= 40, "too few scripts compared");
}

/// Compile-rate probe: FO4 Base sources against Starfield headers (imports Starfield Source, then FO4 Base). Reports
/// our pass rate next to PapyrusCompiler 4.7's on the same sample and fails when the two compilers disagree on whether
/// a script compiles. `PAPYRUS_FO4_SAMPLE_LIST` (one absolute path per line) replaces the built-in stratified sample.
///
/// PapyrusCompiler.exe runs once per script: in one batch it writes PEX for scripts it rejects when compiled alone
/// (14 of 400, e.g. FO4 `OnEffectStart` signatures and `DefaultScriptFunctions.DefaultScriptTrace`), so the batch's
/// 330/400 overstates it.
#[test]
#[ignore = "needs STARFIELD_DIR and FO4_DIR"]
fn fo4_sample_against_starfield_headers_matches_papyrus_compiler() {
    let (Some(starfield), Some(fo4)) = (std::env::var_os("STARFIELD_DIR"), std::env::var_os("FO4_DIR")) else {
        eprintln!("skipped: STARFIELD_DIR or FO4_DIR is not set");
        return;
    };
    let starfield = PathBuf::from(starfield);
    let base = PathBuf::from(fo4).join("Data/Scripts/Source/Base");
    let imports = vec![starfield.join("Data/Scripts/Source"), base.clone()];
    let scripts: Vec<PathBuf> = match std::env::var("PAPYRUS_FO4_SAMPLE_LIST") {
        Ok(list) => fs::read_to_string(list).unwrap().lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect(),
        Err(_) => {
            let quota = [("", 200), ("Fragments/Quests", 60), ("Fragments/TopicInfos", 60), ("Fragments/Scenes", 40),
                ("Fragments/Terminals", 20), ("Fragments/Packages", 10), ("Fragments/Perks", 10)];
            quota
                .iter()
                .flat_map(|(dir, n)| {
                    let mut files: Vec<PathBuf> = fs::read_dir(base.join(dir))
                        .unwrap()
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("psc")))
                        .collect();
                    files.sort();
                    let step = (files.len() / n).max(1);
                    files.into_iter().step_by(step).take(*n).collect::<Vec<_>>()
                })
                .collect()
        }
    };
    let temp = tempfile::tempdir().unwrap();
    let compiler_exe = starfield.join("Tools/Papyrus Compiler/PapyrusCompiler.exe");
    let flags = format!("-f={}", imports[0].join("Starfield_Papyrus_Flags.flg").display());
    let import_arg = format!("-i={};{}", imports[0].display(), imports[1].display());
    let out_arg = format!("-o={}", temp.path().display());

    let import_strings: Vec<String> = imports.iter().map(|p| p.display().to_string()).collect();
    let (mut ours_ok, mut official_ok, mut disagree) = (0, 0, Vec::new());
    for script in &scripts {
        let text = fs::read_to_string(script).unwrap();
        let path = script.display().to_string();
        let result = compiler::compile_source_with_path(&text, &import_strings, Game::Starfield, None, Some(&path));
        let ours = result.pex_bytes.is_some();
        let official = std::process::Command::new(&compiler_exe)
            .arg(script)
            .args([&flags, &import_arg, &out_arg, "-q", "-ignorecwd"])
            .output()
            .unwrap()
            .status
            .success();
        ours_ok += ours as usize;
        official_ok += official as usize;
        if ours != official {
            let first = result.diagnostics.first().map(|d| format!("{}:{} {}", d.line, d.col, d.message));
            disagree.push(format!("{}: ours {ours} / official {official} {first:?}", script.strip_prefix(&base).unwrap_or(script).display()));
        }
    }
    let pct = |n: usize| 100.0 * n as f64 / scripts.len() as f64;
    eprintln!(
        "{} FO4 scripts: ours {ours_ok} ({:.1} %), PapyrusCompiler.exe {official_ok} ({:.1} %), {} disagree",
        scripts.len(),
        pct(ours_ok),
        pct(official_ok),
        disagree.len()
    );
    for d in &disagree {
        eprintln!("  {d}");
    }
    assert!(disagree.is_empty());
}
