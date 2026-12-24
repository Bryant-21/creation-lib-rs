use mod_manager::combined_data::{Candidate, CandidateKind, resolve};
use mod_manager::conflicts::{FileEntry, Provider};
use mod_manager::error::{Error, Result};
use mod_manager::extensions::{Adapter, Callback, Registry, builtin_registry};
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use mod_manager::save_inspection::Inspection;
use mod_manager::saves::{self, Save};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

fn text(value: &str) -> Vec<u8> {
    let mut bytes = (value.len() as u16).to_le_bytes().to_vec();
    bytes.extend(value.as_bytes());
    bytes
}

/// Version 15 / form 68 save with one regular and one light plugin.
fn fixture(path: &Path) -> Save {
    let mut fields = [15u32.to_le_bytes(), 7u32.to_le_bytes()].concat();
    fields.extend(text("Fixture Character"));
    fields.extend(42u32.to_le_bytes());
    fields.extend(text("Fixture Settlement"));
    fields.extend(text("01.02.03"));
    fields.extend(text("HumanRace"));
    fields.extend(0u16.to_le_bytes());
    fields.extend(1f32.to_le_bytes());
    fields.extend(2f32.to_le_bytes());
    fields.extend(133000000000000000u64.to_le_bytes());
    fields.extend(2u32.to_le_bytes());
    fields.extend(1u32.to_le_bytes());
    let mut table = vec![2u8];
    table.extend(text("Fallout4.esm"));
    table.extend(text("Fixture.esp"));
    table.extend(1u16.to_le_bytes());
    table.extend(text("Small.esl"));
    let mut file = b"FO4_SAVEGAME".to_vec();
    file.extend((fields.len() as u32).to_le_bytes());
    file.extend(fields);
    file.extend([0u8; 8]);
    file.push(68);
    file.extend(text("1.10.163.0"));
    file.extend((table.len() as u32).to_le_bytes());
    file.extend(table);
    file.extend(b"inert generated body");
    std::fs::write(path, file).unwrap();
    let (_, _, size, modified) = saves::stamp(path).unwrap();
    Save {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        path: path.to_string_lossy().into_owned(),
        size,
        modified,
        companion: String::new(),
        identity: None,
    }
}

fn op<'a>(cancel: &'a CancelToken) -> Op<'a> {
    Op { cancel, progress: &NoProgress, checkpoint: &NoCheckpoint }
}

fn save_adapter(callback: impl Fn(&Save, &Op) -> Result<Inspection> + Send + Sync + 'static) -> Registry {
    let mut registry = Registry::new();
    registry
        .register(Adapter::new("test.save", "Generated callback", "save", "fo4", Callback::Save(Arc::new(callback)), "Fixture only"))
        .unwrap();
    registry
}

fn provider(name: &str) -> Provider {
    Provider { mod_id: name.into(), name: name.into(), priority: 1, enabled: true, hidden: false, path: name.into(), size: 1, modified: 1 }
}

#[test]
fn invalid_contract_registration_is_explicit() {
    let base = builtin_registry().adapters()[0].clone();
    let changes: Vec<(&str, Box<dyn Fn(&mut Adapter)>)> = vec![
        ("api_version", Box::new(|a| a.api_version = 2)),
        ("id", Box::new(|a| a.id = "../invalid".into())),
        ("kind", Box::new(|a| a.kind = "execute".into())),
        ("game", Box::new(|a| a.game = "..".into())),
        ("kind/callback mismatch", Box::new(|a| a.kind = "archive".into())),
        ("name", Box::new(|a| a.name.clear())),
        ("summary", Box::new(|a| a.summary = "x".repeat(1025))),
    ];
    for (label, change) in changes {
        let mut adapter = base.clone();
        change(&mut adapter);
        let result = Registry::new().register(adapter);
        assert!(matches!(result, Err(Error::Invalid(_))), "{label}");
    }
}

#[test]
fn save_callback_faults_are_contained_and_no_result_published() {
    let dir = tempfile::tempdir().unwrap();
    let source = fixture(&dir.path().join("generated.fos"));
    let cancel = CancelToken::new();
    let result = builtin_registry().inspect_save("fo4", &source, &op(&cancel)).unwrap();
    for fault in ["path", "duplicate", "oversized", "stale", "cancel"] {
        let cancel = CancelToken::new();
        let base = result.clone();
        let token = cancel.clone();
        let registry = save_adapter(move |_, _| {
            let mut r = base.clone();
            match fault {
                "path" => r.path = "elsewhere.fos".into(),
                "duplicate" => r.regular = vec!["same.esp".into(), "SAME.esp".into()],
                "oversized" => r.light = vec!["fixture.esl".into(); 4097],
                "stale" => r.stamp.3 = 0,
                _ => token.cancel(),
            }
            Ok(r)
        });
        let outcome = registry.inspect_save("fo4", &source, &op(&cancel));
        let error = outcome.err().unwrap_or_else(|| panic!("{fault}: published"));
        assert_eq!(error.is_cancelled(), fault == "cancel", "{fault}: {error}");
    }
}

#[test]
fn archive_callback_cannot_publish_invalid_provenance() {
    let loose = FileEntry { path: "fixture.txt".into(), providers: vec![provider("owned")] };
    for fault in ["path", "inactive", "explanation"] {
        let mut registry = Registry::new();
        registry
            .register(Adapter::new(
                "test.archive",
                "Generated callback",
                "archive",
                "fo4",
                Callback::Archive(Arc::new(move |path, loose, archives, settings, game| {
                    let mut entry = resolve(path, loose, archives, settings, game);
                    match fault {
                        "path" => entry.path = "another.txt".into(),
                        "inactive" => {
                            entry.winner = Some(Candidate { kind: CandidateKind::Loose, provider: provider("invented"), archive: None })
                        }
                        _ => entry.reason = "x".repeat(4097),
                    }
                    entry
                })),
                "Fixture only",
            ))
            .unwrap();
        let result = registry.resolve_archive("fixture.txt", Some(&loose), &[], &BTreeMap::new(), "fo4");
        assert!(matches!(result, Err(Error::Invalid(_))), "{fault}");
    }
}
