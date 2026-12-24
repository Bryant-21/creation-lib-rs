//! Neutral plugin-backed record lookup for the catalog editor's FormKey pickers.
//!
//! `FormSource`/`PluginRecords` live in `app_catalog_editor`, so the app implements them by delegating to this
//! type; method names and semantics match.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::EspResult;
use crate::plugin_api::{LoadOptions, Plugin, SearchOptions};
use crate::plugin_runtime as rt;

/// Bethesda's own masters, in load order.
pub const OFFICIAL_MASTERS: [&str; 8] = [
    "Fallout4.esm", "DLCRobot.esm", "DLCworkshop01.esm", "DLCCoast.esm", "DLCworkshop02.esm", "DLCworkshop03.esm",
    "DLCNukaWorld.esm", "DLCUltraHighResolution.esm",
];
/// Built by the engine at startup; no plugin carries the record.
pub const PLAYER_REF: &str = "Fallout4.esm:000014";

const GAME: &str = "fo4";

/// `Plugin:ObjectID` (6 hex digits, 8 above 0xFFFFFF).
pub fn form_key(plugin: &str, object_id: u32) -> String {
    let width = if object_id <= 0xFF_FFFF { 6 } else { 8 };
    format!("{plugin}:{object_id:0width$X}")
}

/// `(plugin, id)` for `Plugin.ext:HEX`, else `None` (a zero id is `None`).
pub fn parse_form_key(text: &str) -> Option<(&str, u32)> {
    let (plugin, hex) = text.split_once(':')?;
    if hex.is_empty() || hex.contains(':') || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let dot = plugin.rfind('.')?;
    if dot == 0 || dot == plugin.len() - 1 || plugin.chars().any(char::is_whitespace) {
        return None;
    }
    let id = u32::from_str_radix(hex, 16).ok().filter(|id| *id != 0)?;
    Some((plugin, id))
}

type Resolved = Option<(String, String)>;

/// A plugin and its masters (loaded index-only, from the search dirs) behind one lookup surface.
pub struct PluginCatalog {
    /// Load order: masters before the plugins that need them.
    plugins: Vec<Plugin>,
    primary: usize,
    search_dirs: Vec<PathBuf>,
    resolved: RefCell<HashMap<String, Resolved>>,
}

impl PluginCatalog {
    /// Opens `path` fully; its masters load index-only from `master_dirs`, `data_dir`, then `path`'s folder.
    /// `data_dir` additionally supplies [`OFFICIAL_MASTERS`].
    pub fn open(path: &Path, data_dir: Option<&Path>, master_dirs: &[PathBuf]) -> EspResult<Self> {
        let mut search_dirs: Vec<PathBuf> = master_dirs.to_vec();
        search_dirs.extend(data_dir.map(Path::to_path_buf));
        search_dirs.extend(path.parent().map(Path::to_path_buf));
        let mut catalog = Self { plugins: Vec::new(), primary: 0, search_dirs, resolved: RefCell::default() };
        catalog.primary = catalog.load(path, false)?;
        if let Some(dir) = data_dir {
            for name in OFFICIAL_MASTERS {
                let official = dir.join(name);
                if source_vfs::is_file(&official) {
                    catalog.load_more(&official)?;
                }
            }
        }
        Ok(catalog)
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.plugins.iter().position(|p| p.name().eq_ignore_ascii_case(name))
    }

    /// Loads `path` after its masters; returns its index in `plugins`. Missing masters are skipped.
    fn load(&mut self, path: &Path, as_master: bool) -> EspResult<usize> {
        let options = LoadOptions { game: Some(GAME.into()), lazy_index: as_master, ..Default::default() };
        let plugin = Plugin::load(path, &options)?;
        if let Some(index) = self.position(plugin.name()) {
            return Ok(index);
        }
        for master in plugin.masters()? {
            if self.position(&master).is_some() {
                continue;
            }
            let found = self.search_dirs.iter().map(|dir| dir.join(&master)).find(|p| source_vfs::is_file(&p));
            if let Some(found) = found {
                self.load(&found, true)?;
            }
        }
        self.plugins.push(plugin);
        Ok(self.plugins.len() - 1)
    }

    /// Adds a plugin (and its masters) to the searched records; returns its name.
    pub fn load_more(&mut self, path: &Path) -> EspResult<String> {
        let index = self.load(path, true)?;
        self.resolved.borrow_mut().retain(|_, found| found.is_some());
        Ok(self.plugins[index].name().to_owned())
    }

    pub fn loaded_names(&self) -> Vec<String> {
        self.plugins.iter().map(|p| p.name().to_owned()).collect()
    }

