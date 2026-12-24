//! MO2-style simple-installer detection of the folder that holds a mod's game data.

const DATA_DIRS: &[&str] = &[
    "meshes", "textures", "materials", "scripts", "sound", "interface", "f4se", "music", "strings", "video", "vis",
    "lodsettings", "shadersfx", "tools", "programs", "misc", "grass", "facegen", "seq", "dialogueviews", "bodyslide",
    "calientetools", "source", "terrain", "lod", "ini", "mcm",
];
const DATA_EXTENSIONS: &[&str] = &["esp", "esm", "esl", "ba2", "bsa"];

fn under<'a>(entries: &'a [String], prefix: &str) -> impl Iterator<Item = &'a str> {
    let prefix = if prefix.is_empty() { String::new() } else { format!("{}/", prefix.to_lowercase()) };
    entries.iter().filter_map(move |entry| {
        let entry = entry.trim_start_matches('/');
        entry.to_lowercase().starts_with(&prefix).then(|| &entry[prefix.len()..])
    })
}

/// First path component and whether it is a folder.
fn top(entry: &str) -> (&str, bool) {
    match entry.split_once('/') {
        Some((head, _)) => (head, true),
        None => (entry, false),
    }
}

/// True when the top level of `prefix` holds a plugin, an archive or a known data folder.
pub fn looks_valid(entries: &[String], prefix: &str) -> bool {
    under(entries, prefix.trim_matches('/')).any(|rest| {
        let (head, is_dir) = top(rest);
        let lower = head.to_lowercase();
        if is_dir {
            DATA_DIRS.contains(&lower.as_str())
        } else {
            lower.rsplit_once('.').is_some_and(|(_, ext)| DATA_EXTENSIONS.contains(&ext))
        }
    })
}

/// Unwraps single wrapper folders and a `Data` folder; `Some("")` means the archive root is the data root.
/// `None` when nothing looks like game data or the archive is a FOMOD.
pub fn detect_data_root(entries: &[String]) -> Option<String> {
    let mut prefix = String::new();
    loop {
        let mut dirs: Vec<&str> = Vec::new();
        let mut files = 0;
        for rest in under(entries, &prefix) {
            let (head, is_dir) = top(rest);
            if is_dir {
                if !dirs.iter().any(|dir| dir.eq_ignore_ascii_case(head)) {
                    dirs.push(head);
                }
            } else {
                files += 1;
            }
        }
        if dirs.iter().any(|dir| dir.eq_ignore_ascii_case("fomod")) {
            return None;
        }
        let join = |name: &str| if prefix.is_empty() { name.to_owned() } else { format!("{prefix}/{name}") };
        if let Some(data) = dirs.iter().find(|dir| dir.eq_ignore_ascii_case("data")) {
            return Some(join(data));
        }
        if looks_valid(entries, &prefix) {
            return Some(prefix);
        }
        match (dirs.as_slice(), files) {
            ([only], 0) => prefix = join(only),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn wrapper_folder_is_unwrapped() {
        let entries = list(&["My Mod 1.0/Textures/a.dds", "My Mod 1.0/Mod.esp"]);
        assert_eq!(detect_data_root(&entries).as_deref(), Some("My Mod 1.0"));
    }

    #[test]
    fn fomod_archive_is_untouched() {
        let entries = list(&["Wrapper/fomod/ModuleConfig.xml", "Wrapper/Core/Mod.esp"]);
        assert_eq!(detect_data_root(&entries), None);
        let entries = list(&["fomod/ModuleConfig.xml", "Core/Meshes/a.nif"]);
        assert_eq!(detect_data_root(&entries), None);
    }

    #[test]
    fn no_game_data_is_invalid() {
        let entries = list(&["docs/readme.txt", "notes.txt"]);
        assert_eq!(detect_data_root(&entries), None);
        assert!(!looks_valid(&entries, ""));
        assert!(!looks_valid(&list(&["Wrapper/Meshes/a.nif"]), ""));
        assert!(looks_valid(&list(&["Wrapper/Meshes/a.nif"]), "Wrapper"));
    }
}
