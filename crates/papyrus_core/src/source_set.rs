//! The scripts of a source game, sorted into engine declarations and user scripts, for a cross-game port.

use std::collections::{HashMap, HashSet};

use crate::pex::PexFilePayload;

struct SourceScript {
    /// Lowercase name.
    key: String,
    name: String,
    /// Lowercase.
    parent: String,
    engine: bool,
    functions: Vec<String>,
    /// (name, type), lowercase.
    properties: Vec<(String, String)>,
}

/// Engine scripts (any native function, or only a declaration) are not ported; a port renames the user scripts into
/// a namespace.
pub struct SourceScripts {
    scripts: Vec<SourceScript>,
    pub user: HashSet<String>,
    prefix: String,
}

impl SourceScripts {
    pub fn new<'a>(pex: impl Iterator<Item = &'a PexFilePayload>, namespace: &str) -> Self {
        let scripts: Vec<SourceScript> = pex.filter_map(source_script).collect();
        let user = scripts.iter().filter(|s| !s.engine).map(|s| s.key.clone()).collect();
        SourceScripts { scripts, user, prefix: namespace.to_lowercase() }
    }

    pub fn namespaced(&self, key: &str) -> String {
        if self.user.contains(key) { format!("{}:{key}", self.prefix) } else { key.to_owned() }
    }

    /// Script → parent, lowercase, under the source and the namespaced names.
    pub fn parents(&self) -> HashMap<String, String> {
        self.scripts
            .iter()
            .filter(|s| !s.parent.is_empty())
            .flat_map(|s| [(s.key.clone(), s.parent.clone()), (self.namespaced(&s.key), self.namespaced(&s.parent))])
            .collect()
    }

    fn user_scripts(&self) -> impl Iterator<Item = &SourceScript> {
        self.scripts.iter().filter(|s| !s.engine)
    }

    /// (user script, function) pairs, lowercase, under both names.
    pub fn declared(&self) -> HashSet<(String, String)> {
        self.user_scripts()
            .flat_map(|s| s.functions.iter().flat_map(|f| [(s.key.clone(), f.clone()), (self.namespaced(&s.key), f.clone())]))
            .collect()
    }

    /// (user script, property) → type, lowercase, under both names.
    pub fn properties(&self) -> HashMap<(String, String), String> {
        self.user_scripts()
            .flat_map(|s| s.properties.iter().flat_map(|(p, ty)| [((s.key.clone(), p.clone()), ty.clone()), ((self.namespaced(&s.key), p.clone()), ty.clone())]))
            .collect()
    }

    /// Lowercase name → name of every engine script.
    pub fn engine(&self) -> impl Iterator<Item = (&str, &str)> {
        self.scripts.iter().filter(|s| s.engine).map(|s| (s.key.as_str(), s.name.as_str()))
    }
}

fn source_script(pex: &PexFilePayload) -> Option<SourceScript> {
    let object = pex.objects.first()?;
    let functions = || object.states.iter().flat_map(|s| &s.functions);
    // Engine form types without functions are `Native Hidden` declarations; an empty user script only inherits.
    let hidden = pex.user_flags.iter().any(|f| f.name.eq_ignore_ascii_case("hidden") && f.index < 32 && object.user_flags & (1 << f.index) != 0);
    let engine = functions().any(|f| f.is_native)
        || (hidden && !object.name.contains(':') && functions().next().is_none() && object.properties.is_empty() && object.variables.is_empty());
    Some(SourceScript {
        key: object.name.to_lowercase(),
        name: object.name.clone(),
        parent: object.parent.to_lowercase(),
        engine,
        functions: functions().map(|f| f.name.to_lowercase()).collect(),
        properties: object.properties.iter().map(|p| (p.name.to_lowercase(), p.ty.to_lowercase())).collect(),
    })
}
