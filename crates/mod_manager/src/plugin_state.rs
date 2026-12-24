//! Plugin catalog types and the pure order/activation rules for a local profile.

use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::op::Op;
use crate::text::fold;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// Nexus game domain to the adapter id.
pub const DOMAINS: [(&str, &str); 6] = [
    ("fallout4", "fo4"),
    ("skyrimspecialedition", "skyrimse"),
    ("skyrim", "skyrim"),
    ("fallout3", "fo3"),
    ("newvegas", "fnv"),
    ("starfield", "starfield"),
];
/// Adapter id to its base master.
pub const BASE: [(&str, &str); 6] = [
    ("fo4", "Fallout4.esm"),
    ("skyrimse", "Skyrim.esm"),
    ("skyrim", "Skyrim.esm"),
    ("fo3", "Fallout3.esm"),
    ("fnv", "FalloutNV.esm"),
    ("starfield", "Starfield.esm"),
];
pub const FO4_PRIMARY: [&str; 8] = [
    "Fallout4.esm",
    "DLCRobot.esm",
    "DLCworkshop01.esm",
    "DLCCoast.esm",
    "DLCworkshop02.esm",
    "DLCworkshop03.esm",
    "DLCNukaWorld.esm",
    "DLCUltraHighResolution.esm",
];

/// libloadorder's hardcoded Starfield plugins (18.8): the game loads them first, in this order.
pub const STARFIELD_PRIMARY: [&str; 12] = [
    "Starfield.esm",
    "Constellation.esm",
    "OldMars.esm",
    "ShatteredSpace.esm",
    "SFBGS003.esm",
    "SFBGS004.esm",
    "SFBGS006.esm",
    "SFBGS007.esm",
    "SFBGS008.esm",
    "SFBGS00D.esm",
    "SFBGS047.esm",
    "SFBGS050.esm",
];
const LIGHT_GAMES: [&str; 3] = ["fo4", "skyrimse", "starfield"];

pub fn domain_game(domain: &str) -> Option<&'static str> {
    DOMAINS.iter().find(|(d, _)| *d == domain).map(|(_, g)| *g)
}

/// The adapter id of a profile's `_modbox_game`.
pub fn profile_game(files: &Value) -> Option<&'static str> {
    domain_game(&crate::nexus::game_domain(files["_modbox_game"].as_str().unwrap_or("")))
}

/// Game masters that always load first, in their defined order.
pub fn primary_masters(game: &str) -> Vec<&'static str> {
    match game {
        "fo4" => return FO4_PRIMARY.to_vec(),
        "starfield" => return STARFIELD_PRIMARY.to_vec(),
        _ => {}
    }
    BASE.iter()
        .find(|(g, _)| *g == game)
        .map_or_else(|| vec!["Starfield.esm"], |(_, base)| vec![*base])
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plugin {
    pub name: String,
    pub path: String,
    pub provider: String,
    pub mod_id: String,
    pub enabled: bool,
    pub priority: i64,
    pub forced: bool,
    pub header: Option<Value>,
    pub masters: Option<Vec<String>>,
    /// `(size, mtime_ns)` of the file when it was inventoried.
    pub fingerprint: Option<(u64, i64)>,
    pub ghosted: bool,
    pub library_priority: i64,
    /// Set when the selected launch install's Data lacks or differs from the instance game's copy.
    pub install_note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalog {
    pub profile_id: String,
    pub signature: String,
    pub game: String,
    pub plugins: Vec<Plugin>,
    pub issues: Vec<String>,
    pub locked: Vec<(String, usize)>,
    pub custom_order: bool,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            profile_id: String::new(),
            signature: String::new(),
            game: String::new(),
            plugins: Vec::new(),
            issues: Vec::new(),
            locked: Vec::new(),
            custom_order: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    pub catalog: Arc<Catalog>,
    pub order: Vec<String>,
    /// Folded names of the active plugins.
    pub enabled: BTreeSet<String>,
    pub locked: Vec<(String, usize)>,
    /// Active plugins with a missing or inactive master, by folded name, with their warning.
    /// They stay active in the profile, as in MO2, but launches leave them out.
    pub skipped: BTreeMap<String, String>,
}

/// `(header, masters)` as `modkit esp header` / `esp masters list` report them.
pub type Metadata = (Value, Vec<String>);
/// Replaces the modkit CLI reader: `(plugin path, game, op)`.
pub type MetadataReader<'a> = dyn Fn(&Path, &str, &Op) -> Result<Metadata> + Sync + 'a;

pub struct CachedMetadata<'a> {
    pub library: &'a Library,
    pub reader: Option<&'a MetadataReader<'a>>,
}

