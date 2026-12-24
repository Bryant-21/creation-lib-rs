mod fomod_support;

use fomod_support::*;

#[test]
fn source_derived_semantics_and_documented_guard_differences() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(dir.path().join(name), "generated inert data").unwrap();
    }
    let package = open(dir.path());
    let all = cases();
    assert_eq!(all.len(), 5 * 12 + 4 * 2 + 2, "case count drifted from the recorded corpus");
    for case in &all {
        for (policy, expected) in [("mo2", &case.mo2_plan), ("schema", &case.schema_plan)] {
            let result = run_case(case, &package, policy);
            assert_eq!(&result.plan, expected, "{} {policy}: {}", case.name, result.error);
            assert_eq!(!result.error.is_empty(), expected.is_none(), "{} {policy}", case.name);
        }
        if case.name == "v5-first-duplicate-flag" {
            assert_eq!(run_case(case, &package, "mo2").flags, map(&[("shared", "first")]));
            assert_eq!(run_case(case, &package, "schema").flags, map(&[("shared", " last ")]));
        }
    }
}

/// `FOMOD_CORPUS_OUT=<dir> cargo test -p mod_manager --test fomod_corpus -- --ignored` regenerates the
/// manifest for the external XSD validator (`validate_fomod_schemas.ps1`).
#[test]
#[ignore = "writes to FOMOD_CORPUS_OUT for the external XSD validator"]
fn export_to_requested_directory() {
    let out = std::env::var_os("FOMOD_CORPUS_OUT").expect("set FOMOD_CORPUS_OUT");
    let report = export(std::path::Path::new(&out));
    println!("{{\"cases\": {}}}", report["cases"].as_array().unwrap().len());
}
