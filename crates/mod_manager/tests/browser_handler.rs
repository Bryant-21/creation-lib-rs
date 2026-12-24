//! Browser-handler registration. Registrations go to an in-memory registry
//! or a private scratch key; the real `nxm` handler is never written.

use mod_manager::browser_links::{Registry, WindowsRegistry, protocol_command, register_handler};
use mod_manager::error::Result;
use std::cell::RefCell;
use std::path::Path;

const EXE: &str = r"C:\Program Files\ModBox21\ModBox21.exe";

struct Memory {
    previous: String,
    writes: RefCell<Vec<(String, String, String)>>,
}

impl Registry for Memory {
    fn current_handler(&self) -> Result<String> {
        Ok(self.previous.clone())
    }

    fn set_values(&self, path: &str, values: &[(&str, &str)]) -> Result<()> {
        for (name, value) in values {
            self.writes
                .borrow_mut()
                .push((path.into(), (*name).into(), (*value).into()));
        }
        Ok(())
    }
}

#[test]
fn protocol_command_quotes_the_host_and_passes_the_link_last() {
    let command = protocol_command(Path::new(EXE));
    assert_eq!(command, format!("\"{EXE}\" --nxm \"%1\""));
}

#[test]
fn registry_handler_requires_opt_in_and_uses_the_safe_command() {
    let registry = Memory {
        previous: "\"FixtureMO2.exe\" \"%1\"".into(),
        writes: RefCell::default(),
    };
    let error = register_handler(false, &registry, Path::new(EXE)).unwrap_err();
    assert!(error.to_string().contains("Confirm"), "{error}");
    assert!(registry.writes.borrow().is_empty());
    let previous = register_handler(true, &registry, Path::new(EXE)).unwrap();
    assert!(previous.contains("FixtureMO2"));
    let writes = registry.writes.borrow();
    assert!(
        writes
            .iter()
            .any(|(path, _, _)| path.contains("ModBox21.nxm"))
    );
    let commands: Vec<_> = writes
        .iter()
        .filter(|(path, _, _)| path.ends_with(r"shell\open\command"))
        .collect();
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .all(|(_, name, value)| name.is_empty() && *value == protocol_command(Path::new(EXE)))
    );
    assert!(
        writes
            .iter()
            .any(|(path, name, value)| path.ends_with("URLAssociations")
                && name == "nxm"
                && value == "ModBox21.nxm")
    );
}

#[test]
fn a_scratch_key_round_trips_registration_without_touching_the_real_handler() {
    let base = format!(r"Software\ModBox21-Tests\{}", uuid::Uuid::new_v4().simple());
    let registry = WindowsRegistry::scratch(&base);
    assert_eq!(registry.current_handler().unwrap(), "");
    let previous = register_handler(true, &registry, Path::new(EXE)).unwrap();
    assert_eq!(previous, "");
    assert_eq!(
        registry.current_handler().unwrap(),
        protocol_command(Path::new(EXE))
    );
    registry.remove_scratch().unwrap();
    assert_eq!(registry.current_handler().unwrap(), "");
}