impl CachedMetadata<'_> {
    pub fn read(&self, path: &Path, game: &str, op: &Op) -> Result<Metadata> {
        crate::plugin_inventory::cached_metadata(self.library, self.reader, path, game, op)
    }
}

fn truth(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
        Value::Number(v) => v.as_f64().is_some_and(|v| v != 0.),
    }
}

fn header_flag(plugin: &Plugin, flag: &str) -> bool {
    plugin
        .header
        .as_ref()
        .is_some_and(|header| truth(&header["flags"][flag]))
}

pub fn plugin_name(value: &str) -> Result<String> {
    let value = crate::fs::relative_path(value, false)?;
    if value.contains('/')
        || ![".esp", ".esm", ".esl"]
            .iter()
            .any(|suffix| fold(&value).ends_with(suffix))
    {
        return Err(Error::invalid(
            "Plugin names must be root-level ESP, ESM or ESL filenames.",
        ));
    }
    Ok(value)
}

pub fn is_light(plugin: &Plugin) -> bool {
    // Starfield's update flag stops the .esl extension from forcing the light flag.
    header_flag(plugin, "esl")
        || (fold(&plugin.name).ends_with(".esl") && !header_flag(plugin, "update"))
}

/// A Starfield medium plugin (`FD:xx`); the medium flag is ignored on a light plugin.
pub fn is_medium(plugin: &Plugin) -> bool {
    header_flag(plugin, "medium") && !is_light(plugin)
}

/// A Starfield blueprint master: the game loads these after every other plugin.
fn is_blueprint(plugin: &Plugin) -> bool {
    header_flag(plugin, "blueprint") && is_master(plugin)
}

pub fn is_master(plugin: &Plugin) -> bool {
    header_flag(plugin, "esm")
        || [".esm", ".esl"]
            .iter()
            .any(|suffix| fold(&plugin.name).ends_with(suffix))
}

/// The text of the profile file `name` (case-insensitive key), `""` when absent.
pub fn snapshot(files: &Value, name: &str) -> String {
    files
        .as_object()
        .into_iter()
        .flat_map(|v| v.iter())
        .find(|(key, _)| fold(key) == name)
        .and_then(|(_, v)| v.as_str())
        .unwrap_or("")
        .into()
}

/// `(name, active)` per line of a plugins.txt / loadorder.txt text.
pub fn lines(value: &str, stars: bool) -> Result<Vec<(String, bool)>> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in value.lines() {
        let raw = raw.trim().trim_start_matches('\u{feff}');
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let active = raw.starts_with('*');
        let name = plugin_name(if active { &raw[1..] } else { raw })?;
        if !seen.insert(fold(&name)) {
            return Err(Error::invalid(format!(
                "Duplicate plugin in local state: {name}"
            )));
        }
        result.push((name, !stars || active));
    }
    Ok(result)
}

pub fn locked_order(value: &str) -> Result<Vec<(String, usize)>> {
    if value.len() > 2 * 1024 * 1024 {
        return Err(Error::invalid(
            "Locked plugin order exceeds its 2 MiB limit.",
        ));
    }
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in value.lines() {
        let raw = raw.trim().trim_start_matches('\u{feff}');
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let fields = raw.split('|').collect::<Vec<_>>();
        if fields.len() != 2
            || fields[1].trim().is_empty()
            || !fields[1].trim().bytes().all(|v| v.is_ascii_digit())
        {
            return Err(Error::invalid(
                "Locked plugin order needs filename|nonnegative priority lines.",
            ));
        }
        let name = plugin_name(fields[0].trim())?;
        let position = fields[1].trim().parse::<usize>().unwrap_or(usize::MAX);
        if !seen.insert(fold(&name)) || position > 9999 {
            return Err(Error::invalid(
                "Locked plugin order contains a duplicate name or out-of-range priority.",
            ));
        }
        result.push((name, position));
        if result.len() > 10_000 {
            return Err(Error::invalid(
                "Locked plugin order exceeds its 10,000-name limit.",
            ));
        }
    }
    Ok(result)
}