    /// Masters the open plugin names that are not loaded.
    pub fn missing_masters(&self) -> Vec<String> {
        let masters = self.plugins[self.primary].masters().unwrap_or_default();
        masters.into_iter().filter(|m| self.position(m).is_none()).collect()
    }

    fn key_in(&self, plugin: usize, form_id: u32) -> String {
        let plugin = &self.plugins[plugin];
        let masters = plugin.masters().unwrap_or_default();
        let origin = masters.get((form_id >> 24) as usize).map_or(plugin.name(), String::as_str);
        form_key(origin, form_id & 0xFF_FFFF)
    }

    /// `(signature, EditorID)` of the record `key` names, from the plugin that owns it.
    pub fn resolve(&self, key: &str) -> Option<(String, String)> {
        if let Some(found) = self.resolved.borrow().get(key) {
            return found.clone();
        }
        let found = if key == PLAYER_REF {
            Some(("ACHR".to_owned(), "PlayerRef".to_owned()))
        } else {
            self.lookup(key)
        };
        self.resolved.borrow_mut().insert(key.to_owned(), found.clone());
        found
    }

    fn lookup(&self, key: &str) -> Resolved {
        let (name, id) = parse_form_key(key)?;
        let plugin = &self.plugins[self.position(name)?];
        let canonical = form_key(plugin.name(), id);
        let rows = plugin.record_index_rows(None, Some(&[canonical.as_str()])).ok()?;
        rows.into_iter().next().map(|row| (row.2, row.1))
    }

