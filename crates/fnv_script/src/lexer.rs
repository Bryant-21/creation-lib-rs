use crate::error::FnvScriptError;

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Keyword(String),
    Ident(String),
    IntLit(i64),
    FloatLit(f64),
    StringLit(String),
    Punct(char),
    Op(String),
    Newline,
}

const KEYWORDS: &[&str] = &[
    "ScriptName",
    "scn",
    "Begin",
    "End",
    "if",
    "elseif",
    "else",
    "endif",
    "Set",
    "to",
    "Return",
    "int",
    "float",
    "ref",
    // The GECK accepts `Reference x` for `ref x` (NVDLC04RadiationHealTriggerSCRIPT).
    "reference",
    "short",
    "long",
    "string_var",
    "array_var",
    "let",
    "while",
    "loop",
    "foreach",
    "break",
    "continue",
    "eval",
];

/// The GECK compiler accepts lines of dashes or equals signs (authors' banners around variable groups).
fn is_banner_line(line: &str) -> bool {
    let line = line.trim();
    (line.len() >= 2 && line.chars().all(|c| matches!(c, '-' | '=' | '*' | '#' | '~' | '/')))
        // `:Ref ID: BettyRef`, `:-----`: a mistyped comment the GECK compiler skips.
        || (line.starts_with(':') && !line.starts_with(":="))
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, FnvScriptError> {
    let mut out = Vec::new();
    let src = src.split('\n').map(|line| if is_banner_line(line) { "" } else { line }).collect::<Vec<_>>().join("\n");
    let mut chars = src.chars().peekable();
    let mut line = 1usize;
    let mut col = 1usize;

    while let Some(&c) = chars.peek() {
        match c {
            ';' => {
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    chars.next();
                    col += 1;
                }
            }
            '\r' => {
                chars.next();
            }
            '\n' => {
                out.push(Token {
                    kind: TokenKind::Newline,
                    line,
                    col,
                });
                chars.next();
                line += 1;
                col = 1;
            }
            // DEL opens some INFO result scripts (MS03 TIF 02E719); their SCDA compiled as if it were not there.
            // Long15Reloaded INFO 003B49's result script is a lone `\`; Oblivion's MG09Script ends a line with "endif`".
            c if c.is_whitespace() || matches!(c, '\u{7f}' | '\\' | '`') => {
                chars.next();
                col += 1;
            }
            '"' => {
                let start_col = col;
                chars.next();
                col += 1;
                let mut s = String::new();
                let mut terminated = false;
                while let Some(&n) = chars.peek() {
                    match n {
                        '"' => {
                            chars.next();
                            col += 1;
                            terminated = true;
                            break;
                        }
                        '\n' => {
                            return Err(FnvScriptError::Parse {
                                line,
                                col,
                                msg: "unterminated string literal".into(),
                            });
                        }
                        _ => {
                            s.push(n);
                            chars.next();
                            col += 1;
                        }
                    }
                }
                if !terminated {
                    return Err(FnvScriptError::Parse {
                        line,
                        col: start_col,
                        msg: "unterminated string literal".into(),
                    });
                }
                out.push(Token {
                    kind: TokenKind::StringLit(s),
                    line,
                    col: start_col,
                });
            }
            c if c.is_ascii_digit()
                || (matches!(c, '-' | '.') && matches_digit_lookahead(&chars)) =>
            {
                let start_col = col;
                let mut s = String::new();
                let mut is_float = false;
                while let Some(&n) = chars.peek() {
                    if n.is_ascii_digit() || n == '.' || (n == '-' && s.is_empty()) {
                        if n == '.' {
                            is_float = true;
                        }
                        s.push(n);
                        chars.next();
                        col += 1;
                    } else {
                        break;
                    }
                }
                // GECK allows identifiers such as `1stFloorDetect`; Papyrus does not, so they get a prefix.
                let member = s.starts_with('.') && s[1..].bytes().all(|b| b.is_ascii_digit());
                if (!is_float || member) && !s.starts_with('-') && chars.peek().is_some_and(|n| n.is_ascii_alphabetic() || *n == '_') {
                    if member {
                        out.push(Token { kind: TokenKind::Punct('.'), line, col: start_col });
                        s.remove(0);
                    }
                    while let Some(&n) = chars.peek() {
                        if !(n.is_ascii_alphanumeric() || n == '_') {
                            break;
                        }
                        s.push(n);
                        chars.next();
                        col += 1;
                    }
                    out.push(Token { kind: TokenKind::Ident(format!("v{s}")), line, col: start_col });
                    continue;
                }
                // An eight-digit FormID (`player.additem 00004240 100`) is a name like `0008ecf5`, which binds its SCRO form.
                if s.len() == 8 && s.starts_with("00") && s.bytes().all(|b| b.is_ascii_digit()) {
                    out.push(Token { kind: TokenKind::Ident(format!("v{s}")), line, col: start_col });
                    continue;
                }
                let kind = if is_float {
                    TokenKind::FloatLit(s.parse().map_err(|_| FnvScriptError::Parse {
                        line,
                        col: start_col,
                        msg: format!("bad float {s}"),
                    })?)
                } else {
                    TokenKind::IntLit(s.parse().map_err(|_| FnvScriptError::Parse {
                        line,
                        col: start_col,
                        msg: format!("bad int {s}"),
                    })?)
                };
                out.push(Token {
                    kind,
                    line,
                    col: start_col,
                });
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start_col = col;
                let mut s = String::new();
                while let Some(&n) = chars.peek() {
                    if n.is_ascii_alphanumeric() || n == '_' {
                        s.push(n);
                        chars.next();
                        col += 1;
                    } else {
                        break;
                    }
                }
                let kind = match KEYWORDS
                    .iter()
                    .find(|keyword| keyword.eq_ignore_ascii_case(&s))
                {
                    Some(keyword) => TokenKind::Keyword((*keyword).to_string()),
                    None => TokenKind::Ident(s),
                };
                out.push(Token {
                    kind,
                    line,
                    col: start_col,
                });
            }
            // An unquoted text macro string argument (`setrefname &PCName;'s Items`): the GECK reads `&PCName` and
            // the `;` opens a comment (TFMedSceneTriggerScript).
            '&' if text_macro_len(&chars).is_some() => {
                let len = text_macro_len(&chars).unwrap();
                let text: String = chars.by_ref().take(len).collect();
                out.push(Token { kind: TokenKind::StringLit(text), line, col });
                col += len;
            }
            '=' | '!' | '<' | '>' | '&' | '|' | '+' | '-' | '*' | '/' | '%' | ':' | '^' | '$' => {
                let start_col = col;
                let mut op = String::new();
                op.push(c);
                chars.next();
                col += 1;
                if let Some(&n) = chars.peek() {
                    let combo = format!("{op}{n}");
                    // xNVSE: `:=` assigns, `::` pairs, `<-` iterates, `->` subscripts, compound assignment.
                    if matches!(
                        combo.as_str(),
                        "==" | "!=" | "<=" | ">=" | "&&" | "||" | ":=" | "::" | "<-" | "->" | "+=" | "-=" | "*=" | "/=" | "^=" | "%=" | "<<" | ">>"
                    ) {
                        op.push(n);
                        chars.next();
                        col += 1;
                    }
                }
                out.push(Token {
                    kind: TokenKind::Op(op),
                    line,
                    col: start_col,
                });
            }
            // `'` only reaches the parser in text the GECK ignores (`short x  x=don't replay`), else it is a parse error.
            '(' | ')' | ',' | '.' | '[' | ']' | '{' | '}' | '\'' => {
                out.push(Token {
                    kind: TokenKind::Punct(c),
                    line,
                    col,
                });
                chars.next();
                col += 1;
            }
            other => {
                return Err(FnvScriptError::Parse {
                    line,
                    col,
                    msg: format!("unexpected char '{other}'"),
                });
            }
        }
    }

    Ok(out)
}

fn text_macro_len(chars: &std::iter::Peekable<std::str::Chars<'_>>) -> Option<usize> {
    let mut rest = chars.clone().skip(1);
    let name = rest.by_ref().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').count();
    // take_while consumed the first non-name char: it must be the macro's closing `;`.
    (name > 0 && chars.clone().nth(name + 1) == Some(';')).then_some(name + 1)
}

fn matches_digit_lookahead(chars: &std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    let mut cloned = chars.clone();
    let first = cloned.next();
    match cloned.next() {
        Some(d) if d.is_ascii_digit() => true,
        // `player.setangle x -.6` is a negative literal like `-6`.
        Some('.') if first == Some('-') => cloned.next().is_some_and(|d| d.is_ascii_digit()),
        _ => false,
    }
}