fn index_limit(game: &str, light: bool, medium: bool) -> usize {
    match game {
        "fo4" | "skyrimse" => 254,
        // FE and FD are taken only while a light or medium plugin is active (libloadorder).
        "starfield" => 255 - usize::from(light) - usize::from(medium),
        _ => 255,
    }
}

/// Checks an order/activation/lock draft against the inventory; `None` keeps the current value.
pub fn review(
    catalog: &Arc<Catalog>,
    order: Option<&[String]>,
    enabled: Option<&[String]>,
    locked: Option<&[(String, usize)]>,
) -> Result<Review> {
    let plugins = &catalog.plugins;
    let by_name = plugins
        .iter()
        .map(|v| (fold(&v.name), v))
        .collect::<BTreeMap<_, _>>();
    let order = match order {
        None => plugins.iter().map(|v| v.name.clone()).collect(),
        Some(order) => order.to_vec(),
    };
    let order = order
        .iter()
        .map(|v| plugin_name(v))
        .collect::<Result<Vec<_>>>()?;
    let lowered = order.iter().map(|v| fold(v)).collect::<Vec<_>>();
    let names = lowered.iter().cloned().collect::<BTreeSet<_>>();
    if lowered.len() != names.len() || names != by_name.keys().cloned().collect() {
        return Err(Error::invalid(
            "Plugin order must contain every inventory name exactly once.",
        ));
    }
    let active = match enabled {
        None => plugins
            .iter()
            .filter(|v| v.enabled)
            .map(|v| fold(&v.name))
            .collect::<BTreeSet<_>>(),
        Some(enabled) => enabled.iter().map(|v| fold(v)).collect(),
    };
    if !active.is_subset(&names) {
        return Err(Error::invalid(
            "Activation contains a plugin outside this inventory.",
        ));
    }
    let positions = lowered
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), index))
        .collect::<BTreeMap<_, _>>();
    let primary = plugins
        .iter()
        .filter(|v| v.forced)
        .map(|v| fold(&v.name))
        .collect::<Vec<_>>();
    if !lowered.starts_with(&primary) || primary.iter().any(|v| !active.contains(v)) {
        return Err(Error::invalid(
            "Required game masters must stay active and first in their defined order.",
        ));
    }
    let raw = locked
        .unwrap_or(&catalog.locked)
        .iter()
        .map(|(name, position)| format!("{name}|{position}\n"))
        .collect::<String>();
    let locks = locked_order(&raw)?;
    let mut occupied = BTreeSet::new();
    for (name, position) in &locks {
        let key = fold(name);
        if primary.contains(&key) {
            return Err(Error::invalid(
                "Required game masters already have fixed positions and cannot be locked.",
            ));
        }
        if by_name.contains_key(&key)
            && (!occupied.insert(*position) || positions[&key] != *position)
        {
            return Err(Error::invalid(format!(
                "Locked plugin {name} must remain at priority {position}. Unlock it to change its position."
            )));
        }
    }
    let mut full = 0;
    let mut light = 0;
    let mut medium = 0;
    let mut warnings = Vec::new();
    let mut skipped = BTreeMap::new();
    let game = catalog.game.as_str();
    for name in &lowered {
        if !active.contains(name) {
            continue;
        }
        let plugin = by_name[name];
        let actual = &plugin.name;
        if plugin.path.is_empty() {
            // Its mod is disabled or absent: the game skips it, and keeping the entry restores it
            // when the mod comes back.
            continue;
        }
        if plugin.ghosted {
            return Err(Error::invalid(format!(
                "Active plugin is ghosted: {actual}. Unghost its owned file before activation."
            )));
        }
        let masters = plugin.masters.as_ref().filter(|_| plugin.header.is_some());
        let mut missing = None;
        for master in masters.into_iter().flatten() {
            let key = fold(&plugin_name(master)?);
            // Masters load first, so a skipped master is already in `skipped` and its dependents follow it.
            if !active.contains(&key)
                || skipped.contains_key(&key)
                || by_name.get(&key).is_none_or(|m| m.path.is_empty())
            {
                missing = Some(master);
                break;
            }
            if positions[&key] >= positions[name] {
                return Err(Error::invalid(format!(
                    "{master} must load before {actual}; dependency cycles are rejected."
                )));
            }
        }
        if let Some(master) = missing {
            let warning = format!("{actual} is left out of launches: its master {master} is missing or inactive.");
            warnings.push(warning.clone());
            skipped.insert(name.clone(), warning);
            continue;
        }
        if is_light(plugin) {
            light += 1;
        } else if game == "starfield" && is_medium(plugin) {
            medium += 1;
        } else {
            full += 1;
        }
        if masters.is_none() {
            warnings.push(format!(
                "{actual}: header could not be read; its masters are unknown and were not checked."
            ));
            continue;
        }
        if is_master(plugin) && !is_blueprint(plugin) {
            for preceding in &lowered[..positions[name]] {
                let other = by_name[preceding];
                if active.contains(preceding)
                    && !skipped.contains_key(preceding)
                    && other.header.as_ref().is_some_and(truth)
                    && !is_master(other)
                {
                    return Err(Error::invalid(
                        "Master plugins must load before regular plugins in this adapter.",
                    ));
                }
            }
        }
    }
    if full > index_limit(game, light > 0, medium > 0) || light > 4096 || medium > 256 {
        return Err(Error::invalid(
            "Plugin activation exceeds the adapter's full/medium/light index limits.",
        ));
    }
    if light > 0 && !LIGHT_GAMES.contains(&game) {
        return Err(Error::invalid(
            "This game adapter does not support light plugins.",
        ));
    }
    let fresh = warnings
        .into_iter()
        .filter(|w| !catalog.issues.contains(w))
        .collect::<Vec<_>>();
    let catalog = if fresh.is_empty() {
        catalog.clone()
    } else {
        let mut copy = (**catalog).clone();
        copy.issues.extend(fresh);
        Arc::new(copy)
    };
    Ok(Review {
        catalog,
        order,
        enabled: active,
        locked: locks,
        skipped,
    })
}

