#![allow(dead_code)]
//! An agent whose credentials live in memory and whose helper spawn refuses to start anything
//! unless a test replaces it.

use mod_manager::agent::Agent;
use mod_manager::error::Result;
use mod_manager::nexus_auth::Credentials;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Memory(pub Mutex<String>);

impl Credentials for Memory {
    fn read(&self) -> Result<String> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn write(&self, key: &str) -> Result<()> {
        *self.0.lock().unwrap() = key.into();
        Ok(())
    }

    fn delete(&self) -> Result<()> {
        self.0.lock().unwrap().clear();
        Ok(())
    }
}

pub fn agent(directory: &Path) -> Agent {
    let mut agent = Agent::new(crate::controller_support::host(directory));
    agent.credentials = Arc::new(Memory::default());
    agent.helper_spawn = Arc::new(|_, _| panic!("a test started a process"));
    agent
}

/// `game/` holding a Data folder, `Fallout4.exe` and `f4se_loader.exe`.
pub fn game_fixture(directory: &Path) -> PathBuf {
    let game = directory.join("game");
    std::fs::create_dir_all(game.join("Data")).unwrap();
    crate::runtime_support::pe(&game.join("Fallout4.exe"), 0x8664);
    crate::runtime_support::pe(&game.join("f4se_loader.exe"), 0x8664);
    game
}

/// A library with a standalone instance and its `Default` profile.
pub fn library_fixture(directory: &Path) -> (Agent, PathBuf) {
    let agent = agent(directory);
    let root = directory.join("library");
    agent
        .create_instance(&root, "fo4", &game_fixture(directory), "Default")
        .unwrap();
    (agent, root)
}

pub fn count(directory: &Path) -> usize {
    std::fs::read_dir(directory).map_or(0, |entries| entries.count())
}

/// Replaces the filespace build with a fake CMake that writes a PE and points the game's user
/// folders into `directory`, so a launch plan needs no toolchain and no real Documents folder.
pub fn buildable(agent: &mut Agent, directory: &Path) {
    use mod_manager::native_builder::Builder;
    let source = directory.join("vfs-source");
    std::fs::create_dir_all(source.join("vendor/minhook")).unwrap();
    std::fs::write(source.join("filespace.cpp"), "fixture source").unwrap();
    std::fs::write(source.join("vendor/minhook/LICENSE.txt"), "notice").unwrap();
    std::fs::write(source.join("LICENSE.txt"), "project notice").unwrap();
    agent.builder = Some(Builder {
        source,
        packaged: directory.join("packaged"),
        cache: directory.join("vfs-cache"),
        frozen: false,
        cmake: Some(PathBuf::from("fixture-cmake.exe")),
        search_path: None,
    });
    agent.build_runner = Some(Arc::new(|argv, _| {
        if let Some(at) = argv.iter().position(|a| a == "--build") {
            let binary = Path::new(&argv[at + 1]).join("Release/modbox_vfs.dll");
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            crate::runtime_support::pe(&binary, 0x8664);
        }
        Ok(())
    }));
    let user = directory.join("user");
    std::fs::create_dir_all(&user).unwrap();
    agent.user_targets = Some((user.join("plugins"), user.join("ini")));
    agent.steam_running = Some(Arc::new(|| Ok(true)));
}
