#![allow(dead_code)]
//! Generated inert PE images (with real version resources), F4SE packages and a target world.

use mod_manager::error::{Error, Result};
use mod_manager::f4se_setup::{self, Acquire};
use mod_manager::instances;
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, Checkpoint, NoProgress, Op};
use mod_manager::target_review::{self, TargetRequest};
use mod_manager::target_settings::{Target, targets};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

fn put16(raw: &mut [u8], at: usize, value: u16) {
    raw[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(raw: &mut [u8], at: usize, value: u32) {
    raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// A small valid PE32+ image: one data export (`symbol` -> `data`) and, with `version`, an
/// RT_VERSION resource with a fixed file version.
pub fn image_bytes(symbol: &str, data: &[u8], version: Option<[u32; 4]>, machine: u16) -> Vec<u8> {
    let mut raw = vec![0u8; 0x1600];
    raw[..2].copy_from_slice(b"MZ");
    put32(&mut raw, 60, 0x100);
    raw[0x100..0x104].copy_from_slice(b"PE\0\0");
    put16(&mut raw, 0x104, machine);
    put16(&mut raw, 0x106, 2);
    put16(&mut raw, 0x114, 0xf0);
    put16(&mut raw, 0x116, 0x2022);
    let optional = 0x118;
    put16(&mut raw, optional, 0x20b);
    put32(&mut raw, optional + 24, 0);
    raw[optional + 24..optional + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
    put32(&mut raw, optional + 32, 0x1000);
    put32(&mut raw, optional + 36, 0x200);
    put16(&mut raw, optional + 40, 6);
    put16(&mut raw, optional + 48, 6);
    put32(&mut raw, optional + 56, 0x3000);
    put32(&mut raw, optional + 60, 0x400);
    put16(&mut raw, optional + 68, 3);
    put32(&mut raw, optional + 108, 16);
    let text = optional + 0xf0;
    raw[text..text + 5].copy_from_slice(b".text");
    for (index, value) in [0x1000, 0x1000, 0x1000, 0x400].into_iter().enumerate() {
        put32(&mut raw, text + 8 + index * 4, value);
    }
    put32(&mut raw, text + 36, 0x4000_0040);
    let resource = text + 40;
    raw[resource..resource + 5].copy_from_slice(b".rsrc");
    for (index, value) in [0x200, 0x2000, 0x200, 0x1400].into_iter().enumerate() {
        put32(&mut raw, resource + 8 + index * 4, value);
    }
    put32(&mut raw, resource + 36, 0x4000_0040);
    if !symbol.is_empty() {
        put32(&mut raw, optional + 112, 0x1000);
        put32(&mut raw, optional + 116, 0x90);
        for (index, value) in [1, 1, 0x1040, 0x1050, 0x1060].into_iter().enumerate() {
            put32(&mut raw, 0x400 + 20 + index * 4, value);
        }
        put32(&mut raw, 0x440, 0x1100);
        put32(&mut raw, 0x450, 0x1080);
        put16(&mut raw, 0x460, 0);
        raw[0x480..0x480 + symbol.len()].copy_from_slice(symbol.as_bytes());
        raw[0x500..0x500 + data.len()].copy_from_slice(data);
    }
    if let Some(version) = version {
        put32(&mut raw, optional + 128, 0x2000);
        put32(&mut raw, optional + 132, 0x100);
        let base = 0x1400;
        // directory -> RT_VERSION (16) -> id 1 -> language 0x409 -> data entry
        put16(&mut raw, base + 14, 1);
        put32(&mut raw, base + 16, 16);
        put32(&mut raw, base + 20, 0x8000_0018);
        put16(&mut raw, base + 0x18 + 14, 1);
        put32(&mut raw, base + 0x18 + 16, 1);
        put32(&mut raw, base + 0x18 + 20, 0x8000_0030);
        put16(&mut raw, base + 0x30 + 14, 1);
        put32(&mut raw, base + 0x30 + 16, 0x409);
        put32(&mut raw, base + 0x30 + 20, 0x48);
        put32(&mut raw, base + 0x48, 0x2060);
        put32(&mut raw, base + 0x48 + 4, 92);
        let block = base + 0x60;
        put16(&mut raw, block, 92);
        put16(&mut raw, block + 2, 52);
        for (index, unit) in "VS_VERSION_INFO".encode_utf16().enumerate() {
            put16(&mut raw, block + 6 + index * 2, unit);
        }
        let fixed = block + 40;
        put32(&mut raw, fixed, 0xFEEF04BD);
        put32(&mut raw, fixed + 4, 0x10000);
        put32(&mut raw, fixed + 8, version[0] << 16 | version[1]);
        put32(&mut raw, fixed + 12, version[2] << 16 | version[3]);
        put32(&mut raw, fixed + 16, version[0] << 16 | version[1]);
        put32(&mut raw, fixed + 20, version[2] << 16 | version[3]);
    }
    raw
}

pub fn image(path: &Path, symbol: &str, data: &[u8], version: Option<[u32; 4]>) -> PathBuf {
    write(path, &image_bytes(symbol, data, version, 0x8664))
}

pub fn pe(path: &Path, machine: u16) -> PathBuf {
    write(path, &image_bytes("", b"", None, machine))
}

pub fn write(path: &Path, bytes: &[u8]) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    path.to_path_buf()
}

pub fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

/// Fails with an I/O error when the named seam is reached.
pub struct FailAt(pub &'static str);

impl Checkpoint for FailAt {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            return Err(Error::Io(std::io::Error::other("generated failure")));
        }
        Ok(())
    }
}

pub struct CancelAt<'a>(pub &'static str, pub &'a CancelToken);

impl Checkpoint for CancelAt<'_> {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            self.1.cancel();
        }
        Ok(())
    }
}