/// Load-order index label per folded plugin name: `00`.., `FE:000`.., an em dash for inactive, `Missing`
/// for an active plugin with no file (the game skips it), `?` unknown.
pub fn indices(
    catalog: &Catalog,
    order: &[String],
    enabled: &[String],
) -> Result<BTreeMap<String, String>> {
    let by_name = catalog
        .plugins
        .iter()
        .map(|v| (fold(&v.name), v))
        .collect::<BTreeMap<_, _>>();
    let missing = |key: &String| by_name.get(key).is_some_and(|p| p.path.is_empty());
    let active = enabled.iter().map(|v| fold(v)).filter(|v| !missing(v)).collect::<BTreeSet<_>>();
    let game = catalog.game.as_str();
    let known = active.iter().all(|v| by_name.get(v).is_some_and(|p| p.header.is_some()));
    let wanted = enabled.iter().map(|v| fold(v)).collect::<BTreeSet<_>>();
    let modern = LIGHT_GAMES.contains(&game);
    let starfield = game == "starfield";
    let kinds = |test: fn(&Plugin) -> bool| active.iter().any(|v| by_name.get(v).is_some_and(|p| test(p)));
    let limit = index_limit(game, kinds(is_light), starfield && kinds(is_medium));
    let mut result = BTreeMap::new();
    let mut full = 0;
    let mut light = 0;
    let mut medium = 0;
    for name in order {
        let key = fold(name);
        let plugin = || {
            by_name
                .get(&key)
                .ok_or_else(|| Error::invalid("Plugin inventory changed. Refresh plugins."))
        };
        let label = if wanted.contains(&key) && missing(&key) {
            "Missing".into()
        } else if !active.contains(&key) {
            "—".into()
        } else if !known {
            "?".into()
        } else if is_light(plugin()?) {
            let label = if modern && light < 4096 {
                format!("FE:{light:03X}")
            } else {
                "Invalid".into()
            };
            light += 1;
            label
        } else if starfield && is_medium(plugin()?) {
            let label = if medium < 256 {
                format!("FD:{medium:02X}")
            } else {
                "Invalid".into()
            };
            medium += 1;
            label
        } else {
            let label = if full < limit {
                format!("{full:02X}")
            } else {
                "Invalid".into()
            };
            full += 1;
            label
        };
        result.insert(key, label);
    }
    Ok(result)
}

