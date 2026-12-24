mod runtime_support;

use mod_manager::error::Error;
use mod_manager::native_builder::{Builder, CommandRunner};
use mod_manager::op::Op;
use mod_manager::runtime::HELPER_FLAG;
use mod_manager::runtime_helper::runtime_helper_main;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use runtime_support::pe;

struct Builds {
    _dir: tempfile::TempDir,
    builder: Builder,
    calls: RefCell<Vec<Vec<String>>>,
}

fn builds() -> Builds {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(source.join("vendor/minhook")).unwrap();
    std::fs::write(source.join("filespace.cpp"), "original fixture source").unwrap();
    std::fs::write(source.join("vendor/minhook/LICENSE.txt"), "fixture notice").unwrap();
    std::fs::write(source.join("LICENSE.txt"), "fixture project GPL-3.0 notice").unwrap();
    let builder = Builder {
        source,
        packaged: dir.path().join("packaged"),
        cache: dir.path().join("cache"),
        frozen: false,
        cmake: Some(PathBuf::from("fixture-cmake.exe")),
        search_path: None,
    };
    Builds {
        _dir: dir,
        builder,
        calls: RefCell::new(Vec::new()),
    }
}

impl Builds {
    fn command(&self, argv: &[String], _: &Op) -> mod_manager::error::Result<()> {
        self.calls.borrow_mut().push(argv.to_vec());
        if let Some(at) = argv.iter().position(|a| a == "--build") {
            let binary = Path::new(&argv[at + 1]).join("Release/modbox_vfs.dll");
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            pe(&binary, 0x8664);
        }
        Ok(())
    }

    fn ensure(&self, op: &Op) -> mod_manager::error::Result<PathBuf> {
        let runner: CommandRunner = &|argv, op| self.command(argv, op);
        self.builder.ensure(runner, op)
    }

    fn pointer(&self) -> PathBuf {
        std::fs::read_dir(&self.builder.cache)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap()
    }
}

fn sha(path: &Path) -> String {
    format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
}

#[test]
fn build_cache_repeated_use_has_no_upstream_dependency_or_compile() {
    let b = builds();
    let root = b.ensure(&Op::none()).unwrap();
    assert_eq!(b.calls.borrow().len(), 2);
    assert_eq!(b.ensure(&Op::none()).unwrap(), root);
    assert_eq!(b.calls.borrow().len(), 2);
    assert!(b.calls.borrow()[0].contains(&"-DMODBOX_VFS_TESTING=OFF".to_string()));
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("native-receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt["abi"], 1);
    assert_eq!(receipt["modbox_vfs.dll"], sha(&root.join("modbox_vfs.dll")));
    assert_eq!(
        std::fs::read_to_string(root.join("MinHook-LICENSE.txt")).unwrap(),
        "fixture notice"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("Project-LICENSE.txt")).unwrap(),
        "fixture project GPL-3.0 notice"
    );
}

#[test]
fn repair_or_source_update_publishes_new_generation_and_retains_prior() {
    for fault in [
        "dll",
        "receipt",
        "notice",
        "project_notice",
        "source",
        "pointer",
    ] {
        let b = builds();
        let old = b.ensure(&Op::none()).unwrap();
        match fault {
            "source" => std::fs::write(
                b.builder.source.join("filespace.cpp"),
                "changed original source",
            )
            .unwrap(),
            "pointer" => std::fs::write(b.pointer(), r#"{"generation":"../outside"}"#).unwrap(),
            _ => {
                let name = match fault {
                    "dll" => "modbox_vfs.dll",
                    "receipt" => "native-receipt.json",
                    "notice" => "MinHook-LICENSE.txt",
                    _ => "Project-LICENSE.txt",
                };
                std::fs::write(old.join(name), b"corrupt").unwrap();
            }
        }
        let repaired = b.ensure(&Op::none()).unwrap();
        assert_ne!(repaired, old, "{fault}");
        assert!(old.is_dir());
        assert_eq!(b.calls.borrow().len(), 4, "{fault}");
        assert_eq!(
            b.builder.validate(&repaired, &Op::none()).unwrap(),
            repaired
        );
    }
}

#[test]
fn failed_cancelled_build_does_not_publish_or_replace_prior_generation() {
    for outcome in ["cancelled", "failed"] {
        let b = builds();
        let old = b.ensure(&Op::none()).unwrap();
        let pointer = b.pointer();
        let original = std::fs::read(&pointer).unwrap();
        std::fs::write(b.builder.source.join("filespace.cpp"), "next source").unwrap();
        let stop: CommandRunner = &|_, _| {
            Err(if outcome == "cancelled" {
                Error::Cancelled("fixture cancel".into())
            } else {
                Error::invalid("fixture failure")
            })
        };
        let error = b.builder.ensure(stop, &Op::none()).unwrap_err();
        assert_eq!(matches!(error, Error::Cancelled(_)), outcome == "cancelled");
        assert_eq!(std::fs::read(&pointer).unwrap(), original);
        assert!(old.is_dir());
        let receipts = std::fs::read_dir(&b.builder.cache)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .join("native-receipt.json")
                    .is_file()
            })
            .count();
        assert_eq!(receipts, 1);
    }
}

#[test]
fn frozen_build_uses_only_the_packaged_payload() {
    let mut b = builds();
    let root = b.ensure(&Op::none()).unwrap();
    b.builder.frozen = true;
    b.builder.packaged = root.clone();
    b.builder.source = b.builder.cache.join("no-source-in-a-packaged-app");
    let calls = b.calls.borrow().len();
    assert_eq!(b.ensure(&Op::none()).unwrap(), root);
    assert_eq!(b.calls.borrow().len(), calls);
    b.builder.packaged = b.builder.cache.join("missing");
    assert!(b.ensure(&Op::none()).is_err());
}

#[test]
fn frozen_helper_dispatch_is_early_exact_and_inert_for_normal_args() {
    let b = builds();
    let args = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
    assert_eq!(runtime_helper_main(&args(&["--normal"]), &b.builder), None);
    assert_eq!(runtime_helper_main(&[], &b.builder), None);
    assert_eq!(
        runtime_helper_main(&args(&[HELPER_FLAG]), &b.builder),
        Some(2)
    );
    let missing = b._dir.path().join("fixture-request.json");
    assert_eq!(
        runtime_helper_main(
            &args(&[HELPER_FLAG, &missing.to_string_lossy()]),
            &b.builder
        ),
        Some(1)
    );
}

#[test]
fn host_finds_the_filespace_source_in_either_checkout_layout() {
    for layout in ["crates", "creation-lib-rs/crates"] {
        let root = tempfile::tempdir().unwrap();
        let host = mod_manager::host::HostPaths::new(root.path().join("data"), root.path(), root.path().join("app.exe"));
        assert!(host.native_builder().frozen);
        let source = root.path().join(layout).join("mod_manager_vfs");
        std::fs::create_dir_all(&source).unwrap();
        let builder = host.native_builder();
        assert!(!builder.frozen);
        assert_eq!(builder.source, source);
    }
}
