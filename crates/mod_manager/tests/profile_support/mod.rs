#![allow(dead_code)]

use mod_manager::error::{Error, Result};
use mod_manager::instances;
use mod_manager::library::Library;
use mod_manager::op::Op;
use mod_manager::plugin_inventory::Scope;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// `game/Data`, `Fallout4.exe` and `f4se_loader.exe` (contents are never parsed).
pub fn game_fixture(dir: &Path) -> PathBuf {
    let game = dir.join("game");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    std::fs::write(game.join("Fallout4.exe"), b"MZ generated").unwrap();
    std::fs::write(game.join("f4se_loader.exe"), b"MZ generated").unwrap();
    game
}

pub struct Standalone {
    pub dir: tempfile::TempDir,
    pub library: Library,
    pub profile: String,
    pub game: PathBuf,
}

impl Standalone {
    pub fn scope(&self) -> Scope<'_> {
        Scope::plain(&self.library)
    }

    pub fn files(&self) -> Value {
        self.library.profiles().unwrap().remove(0).files
    }

    pub fn set_files(&self, change: impl FnOnce(&mut Value)) {
        let mut files = self.files();
        change(&mut files);
        set_files(&self.library, &self.profile, &files);
    }

    pub fn overwrite_dir(&self) -> PathBuf {
        self.library
            .root()
            .join("runtime/profiles")
            .join(&self.profile)
            .join("overwrite")
    }
}

pub fn standalone() -> Standalone {
    standalone_for("fo4")
}

/// A standalone profile of `game_id`; its generated folder also holds that game's executable.
pub fn standalone_for(game_id: &str) -> Standalone {
    let dir = tempfile::tempdir().unwrap();
    let game = game_fixture(dir.path());
    std::fs::write(game.join(instances::game(game_id).unwrap().binary), b"MZ generated").unwrap();
    let library = Library::open(dir.path().join("library"), true).unwrap().0;
    let profile = library
        .db(|db| {
            let id = instances::create(
                db.conn(),
                library_root(&library),
                game_id,
                &game,
                "Default",
                &Op::none(),
            )?;
            db.conn().execute_batch("COMMIT")?;
            Ok(id)
        })
        .unwrap();
    Standalone {
        dir,
        library,
        profile,
        game,
    }
}

fn library_root(library: &Library) -> &Path {
    library.root()
}

pub fn set_files(library: &Library, profile: &str, files: &Value) {
    library
        .db(|db| {
            db.conn().execute(
                "UPDATE profiles SET files=? WHERE id=?",
                rusqlite::params![files.to_string(), profile],
            )?;
            Ok(())
        })
        .unwrap();
}

pub fn execute(library: &Library, sql: &str, params: &[&dyn rusqlite::ToSql]) {
    library
        .db(|db| {
            db.conn().execute(sql, params)?;
            Ok(())
        })
        .unwrap();
}

/// External provider `id` with the given files, placed at `priority` in the profile.
pub fn provider(
    s: &Standalone,
    root: &Path,
    id: &str,
    names: &[&str],
    priority: i64,
    enabled: bool,
) -> PathBuf {
    let folder = root.join(id);
    for name in names {
        let target = folder.join(name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, id.as_bytes()).unwrap();
    }
    std::fs::create_dir_all(&folder).unwrap();
    execute(
        &s.library,
        "INSERT INTO mods(id,name,source,kind) VALUES (?,?,?,'external')",
        &[&id, &id, &folder.to_string_lossy().as_ref()],
    );
    execute(
        &s.library,
        "INSERT INTO entries VALUES (?,?,?,?,'')",
        &[&s.profile, &id, &priority, &(enabled as i64)],
    );
    folder
}

/// Small uncompressed GNRL BA2 holding one placeholder byte per generated name.
pub fn ba2_fixture(path: &Path, names: &[&str]) {
    let payload = b"x";
    let records_end = 24 + names.len() * 36;
    let mut data = Vec::new();
    data.extend_from_slice(b"BTDX");
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(b"GNRL");
    data.extend_from_slice(&(names.len() as u32).to_le_bytes());
    data.extend_from_slice(&((records_end + names.len()) as u64).to_le_bytes());
    for (index, name) in names.iter().enumerate() {
        let extension = Path::new(name)
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut ext = [0u8; 4];
        for (slot, byte) in ext.iter_mut().zip(extension.bytes()) {
            *slot = byte;
        }
        let parent = Path::new(name)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        data.extend_from_slice(&crc32(name.as_bytes()).to_le_bytes());
        data.extend_from_slice(&ext);
        data.extend_from_slice(&crc32(parent.as_bytes()).to_le_bytes());
        data.extend_from_slice(&0x0010_0100u32.to_le_bytes());
        data.extend_from_slice(&((records_end + index) as u64).to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        data.extend_from_slice(&0xBAAD_F00Du32.to_le_bytes());
    }
    for _ in names {
        data.extend_from_slice(payload);
    }
    for name in names {
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(name.as_bytes());
    }
    std::fs::write(path, data).unwrap();
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error.to_string(),
    }
}

pub fn is_cancelled<T>(result: &Result<T>) -> bool {
    matches!(result, Err(error) if error.is_cancelled())
}

pub fn invalid<T>(result: Result<T>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}
