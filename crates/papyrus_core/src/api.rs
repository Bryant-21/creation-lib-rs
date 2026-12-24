//! Entry points for parse, validate, PEX parse/decompile/write/compile, header emit, script DB and sessions. Results
//! that callers read as JSON stay JSON strings; Rust callers can use the typed modules directly.

use crate::emitter;
use crate::parser;
use crate::resolver;
use crate::session;
use serde_json::json;

pub fn parse_text(text: &str) -> String {
    let r = parser::parse_script(text);
    json!({
        "ast": r.ast,
        "errors": r.errors.iter().map(|e| json!({
            "line": e.line,
            "col": e.col,
            "message": e.message,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}

pub fn validate_filename(path: &str, script_name: &str) -> String {
    match parser::validate_filename(path, script_name) {
        Some(e) => json!({
            "line": e.line,
            "col": e.col,
            "message": e.message,
        })
        .to_string(),
        None => "null".to_string(),
    }
}

/// Renders a serialized AST (the JSON shape `parse_text` produces) back to Papyrus source.
pub fn emit_script_json(ast_json: &str) -> Result<String, String> {
    match serde_json::from_str::<crate::ast::ScriptNode>(ast_json) {
        Ok(ast) => Ok(emitter::emit_script(&ast)),
        Err(e) => Err(format!("invalid script AST JSON: {e}")),
    }
}

pub fn parse_pex_bytes(data: &[u8]) -> Result<String, String> {
    match crate::pex::parse_pex_bytes(data) {
        Ok(payload) => serde_json::to_string(&payload)
            .map_err(|e| format!("failed to encode PEX JSON: {e}")),
        Err(e) => Err(e),
    }
}

pub fn parse_pex_file(path: &str) -> Result<String, String> {
    match crate::pex::parse_pex_file(path) {
        Ok(payload) => serde_json::to_string(&payload)
            .map_err(|e| format!("failed to encode PEX JSON: {e}")),
        Err(e) => Err(e),
    }
}

pub fn decompile_pex_json(payload_json: &str, options_json: &str) -> Result<String, String> {
    let payload = serde_json::from_str(payload_json)
        .map_err(|e| format!("invalid PEX payload JSON: {e}"))?;
    let options = serde_json::from_str(options_json)
        .map_err(|e| format!("invalid decompiler options JSON: {e}"))?;
    let ast = crate::decompiler::decompile(&payload, &options)?;
    serde_json::to_string(&ast).map_err(|e| e.to_string())
}

pub fn decompile_pex_type_names(payload_json: &str) -> Result<Vec<String>, String> {
    let payload = serde_json::from_str(payload_json)
        .map_err(|e| format!("invalid PEX payload JSON: {e}"))?;
    Ok(crate::decompiler::type_names(&payload))
}

#[derive(serde::Deserialize)]
struct FunctionDecompileRequest {
    function: crate::pex::PexFunctionPayload,
    auto_vars: std::collections::HashMap<String, String>,
    type_aliases: std::collections::HashMap<String, String>,
    emit_locals: bool,
    external_types: std::collections::HashMap<String, String>,
    fo4_api_compat: bool,
}

pub fn decompile_function_json(request_json: &str) -> Result<String, String> {
    let request: FunctionDecompileRequest = serde_json::from_str(request_json)
        .map_err(|e| format!("invalid function decompiler request: {e}"))?;
    let body = crate::decompiler::decompile_function(
        &request.function,
        &request.auto_vars,
        &|ty| {
            request
                .type_aliases
                .get(ty)
                .cloned()
                .unwrap_or_else(|| ty.to_owned())
        },
        request.emit_locals,
        &request.external_types,
        request.fo4_api_compat,
    )?;
    serde_json::to_string(&body).map_err(|e| e.to_string())
}

pub fn write_pex_bytes(payload_json: &str) -> Result<Vec<u8>, String> {
    let payload: crate::pex::PexFilePayload = serde_json::from_str(payload_json)
        .map_err(|e| format!("invalid PEX payload JSON: {e}"))?;
    crate::pex_writer::write_pex_bytes(&payload)
}

/// Compile Papyrus source to `.pex` bytes with header identity fields zeroed.
/// Returns `(meta_json, pex_bytes_or_none)` where `meta_json` carries
/// `{"ok", "diagnostics"}`; raw bytes are returned out-of-band (no base64).
pub fn compile_source(
    text: &str,
    imports: &[String],
    game: &str,
    flags: Option<&str>,
    source_path: Option<&str>,
) -> Result<(String, Option<Vec<u8>>), String> {
    let g = match game {
        "fo4" => crate::profile::Game::Fo4,
        "skyrimse" => crate::profile::Game::SkyrimSe,
        "starfield" => crate::profile::Game::Starfield,
        other => return Err(format!("unknown game {other}")),
    };
    let r = crate::compiler::compile_source_with_path(text, imports, g, flags, source_path);
    let meta = json!({ "ok": r.ok, "diagnostics": r.diagnostics }).to_string();
    Ok((meta, r.pex_bytes))
}

pub fn db_open(source_dirs: Option<&[String]>) -> u64 {
    session::db_open(source_dirs.unwrap_or_default())
}

pub fn db_close(db_id: u64) -> bool {
    session::db_close(db_id)
}

pub fn db_add_source_dir(db_id: u64, path: &str) -> bool {
    match session::db_get(db_id) {
        Some(db) => {
            db.add_source_dir(path);
            true
        }
        None => false,
    }
}

pub fn db_script_exists(db_id: u64, name: &str) -> bool {
    match session::db_get(db_id) {
        Some(db) => db.script_exists(name),
        None => false,
    }
}

pub fn db_get_hierarchy(db_id: u64, name: &str) -> String {
    let chain = match session::db_get(db_id) {
        Some(db) => db.get_hierarchy(name),
        None => Vec::new(),
    };
    json!(chain).to_string()
}

pub fn db_register_ast_json(db_id: u64, ast_json: &str) -> Result<bool, String> {
    match serde_json::from_str::<crate::ast::ScriptNode>(ast_json) {
        Ok(ast) => match session::db_get(db_id) {
            Some(db) => {
                db.register_ast(&ast);
                Ok(true)
            }
            None => Ok(false),
        },
        Err(e) => Err(format!("invalid script AST JSON: {e}")),
    }
}

pub fn db_get_extends(db_id: u64, name: &str) -> Option<String> {
    session::db_get(db_id).and_then(|db| db.get_extends(name))
}

pub fn db_get_functions(db_id: u64, name: &str) -> String {
    let funcs = match session::db_get(db_id) {
        Some(db) => db.get_functions(name),
        None => Vec::new(),
    };
    let payload: Vec<_> = funcs
        .into_iter()
        .map(|f| json!({"return_type": f.return_type, "name": f.name, "params": f.params}))
        .collect();
    json!(payload).to_string()
}

pub fn db_get_events(db_id: u64, name: &str) -> String {
    let events = match session::db_get(db_id) {
        Some(db) => db.get_events(name),
        None => Vec::new(),
    };
    let payload: Vec<_> = events
        .into_iter()
        .map(|e| json!({"name": e.name, "params": e.params}))
        .collect();
    json!(payload).to_string()
}

pub fn db_get_properties(db_id: u64, name: &str) -> String {
    let props = match session::db_get(db_id) {
        Some(db) => db.get_properties(name),
        None => Vec::new(),
    };
    let payload: Vec<_> = props
        .into_iter()
        .map(|p| json!({"type": p.ty, "name": p.name}))
        .collect();
    json!(payload).to_string()
}

pub fn db_has_function(db_id: u64, script_name: &str, func_name: &str) -> bool {
    match session::db_get(db_id) {
        Some(db) => db.has_function(script_name, func_name),
        None => false,
    }
}

pub fn db_has_event(db_id: u64, script_name: &str, event_name: &str) -> bool {
    match session::db_get(db_id) {
        Some(db) => db.has_event(script_name, event_name),
        None => false,
    }
}

pub fn db_has_property(db_id: u64, script_name: &str, prop_name: &str) -> bool {
    match session::db_get(db_id) {
        Some(db) => db.has_property(script_name, prop_name),
        None => false,
    }
}

pub fn db_get_function_return_type(db_id: u64, script_name: &str, func_name: &str) -> Option<String> {
    session::db_get(db_id).and_then(|db| db.get_function_return_type(script_name, func_name))
}

pub fn db_get_script_path(db_id: u64, name: &str) -> Option<String> {
    session::db_get(db_id).and_then(|db| db.get_script_path(name))
}

pub fn db_get_source(db_id: u64, name: &str) -> Option<String> {
    session::db_get(db_id).and_then(|db| db.get_source(name))
}

pub fn db_search_scripts(db_id: u64, prefix: &str) -> String {
    let names = match session::db_get(db_id) {
        Some(db) => db.search_scripts(prefix),
        None => Vec::new(),
    };
    json!(names).to_string()
}

pub fn db_get_all_members(db_id: u64, name: &str) -> String {
    let (functions, properties, events) = match session::db_get(db_id) {
        Some(db) => db.get_all_members(name),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    let f_json: Vec<_> = functions
        .into_iter()
        .map(|f| json!({"return_type": f.return_type, "name": f.name, "params": f.params}))
        .collect();
    let p_json: Vec<_> = properties
        .into_iter()
        .map(|p| json!({"type": p.ty, "name": p.name}))
        .collect();
    let e_json: Vec<_> = events
        .into_iter()
        .map(|e| json!({"name": e.name, "params": e.params}))
        .collect();
    json!({"functions": f_json, "properties": p_json, "events": e_json}).to_string()
}

/// Run the resolver on a serialized AST against a DB handle. Returns a JSON
/// list of diagnostics (same shape as `session_diagnostics`).
pub fn resolve_ast(ast_json: &str, db_id: Option<u64>) -> Result<String, String> {
    match serde_json::from_str::<crate::ast::ScriptNode>(ast_json) {
        Ok(ast) => {
            let diags = match db_id.and_then(session::db_get) {
                Some(db) => resolver::resolve(&ast, &db),
                None => resolver::resolve(&ast, &crate::script_db::ScriptDB::empty()),
            };
            Ok(json!(diags).to_string())
        }
        Err(e) => Err(format!("invalid script AST JSON: {e}")),
    }
}

pub fn emit_pex_header(object_json: &str, manifest_json: &str) -> Result<String, String> {
    let object = serde_json::from_str(object_json).map_err(|e| e.to_string())?;
    let manifest = serde_json::from_str(manifest_json).map_err(|e| e.to_string())?;
    Ok(crate::headers::emit_header_object(&object, &manifest))
}

pub fn emit_pex_file_headers(path: &str, manifest_json: &str) -> Result<Vec<(String, String)>, String> {
    let manifest = serde_json::from_str(manifest_json).map_err(|e| e.to_string())?;
    crate::headers::emit_headers_for_file(std::path::Path::new(path), &manifest)
}
