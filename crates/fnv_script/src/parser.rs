use crate::ast::*;
use crate::error::FnvScriptError;
use crate::lexer::{Token, TokenKind, tokenize};

const VAR_TYPES: &[&str] = &["int", "long", "short", "float", "ref", "reference", "string_var", "array_var"];

type Level = &'static [(&'static str, BinOp)];

/// `set`/`if`, loosest first. Geck.exe (FNV and FO3) and the TES4 engine share one operator table: `&&` 1, `||` 2,
/// comparisons 3, `+ -` 4, `* / %` 5, so `a || b && c` is `(a || b) && c` (SCDA of 16 vanilla FNV/FO3 blocks).
/// The vanilla compiler has no bitwise, shift or `^` operators; they sit where xNVSE puts them.
const GECK_LEVELS: &[Level] = &[
    &[("&&", BinOp::And)],
    &[("||", BinOp::Or)],
    &[("==", BinOp::Eq), ("!=", BinOp::Ne), ("<", BinOp::Lt), ("<=", BinOp::Le), (">", BinOp::Gt), (">=", BinOp::Ge)],
    &[("|", BinOp::BitOr)],
    &[("&", BinOp::BitAnd)],
    &[("<<", BinOp::Shl), (">>", BinOp::Shr)],
    &[("+", BinOp::Add), ("-", BinOp::Sub)],
    &[("*", BinOp::Mul), ("/", BinOp::Div), ("%", BinOp::Mod)],
    &[("^", BinOp::Pow)],
];

/// xNVSE's expression parser (`Let`, `eval`, `while`, `foreach`, `_Block` compiler override): `s_operators` in
/// ScriptUtils.cpp, `||` 5, `&&` 7, `== !=` 13, `< > <= >=` 15, `|` 16, `&` 17, `<< >>` 18, `+ -` 19, `* / %` 21, `^` 23.
const NVSE_LEVELS: &[Level] = &[
    &[("||", BinOp::Or)],
    &[("&&", BinOp::And)],
    &[("==", BinOp::Eq), ("!=", BinOp::Ne)],
    &[("<", BinOp::Lt), ("<=", BinOp::Le), (">", BinOp::Gt), (">=", BinOp::Ge)],
    &[("|", BinOp::BitOr)],
    &[("&", BinOp::BitAnd)],
    &[("<<", BinOp::Shl), (">>", BinOp::Shr)],
    &[("+", BinOp::Add), ("-", BinOp::Sub)],
    &[("*", BinOp::Mul), ("/", BinOp::Div), ("%", BinOp::Mod)],
    &[("^", BinOp::Pow)],
];

pub fn parse_script(src: &str) -> Result<Script, FnvScriptError> {
    let toks = tokenize(src)?;
    let mut parser = Parser { toks, pos: 0, event_variables: Vec::new(), paren_depth: 0, list_depth: 0, in_open_if_body: false, nvse: false };
    parser.skip_newlines();
    let name = parser.try_parse_script_name()?;
    let mut variables = Vec::new();
    let mut blocks = Vec::new();

    while !parser.is_eof() {
        parser.skip_newlines();
        if parser.is_eof() {
            break;
        }

        let start = parser.pos;

        if parser.peek_keyword_one_of(VAR_TYPES) {
            variables.push(parser.parse_var_decl()?);
        } else if parser.peek_keyword("Begin") {
            blocks.push(parser.parse_block()?);
        } else if parser.toks[parser.pos..].iter().take_while(|token| !matches!(token.kind, TokenKind::Newline)).all(|token| matches!(token.kind, TokenKind::Op(_))) {
            // An operator-only line outside a block (RedScript's `!!!!` banner) compiles to nothing.
            while parser.peek().is_some_and(|token| !matches!(token.kind, TokenKind::Newline)) {
                parser.bump();
            }
        } else {
            blocks.push(Block {
                event: "GameMode".into(),
                args: Vec::new(),
                statements: parser.parse_stmt_list_until(&["End"])?,
            });
        }
        parser.ensure_progress(start, "top-level declaration or block")?;
    }

    variables.extend(parser.event_variables);
    Ok(Script {
        name,
        variables,
        blocks,
        script_kind: ScriptKind::Unknown,
    })
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    paren_depth: usize,
    /// Inside `[..]`, `{..}` or `f(a, b)`, where commas separate items rather than command arguments.
    list_depth: usize,
    /// Parsing an If's then or ElseIf body, where a nested If's EndIf may be followed by that If's own ElseIf.
    in_open_if_body: bool,
    event_variables: Vec<VarDecl>,
    /// Compiling with xNVSE's expression parser and operator precedence instead of the GECK's.
    nvse: bool,
}

impl Parser {
    fn ensure_progress(&self, start: usize, context: &str) -> Result<(), FnvScriptError> {
        if self.pos > start {
            return Ok(());
        }
        let token = self.peek();
        Err(FnvScriptError::Parse {
            line: token.map_or(1, |token| token.line),
            col: token.map_or(1, |token| token.col),
            msg: format!("parser made no forward progress while parsing {context}"),
        })
    }