pub struct At<F: Fn(&str) + Sync>(pub F);

impl<F: Fn(&str) + Sync> Checkpoint for At<F> {
    fn hit(&self, name: &str) -> Result<()> {
        (self.0)(name);
        Ok(())
    }
}

pub fn with_checkpoint<T>(checkpoint: &dyn Checkpoint, body: impl FnOnce(&Op) -> T) -> T {
    let cancel = CancelToken::new();
    body(&Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint,
    })
}

pub fn no_processes() -> Result<BTreeSet<String>> {
    Ok(BTreeSet::from(["steam.exe".to_owned()]))
}

pub struct World {
    pub dir: tempfile::TempDir,
    pub library: Library,
    pub profile: String,
    pub game: PathBuf,
    pub id: String,
}

impl World {
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn target(&self) -> Target {
        self.targets().remove(0)
    }

    pub fn targets(&self) -> Vec<Target> {
        self.library.db(|db| targets(db.conn())).unwrap()
    }
}

pub fn make_game(root: &Path, name: &str, build: [u32; 4]) -> PathBuf {
    let game = root.join(name);
    std::fs::create_dir_all(game.join("Data")).unwrap();
    image(&game.join("Fallout4.exe"), "", b"", Some(build));
    game
}

pub fn create_instance(library: &Library, game: &Path) -> String {
    library
        .db(|db| {
            db.immediate(|tx| {
                instances::create(tx, library.root(), "fo4", game, "Default", &Op::none())
            })
        })
        .unwrap()
}

pub fn add_target(library: &Library, name: &str, game: &Path) -> String {
    let plan = target_review::review(
        library,
        &TargetRequest {
            name: name.into(),
            game_root: game.to_string_lossy().into_owned(),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap();
    target_review::apply(library, &plan, &Op::none()).unwrap()
}

/// A library with a standalone FO4 instance and one target for `game`.
pub fn world(build: [u32; 4]) -> World {
    let dir = tempfile::tempdir().unwrap();
    let game = make_game(dir.path(), "game", build);
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let profile = create_instance(&library, &game);
    let id = add_target(&library, "Target", &game);
    World {
        dir,
        library,
        profile,
        game,
        id,
    }
}

#[derive(Default, Clone)]
pub struct Package {
    pub version: String,
    pub omit: String,
    pub wrong_core: bool,
}

/// A ZIP laid out like the official package (`f4se_fixture/...`), plus a source file to ignore.
pub fn package(dir: &Path, build: [u32; 4], options: &Package) -> PathBuf {
    let release = f4se_setup::release(&build).unwrap();
    let version = if options.version.is_empty() {
        release.version
    } else {
        &options.version
    };
    let parts: Vec<u32> = version.split('.').map(|v| v.parse().unwrap()).collect();
    let loader = [parts[0], parts[1], parts[2], 0];
    let current = mod_manager::pe_metadata::pe_packed_runtime(&if options.wrong_core {
        vec![1, 1, 1]
    } else {
        build.iter().map(|v| i64::from(*v)).collect()
    })
    .unwrap();
    let mut core = 1u32.to_le_bytes().to_vec();
    core.extend(current.to_le_bytes());
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (
            "f4se_loader.exe".into(),
            image_bytes("", b"", Some(loader), 0x8664),
        ),
        (
            f4se_setup::runtime_name(&build),
            image_bytes("F4SECore_Version", &core, None, 0x8664),
        ),
        (
            "Data/Scripts/F4SE.pex".into(),
            b"inert generated script".to_vec(),
        ),
        ("src/not-runtime.cpp".into(), b"generated ignored source".to_vec()),
    ];
    if release.steam_loader {
        files.push((
            "f4se_steam_loader.dll".into(),
            image_bytes("", b"", None, 0x8664),
        ));
    }
    let path = dir.join("fixture.zip");
    let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let zip_options = zip::write::SimpleFileOptions::default();
    for (name, bytes) in files {
        if Path::new(&name).file_name().unwrap().to_string_lossy() == options.omit {
            continue;
        }
        archive
            .start_file(format!("f4se_fixture/{name}"), zip_options)
            .unwrap();
        archive.write_all(&bytes).unwrap();
    }
    archive.finish().unwrap();
    path
}

pub fn prepare_with(world: &World, archive: &Path) -> Target {
    f4se_setup::prepare(
        &world.library,
        &world.id,
        &Acquire {
            archive: Some(archive),
            ..Default::default()
        },
        &Op::none(),
    )
    .unwrap()
}

/// A world whose target has a privately staged F4SE for `build`.
pub fn prepared(build: [u32; 4]) -> (World, PathBuf) {
    let world = world(build);
    let archive = package(world.root(), build, &Package::default());
    prepare_with(&world, &archive);
    (world, archive)
}

/// Relative path -> bytes of every file below `folder`.
pub fn files(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, directory: &Path, into: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, into);
            } else {
                into.insert(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    walk(folder, folder, &mut result);
    result
}

pub fn junction(link: &Path, target: &Path) {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(status.status.success(), "mklink failed");
}
