//! Script symbol lookups over `.psc` source directories (base game and user scripts), parsed on demand.

use crate::parser::parse_script;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Default)]
pub struct DbFunction {
    pub return_type: String,
    pub name: String,
    pub params: String,
}

#[derive(Debug, Clone, Default)]
pub struct DbEvent {
    pub name: String,
    pub params: String,
}

#[derive(Debug, Clone, Default)]
pub struct DbProperty {
    pub ty: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
struct DiskScript {
    name: String,
    extends: Option<String>,
    functions: Vec<DbFunction>,
    properties: Vec<DbProperty>,
    events: Vec<DbEvent>,
    #[allow(dead_code)]
    path: Option<PathBuf>,
}

pub struct ScriptDB {
    source_dirs: Mutex<Vec<PathBuf>>,
    disk_cache: Mutex<HashMap<String, Option<DiskScript>>>,
    script_names: Mutex<Option<Vec<String>>>,
}

impl ScriptDB {
    /// Earlier dirs win when two hold a script of the same name.
    pub fn new(source_dirs: &[String]) -> Self {
        Self {
            source_dirs: Mutex::new(source_dirs.iter().map(PathBuf::from).collect()),
            disk_cache: Mutex::new(HashMap::new()),
            script_names: Mutex::new(None),
        }
    }

    pub fn empty() -> Self {
        Self::new(&[])
    }

    pub fn add_source_dir(&self, path: &str) {
        let p = PathBuf::from(path);
        let mut dirs = self.source_dirs.lock().unwrap();
        if !dirs.iter().any(|d| d == &p) {
            dirs.push(p);
            *self.script_names.lock().unwrap() = None;
        }
    }

    /// Registers a live AST (e.g. an open editor buffer not yet saved or indexed) as a disk-script fallback.
    pub fn register_ast(&self, ast: &crate::ast::ScriptNode) {
        let name_lower = ast.name.to_ascii_lowercase();
        let mut funcs: Vec<DbFunction> = ast
            .functions
            .iter()
            .map(|f| DbFunction {
                return_type: f.return_type.clone(),
                name: f.name.clone(),
                params: render_params(&f.params),
            })
            .collect();
        for state in &ast.states {
            for f in &state.functions {
                funcs.push(DbFunction {
                    return_type: f.return_type.clone(),
                    name: f.name.clone(),
                    params: render_params(&f.params),
                });
            }
        }
        let disk = DiskScript {
            name: ast.name.clone(),
            extends: ast.parent.clone(),
            functions: funcs,
            properties: ast
                .properties
                .iter()
                .map(|p| DbProperty {
                    ty: p.ty.clone(),
                    name: p.name.clone(),
                })
                .collect(),
            events: ast
                .events
                .iter()
                .map(|e| DbEvent {
                    name: e.name.clone(),
                    params: render_params(&e.params),
                })
                .collect(),
            path: None,
        };
        self.disk_cache
            .lock()
            .unwrap()
            .insert(name_lower, Some(disk));
    }

    fn find_on_disk(&self, name: &str) -> Option<DiskScript> {
        let key = name.to_ascii_lowercase();
        {
            let cache = self.disk_cache.lock().unwrap();
            if let Some(entry) = cache.get(&key) {
                return entry.clone();
            }
        }
        let rel = name.replace(':', std::path::MAIN_SEPARATOR_STR);
        let rel_path = PathBuf::from(format!("{rel}.psc"));
        let dirs = self.source_dirs.lock().unwrap().clone();
        for dir in dirs {
            let full = dir.join(&rel_path);
            if source_vfs::is_file(&full) {
                let disk = parse_to_disk_script(&full);
                if let Some(ref d) = disk {
                    self.disk_cache
                        .lock()
                        .unwrap()
                        .insert(key.clone(), Some(d.clone()));
                    return Some(d.clone());
                }
            }
        }
        self.disk_cache.lock().unwrap().insert(key, None);
        None
    }

    pub fn script_exists(&self, name: &str) -> bool {
        self.find_on_disk(name).is_some()
    }