    fn nvse_scope<T>(&mut self, parse: fn(&mut Self) -> Result<T, FnvScriptError>) -> Result<T, FnvScriptError> {
        let outer = std::mem::replace(&mut self.nvse, true);
        let parsed = parse(self);
        self.nvse = outer;
        parsed
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let token = self.toks.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Newline)) {
            self.pos += 1;
        }
    }

    fn peek_keyword(&self, kw: &str) -> bool {
        matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Keyword(k)) if k.eq_ignore_ascii_case(kw))
    }

    fn peek_keyword_one_of(&self, kws: &[&str]) -> bool {
        kws.iter().any(|kw| self.peek_keyword(kw))
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<(), FnvScriptError> {
        let token = self
            .bump()
            .ok_or_else(|| self.eof_err(format!("expected '{kw}'")))?;
        if let TokenKind::Keyword(found) = &token.kind
            && found.eq_ignore_ascii_case(kw)
        {
            return Ok(());
        }
        Err(FnvScriptError::Parse {
            line: token.line,
            col: token.col,
            msg: format!("expected '{kw}', got {:?}", token.kind),
        })
    }

    fn eof_err(&self, msg: String) -> FnvScriptError {
        match self.toks.last() {
            Some(token) => FnvScriptError::Parse {
                line: token.line,
                col: token.col,
                msg,
            },
            None => FnvScriptError::Parse {
                line: 1,
                col: 1,
                msg,
            },
        }
    }

    fn try_parse_script_name(&mut self) -> Result<Option<String>, FnvScriptError> {
        if !(self.peek_keyword("ScriptName") || self.peek_keyword("scn")) {
            return Ok(None);
        }

        self.bump();
        let token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected script name".into()))?;
        let name = match token.kind {
            TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
            _ => {
                return Err(FnvScriptError::Parse {
                    line: token.line,
                    col: token.col,
                    msg: "expected script name".into(),
                });
            }
        };
        // The GECK ignores the rest of the line (`scn 188tradingpostbehavior Script`).
        while self.peek().is_some_and(|token| !matches!(token.kind, TokenKind::Newline)) {
            self.bump();
        }
        Ok(Some(name))
    }

    fn parse_var_decl(&mut self) -> Result<VarDecl, FnvScriptError> {
        let token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected var type".into()))?;
        let ty = match &token.kind {
            TokenKind::Keyword(k) => match k.to_ascii_lowercase().as_str() {
                "int" => VarType::Int,
                "long" => VarType::Long,
                "short" => VarType::Short,
                "float" => VarType::Float,
                "ref" | "reference" => VarType::Ref,
                "string_var" => VarType::StringVar,
                "array_var" => VarType::ArrayVar,
                other => {
                    return Err(FnvScriptError::Parse {
                        line: token.line,
                        col: token.col,
                        msg: format!("unknown var type {other}"),
                    });
                }
            },
            _ => unreachable!(),
        };
        let name_token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected var name".into()))?;
        let name = match name_token.kind {
            TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
            _ => {
                return Err(FnvScriptError::Parse {
                    line: name_token.line,
                    col: name_token.col,
                    msg: "expected var name".into(),
                });
            }
        };
        let initial = if self.peek_keyword("to") || self.peek_op(":=") || self.peek_op("=") {
            self.bump();
            Some(self.nvse_scope(Self::parse_expr)?)
        } else {
            None
        };
        // The GECK compiler ignores the rest of a declaration line (`short MS03a 0`, `short x // note`), except in a
        // `{int a, float b}` parameter list.
        while self.list_depth == 0 && self.peek().is_some_and(|token| !matches!(token.kind, TokenKind::Newline)) {
            self.bump();
        }
        Ok(VarDecl { name, ty, initial })
    }

    fn parse_block(&mut self) -> Result<Block, FnvScriptError> {
        self.expect_keyword("Begin")?;
        let event_token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected event".into()))?;
        let event = match event_token.kind {
            TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
            _ => {
                return Err(FnvScriptError::Parse {
                    line: event_token.line,
                    col: event_token.col,
                    msg: "expected event name".into(),
                });
            }
        };

        // xNVSE compiler override: `Begin _GameMode` compiles the block's set/if with xNVSE's expression parser.
        let outer_nvse = std::mem::replace(&mut self.nvse, event.starts_with('_'));
        let parsed = self.parse_block_body();
        self.nvse = outer_nvse;
        let (args, statements) = parsed?;
        self.expect_keyword("End")?;
        // TES4 accepts `End GameMode`, repeating the block name.
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(name) | TokenKind::Keyword(name)) if name.eq_ignore_ascii_case(&event)) {
            self.bump();
        }

        Ok(Block {
            event,
            args,
            statements,
        })
    }

    fn parse_block_body(&mut self) -> Result<(Vec<Expr>, Vec<Stmt>), FnvScriptError> {
        let mut args = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.kind, TokenKind::Newline) {
                break;
            }
            // TES4 accepts a comma between block arguments (`Begin OnAlarm 3, player`).
            if matches!(token.kind, TokenKind::Punct(',')) {
                self.bump();
                continue;
            }
            let start = self.pos;
            args.push(self.parse_expr()?);
            self.ensure_progress(start, "event argument")?;
        }
        self.skip_newlines();
        Ok((args, self.parse_stmt_list_until(&["End"])?))
    }

    fn parse_stmt_list_until(&mut self, terminators: &[&str]) -> Result<Vec<Stmt>, FnvScriptError> {
        let mut statements = Vec::new();
        loop {
            self.skip_newlines();
            if self.is_eof() {
                break;
            }
            if terminators.iter().any(|term| self.peek_keyword(term)) {
                break;
            }
            // The TES4 compiler ignores an `endif` with no open `if` (CGWeaponScript).
            if terminators == ["End"] && self.peek_keyword("endif") {
                self.bump();
                continue;
            }
            if terminators == ["End"] && self.peek_keyword_one_of(&["elseif", "else"]) {
                self.parse_dangling_branches(&mut statements)?;
                continue;
            }
            let start = self.pos;
            if self.peek_keyword_one_of(VAR_TYPES) {
                let mut variable = self.parse_var_decl()?;
                // xNVSE `int x := expr` inside a block assigns when it runs; a literal stays the variable's start value too, and
                // is assigned again on every run.
                if let Some(value) = variable.initial.take_if(|value| !matches!(value, Expr::Int(_) | Expr::Float(_) | Expr::String(_))) {
                    statements.push(Stmt::Set { target: LValue::Var(variable.name.clone()), value });
                } else if let Some(value) = variable.initial.clone() {
                    statements.push(Stmt::Set { target: LValue::Var(variable.name.clone()), value });
                }
                self.event_variables.push(variable);
                self.ensure_progress(start, "event variable declaration")?;
                continue;
            }
            if self.peek_keyword("let") {
                self.bump();
                if self.peek_keyword_one_of(VAR_TYPES) {
                    let mut variable = self.parse_var_decl()?;
                    if let Some(value) = variable.initial.take() {
                        statements.push(Stmt::Set { target: LValue::Var(variable.name.clone()), value });
                    }
                    self.event_variables.push(variable);
                    continue;
                }
                if let [Token { kind: TokenKind::Ident(_), .. }, Token { kind: TokenKind::Punct('.'), .. }, Token { kind: TokenKind::Ident(_), .. }, next, ..] = &self.toks[self.pos..]
                    && !matches!(next.kind, TokenKind::Op(_) | TokenKind::Punct('['))
                {
                    statements.push(Stmt::Call(self.parse_call_stmt()?));
                    continue;
                }
                statements.push(self.nvse_scope(Self::parse_let)?);
                continue;
            }
            // xNVSE `x = value` / `x += value` / `Quest.x = value`: a `let` without the keyword.
            if let [Token { kind: TokenKind::Ident(_), .. }, Token { kind: TokenKind::Op(op), .. }, ..]
            | [Token { kind: TokenKind::Ident(_), .. }, Token { kind: TokenKind::Punct('.'), .. }, Token { kind: TokenKind::Ident(_), .. }, Token { kind: TokenKind::Op(op), .. }, ..] = &self.toks[self.pos..]
                && matches!(op.as_str(), "=" | ":=" | "+=" | "-=" | "*=" | "/=")
            {
                statements.push(self.nvse_scope(Self::parse_let)?);
                continue;
            }
            // xNVSE `testexpr(let x := y)` as a statement: the assignment runs; the discarded result only says
            // whether it raised an error, which Papyrus does not raise.
            if let [Token { kind: TokenKind::Ident(name), .. }, Token { kind: TokenKind::Punct('('), .. }, Token { kind: TokenKind::Keyword(let_kw), .. }, ..] = &self.toks[self.pos..]
                && name.eq_ignore_ascii_case("testexpr")
                && let_kw.eq_ignore_ascii_case("let")
            {
                self.pos += 3;
                statements.push(self.nvse_scope(Self::parse_let)?);
                self.expect_punct(')')?;
                continue;
            }
            if self.peek_keyword("while") {
                self.bump();
                let cond = self.nvse_scope(Self::parse_expr)?;
                self.skip_newlines();
                let body = self.parse_stmt_list_until(&["loop"])?;
                self.expect_keyword("loop")?;
                statements.push(Stmt::While { cond, body });
                continue;
            }
            if self.peek_keyword("foreach") {
                self.bump();
                // xNVSE `foreach array_var entry <- list` declares the loop variable; the list depth keeps the
                // declaration from swallowing the `<- list` that follows.
                if self.peek_keyword_one_of(VAR_TYPES) {
                    self.list_depth += 1;
                    let variable = self.parse_var_decl();
                    self.list_depth -= 1;
                    self.event_variables.push(variable?);
                    self.pos -= 1;
                }
                let LValue::Var(var) = self.parse_lvalue()? else {
                    return Err(self.eof_err("foreach needs a variable".into()));
                };
                self.expect_op("<-")?;
                let iterable = self.nvse_scope(Self::parse_expr)?;
                self.skip_newlines();
                let body = self.parse_stmt_list_until(&["loop"])?;
                self.expect_keyword("loop")?;
                statements.push(Stmt::ForEach { var, iterable, body });
                continue;
            }
            if self.peek_keyword("break") || self.peek_keyword("continue") {
                let token = self.bump();
                statements.push(if matches!(token.map(|token| token.kind), Some(TokenKind::Keyword(k)) if k == "break") { Stmt::Break } else { Stmt::Continue });
                continue;
            }
            if self.peek_keyword("eval") {
                self.bump();
                match self.nvse_scope(Self::parse_expr)? {
                    Expr::Call(call) => statements.push(Stmt::Call(call)),
                    Expr::Ident(name) => statements.push(Stmt::Call(FunctionCall { name, receiver: None, args: Vec::new() })),
                    _ => {}
                }
                continue;
            }
            if self.peek_keyword("Set") {
                statements.push(self.parse_set()?);
                self.ensure_progress(start, "set statement")?;
                continue;
            }
            if self.peek_keyword("if") {
                statements.push(self.parse_if()?);
                self.ensure_progress(start, "if statement")?;
                continue;
            }
            if self.peek_keyword("Return") {
                self.bump();
                statements.push(Stmt::Return);
                self.ensure_progress(start, "return statement")?;
                continue;
            }

            // `Ref.Set Var to Value` (MS14PowerArmorScript) sets the variable on that reference's script.
            if let [Token { kind: TokenKind::Ident(receiver), .. }, Token { kind: TokenKind::Punct('.'), .. }, Token { kind: TokenKind::Keyword(set), .. }, ..] = &self.toks[self.pos..]
                && set.eq_ignore_ascii_case("Set")
            {
                let receiver = Expr::Ident(receiver.clone());
                self.pos += 2;
                if let Stmt::Set { target: LValue::Var(name), value } = self.parse_set()? {
                    statements.push(Stmt::Set { target: LValue::Member { receiver, name }, value });
                    continue;
                }
                return Err(self.eof_err("expected a variable after Ref.Set".into()));
            }
            let call = self.parse_call_stmt()?;
            statements.push(Stmt::Call(call));
            self.ensure_progress(start, "call statement")?;
        }
        Ok(statements)
    }

    fn parse_set(&mut self) -> Result<Stmt, FnvScriptError> {
        self.expect_keyword("Set")?;
        let target = self.parse_lvalue()?;
        self.expect_keyword("to")?;
        let mut value = self.parse_expr()?;
        // `set x to Ref.PlaceAtMe Item 1`: the rest of the line is the command's arguments, whatever the command.
        if self.prefix_arg_starts_here() {
            let (name, receiver) = match value {
                Expr::Member { name, receiver } => (name, Some(receiver)),
                Expr::Ident(name) => (name, None),
                // `set x to 0 1`: the GECK compiled the line to postfix, so the last value is the one assigned.
                _ if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::IntLit(_) | TokenKind::FloatLit(_))) => {
                    return Ok(Stmt::Set { target, value: self.parse_expr()? });
                }
                other => return Ok(Stmt::Set { target, value: other }),
            };
            value = Expr::Call(FunctionCall { name, receiver, args: self.parse_statement_args()? });
        }
        Ok(Stmt::Set { target, value })
    }

    fn parse_if(&mut self) -> Result<Stmt, FnvScriptError> {
        let if_line = self.peek().map_or(1, |token| token.line);
        let if_col = self.peek().map_or(1, |token| token.col);
        self.expect_keyword("if")?;
        let enclosing_open = std::mem::replace(&mut self.in_open_if_body, true);
        let parsed = self.parse_if_rest(if_line, if_col, enclosing_open);
        self.in_open_if_body = enclosing_open;
        parsed
    }

    fn parse_if_rest(&mut self, if_line: usize, if_col: usize, enclosing_open: bool) -> Result<Stmt, FnvScriptError> {
        let cond = self.parse_condition()?;
        self.skip_newlines();
        let then_branch = self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
        let mut elif_branches = Vec::new();

        while self.peek_keyword("elseif") {
            self.bump();
            let elif_cond = self.parse_condition()?;
            self.skip_newlines();
            let body = self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
            elif_branches.push((elif_cond, body));
        }

        // `else ( Freed == 0 )` is a plain else in the compiled script (opcode 0x17, length 2), and the condition leaves no
        // reference to the names in it.
        let mut else_branch = if self.peek_keyword("else") {
            self.bump();
            self.skip_line();
            self.in_open_if_body = false;
            self.parse_stmt_list_until(&["elseif", "else", "endif"])?
        } else {
            Vec::new()
        };

        // The GECK runs one branch per If: an ElseIf or Else after the Else is unreachable.
        while self.peek_keyword_one_of(&["elseif", "else"]) {
            if self.peek_keyword("elseif") {
                self.bump();
                self.parse_expr()?;
            } else {
                self.bump();
                self.skip_line();
            }
            self.skip_newlines();
            self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
        }

        let mut endif_col = self.peek().map_or(1, |token| token.col);
        self.expect_keyword("endif").map_err(|error| match error {
            FnvScriptError::Parse { line, col, msg } => FnvScriptError::Parse {
                line,
                col,
                msg: format!("{msg} for if starting on line {if_line}"),
            },
            other => other,
        })?;

        // Inside an enclosing If's then or ElseIf body, an ElseIf after the EndIf is the enclosing If's, as the GECK's If
        // stack reads it.
        if elif_branches.is_empty() && else_branch.is_empty() && !enclosing_open {
            // Some GECK sources close an If right before a same-level ElseIf, sometimes several times in a row.
            loop {
                let checkpoint = self.pos;
                self.skip_newlines();
                // ...or an Else at the If's column after an EndIf indented as the body's; an Else level with both belongs to an
                // enclosing If.
                let stray_else = endif_col != if_col && self.peek_keyword_at_col("else", if_col);
                if !self.peek_keyword_at_either_col("elseif", if_col, endif_col) && !stray_else {
                    self.pos = checkpoint;
                    break;
                }
                while self.peek_keyword_at_either_col("elseif", if_col, endif_col) {
                    self.bump();
                    let elif_cond = self.parse_condition()?;
                    self.skip_newlines();
                    self.in_open_if_body = true;
                    let body = self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
                    elif_branches.push((elif_cond, body));
                }
                if self.peek_keyword_at_either_col("else", if_col, endif_col) {
                    self.bump();
                    self.skip_line();
                    self.in_open_if_body = false;
                    else_branch = self.parse_stmt_list_until(&["endif"])?;
                }
                endif_col = self.peek().map_or(1, |token| token.col);
                self.expect_keyword("endif")?;
                if !else_branch.is_empty() {
                    break;
                }
            }
        }

        Ok(Stmt::If {
            cond,
            then_branch,
            elif_branches,
            else_branch,
        })
    }

    /// A block-level ElseIf/Else after its If's EndIf. The GECK compiles it as written and the runtime's per-level branch
    /// flag outlives the EndIf, so it continues the block's last If chain; with no If before it, the chain starts at it.
    fn parse_dangling_branches(&mut self, statements: &mut Vec<Stmt>) -> Result<(), FnvScriptError> {
        let mut elif = Vec::new();
        while self.peek_keyword("elseif") {
            self.bump();
            let cond = self.parse_condition()?;
            self.skip_newlines();
            elif.push((cond, self.parse_stmt_list_until(&["elseif", "else", "endif"])?));
        }
        let mut otherwise = Vec::new();
        if self.peek_keyword("else") {
            self.bump();
            self.skip_line();
            otherwise = self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
        }
        while self.peek_keyword_one_of(&["elseif", "else"]) {
            self.bump();
            self.skip_line();
            self.parse_stmt_list_until(&["elseif", "else", "endif"])?;
        }
        self.expect_keyword("endif")?;
        let chain = statements.iter_mut().rev().find_map(|stmt| match stmt {
            Stmt::If { elif_branches, else_branch, .. } => Some((elif_branches, else_branch)),
            _ => None,
        });
        match chain {
            // An Else already ran a branch: what follows it never does.
            Some((_, else_branch)) if !else_branch.is_empty() => {}
            Some((elif_branches, else_branch)) => {
                elif_branches.extend(elif);
                *else_branch = otherwise;
            }
            None if elif.is_empty() => statements.extend(otherwise),
            None => {
                let (cond, then_branch) = elif.remove(0);
                statements.push(Stmt::If { cond, then_branch, elif_branches: elif, else_branch: otherwise });
            }
        }
        Ok(())
    }

    /// The GECK compiler ignores whatever follows `else` on its line: `else if x` is a plain `else`.
    fn skip_line(&mut self) {
        while self.peek().is_some_and(|token| !matches!(token.kind, TokenKind::Newline)) {
            self.bump();
        }
        self.skip_newlines();
    }

    fn parse_lvalue(&mut self) -> Result<LValue, FnvScriptError> {
        let token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected lvalue".into()))?;
        let name = match token.kind {
            TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
            _ => {
                return Err(FnvScriptError::Parse {
                    line: token.line,
                    col: token.col,
                    msg: "expected identifier".into(),
                });
            }
        };

        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct('.'))) {
            self.bump();
            let member_token = self
                .bump()
                .ok_or_else(|| self.eof_err("expected member".into()))?;
            let member = match member_token.kind {
                TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
                _ => {
                    return Err(FnvScriptError::Parse {
                        line: member_token.line,
                        col: member_token.col,
                        msg: "expected member".into(),
                    });
                }
            };
            return Ok(LValue::Member {
                receiver: Expr::Ident(name),
                name: member,
            });
        }

        let mut target = LValue::Var(name);
        while let Some(key) = self.parse_subscript()? {
            target = LValue::Index { base: lvalue_expr(target), key };
        }
        Ok(target)
    }

    fn parse_let(&mut self) -> Result<Stmt, FnvScriptError> {
        let target = self.parse_lvalue()?;
        let token = self.bump().ok_or_else(|| self.eof_err("expected ':='".into()))?;
        let op = match &token.kind {
            TokenKind::Op(op) => op.clone(),
            other => {
                return Err(FnvScriptError::Parse { line: token.line, col: token.col, msg: format!("expected ':=', got {other:?}") });
            }
        };
        let mut value = if self.assignment_starts_here() { self.parse_assignment_expr()? } else { self.parse_expr()? };
        // `iMask = ClearBit iMask, 8` (Titans TNWProcessItemsLate): like `set`, the rest of the line is the command's arguments.
        if self.prefix_arg_follows()
            && let Expr::Member { .. } | Expr::Ident(_) = &value
        {
            let (name, receiver) = match value {
                Expr::Member { name, receiver } => (name, Some(receiver)),
                Expr::Ident(name) => (name, None),
                _ => unreachable!(),
            };
            value = Expr::Call(FunctionCall { name, receiver, args: self.parse_statement_args()? });
        }
        let value = match value {
            Expr::Assign { target: inner, value } if *inner == target => *value,
            value => value,
        };
        let compound = match op.as_str() {
            ":=" | "=" => None,
            "+=" => Some(BinOp::Add),
            "-=" => Some(BinOp::Sub),
            "*=" => Some(BinOp::Mul),
            "/=" => Some(BinOp::Div),
            "^=" => Some(BinOp::Pow),
            "%=" => Some(BinOp::Mod),
            _ => {
                return Err(FnvScriptError::Parse { line: token.line, col: token.col, msg: format!("unexpected assignment operator {op}") });
            }
        };
        let value = match compound {
            Some(op) => Expr::BinOp { op, lhs: Box::new(lvalue_expr(target.clone())), rhs: Box::new(value) },
            None => value,
        };
        Ok(Stmt::Set { target, value })
    }

    fn peek_op(&self, op: &str) -> bool {
        matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Op(found)) if found == op)
    }

    fn peek_punct(&self, punct: char) -> bool {
        matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct(found)) if *found == punct)
    }

    fn expect_op(&mut self, op: &str) -> Result<(), FnvScriptError> {
        if self.peek_op(op) {
            self.bump();
            return Ok(());
        }
        Err(self.peek().map_or_else(
            || self.eof_err(format!("expected '{op}'")),
            |token| FnvScriptError::Parse { line: token.line, col: token.col, msg: format!("expected '{op}', got {:?}", token.kind) },
        ))
    }

    fn expect_punct(&mut self, punct: char) -> Result<(), FnvScriptError> {
        if self.peek_punct(punct) {
            self.bump();
            return Ok(());
        }
        Err(self.peek().map_or_else(
            || self.eof_err(format!("expected '{punct}'")),
            |token| FnvScriptError::Parse { line: token.line, col: token.col, msg: format!("expected '{punct}', got {:?}", token.kind) },
        ))
    }

    fn parse_subscript(&mut self) -> Result<Option<Expr>, FnvScriptError> {
        if self.peek_op("->") {
            self.bump();
            let token = self.bump().ok_or_else(|| self.eof_err("expected key after '->'".into()))?;
            return match token.kind {
                TokenKind::Ident(key) | TokenKind::Keyword(key) => Ok(Some(Expr::String(key))),
                other => Err(FnvScriptError::Parse { line: token.line, col: token.col, msg: format!("expected key after '->', got {other:?}") }),
            };
        }
        if !self.peek_punct('[') {
            return Ok(None);
        }
        self.bump();
        let low = self.parse_expr()?;
        let key = if self.peek_op(":") {
            self.bump();
            Expr::Slice { low: Box::new(low), high: Box::new(self.parse_expr()?) }
        } else {
            low
        };
        self.expect_punct(']')?;
        Ok(Some(key))
    }

    /// xNVSE `({params} => expr)`: a `{...}` list followed by `=>` (lexed as `=` then `>`).
    fn arrow_lambda_starts_here(&self) -> bool {
        if !self.peek_punct('{') {
            return false;
        }
        let Some(close) = self.toks[self.pos..].iter().position(|t| matches!(t.kind, TokenKind::Punct('}'))) else { return false };
        let after = &self.toks[self.pos + close + 1..];
        matches!((after.first().map(|t| &t.kind), after.get(1).map(|t| &t.kind)), (Some(TokenKind::Op(a)), Some(TokenKind::Op(b))) if a == "=" && b == ">")
    }

    fn parse_list_until(&mut self, close: char) -> Result<Vec<Expr>, FnvScriptError> {
        self.list_depth += 1;
        let items = self.parse_list_items(close);
        self.list_depth -= 1;
        items
    }

    fn parse_list_items(&mut self, close: char) -> Result<Vec<Expr>, FnvScriptError> {
        let mut items = Vec::new();
        while !self.peek_punct(close) {
            let start = self.pos;
            items.push(self.parse_expr()?);
            self.ensure_progress(start, "list element")?;
            if self.peek_punct(',') {
                self.bump();
            } else {
                break;
            }
        }
        self.expect_punct(close)?;
        Ok(items)
    }

    fn parse_call_stmt(&mut self) -> Result<FunctionCall, FnvScriptError> {
        // `.Activate player`: a call on the implicit reference with a stray leading dot, which the GECK accepts.
        if self.peek_punct('.') {
            self.bump();
        }
        let head = self
            .bump()
            .ok_or_else(|| self.eof_err("expected function call".into()))?;
        let mut name = match head.kind {
            TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
            _ => {
                return Err(FnvScriptError::Parse {
                    line: head.line,
                    col: head.col,
                    msg: "expected function name".into(),
                });
            }
        };

        let mut receiver = None;
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct('.'))) {
            self.bump();
            let member_token = self
                .bump()
                .ok_or_else(|| self.eof_err("expected member".into()))?;
            let member = match member_token.kind {
                TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
                _ => {
                    return Err(FnvScriptError::Parse {
                        line: member_token.line,
                        col: member_token.col,
                        msg: "expected member".into(),
                    });
                }
            };
            receiver = Some(Box::new(Expr::Ident(name)));
            name = member;
        }

        let args = self.parse_statement_args()?;
        Ok(FunctionCall {
            name,
            receiver,
            args,
        })
    }

    fn parse_statement_args(&mut self) -> Result<Vec<Expr>, FnvScriptError> {
        let mut args = Vec::new();
        // The GECK drops an arithmetic operator ending a command's argument list (`ApplyImageSpaceModifier X *`) and a stray
        // apostrophe (`Marker.enable'`).
        let mut line_end = (self.pos..self.toks.len()).find(|&i| matches!(self.toks[i].kind, TokenKind::Newline)).unwrap_or(self.toks.len());
        if line_end > self.pos && matches!(self.toks[line_end - 1].kind, TokenKind::Punct('\'')) {
            self.toks.remove(line_end - 1);
            line_end -= 1;
        }
        if line_end > self.pos + 1 && matches!(&self.toks[line_end - 1].kind, TokenKind::Op(op) if matches!(op.as_str(), "*" | "/" | "+" | "-")) {
            self.toks.remove(line_end - 1);
        }
        while let Some(token) = self.peek() {
            if matches!(token.kind, TokenKind::Newline) {
                break;
            }
            // The GECK and TES4 compilers accept commas between statement-call arguments (`AddItem Gold001, 10`).
            if matches!(token.kind, TokenKind::Punct(',')) || matches!(&token.kind, TokenKind::Op(op) if op == ":") {
                self.bump();
                continue;
            }
            // `GetDead == 0` as a statement: the GECK evaluates the comparison and discards it.
            if matches!(&token.kind, TokenKind::Op(op) if matches!(op.as_str(), "==" | "!=" | "<" | "<=" | ">" | ">=")) {
                while self.peek().is_some_and(|token| !matches!(token.kind, TokenKind::Newline)) {
                    self.bump();
                }
                break;
            }
            let start = self.pos;
            args.push(self.parse_expr()?);
            self.ensure_progress(start, "call argument")?;
        }
        Ok(args)
    }

    fn parse_condition(&mut self) -> Result<Expr, FnvScriptError> {
        let mut cond = self.parse_expr()?;
        // shortcut: `if a == 1, b == 1` keeps only the last comparison, as the GECK's postfix code leaves it on top;
        // upgrade if an SCDA shows the GECK combining them.
        while self.peek_punct(',') && !matches!(self.toks.get(self.pos + 1).map(|t| &t.kind), None | Some(TokenKind::Newline)) {
            self.bump();
            cond = self.parse_expr()?;
        }
        Ok(cond)
    }

    fn parse_expr(&mut self) -> Result<Expr, FnvScriptError> {
        let lhs = self.parse_binary(0)?;
        if self.peek_op("::") {
            self.bump();
            return Ok(Expr::Pair { key: Box::new(lhs), value: Box::new(self.parse_binary(0)?) });
        }
        Ok(lhs)
    }

    /// One binary precedence level and everything that binds tighter, left-associative as both compilers read it.
    fn parse_binary(&mut self, level: usize) -> Result<Expr, FnvScriptError> {
        let levels = if self.nvse { NVSE_LEVELS } else { GECK_LEVELS };
        let Some(ops) = levels.get(level) else { return self.parse_unary() };
        let mut lhs = self.parse_binary(level + 1)?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Op(found)) => ops.iter().find(|(text, _)| text == found).map(|(_, op)| *op),
                _ => None,
            };
            let Some(op) = op else {
                // `(a -1)`: the lexer read `-1` as a literal; inside parentheses the GECK compiled a subtraction.
                if ops.contains(&("-", BinOp::Sub))
                    && self.paren_depth > 0
                    && let Some(rhs) = self.negative_literal()
                {
                    self.bump();
                    lhs = Expr::BinOp { op: BinOp::Sub, lhs: Box::new(lhs), rhs: Box::new(rhs) };
                    continue;
                }
                return Ok(lhs);
            };
            self.bump();
            // `a && && b` (TFSSQIndSlaver*Script): the GECK compiled the doubled operator as one.
            while op == BinOp::And && self.peek_op("&&") {
                self.bump();
            }
            let rhs = self.parse_binary(level + 1)?;
            // GECK compiled an expression to postfix as written: `(a < 75 b == 0)` is `a 75 b < 0 ==`, so the comparison reads
            // 75 and b, and `a` is never read.
            let juxtaposed = matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
                && self.paren_depth > 0
                && matches!(rhs, Expr::Int(_) | Expr::Float(_))
                && matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(_) | TokenKind::IntLit(_) | TokenKind::FloatLit(_)));
            lhs = if juxtaposed {
                let next = self.parse_binary(level + 1)?;
                Expr::BinOp { op, lhs: Box::new(rhs), rhs: Box::new(next) }
            } else {
                Expr::BinOp { op, lhs: Box::new(lhs), rhs: Box::new(rhs) }
            };
        }
    }

    fn parse_unary(&mut self) -> Result<Expr, FnvScriptError> {
        if self.peek_op("+") {
            self.bump();
            return self.parse_unary();
        }
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Op(op)) if op == "-") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::UnaryOp {
                op: UnaryOp::Neg,
                operand: Box::new(operand),
            });
        }
        if self.peek_op("$") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::UnaryOp { op: UnaryOp::ToString, operand: Box::new(operand) });
        }
        // xNVSE `*entry`: the value of a foreach element (`entry["value"]`).
        if self.peek_op("*") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::Index { base: Box::new(operand), key: Box::new(Expr::String("value".into())) });
        }
        // xNVSE box `&value`: a one-element array `*` unboxes (`(*boxed)["key"]`).
        if self.peek_op("&") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::Call(FunctionCall { name: "ar_Box".into(), receiver: None, args: vec![operand] }));
        }
        if self.peek_op("$") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::UnaryOp { op: UnaryOp::ToString, operand: Box::new(operand) });
        }
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Op(op)) if op == "!") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::UnaryOp {
                op: UnaryOp::Not,
                operand: Box::new(operand),
            });
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<Expr, FnvScriptError> {
        let mut expr = self.parse_primary()?;
        while let Some(key) = self.parse_subscript()? {
            expr = Expr::Index { base: Box::new(expr), key: Box::new(key) };
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, FnvScriptError> {
        if self.peek_keyword("eval") {
            self.bump();
            // A TES4 script may name a variable Eval (`if Eval == 0`).
            if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Op(op)) if matches!(op.as_str(), "==" | "!=" | "<" | "<=" | ">" | ">=")) {
                return Ok(Expr::Ident("Eval".into()));
            }
            return self.nvse_scope(Self::parse_expr);
        }
        if self.peek_punct('[') {
            self.bump();
            return Ok(Expr::ArrayLit(self.parse_list_until(']')?));
        }
        if self.peek_punct('{') {
            self.bump();
            if self.peek_keyword_one_of(VAR_TYPES) {
                let mut names = Vec::new();
                while self.peek_keyword_one_of(VAR_TYPES) {
                    self.list_depth += 1;
                    let variable = self.parse_var_decl();
                    self.list_depth -= 1;
                    let variable = variable?;
                    names.push(Expr::Ident(variable.name.clone()));
                    self.event_variables.push(variable);
                    if !self.peek_punct(',') {
                        break;
                    }
                    self.bump();
                }
                self.expect_punct('}')?;
                return Ok(Expr::MapLit(names));
            }
            return Ok(Expr::MapLit(self.parse_list_until('}')?));
        }
        let token = self
            .bump()
            .ok_or_else(|| self.eof_err("expected expression".into()))?;
        match token.kind {
            TokenKind::IntLit(value) => Ok(Expr::Int(value)),
            TokenKind::FloatLit(value) => Ok(Expr::Float(value)),
            TokenKind::StringLit(value) => Ok(Expr::String(value)),
            TokenKind::Ident(name) | TokenKind::Keyword(name) => {
                let name_end = (token.line, token.col + name.chars().count());
                let mut receiver = None;
                let mut current_name = name;
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct('.'))) {
                    self.bump();
                    let member_token = self
                        .bump()
                        .ok_or_else(|| self.eof_err("expected member".into()))?;
                    let member = match member_token.kind {
                        TokenKind::Ident(name) | TokenKind::Keyword(name) => name,
                        _ => {
                            return Err(FnvScriptError::Parse {
                                line: member_token.line,
                                col: member_token.col,
                                msg: "expected member".into(),
                            });
                        }
                    };
                    receiver = Some(Box::new(Expr::Ident(current_name)));
                    current_name = member;
                }
                // `Call TNWEquip Player (Player.GetEqObj 2)`: a parenthesis after a space starts the next argument, unless
                // the name is a function read in expressions.
                let spaced = receiver.is_none() && !looks_like_prefix_function(&current_name)
                    && self.peek().is_some_and(|paren| (paren.line, paren.col) != name_end);
                if !spaced && matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct('('))) {
                    self.bump();
                    let mut args = Vec::new();
                    if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct(')'))) {
                        loop {
                            let start = self.pos;
                            self.list_depth += 1;
                            let arg = self.parse_expr();
                            self.list_depth -= 1;
                            args.push(arg?);
                            self.ensure_progress(start, "parenthesized call argument")?;
                            if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Punct(','))) {
                                self.bump();
                                continue;
                            }
                            break;
                        }
                    }
                    let closing = self
                        .bump()
                        .ok_or_else(|| self.eof_err("expected ')'".into()))?;
                    if !matches!(closing.kind, TokenKind::Punct(')')) {
                        return Err(FnvScriptError::Parse {
                            line: closing.line,
                            col: closing.col,
                            msg: "expected ')'".into(),
                        });
                    }
                    if args.len() == 1 && looks_like_prefix_function(&current_name) {
                        while self.prefix_arg_follows() {
                            args.push(self.parse_unary()?);
                        }
                    }
                    return Ok(Expr::Call(FunctionCall {
                        name: current_name,
                        receiver,
                        args,
                    }));
                }
                // `rand -.3, .3`: the lexer reads `-.3` as an operator and `.3`.
                let rand_negative = current_name.eq_ignore_ascii_case("rand") && self.peek_op("-");
                if rand_negative || (looks_like_prefix_function(&current_name) && self.prefix_arg_starts_here()) {
                    let mut args = Vec::new();
                    if rand_negative {
                        args.push(self.parse_unary()?);
                    }
                    while self.prefix_arg_follows() {
                        let arg = self.parse_unary()?;
                        // xNVSE `ar_Map "a"::1 "b"::2`.
                        if self.peek_op("::") {
                            self.bump();
                            args.push(Expr::Pair { key: Box::new(arg), value: Box::new(self.parse_unary()?) });
                            continue;
                        }
                        args.push(arg);
                    }
                    return Ok(Expr::Call(FunctionCall {
                        name: current_name,
                        receiver,
                        args,
                    }));
                }
                if let Some(receiver) = receiver {
                    return Ok(Expr::Member {
                        receiver,
                        name: current_name,
                    });
                }
                Ok(Expr::Ident(current_name))
            }
            TokenKind::Punct('(') if self.peek_keyword("begin") => {
                let block = self.parse_block()?;
                self.expect_punct(')')?;
                Ok(Expr::Lambda(Box::new(block)))
            }
            TokenKind::Punct('(') if self.arrow_lambda_starts_here() => {
                let params = self.parse_primary()?;
                self.bump();
                self.bump();
                self.paren_depth += 1;
                let body = if self.assignment_starts_here() { self.parse_assignment_expr() } else { self.parse_expr() };
                self.paren_depth -= 1;
                let mut body = body?;
                // `({} => Player.DeactivateAnim "x.kf")`: a command with arguments.
                if self.prefix_arg_starts_here()
                    && let Expr::Member { .. } | Expr::Ident(_) = &body
                {
                    let (name, receiver) = match body {
                        Expr::Member { name, receiver } => (name, Some(receiver)),
                        Expr::Ident(name) => (name, None),
                        _ => unreachable!(),
                    };
                    let mut args = Vec::new();
                    while self.prefix_arg_follows() {
                        args.push(self.parse_unary()?);
                    }
                    body = Expr::Call(FunctionCall { name, receiver, args });
                }
                self.expect_punct(')')?;
                Ok(Expr::ArrowLambda { params: vec![params], body: Box::new(body) })
            }
            TokenKind::Punct('(') if self.assignment_starts_here() => {
                let assignment = self.parse_assignment_expr()?;
                self.expect_punct(')')?;
                Ok(assignment)
            }
            TokenKind::Punct('(') => {
                self.paren_depth += 1;
                let expr = self.parse_expr();
                self.paren_depth -= 1;
                let mut expr = expr?;
                // `(player.AddPerk Perk)`: a command with arguments inside parentheses.
                if self.prefix_arg_starts_here()
                    && self.negative_literal().is_none()
                    && let Expr::Member { .. } | Expr::Ident(_) = &expr
                {
                    let (name, receiver) = match expr {
                        Expr::Member { name, receiver } => (name, Some(receiver)),
                        Expr::Ident(name) => (name, None),
                        _ => unreachable!(),
                    };
                    let mut args = Vec::new();
                    while self.prefix_arg_follows() {
                        args.push(self.parse_unary()?);
                    }
                    expr = Expr::Call(FunctionCall { name, receiver, args });
                }
                // `(x -1)`: the lexer reads `-1` as a literal; inside parentheses it is a subtraction.
                while let Some(rhs) = self.negative_literal() {
                    self.bump();
                    expr = Expr::BinOp { op: BinOp::Sub, lhs: Box::new(expr), rhs: Box::new(rhs) };
                }
                let closing = self
                    .bump()
                    .ok_or_else(|| self.eof_err("expected ')'".into()))?;
                if !matches!(closing.kind, TokenKind::Punct(')')) {
                    return Err(FnvScriptError::Parse {
                        line: closing.line,
                        col: closing.col,
                        msg: "expected ')'".into(),
                    });
                }
                Ok(expr)
            }
            other => Err(FnvScriptError::Parse {
                line: token.line,
                col: token.col,
                msg: format!("unexpected token {other:?}"),
            }),
        }
    }

    /// The magnitude of a negative numeric literal at the cursor.
    fn negative_literal(&self) -> Option<Expr> {
        self.peek().and_then(|token| match token.kind {
            TokenKind::IntLit(value) if value < 0 => Some(Expr::Int(-value)),
            TokenKind::FloatLit(value) if value < 0.0 => Some(Expr::Float(-value)),
            _ => None,
        })
    }

    /// xNVSE takes commas between command arguments (`Ar_List 1, 2`, `GetVariable "x", rRef`).
    fn prefix_arg_follows(&mut self) -> bool {
        if self.list_depth == 0
            && self.peek_punct(',')
            && matches!(
                self.toks.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Ident(_) | TokenKind::IntLit(_) | TokenKind::FloatLit(_) | TokenKind::StringLit(_) | TokenKind::Punct('('))
            )
        {
            self.pos += 1;
        }
        self.prefix_arg_starts_here()
    }

    fn assignment_starts_here(&self) -> bool {
        let assign = |kind: Option<&TokenKind>| matches!(kind, Some(TokenKind::Op(op)) if matches!(op.as_str(), "=" | ":=" | "+=" | "-=" | "*=" | "/="));
        let at = |offset: usize| self.toks.get(self.pos + offset).map(|t| &t.kind);
        matches!(at(0), Some(TokenKind::Ident(_)))
            && (assign(at(1)) || (matches!(at(1), Some(TokenKind::Punct('.'))) && matches!(at(2), Some(TokenKind::Ident(_))) && assign(at(3))))
    }

    fn parse_assignment_expr(&mut self) -> Result<Expr, FnvScriptError> {
        let Stmt::Set { target, value } = self.parse_let()? else { unreachable!("parse_let returns a Set") };
        Ok(Expr::Assign { target: Box::new(target), value: Box::new(value) })
    }

    fn prefix_arg_starts_here(&self) -> bool {
        match self.peek().map(|token| &token.kind) {
            Some(TokenKind::Ident(_))
            | Some(TokenKind::IntLit(_))
            | Some(TokenKind::FloatLit(_))
            | Some(TokenKind::StringLit(_))
            | Some(TokenKind::Punct('(')) => true,
            Some(TokenKind::Op(op)) => op == "$",
            Some(TokenKind::Keyword(keyword)) => !matches!(
                keyword.to_ascii_lowercase().as_str(),
                "elseif" | "else" | "endif" | "end" | "to" | "begin" | "set" | "return" | "let" | "while" | "loop" | "foreach" | "break" | "continue"
            ),
            _ => false,
        }
    }

    fn peek_keyword_at_col(&self, keyword: &str, col: usize) -> bool {
        self.peek_keyword(keyword) && self.peek().is_some_and(|token| token.col == col)
    }

    fn peek_keyword_at_either_col(&self, keyword: &str, first: usize, second: usize) -> bool {
        self.peek_keyword_at_col(keyword, first) || self.peek_keyword_at_col(keyword, second)
    }
}

