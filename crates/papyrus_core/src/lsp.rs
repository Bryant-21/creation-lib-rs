//! Editor features over the parser and script database: completion items,
//! go-to-definition and hover. Positions are 0-based (line, column in characters).

use crate::ast::{Pos, ScriptNode, Stmt};
use crate::script_db::{DbEvent, DbFunction, DbProperty, ScriptDB};

/// What completion and definition need from a script database.
pub trait ScriptLookup {
    fn script_exists(&self, name: &str) -> bool;
    fn get_all_members(&self, name: &str) -> (Vec<DbFunction>, Vec<DbProperty>, Vec<DbEvent>);
    fn search_scripts(&self, prefix: &str) -> Vec<String>;
    fn get_script_path(&self, name: &str) -> Option<String>;
    fn get_source(&self, name: &str) -> Option<String>;
}

impl ScriptLookup for ScriptDB {
    fn script_exists(&self, name: &str) -> bool {
        ScriptDB::script_exists(self, name)
    }
    fn get_all_members(&self, name: &str) -> (Vec<DbFunction>, Vec<DbProperty>, Vec<DbEvent>) {
        ScriptDB::get_all_members(self, name)
    }
    fn search_scripts(&self, prefix: &str) -> Vec<String> {
        ScriptDB::search_scripts(self, prefix)
    }
    fn get_script_path(&self, name: &str) -> Option<String> {
        ScriptDB::get_script_path(self, name)
    }
    fn get_source(&self, name: &str) -> Option<String> {
        ScriptDB::get_source(self, name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Function,
    Property,
    Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionResult {
    /// Absolute path of the `.psc`; empty when the definition is in the open buffer.
    pub path: String,
    pub line: usize,
}

/// Parse for editor use: empty text has no AST; parse errors keep whatever AST recovered.
pub fn parse_ast(text: &str) -> Option<ScriptNode> {
    if text.trim().is_empty() {
        return None;
    }
    crate::parser::parse_script(text).ast
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn line_chars(text: &str, line: usize) -> Option<Vec<char>> {
    text.split('\n').nth(line).map(|l| l.chars().collect())
}

fn word_start(chars: &[char], mut pos: usize) -> usize {
    while pos > 0 && is_word(chars[pos - 1]) {
        pos -= 1;
    }
    pos
}

fn word_end(chars: &[char], mut pos: usize) -> usize {
    while pos < chars.len() && is_word(chars[pos]) {
        pos += 1;
    }
    pos
}

/// Cursor after `receiver.member`: returns `(receiver, member)`, member empty right after the dot.
fn find_dot_context(text: &str, line: usize, col: usize) -> Option<(String, String)> {
    let chars = line_chars(text, line)?;
    let pos = col.min(chars.len());
    let start = word_start(&chars, pos);
    let member: String = chars[start..pos].iter().collect();
    let receiver = receiver_before(&chars, start)?;
    Some((receiver, member))
}

/// The word before the `.` that precedes `member_start` (spaces allowed between).
fn receiver_before(chars: &[char], member_start: usize) -> Option<String> {
    let mut dot = member_start.checked_sub(1)?;
    while chars[dot] == ' ' {
        dot = dot.checked_sub(1)?;
    }
    if chars[dot] != '.' {
        return None;
    }
    let recv_start = word_start(chars, dot);
    (recv_start < dot).then(|| chars[recv_start..dot].iter().collect())
}

fn infer_receiver_type(ast: &ScriptNode, receiver: &str, db: &dyn ScriptLookup) -> Option<String> {
    let lower = receiver.to_lowercase();
    match lower.as_str() {
        "self" => return Some(ast.name.clone()),
        "parent" => return ast.parent.clone(),
        _ => {}
    }
    if let Some(p) = ast.properties.iter().find(|p| p.name.to_lowercase() == lower) {
        return Some(p.ty.clone());
    }
    if let Some(v) = ast.variables.iter().find(|v| v.name.to_lowercase() == lower) {
        return Some(v.ty.clone());
    }
    db.script_exists(receiver).then(|| receiver.to_string())
}

pub fn get_completions(text: &str, line: usize, col: usize, db: &dyn ScriptLookup) -> Vec<CompletionItem> {
    let mut items = Vec::new();

    if let Some((receiver, _member)) = find_dot_context(text, line, col) {
        // An incomplete `x.` rarely parses; retry without the cursor line.
        let ast = parse_ast(text).or_else(|| {
            let kept: Vec<&str> = text.split('\n').enumerate().filter(|(i, _)| *i != line).map(|(_, l)| l).collect();
            parse_ast(&kept.join("\n"))
        });
        if let Some(ty) = ast.as_ref().and_then(|a| infer_receiver_type(a, &receiver, db)) {
            let (functions, properties, events) = db.get_all_members(&ty);
            for f in functions {
                items.push(CompletionItem {
                    detail: format!("{} {}({})", f.return_type, f.name, f.params),
                    label: f.name,
                    kind: CompletionKind::Function,
                });
            }
            for p in properties {
                items.push(CompletionItem {
                    detail: format!("{} {}", p.ty, p.name),
                    label: p.name,
                    kind: CompletionKind::Property,
                });
            }
            for e in events {
                items.push(CompletionItem {
                    detail: format!("Event {}({})", e.name, e.params),
                    label: e.name,
                    kind: CompletionKind::Function,
                });
            }
            if !items.is_empty() {
                return items;
            }
        }
    }

    let prefix: String = line_chars(text, line)
        .map(|chars| {
            let pos = col.min(chars.len());
            chars[word_start(&chars, pos)..pos].iter().collect::<String>().to_lowercase()
        })
        .unwrap_or_default();

    if let Some(ast) = parse_ast(text) {
        for p in ast.properties.iter().filter(|p| p.name.to_lowercase().starts_with(&prefix)) {
            items.push(CompletionItem {
                label: p.name.clone(),
                kind: CompletionKind::Property,
                detail: format!("{} Property", p.ty),
            });
        }
        for v in ast.variables.iter().filter(|v| v.name.to_lowercase().starts_with(&prefix)) {
            items.push(CompletionItem { label: v.name.clone(), kind: CompletionKind::Type, detail: v.ty.clone() });
        }
        for f in ast.functions.iter().filter(|f| f.name.to_lowercase().starts_with(&prefix)) {
            let params: Vec<String> = f.params.iter().map(|p| format!("{} {}", p.ty, p.name)).collect();
            let mut detail = format!("({})", params.join(", "));
            if f.return_type != "None" {
                detail.push_str(&format!(" -> {}", f.return_type));
            }
            items.push(CompletionItem { label: f.name.clone(), kind: CompletionKind::Function, detail });
        }
    }

    let script = |label: String| CompletionItem { label, kind: CompletionKind::Type, detail: "Script".into() };
    if prefix.chars().count() >= 2 {
        items.extend(db.search_scripts(&prefix).into_iter().map(script));
    } else if prefix.is_empty() {
        for name in ["Game", "Debug", "Utility", "Math", "Actor", "ObjectReference", "Form"] {
            items.push(script(name.to_string()));
        }
    }

    if items.is_empty() {
        items.extend(db.search_scripts("").into_iter().take(20).map(script));
    }
    items
}

fn lower_chars(s: &str) -> Vec<char> {
    s.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

/// Does `line` declare `name` with `keyword` (`\bkeyword\s+name\b`, case-insensitive)?
/// Without a keyword it is a plain whole-word mention (`\bname\b`).
fn declares(line: &str, keyword: Option<&str>, name: &str) -> bool {
    let chars = lower_chars(line);
    let name = lower_chars(name);
    let keyword = keyword.map(lower_chars);
    let boundary_before = |i: usize| i == 0 || !is_word(chars[i - 1]);
    let name_at = |j: usize| {
        chars.get(j..j + name.len()) == Some(&name[..])
            && boundary_before(j)
            && chars.get(j + name.len()).is_none_or(|c| !is_word(*c))
    };
    (0..chars.len()).any(|i| match &keyword {
        None => name_at(i),
        Some(kw) => {
            if chars.get(i..i + kw.len()) != Some(&kw[..]) || !boundary_before(i) {
                return false;
            }
            let mut j = i + kw.len();
            let ws_start = j;
            while chars.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            j > ws_start && name_at(j)
        }
    })
}

fn first_line_declaring(source: &str, keyword: Option<&str>, name: &str) -> Option<usize> {
    source.split('\n').position(|l| declares(l, keyword, name))
}

/// Line of a function/event/property definition in `source`; 0 when absent.
fn find_definition_in_source(source: &str, symbol: &str) -> usize {
    source
        .split('\n')
        .position(|l| ["function", "event", "property"].iter().any(|kw| declares(l, Some(kw), symbol)))
        .unwrap_or(0)
}

fn search_local_definition(ast: &ScriptNode, text: &str, word_lower: &str) -> Option<usize> {
    let names = ast
        .functions
        .iter()
        .map(|f| (&f.name, Some("function")))
        .chain(ast.events.iter().map(|e| (&e.name, Some("event"))))
        .chain(ast.properties.iter().map(|p| (&p.name, Some("property"))))
        .chain(ast.variables.iter().map(|v| (&v.name, None)))
        .chain(ast.states.iter().map(|s| (&s.name, Some("state"))));
    for (name, keyword) in names {
        if name.to_lowercase() == word_lower {
            if let Some(line) = first_line_declaring(text, keyword, name) {
                return Some(line);
            }
        }
    }
    None
}

pub fn get_definition(text: &str, line: usize, col: usize, db: &dyn ScriptLookup) -> Option<DefinitionResult> {
    let chars = line_chars(text, line);
    let word = chars.as_ref().filter(|c| col <= c.len()).and_then(|c| {
        let (s, e) = (word_start(c, col), word_end(c, col));
        (s < e).then(|| c[s..e].iter().collect::<String>())
    })?;
    let ast = parse_ast(text);

    if let Some(ast) = &ast {
        if let Some(local) = search_local_definition(ast, text, &word.to_lowercase()) {
            return Some(DefinitionResult { path: String::new(), line: local });
        }
    }

    if let Some(path) = db.get_script_path(&word).filter(|p| source_vfs::exists(&std::path::Path::new(p))) {
        return Some(DefinitionResult { path, line: 0 });
    }

    let chars = chars?;
    let pos = col.min(chars.len());
    let receiver = receiver_before(&chars, word_start(&chars, pos))?;
    let receiver_type = infer_receiver_type(ast.as_ref()?, &receiver, db)?;
    let path = db.get_script_path(&receiver_type).filter(|p| source_vfs::exists(&std::path::Path::new(p)))?;
    let line = db.get_source(&receiver_type).map_or(0, |src| find_definition_in_source(&src, &word));
    Some(DefinitionResult { path, line })
}

fn hover_markdown(signature: String, doc: &str, script: &str) -> String {
    let mut md = format!("```papyrus\n{signature}\n```");
    if !doc.trim().is_empty() {
        md.push_str(&format!("\n{}", doc.trim()));
    }
    md + &format!("\nDeclared in {script}")
}

fn params_text(params: &[crate::ast::Parameter]) -> String {
    crate::script_db::render_params(params)
}

struct Declared<'a> {
    ty: &'a str,
    name: &'a str,
    is_param: bool,
}

/// Locals declared at or before `line` (1-based) in the block that holds it, outermost first.
fn collect_visible_locals<'a>(stmts: &'a [Stmt], line: u32, out: &mut Vec<Declared<'a>>) {
    for stmt in stmts {
        match stmt {
            Stmt::LocalVarStmt { name, ty, pos, .. } if pos.line <= line => out.push(Declared { ty, name, is_param: false }),
            Stmt::IfStmt { body, elseif_clauses, else_body, pos, .. } if pos.line <= line && line <= pos.end_line => {
                let block = if else_body.first().is_some_and(|s| stmt_line(s) <= line) {
                    else_body
                } else if let Some(c) = elseif_clauses.iter().rev().find(|c| c.pos.line <= line) {
                    &c.body
                } else {
                    body
                };
                collect_visible_locals(block, line, out);
            }
            Stmt::WhileStmt { body, pos, .. } if pos.line <= line && line <= pos.end_line => collect_visible_locals(body, line, out),
            Stmt::GuardStmt { body, else_body, pos, .. } if pos.line <= line && line <= pos.end_line => {
                let block = if else_body.first().is_some_and(|s| stmt_line(s) <= line) { else_body } else { body };
                collect_visible_locals(block, line, out);
            }
            _ => {}
        }
    }
}

fn stmt_line(stmt: &Stmt) -> u32 {
    match stmt {
        Stmt::ExprStmt { pos, .. }
        | Stmt::AssignStmt { pos, .. }
        | Stmt::ReturnStmt { pos, .. }
        | Stmt::IfStmt { pos, .. }
        | Stmt::WhileStmt { pos, .. }
        | Stmt::GuardStmt { pos, .. }
        | Stmt::LocalVarStmt { pos, .. } => pos.line,
    }
}

/// Hover for a parameter or local of the function/event whose body holds `line` (0-based); the latest declaration wins.
fn hover_local(ast: &ScriptNode, line: usize, word: &str) -> Option<String> {
    let line = line as u32 + 1;
    type Member<'a> = (&'a str, &'a [crate::ast::Parameter], &'a [Stmt], Pos);
    fn of_fn(f: &crate::ast::FunctionDef) -> Member<'_> {
        (&f.name, &f.params, &f.body, f.pos)
    }
    fn of_event(e: &crate::ast::EventDef) -> Member<'_> {
        (&e.name, &e.params, &e.body, e.pos)
    }
    let in_properties = ast.properties.iter().flat_map(|p| p.getter.iter().chain(p.setter.iter()));
    let in_states = ast.states.iter().flat_map(|s| s.functions.iter());
    let members: Vec<Member> = ast
        .functions
        .iter()
        .chain(in_properties)
        .chain(in_states)
        .map(of_fn)
        .chain(ast.events.iter().chain(ast.states.iter().flat_map(|s| s.events.iter())).map(of_event))
        .collect();
    let (owner, params, body, _) = members.into_iter().find(|m| m.3.line <= line && line <= m.3.end_line)?;
    let mut visible: Vec<Declared> = params.iter().map(|p| Declared { ty: &p.ty, name: &p.name, is_param: true }).collect();
    collect_visible_locals(body, line, &mut visible);
    let d = visible.iter().rev().find(|d| d.name.eq_ignore_ascii_case(word))?;
    let kind = if d.is_param { "Parameter" } else { "Local variable" };
    Some(format!("```papyrus
{} {}
```
{kind} of {owner}", d.ty, d.name))
}

fn function_signature(f: &crate::ast::FunctionDef) -> String {
    let ret = if f.return_type.is_empty() || f.return_type.eq_ignore_ascii_case("none") { String::new() } else { format!("{} ", f.return_type) };
    let global = if f.is_global { " Global" } else { "" };
    let native = if f.is_native { " Native" } else { "" };
    format!("{ret}Function {}({}){global}{native}", f.name, params_text(&f.params))
}

/// Hover for a symbol declared in `ast` itself (state members included).
fn hover_in_script(ast: &ScriptNode, word: &str) -> Option<String> {
    let is = |name: &str| name.eq_ignore_ascii_case(word);
    let script = ast.name.as_str();
    let state_functions = ast.states.iter().flat_map(|s| &s.functions);
    if let Some(f) = ast.functions.iter().chain(state_functions).find(|f| is(&f.name)) {
        return Some(hover_markdown(function_signature(f), &f.docstring, script));
    }
    if let Some(e) = ast.events.iter().chain(ast.states.iter().flat_map(|s| &s.events)).find(|e| is(&e.name)) {
        let native = if e.is_native { " Native" } else { "" };
        return Some(hover_markdown(format!("Event {}({}){native}", e.name, params_text(&e.params)), &e.docstring, script));
    }
    if let Some(p) = ast.properties.iter().find(|p| is(&p.name)) {
        let flags: String = p.flags.iter().map(|f| format!(" {f}")).collect();
        return Some(hover_markdown(format!("{} Property {}{flags}", p.ty, p.name), &p.docstring, script));
    }
    if let Some(v) = ast.variables.iter().find(|v| is(&v.name)) {
        return Some(hover_markdown(format!("{} {}", v.ty, v.name), "", script));
    }
    let s = ast.states.iter().find(|s| is(&s.name))?;
    Some(hover_markdown(format!("{}State {}", if s.is_auto { "Auto " } else { "" }, s.name), "", script))
}

fn script_source(name: &str, db: &dyn ScriptLookup) -> Option<String> {
    db.get_source(name).or_else(|| db.get_script_path(name).and_then(|p| source_vfs::read_to_string(p).ok()))
}

/// Walks `script` and its parents for `word`; falls back to the DB signature when no source parses.
fn hover_in_chain(script: &str, word: &str, db: &dyn ScriptLookup) -> Option<String> {
    let mut name = script.to_string();
    for _ in 0..32 {
        let Some(ast) = script_source(&name, db).and_then(|s| parse_ast(&s)) else { break };
        if let Some(md) = hover_in_script(&ast, word) {
            return Some(md);
        }
        match ast.parent {
            Some(parent) => name = parent,
            None => return None,
        }
    }
    let (functions, properties, events) = db.get_all_members(script);
    let signature = functions
        .into_iter()
        .find(|f| f.name.eq_ignore_ascii_case(word))
        .map(|f| format!("{} Function {}({})", f.return_type, f.name, f.params))
        .or_else(|| properties.into_iter().find(|p| p.name.eq_ignore_ascii_case(word)).map(|p| format!("{} Property {}", p.ty, p.name)))
        .or_else(|| events.into_iter().find(|e| e.name.eq_ignore_ascii_case(word)).map(|e| format!("Event {}({})", e.name, e.params)))?;
    Some(format!("```papyrus\n{signature}\n```\nMember of {script}"))
}

/// Markdown hover for the word at `(line, col)`: a ```papyrus block with the declaration, the doc
/// comment, and the script that declares it. `ast` is the buffer's (possibly error-recovered) parse.
pub fn get_hover(text: &str, line: usize, col: usize, ast: Option<&ScriptNode>, db: &dyn ScriptLookup) -> Option<String> {
    let chars = line_chars(text, line)?;
    let col = col.min(chars.len());
    let (start, end) = (word_start(&chars, col), word_end(&chars, col));
    if start == end || chars[start].is_numeric() {
        return None;
    }
    let word: String = chars[start..end].iter().collect();

    if let Some(receiver) = receiver_before(&chars, start) {
        let ty = match ast {
            Some(ast) => infer_receiver_type(ast, &receiver, db),
            None => db.script_exists(&receiver).then_some(receiver),
        }?;
        return hover_in_chain(&ty, &word, db);
    }
    if let Some(md) = ast.and_then(|a| hover_local(a, line, &word)) {
        return Some(md);
    }
    if let Some(md) = ast.and_then(|a| hover_in_script(a, &word)) {
        return Some(md);
    }
    let is_self = ast.is_some_and(|a| a.name.eq_ignore_ascii_case(&word));
    if is_self || db.script_exists(&word) {
        let source = if is_self { Some(text.to_string()) } else { script_source(&word, db) };
        let parsed = source.map(|s| crate::parser::parse_script(&s));
        let header = parsed.as_ref().and_then(|p| p.ast.as_ref());
        let extends = header.and_then(|h| h.parent.as_ref()).map(|p| format!(" extends {p}")).unwrap_or_default();
        let name = header.map_or(word.as_str(), |h| h.name.as_str());
        let mut md = format!("```papyrus\nScriptname {name}{extends}\n```");
        let doc = parsed.as_ref().map_or("", |p| p.script_docstring.trim());
        if !doc.is_empty() {
            md.push_str(&format!("\n{doc}"));
        }
        return Some(md);
    }
    hover_in_chain(ast?.parent.as_deref()?, &word, db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MockDb {
        scripts: HashMap<String, (Option<String>, String)>,
        actor_members: bool,
    }

    impl ScriptLookup for MockDb {
        fn script_exists(&self, name: &str) -> bool {
            self.scripts.contains_key(&name.to_lowercase())
        }
        fn get_all_members(&self, name: &str) -> (Vec<DbFunction>, Vec<DbProperty>, Vec<DbEvent>) {
            if self.actor_members && name.eq_ignore_ascii_case("actor") {
                (
                    vec![DbFunction {
                        return_type: "Float".into(),
                        name: "GetActorValue".into(),
                        params: "ActorValue akValue".into(),
                    }],
                    vec![DbProperty { ty: "Race".into(), name: "Race".into() }],
                    vec![],
                )
            } else {
                Default::default()
            }
        }
        fn search_scripts(&self, prefix: &str) -> Vec<String> {
            ["Actor", "ActorBase", "Game", "ObjectReference"]
                .iter()
                .filter(|s| s.to_lowercase().starts_with(&prefix.to_lowercase()))
                .map(|s| s.to_string())
                .collect()
        }
        fn get_script_path(&self, name: &str) -> Option<String> {
            self.scripts.get(&name.to_lowercase()).and_then(|s| s.0.clone())
        }
        fn get_source(&self, name: &str) -> Option<String> {
            self.scripts.get(&name.to_lowercase()).map(|s| s.1.clone())
        }
    }

    fn completion_db() -> MockDb {
        let mut db = MockDb { actor_members: true, ..Default::default() };
        for n in ["actor", "game", "objectreference"] {
            db.scripts.insert(n.into(), (None, String::new()));
        }
        db
    }

    fn labels(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn dot_completion_returns_members() {
        let items = get_completions("ScriptName TestScript\nActor akActor\nakActor.", 2, 8, &completion_db());
        assert!(labels(&items).contains(&"GetActorValue"));
        assert!(labels(&items).contains(&"Race"));
        assert_eq!(items[0].detail, "Float GetActorValue(ActorValue akValue)");
    }

    #[test]
    fn definition_finds_local_function_line_and_member_in_receiver_source() {
        let text = "ScriptName T\n\nFunction Foo()\nEndFunction\n";
        let got = get_definition(text, 2, 10, &MockDb::default()).unwrap();
        assert_eq!(got, DefinitionResult { path: String::new(), line: 2 });

        let dir = tempfile::tempdir().unwrap();
        let psc = dir.path().join("Other.psc");
        let src = "ScriptName Other\n\nFunction Bar()\nEndFunction\n";
        std::fs::write(&psc, src).unwrap();
        let mut db = MockDb::default();
        db.scripts.insert("other".into(), (Some(psc.display().to_string()), src.into()));
        let text = "ScriptName T\nOther Property o Auto\nFunction F()\no.Bar()\nEndFunction\n";
        let got = get_definition(text, 3, 3, &db).unwrap();
        assert_eq!(got.line, 2);
        assert_eq!(got.path, psc.display().to_string());
    }

    fn hover(text: &str, line: usize, col: usize, db: &dyn ScriptLookup) -> Option<String> {
        get_hover(text, line, col, parse_ast(text).as_ref(), db)
    }

    const LOCALS: &str = "ScriptName T
Int x
Function Foo(Int amount, Bool b = false)
Float x = 1.0
x = amount
If b
String inner = \"a\"
inner = \"b\"
Else
Int other = 2
other = 3
EndIf
inner = \"c\"
EndFunction
";

    #[test]
    fn hover_resolves_params_and_locals_with_shadowing() {
        let db = MockDb::default();
        let p = hover(LOCALS, 4, 6, &db).unwrap();
        assert!(p.contains("Int amount") && p.contains("Parameter of Foo"), "{p}");
        let local = hover(LOCALS, 4, 0, &db).unwrap();
        assert!(local.contains("Float x") && local.contains("Local variable of Foo"), "{local}");
        let script_level = hover("ScriptName T
Int x
Function Foo()
EndFunction
Function Bar()
x = 1
EndFunction
", 5, 0, &db).unwrap();
        assert!(script_level.contains("Int x") && script_level.contains("Declared in T"), "{script_level}");
        let before_decl = hover(LOCALS, 2, 0, &db);
        assert!(before_decl.is_none_or(|m| !m.contains("Local variable")));
    }

    #[test]
    fn hover_locals_follow_nested_block_scope() {
        let db = MockDb::default();
        assert!(hover(LOCALS, 7, 0, &db).unwrap().contains("String inner"));
        assert!(hover(LOCALS, 10, 0, &db).unwrap().contains("Int other"));
        assert!(hover(LOCALS, 12, 0, &db).is_none(), "inner is out of scope after EndIf");
        assert!(hover(LOCALS, 7, 0, &db).is_some() && hover(LOCALS, 10, 1, &db).is_some());
    }
}
