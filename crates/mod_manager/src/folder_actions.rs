use crate::db::records;
use crate::error::{Error, Result};
use crate::executables::launch_local_path;
use crate::fs::relative_path;
use crate::library_runtime::Library;
use crate::text::fold;
use serde_json::Value;
use std::path::{Path, PathBuf};

const NOT_AVAILABLE: &str = "Select an available mod folder in this local profile.";

pub fn reveal_mod(library: &Library, profile: &str, mod_id: &str) -> Result<()> {
    let row = library.db(|db| {
        Ok(records(
            db.conn(),
            "SELECT mods.* FROM mods JOIN entries ON mods.id=entries.mod_id WHERE entries.profile_id=? AND mods.id=?",
            [profile, mod_id],
        )?
        .into_iter()
        .next())
    })?;
    let source = mod_folder(library.root(), row.as_ref(), mod_id)?;
    open(&source, "Selected mod folder")
}

pub fn reveal_library(library: &Library) -> Result<()> {
    open(library.root(), "Manager library")
}

pub(crate) fn open(path: &Path, label: &str) -> Result<()> {
    let path = launch_local_path(&path.to_string_lossy(), label, true)?;
    std::process::Command::new("explorer.exe")
        .arg(path)
        .spawn()?;
    Ok(())
}

fn mod_folder(root: &Path, row: Option<&Value>, mod_id: &str) -> Result<PathBuf> {
    let Some(row) = row else {
        return Err(Error::invalid(NOT_AVAILABLE));
    };
    let source = row["source"].as_str().unwrap_or("");
    match row["kind"].as_str().unwrap_or("") {
        "external" => Ok(PathBuf::from(source)),
        "owned" => {
            if mod_id.contains('/') || relative_path(mod_id, false)? != mod_id {
                return Err(Error::invalid("Owned mod folder identity is invalid."));
            }
            let expected = root.join("mods").join(mod_id);
            let actual = std::path::absolute(source)?;
            if fold(&actual.to_string_lossy()) != fold(&expected.to_string_lossy()) {
                return Err(Error::invalid(
                    "Owned mod folder metadata no longer matches its library location.",
                ));
            }
            Ok(PathBuf::from(source))
        }
        _ => Err(Error::invalid(NOT_AVAILABLE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\lib" } else { "/lib" })
    }

    fn message(result: Result<PathBuf>) -> String {
        result.err().expect("expected an error").to_string()
    }

    #[test]
    fn owned_mod_must_sit_under_library_mods() {
        let inside =
            json!({"kind": "owned", "source": root().join("mods").join("abc").to_string_lossy()});
        assert_eq!(
            mod_folder(&root(), Some(&inside), "abc").unwrap(),
            root().join("mods").join("abc")
        );
        let moved = json!({"kind": "owned", "source": root().join("elsewhere").to_string_lossy()});
        assert_eq!(
            message(mod_folder(&root(), Some(&moved), "abc")),
            "Owned mod folder metadata no longer matches its library location."
        );
    }

    #[test]
    fn owned_ids_must_be_single_path_segments() {
        let row = json!({"kind": "owned", "source": root().join("mods").join("a").join("b").to_string_lossy()});
        assert_eq!(
            message(mod_folder(&root(), Some(&row), "a/b")),
            "Owned mod folder identity is invalid."
        );
        assert!(mod_folder(&root(), Some(&row), "..").is_err());
    }
}