fn looks_like_prefix_function(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase();
    normalized.starts_with("get") || normalized.starts_with("is") || normalized.starts_with("has")
        || normalized.starts_with("same")
        // xNVSE commands used inside `let` expressions (`let n := ar_Size arr`).
        || normalized.starts_with("ar_")
        || normalized.starts_with("sv_")
        // xNVSE / JIP queries read in expressions (`Goo1.AuxVarGetFlt "*x" == 0`, `Clamp x 0 1`).
        || normalized.starts_with("auxvar")
        || matches!(
            normalized.as_str(),
            "abs" | "sqrt" | "sin" | "cos" | "tan" | "log" | "exp" | "exists" | "playerinregion" | "challengelocked"
                | "placeatmehealthpercent" | "call" | "tostring" | "tonumber" | "typeof" | "menumode"
                // TES4 Say / SayTo return the line's length: `set timer to ref.Say Topic 1`.
                | "say" | "sayto"
                // xNVSE list queries read in conditions: `if ListGetFormIndex Scripts rScript < 0` (TFTankBuster).
                | "listgetformindex" | "listgetnthform" | "listgetcount"
                | "clamp" | "fileexists" | "modelhasblock" | "editoridtoformid" | "iff"
                // `Rand -300, 300`: its first argument may be a negative literal.
                | "rand"
                // Frontier and Titans: `7000 * fsin plZ`, `LogicalAnd flags 3072 == 0`, `if WeaponHasFlag 4 rForm`.
                | "fsin" | "fcos" | "ftan" | "logicaland" | "logicalor" | "logicalxor" | "creaturehasmodel" | "glta"
                | "weaponhasflag" | "objectunderreticle" | "basegetitemcount"
                // Long15: `if Player.ActorHasEffect ChemIncSTAlcohol == 1`.
                | "actorhaseffect"
                // Titans: `Call (CompileScript "EFOV\EFOV_SC2.txt") iPOV iFOVw` (TNWRedGlareScope).
                | "compilescript"
                // JohnnyGuitar file hashes in integrity checks: `if SHA1File "Data\x.nif" != "5763..."`.
                | "sha1file" | "md5file"
        )
}

fn lvalue_expr(target: LValue) -> Expr {
    match target {
        LValue::Var(name) => Expr::Ident(name),
        LValue::Member { receiver, name } => Expr::Member { receiver: Box::new(receiver), name },
        LValue::Index { base, key } => Expr::Index { base: Box::new(base), key: Box::new(key) },
    }
}
