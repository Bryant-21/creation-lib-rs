#![allow(dead_code)]

use mod_manager::controller::Controller;
use mod_manager::error::{Error, Result};
use mod_manager::host::HostPaths;
use mod_manager::library::Library;
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, Op};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn host(directory: &Path) -> HostPaths {
    HostPaths::new(
        directory.join("app-data"),
        directory.join("app-code"),
        directory.join("app").join("ModBox21.exe"),
    )
}

pub fn controller(directory: &Path) -> Controller {
    Controller::new(host(directory))
}

/// Polls until the controller has no job; fails the test after a generous deadline.
pub fn settle(controller: &mut Controller) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while controller.busy() {
        controller.poll().unwrap();
        assert!(Instant::now() < deadline, "job did not finish");
        std::thread::sleep(Duration::from_millis(2));
    }
    controller.poll().unwrap();
}

pub fn wait(controller: &mut Controller, what: &str, condition: impl Fn(&Controller) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !condition(controller) {
        controller.poll().unwrap();
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

/// A library with the fixture MO2 instance imported, opened in a controller.
pub struct Imported {
    pub controller: Controller,
    pub library: Library,
    pub instance: PathBuf,
}

pub fn imported(directory: &Path, instance: PathBuf) -> Imported {
    let library = Library::open(directory.join("library"), true).unwrap().0;
    let preview = inspect(&instance, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &Op::none()).unwrap();
    let mut controller = controller(directory);
    controller.library = Some(library.clone());
    controller.refresh().unwrap();
    Imported {
        controller,
        library,
        instance,
    }
}

pub fn failure(text: &str) -> Error {
    Error::invalid(text)
}