fn validate_dependency_order(plugins: &[Plugin], order: &[String]) -> Result<()> {
    let positions = order
        .iter()
        .enumerate()
        .map(|(i, name)| (fold(name), i))
        .collect::<BTreeMap<_, _>>();
    let mut regular = None;
    let by_name = plugins
        .iter()
        .map(|p| (fold(&p.name), p))
        .collect::<BTreeMap<_, _>>();
    for name in order {
        let key = fold(name);
        let p = by_name
            .get(&key)
            .ok_or_else(|| Error::invalid("Plugin inventory changed. Refresh plugins."))?;
        if p.header.is_none() || p.path.is_empty() || p.ghosted {
            continue;
        }
        if !is_master(p) {
            regular = Some(name);
        } else if let Some(earlier) = regular.filter(|_| !is_blueprint(p)) {
            return Err(Error::invalid(format!(
                "Master {name} must load before regular plugin {earlier}."
            )));
        }
        for master in p.masters.iter().flatten() {
            if positions
                .get(&fold(master))
                .is_some_and(|position| *position >= positions[&key])
            {
                return Err(Error::invalid(format!(
                    "{name} depends on {master}, which must load first."
                )));
            }
        }
    }
    Ok(())
}

/// The library order: masters before dependents, game masters first, then library priority.
pub fn default_order(catalog: &Catalog) -> Result<Vec<String>> {
    let plugins = &catalog.plugins;
    if plugins
        .iter()
        .any(|p| !p.path.is_empty() && !p.ghosted && (p.header.is_none() || p.masters.is_none()))
    {
        return Err(Error::invalid(
            "Inspect plugin headers before arranging library order.",
        ));
    }
    let order = dependency_sort(plugins, |i, p| if p.forced { i as i64 } else { p.library_priority })?;
    validate_dependency_order(plugins, &order)?;
    for (name, position) in &catalog.locked {
        if let Some(found) = order.iter().position(|n| fold(n) == fold(name))
            && found != *position
        {
            return Err(Error::invalid(
                "Locked priorities conflict with library order. Clear draft locks first.",
            ));
        }
    }
    Ok(order)
}

/// `order` with the fewest changes that load every master above its dependents and above
/// regular plugins, game masters first.
pub fn repair_order(plugins: &[Plugin], order: &[String]) -> Result<Vec<String>> {
    let position = order
        .iter()
        .enumerate()
        .map(|(i, name)| (fold(name), i as i64))
        .collect::<BTreeMap<_, _>>();
    dependency_sort(plugins, |i, p| position.get(&fold(&p.name)).copied().unwrap_or(i as i64))
}

/// Stable topological sort: game masters, then masters, then regular plugins, each by `priority`,
/// with every plugin after the masters it names.
fn dependency_sort(plugins: &[Plugin], priority: impl Fn(usize, &Plugin) -> i64) -> Result<Vec<String>> {
    let names = plugins
        .iter()
        .enumerate()
        .map(|(i, p)| (fold(&p.name), i))
        .collect::<BTreeMap<_, _>>();
    let mut incoming = vec![0usize; plugins.len()];
    let mut children = vec![Vec::new(); plugins.len()];
    for (i, p) in plugins.iter().enumerate() {
        let masters = p
            .masters
            .iter()
            .flatten()
            .map(|m| fold(m))
            .collect::<BTreeSet<_>>();
        for master in masters {
            if let Some(&parent) = names.get(&master) {
                incoming[i] += 1;
                children[parent].push(i);
            }
        }
    }
    let rank = |i: usize| {
        let p = &plugins[i];
        (
            if p.forced {
                0
            } else if is_blueprint(p) {
                3
            } else if is_master(p) {
                1
            } else {
                2
            },
            priority(i, p),
            fold(&p.name),
            i,
        )
    };
    let mut ready = (0..plugins.len())
        .filter(|&i| incoming[i] == 0)
        .map(rank)
        .collect::<BTreeSet<_>>();
    let mut order = Vec::new();
    while let Some((_, _, _, i)) = ready.pop_first() {
        order.push(plugins[i].name.clone());
        for &child in &children[i] {
            incoming[child] -= 1;
            if incoming[child] == 0 {
                ready.insert(rank(child));
            }
        }
    }
    if order.len() != plugins.len() {
        return Err(Error::invalid(
            "Plugin dependencies contain a cycle; library order cannot be resolved.",
        ));
    }
    Ok(order)
}

