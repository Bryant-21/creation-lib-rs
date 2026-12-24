//! Handle-based document state for the LSP: a static `OnceLock<Mutex<HashMap<u64, Session>>>` plus an atomic id
//! allocator. Each session owns its document text (a `ropey::Rope` for cheap edits) and caches the parsed AST and
//! diagnostics so an unchanged buffer isn't re-parsed. Public methods take `&self`, so concurrent LSP requests are
//! safe.

use crate::ast::ScriptNode;
use crate::parser::{ParseError, parse_script};
use crate::resolver::{Diagnostic, resolve};
use crate::script_db::ScriptDB;
use ropey::Rope;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static DB_POOL: OnceLock<Mutex<HashMap<u64, Arc<ScriptDB>>>> = OnceLock::new();
static NEXT_DB_ID: AtomicU64 = AtomicU64::new(1);

fn db_pool() -> &'static Mutex<HashMap<u64, Arc<ScriptDB>>> {
    DB_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn db_open(source_dirs: &[String]) -> u64 {
    let id = NEXT_DB_ID.fetch_add(1, Ordering::Relaxed);
    let db = Arc::new(ScriptDB::new(source_dirs));
    db_pool().lock().unwrap().insert(id, db);
    id
}

pub fn db_close(id: u64) -> bool {
    db_pool().lock().unwrap().remove(&id).is_some()
}

pub fn db_get(id: u64) -> Option<Arc<ScriptDB>> {
    db_pool().lock().unwrap().get(&id).cloned()
}

static SESSION_POOL: OnceLock<Mutex<HashMap<u64, Arc<Mutex<Session>>>>> = OnceLock::new();
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn session_pool() -> &'static Mutex<HashMap<u64, Arc<Mutex<Session>>>> {
    SESSION_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Default)]
struct CachedAnalysis {
    ast: Option<ScriptNode>,
    parse_errors: Vec<ParseError>,
    diagnostics: Vec<Diagnostic>,
    /// Bumped each time the rope changes; cache is valid when it matches.
    text_revision: u64,
}

pub struct Session {
    pub uri: String,
    pub rope: Rope,
    pub db_id: Option<u64>,
    revision: u64,
    cached: CachedAnalysis,
}

impl Session {
    fn new(uri: String, text: String, db_id: Option<u64>) -> Self {
        Self {
            uri,
            rope: Rope::from_str(&text),
            db_id,
            revision: 1,
            cached: CachedAnalysis::default(),
        }
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn ensure_analyzed(&mut self) {
        if self.cached.text_revision == self.revision && self.cached.ast.is_some() {
            return;
        }
        let text = self.rope.to_string();
        let result = parse_script(&text);
        let diagnostics = match (&result.ast, self.db_id) {
            (Some(ast), Some(db_id)) => match db_get(db_id) {
                Some(db) => resolve(ast, &db),
                None => Vec::new(),
            },
            (Some(ast), None) => {
                // Run resolver with empty DB so we still get extends/import
                // unknown-symbol diagnostics for user scripts that haven't been
                // indexed yet.
                let db = ScriptDB::empty();
                resolve(ast, &db)
            }
            _ => Vec::new(),
        };
        self.cached = CachedAnalysis {
            ast: result.ast,
            parse_errors: result.errors,
            diagnostics,
            text_revision: self.revision,
        };
    }
}

pub fn session_open(uri: String, text: String, db_id: Option<u64>) -> u64 {
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let s = Arc::new(Mutex::new(Session::new(uri, text, db_id)));
    session_pool().lock().unwrap().insert(id, s);
    id
}

pub fn session_close(id: u64) -> bool {
    session_pool().lock().unwrap().remove(&id).is_some()
}

pub fn session_get(id: u64) -> Option<Arc<Mutex<Session>>> {
    session_pool().lock().unwrap().get(&id).cloned()
}

pub fn session_replace_text(id: u64, text: String) -> bool {
    let Some(s) = session_get(id) else {
        return false;
    };
    let mut s = s.lock().unwrap();
    s.rope = Rope::from_str(&text);
    s.invalidate();
    true
}

pub fn session_diagnostics(id: u64) -> Option<Vec<Diagnostic>> {
    let s = session_get(id)?;
    let mut s = s.lock().unwrap();
    s.ensure_analyzed();
    let mut all: Vec<Diagnostic> = s
        .cached
        .parse_errors
        .iter()
        .map(|e| Diagnostic {
            line: e.line,
            col: e.col,
            end_line: e.line,
            end_col: e.col,
            message: e.message.clone(),
            severity: crate::resolver::DiagnosticSeverity::Error,
        })
        .collect();
    all.extend(s.cached.diagnostics.clone());
    Some(all)
}

pub fn session_ast(id: u64) -> Option<ScriptNode> {
    let s = session_get(id)?;
    let mut s = s.lock().unwrap();
    s.ensure_analyzed();
    s.cached.ast.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_text_invalidates_cache() {
        let sid = session_open(
            "file:///x.psc".into(),
            "ScriptName Foo extends Bad\n".into(),
            None,
        );
        let d1 = session_diagnostics(sid).unwrap();
        assert!(d1.iter().any(|d| d.message.contains("Bad")));
        session_replace_text(sid, "ScriptName Foo\n".into());
        let d2 = session_diagnostics(sid).unwrap();
        assert!(d2.iter().all(|d| !d.message.contains("Bad")));
        session_close(sid);
    }
}