    pub fn get_extends(&self, name: &str) -> Option<String> {
        self.find_on_disk(name).and_then(|d| d.extends)
    }

    pub fn get_functions(&self, name: &str) -> Vec<DbFunction> {
        self.find_on_disk(name)
            .map(|d| d.functions)
            .unwrap_or_default()
    }

    pub fn get_events(&self, name: &str) -> Vec<DbEvent> {
        self.find_on_disk(name)
            .map(|d| d.events)
            .unwrap_or_default()
    }

    pub fn get_properties(&self, name: &str) -> Vec<DbProperty> {
        self.find_on_disk(name)
            .map(|d| d.properties)
            .unwrap_or_default()
    }

    pub fn get_hierarchy(&self, name: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = name.to_owned();
        let mut seen: HashSet<String> = HashSet::new();
        for _ in 0..20 {
            let lower = current.to_ascii_lowercase();
            if !seen.insert(lower) {
                break;
            }
            if let Some(disk) = self.find_on_disk(&current) {
                chain.push(disk.name.clone());
                match disk.extends {
                    Some(e) => current = e,
                    None => break,
                }
                continue;
            }
            break;
        }
        chain
    }

    pub fn has_function(&self, script_name: &str, func_name: &str) -> bool {
        for ancestor in self.get_hierarchy(script_name) {
            for f in self.get_functions(&ancestor) {
                if f.name.eq_ignore_ascii_case(func_name) {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_event(&self, script_name: &str, event_name: &str) -> bool {
        for ancestor in self.get_hierarchy(script_name) {
            for e in self.get_events(&ancestor) {
                if e.name.eq_ignore_ascii_case(event_name) {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_property(&self, script_name: &str, prop_name: &str) -> bool {
        for ancestor in self.get_hierarchy(script_name) {
            for p in self.get_properties(&ancestor) {
                if p.name.eq_ignore_ascii_case(prop_name) {
                    return true;
                }
            }
        }
        false
    }

    pub fn get_function_return_type(&self, script_name: &str, func_name: &str) -> Option<String> {
        for ancestor in self.get_hierarchy(script_name) {
            for f in self.get_functions(&ancestor) {
                if f.name.eq_ignore_ascii_case(func_name) {
                    return Some(f.return_type);
                }
            }
        }
        None
    }

    pub fn get_script_path(&self, name: &str) -> Option<String> {
        self.find_on_disk(name)
            .and_then(|d| d.path.as_ref().map(|p| p.to_string_lossy().into_owned()))
    }

    pub fn get_source(&self, name: &str) -> Option<String> {
        self.get_script_path(name).and_then(|p| source_vfs::read_to_string(p).ok())
    }

    /// Up to 50 script names starting with `prefix` (case-insensitive), sorted.
    pub fn search_scripts(&self, prefix: &str) -> Vec<String> {
        let mut names = self.script_names.lock().unwrap();
        let names = names.get_or_insert_with(|| list_script_names(&self.source_dirs.lock().unwrap()));
        let prefix = prefix.to_ascii_lowercase();
        names.iter().filter(|n| n.to_ascii_lowercase().starts_with(&prefix)).take(50).cloned().collect()
    }

    pub fn get_all_members(&self, name: &str) -> (Vec<DbFunction>, Vec<DbProperty>, Vec<DbEvent>) {
        let mut functions: Vec<DbFunction> = Vec::new();
        let mut properties: Vec<DbProperty> = Vec::new();
        let mut events: Vec<DbEvent> = Vec::new();
        let mut seen_funcs: HashSet<String> = HashSet::new();
        let mut seen_props: HashSet<String> = HashSet::new();
        let mut seen_events: HashSet<String> = HashSet::new();
        for ancestor in self.get_hierarchy(name) {
            for f in self.get_functions(&ancestor) {
                let key = f.name.to_ascii_lowercase();
                if seen_funcs.insert(key) {
                    functions.push(f);
                }
            }
            for p in self.get_properties(&ancestor) {
                let key = p.name.to_ascii_lowercase();
                if seen_props.insert(key) {
                    properties.push(p);
                }
            }
            for e in self.get_events(&ancestor) {
                let key = e.name.to_ascii_lowercase();
                if seen_events.insert(key) {
                    events.push(e);
                }
            }
        }
        (functions, properties, events)
    }
}

/// `Int a = 5, Bool b = false`; defaults are literals (or `None`), anything else is omitted.
pub(crate) fn render_params(ps: &[crate::ast::Parameter]) -> String {
    use crate::ast::{Expr, LiteralValue};
    fn literal(e: &Expr) -> Option<String> {
        match e {
            Expr::LiteralExpr { value, .. } => Some(match value {
                LiteralValue::Null => "None".into(),
                LiteralValue::Bool(b) => b.to_string(),
                LiteralValue::Int(i) => i.to_string(),
                LiteralValue::Float(f) => format!("{f:?}"),
                LiteralValue::Str(s) => format!("\"{s}\""),
            }),
            Expr::UnaryExpr { op, operand, .. } => Some(format!("{op}{}", literal(operand)?)),
            _ => None,
        }
    }
    ps.iter()
        .map(|p| match p.default.as_ref().and_then(literal) {
            Some(d) => format!("{} {} = {d}", p.ty, p.name),
            None => format!("{} {}", p.ty, p.name),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `Name` / `Namespace:Name` of every `.psc` under `dirs`, first dir winning on duplicates.
fn list_script_names(dirs: &[PathBuf]) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_dir() {
                walk(root, &path, seen, out);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("psc"))
                && let Ok(rel) = path.with_extension("").strip_prefix(root)
            {
                let name = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join(":");
                if seen.insert(name.to_ascii_lowercase()) {
                    out.push(name);
                }
            }
        }
    }
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    for dir in dirs {
        walk(dir, dir, &mut seen, &mut out);
    }
    out.sort_by_key(|n| n.to_ascii_lowercase());
    out
}

fn parse_to_disk_script(path: &Path) -> Option<DiskScript> {
    let text = source_vfs::read_to_string(path).ok()?;
    let result = parse_script(&text);
    let ast = result.ast?;
    let mut funcs: Vec<DbFunction> = ast
        .functions
        .iter()
        .map(|f| DbFunction {
            return_type: f.return_type.clone(),
            name: f.name.clone(),
            params: render_params(&f.params),
        })
        .collect();
    for state in &ast.states {
        for f in &state.functions {
            funcs.push(DbFunction {
                return_type: f.return_type.clone(),
                name: f.name.clone(),
                params: render_params(&f.params),
            });
        }
    }
    Some(DiskScript {
        name: ast.name.clone(),
        extends: ast.parent.clone(),
        functions: funcs,
        properties: ast
            .properties
            .iter()
            .map(|p| DbProperty {
                ty: p.ty.clone(),
                name: p.name.clone(),
            })
            .collect(),
        events: ast
            .events
            .iter()
            .map(|e| DbEvent {
                name: e.name.clone(),
                params: render_params(&e.params),
            })
            .collect(),
        path: Some(path.to_path_buf()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_dirs_resolve_scripts_and_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Ns")).unwrap();
        std::fs::write(dir.path().join("Base1.psc"), "ScriptName Base1\nFunction F()\nEndFunction\n").unwrap();
        std::fs::write(dir.path().join("Ns/Child.psc"), "ScriptName Ns:Child extends Base1\n").unwrap();
        let db = ScriptDB::new(&[dir.path().to_string_lossy().into_owned()]);
        assert_eq!(db.get_hierarchy("ns:child"), ["Ns:Child", "Base1"]);
        assert!(db.has_function("Ns:Child", "f"));
        assert!(db.get_source("Base1").is_some_and(|s| s.starts_with("ScriptName Base1")));
        assert_eq!(db.search_scripts("b"), ["Base1"]);
        assert_eq!(db.search_scripts(""), ["Base1", "Ns:Child"]);
    }
}