/// Moves the selected plugins to `destination` among the unselected ones, around fixed slots.
pub fn move_plugins(
    catalog: &Catalog,
    order: &[String],
    selected: &[String],
    destination: i64,
    locks: &[(String, usize)],
) -> Result<Vec<String>> {
    let selected = selected.iter().cloned().collect::<BTreeSet<_>>();
    let moving = order
        .iter()
        .filter(|v| selected.contains(*v))
        .cloned()
        .collect::<Vec<_>>();
    if moving.is_empty() || moving.len() != selected.len() {
        return Err(Error::invalid(
            "Selected plugins changed; refresh this draft before moving them.",
        ));
    }
    let names = order
        .iter()
        .map(|v| (fold(v), v.clone()))
        .collect::<BTreeMap<_, _>>();
    let plugins = &catalog.plugins;
    let mut occupied = plugins
        .iter()
        .enumerate()
        .filter(|(_, v)| v.forced)
        .map(|(i, v)| (i, v.name.clone()))
        .collect::<BTreeMap<_, _>>();
    for (name, position) in locks {
        let key = fold(name);
        if !names.contains_key(&key) {
            continue;
        }
        if *position >= order.len() || occupied.contains_key(position) {
            return Err(Error::invalid(
                "Present plugin locks conflict or exceed this inventory. Review locks first.",
            ));
        }
        occupied.insert(*position, names[&key].clone());
    }
    let fixed = occupied.values().map(|v| fold(v)).collect::<BTreeSet<_>>();
    if moving.iter().any(|v| fixed.contains(&fold(v))) {
        return Err(Error::invalid(
            "Unlock selected priorities before moving them. Required game masters are fixed.",
        ));
    }
    let mut remaining = order
        .iter()
        .filter(|v| !selected.contains(*v))
        .cloned()
        .collect::<Vec<_>>();
    let mut destination = destination.max(0).min(remaining.len() as i64) as usize;
    let primary = plugins.iter().filter(|v| v.forced).count();
    if destination < primary {
        return Err(Error::invalid("Required game masters must remain first."));
    }
    if occupied.contains_key(&destination) {
        let first = order.iter().position(|v| selected.contains(v)).unwrap_or(0);
        let direction = if destination < first { -1 } else { 1 };
        let choices = (primary..order.len())
            .filter(|i| !occupied.contains_key(i))
            .collect::<Vec<_>>();
        let preferred = choices
            .iter()
            .copied()
            .filter(|i| (*i as i64 - destination as i64) * direction > 0)
            .collect::<Vec<_>>();
        destination = *(if preferred.is_empty() {
            &choices
        } else {
            &preferred
        })
        .iter()
        .min_by_key(|i| i.abs_diff(destination))
        .ok_or_else(|| Error::invalid("No movable plugin priority is available."))?;
    }
    let destination = destination.min(remaining.len());
    remaining.splice(destination..destination, moving);
    let mut free = remaining.into_iter().filter(|v| !fixed.contains(&fold(v)));
    let candidate: Vec<String> = (0..order.len())
        .map(|index| {
            occupied
                .get(&index)
                .cloned()
                .or_else(|| free.next())
                .ok_or_else(|| Error::invalid("Plugin priorities no longer match this inventory."))
        })
        .collect::<Result<_>>()?;
    // Masters the move put below a dependent (or below regular plugins) go back up.
    let candidate = repair_order(plugins, &candidate)?;
    if occupied.iter().any(|(index, name)| candidate[*index] != *name) {
        return Err(Error::invalid(
            "A locked priority is in the way of this plugin's masters. Unlock it to move here.",
        ));
    }
    validate_dependency_order(plugins, &candidate)?;
    Ok(candidate)
}