    /// Resolves many keys with one index query per plugin.
    pub fn prefetch<'a>(&self, keys: impl IntoIterator<Item = &'a str>) {
        let mut wanted: HashMap<usize, HashMap<String, Vec<&str>>> = HashMap::new();
        for key in keys {
            if self.resolved.borrow().contains_key(key) || key == PLAYER_REF {
                continue;
            }
            let plugin = parse_form_key(key).and_then(|(name, id)| Some((self.position(name)?, id)));
            match plugin {
                Some((index, id)) => wanted
                    .entry(index)
                    .or_default()
                    .entry(form_key(self.plugins[index].name(), id))
                    .or_default()
                    .push(key),
                None => {
                    self.resolved.borrow_mut().insert(key.to_owned(), None);
                }
            }
        }
        for (index, asked) in wanted {
            let canonical: Vec<&str> = asked.keys().map(String::as_str).collect();
            let rows = self.plugins[index].record_index_rows(None, Some(&canonical)).unwrap_or_default();
            let found: HashMap<String, (String, String)> =
                rows.into_iter().map(|row| (row.0.to_lowercase(), (row.2, row.1))).collect();
            for (canonical, keys) in asked {
                for key in keys {
                    self.resolved.borrow_mut().insert(key.to_owned(), found.get(&canonical.to_lowercase()).cloned());
                }
            }
        }
    }

    pub fn resolves(&self, key: &str) -> bool {
        self.resolve(key).is_some()
    }

    /// `"EditorID [SIG] Plugin:ID"`.
    pub fn describe(&self, key: &str) -> Option<String> {
        let (signature, editor_id) = self.resolve(key)?;
        let editor_id = if editor_id.is_empty() { "<no EditorID>" } else { &editor_id };
        Some(format!("{editor_id} [{signature}] {key}"))
    }

    /// A GLOB's value as the last loaded plugin that carries the record sets it.
    pub fn global_value(&self, key: &str) -> Option<f64> {
        let (name, id) = parse_form_key(key)?;
        for plugin in self.plugins.iter().rev() {
            let masters = plugin.masters().ok()?;
            let index = if name.eq_ignore_ascii_case(plugin.name()) {
                masters.len()
            } else if let Some(i) = masters.iter().position(|m| m.eq_ignore_ascii_case(name)) {
                i
            } else {
                continue;
            };
            let raw = ((index as u32) << 24) | id;
            let subrecords = rt::plugin_handle_record_subrecords_native(plugin.handle(), raw).ok().flatten();
            let value = subrecords.into_iter().flatten().find(|(sig, data, _)| sig == "FLTV" && data.len() >= 4);
            if let Some((_, data, _)) = value {
                return Some(f64::from(f32::from_le_bytes([data[0], data[1], data[2], data[3]])));
            }
        }
        None
    }

    /// `(FormKey, "EditorID [SIG] Plugin:ID")` for records whose EditorID or name contains `text`, sorted by label.
    pub fn search(&self, text: &str, signatures: &[&str], limit: usize) -> Vec<(String, String)> {
        self.search_in(text, signatures, limit, None)
    }

    /// As [`search`](Self::search), limited to the named loaded plugins (case-insensitive) when `plugins` is given.
    pub fn search_in(
        &self,
        text: &str,
        signatures: &[&str],
        limit: usize,
        plugins: Option<&[&str]>,
    ) -> Vec<(String, String)> {
        let pattern = if text.is_empty() { "*".to_owned() } else { format!("*{text}*") };
        let options = SearchOptions {
            signatures: signatures.iter().map(|s| (*s).to_owned()).collect(),
            limit: Some(limit),
            ..Default::default()
        };
        let mut found: Vec<(String, String)> = Vec::new();
        'plugins: for (index, plugin) in self.plugins.iter().enumerate() {
            if plugins.is_some_and(|names| !names.iter().any(|n| n.eq_ignore_ascii_case(plugin.name()))) {
                continue;
            }
            let Ok(hits) = plugin.search_records(&pattern, &options) else { continue };
            for hit in hits {
                let key = self.key_in(index, hit.form_id);
                let name = [hit.editor_id.as_deref(), hit.full_name.as_deref()]
                    .into_iter()
                    .flatten()
                    .find(|s| !s.is_empty())
                    .unwrap_or("<no EditorID>");
                let label = format!("{name} [{}] {key}", hit.signature);
                match found.iter_mut().find(|(k, _)| *k == key) {
                    Some(existing) => existing.1 = label,
                    None => found.push((key, label)),
                }
                if found.len() >= limit {
                    continue 'plugins;
                }
            }
        }
        found.sort_by_key(|(_, label)| label.to_lowercase());
        found
    }

    pub fn plugin_name(&self) -> String {
        self.plugins[self.primary].name().to_owned()
    }

    /// `Plugin.esp:HEX` of a FormID as written in the open plugin's file.
    pub fn key(&self, form_id: u32) -> String {
        self.key_in(self.primary, form_id)
    }

    pub fn signature_of(&self, key: &str) -> Option<String> {
        self.resolve(key).map(|(signature, _)| signature)
    }

    /// `(form_id, editor_id)` of the open plugin's own `signature` records (defined or overridden).
    pub fn records(&self, signature: &str) -> Vec<(u32, String)> {
        let rows = self.plugins[self.primary].record_index_rows(Some(&[signature]), None).unwrap_or_default();
        rows.into_iter().map(|row| (row.4, row.1)).collect()
    }

    /// `(subrecord signature, bytes)` in file order.
    pub fn subrecords(&self, form_id: u32) -> Vec<(String, Vec<u8>)> {
        let found = rt::plugin_handle_record_subrecords_native(self.plugins[self.primary].handle(), form_id);
        found.ok().flatten().unwrap_or_default().into_iter().map(|(sig, data, _)| (sig, data)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> Option<PathBuf> {
        let Some(root) = std::env::var_os("MK_PARITY_DIR") else {
            eprintln!("MK_PARITY_DIR unset; skipping");
            return None;
        };
        Some(PathBuf::from(root).join("c13").join("g3").join("fixtures"))
    }

    fn pairs(value: &serde_json::Value) -> Vec<(String, String)> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row[0].as_str().unwrap().to_owned(), row[1].as_str().unwrap().to_owned()))
            .collect()
    }

    #[test]
    fn matches_forms_py_baseline_on_child_fixture() {
        let Some(dir) = fixtures() else { return };
        let baseline = dir.parent().unwrap().parent().unwrap().join("t16").join("baseline.json");
        let Ok(text) = source_vfs::read_to_string(&baseline) else { return };
        let baseline: serde_json::Value = serde_json::from_str(&text).unwrap();
        let catalog = PluginCatalog::open(&dir.join("Child.esp"), Some(&dir), &[]).unwrap();

        assert_eq!(catalog.loaded_names(), ["Base.esm", "Child.esp"]);
        assert_eq!(catalog.search("", &[], 200), pairs(&baseline["search_all"]));
        assert_eq!(catalog.search("kw", &[], 200), pairs(&baseline["search_b21_k"]));
        assert_eq!(catalog.search("", &["MISC", "WEAP"], 200), pairs(&baseline["search_sig"]));
        assert_eq!(catalog.search("", &[], 2), pairs(&baseline["search_limit2"]));
        assert_eq!(catalog.search_in("", &[], 200, Some(&["child.esp"])), pairs(&baseline["search_plugin"]));
        for (key, expected) in baseline["describe"].as_object().unwrap() {
            assert_eq!(catalog.describe(key).as_deref(), expected.as_str(), "describe {key}");
        }
        for (key, expected) in baseline["resolves"].as_object().unwrap() {
            assert_eq!(catalog.resolves(key), expected.as_bool().unwrap(), "resolves {key}");
        }
        assert_eq!(catalog.key(0x0100_0800), baseline["key"][0].as_str().unwrap());
        assert_eq!(catalog.key(0x0000_0805), baseline["key"][1].as_str().unwrap());
    }
}
