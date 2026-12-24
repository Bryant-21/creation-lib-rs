//! Compiled GECK script bytecode (SCDA) back to GECK source text, for scripts that ship no SCTX.
//!
//! Layout follows the GECK compiler and xNVSE's `ScriptAnalyzer`/`ScriptToken::ReadFrom`: each line is
//! `opcode u16, length u16, data` (`0x1C refIdx u16` first for `ref.Command`); `set`/`if` hold the GECK's postfix
//! expression text with binary operands (`s`/`f` locals, `r` remote prefix, `G` globals, `Z` refs, `X` calls); a
//! command's arguments are `count u16` then one typed value per parameter; xNVSE expression commands hold
//! `count u8` then per argument `length u16` (counting itself) and postfix tokens. Oblivion's SCDA (its own
//! command table and OBSE opcodes) is not handled.

use crate::error::FnvScriptError;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Game {
    Fnv,
    Fo3,
}

/// One SCRO/SCRV entry, in record order (the bytecode's 1-based reference index).
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptRef {
    /// SCRO: the referenced form's EditorID.
    Form(String),
    /// SCRV: a local ref variable's index.
    Local(u32),
}

/// One SLSD/SCVR pair.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalVar {
    pub index: u32,
    pub name: String,
    pub is_int: bool,
}

pub struct CompiledScript<'a> {
    /// `scn` name (SCPT EditorID); result scripts have none.
    pub name: Option<&'a str>,
    pub data: &'a [u8],
    pub refs: &'a [ScriptRef],
    pub locals: &'a [LocalVar],
    pub game: Game,
}

/// The name of variable `var` in the script of reference-list entry `ref_index` (0-based): `Quest.var`.
pub type RemoteVar<'a> = &'a dyn Fn(usize, u16) -> Option<String>;

#[derive(Clone, Copy, PartialEq)]
enum Parse {
    Geck,
    MessageBox,
    Expression,
    Loop,
    Call,
    Function,
    NoData,
    Unknown,
}

struct Command {
    name: String,
    params: Vec<(u8, bool)>,
    parse: Parse,
}

fn parse_params(text: &str) -> Vec<(u8, bool)> {
    text.split(',').filter(|p| !p.is_empty()).map(|p| (p.trim_end_matches('?').parse().unwrap(), p.ends_with('?'))).collect()
}

fn tsv(text: &'static str) -> impl Iterator<Item = Vec<&'static str>> {
    text.lines().filter(|line| !line.starts_with('#') && !line.is_empty()).map(|line| line.split('\t').collect())
}

static COMMANDS: LazyLock<HashMap<u16, Command>> = LazyLock::new(|| {
    tsv(include_str!("data/geck_commands.tsv"))
        .map(|f| {
            let parse = match f[3] {
                "D" => Parse::Geck,
                "M" => Parse::MessageBox,
                "E" => Parse::Expression,
                "L" => Parse::Loop,
                "C" => Parse::Call,
                "F" => Parse::Function,
                "N" => Parse::NoData,
                _ => Parse::Unknown,
            };
            (u16::from_str_radix(f[0], 16).unwrap(), Command { name: f[1].to_string(), params: parse_params(f[2]), parse })
        })
        .collect()
});

static EVENTS: LazyLock<HashMap<u16, Command>> = LazyLock::new(|| {
    tsv(include_str!("data/geck_events.tsv"))
        .map(|f| (u16::from_str_radix(f[0], 16).unwrap(), Command { name: f[1].to_string(), params: parse_params(f.get(2).copied().unwrap_or("")), parse: Parse::Geck }))
        .collect()
});

static NAMES: LazyLock<HashMap<(&'static str, &'static str, u32), &'static str>> = LazyLock::new(|| {
    tsv(include_str!("data/geck_names.tsv")).map(|f| ((f[0], f[1], f[2].parse().unwrap()), f[3])).collect()
});

fn enum_name(table: &'static str, game: Game, value: u32) -> Option<&'static str> {
    NAMES.get(&(table, if game == Game::Fnv { "fnv" } else { "fo3" }, value)).copied()
}

fn unknown_opcode(opcode: u16) -> FnvScriptError {
    let owner = match opcode {
        0x1000..=0x13FF => "vanilla GECK range, not in the Geck.exe table",
        0x1400..=0x1FFF => "xNVSE range, not in the xNVSE table",
        _ => "an xNVSE plugin (JIP LN, JohnnyGuitar, ShowOff, kNVSE...) whose command table is not bundled",
    };
    FnvScriptError::Decompile(format!("unknown opcode 0x{opcode:04X} ({owner})"))
}

fn err(msg: impl Into<String>) -> FnvScriptError {
    FnvScriptError::Decompile(msg.into())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], FnvScriptError> {
        let out = self.data.get(self.pos..self.pos + n).ok_or_else(|| err(format!("truncated at byte {}", self.pos)))?;
        self.pos += n;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, FnvScriptError> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, FnvScriptError> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, FnvScriptError> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn peek_u16(&self) -> Option<u16> {
        self.data.get(self.pos..self.pos + 2).map(|b| u16::from_le_bytes(b.try_into().unwrap()))
    }
    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }
}

/// An expression operand: its text and whether it needs parentheses inside another expression.
type Operand = (String, bool);

fn wrap((text, composite): Operand) -> String {
    if composite { format!("({text})") } else { text }
}

struct Decompiler<'a> {
    script: &'a CompiledScript<'a>,
    remote: RemoteVar<'a>,
    /// xNVSE variable kinds the bytecode reveals (2 string, 3 array), by local index.
    nvse_types: BTreeMap<u32, u8>,
}

impl Decompiler<'_> {
    fn local(&self, index: u16) -> Result<String, FnvScriptError> {
        self.script.locals.iter().find(|var| var.index == u32::from(index)).map(|var| var.name.clone())
            .ok_or_else(|| err(format!("local variable {index} has no SCVR name")))
    }

    fn reference(&self, index: u16) -> Result<String, FnvScriptError> {
        match self.script.refs.get(usize::from(index).wrapping_sub(1)) {
            Some(ScriptRef::Form(name)) => Ok(name.clone()),
            Some(ScriptRef::Local(var)) => self.local(u16::try_from(*var).map_err(|_| err("ref variable index overflows"))?),
            None => Err(err(format!("reference {index} is not in the SCRO/SCRV list"))),
        }
    }

    fn remote_var(&self, ref_index: u16, var: u16) -> Result<String, FnvScriptError> {
        let owner = self.reference(ref_index)?;
        Ok(match (self.remote)(usize::from(ref_index).wrapping_sub(1), var) {
            Some(name) => format!("{owner}.{name}"),
            // A variable since deleted from the owner's script: see [`settle_dangling`].
            None => format!("{DANGLING}{owner} variable {var}{DANGLING}"),
        })
    }

    /// A `s`/`f` local or `r idx s|f var` remote variable.
    fn variable(&self, r: &mut Reader) -> Result<String, FnvScriptError> {
        let mut code = r.u8()?;
        let owner = if code == b'r' {
            let owner = r.u16()?;
            code = r.u8()?;
            Some(owner)
        } else {
            None
        };
        if !matches!(code, b's' | b'f' | b'l') {
            return Err(err(format!("unexpected variable code 0x{code:02X}")));
        }
        let var = r.u16()?;
        match owner {
            Some(owner) => self.remote_var(owner, var),
            None => self.local(var),
        }
    }

    fn numeric(&self, r: &mut Reader) -> Result<String, FnvScriptError> {
        match r.data.get(r.pos) {
            Some(b'n') => {
                r.pos += 1;
                Ok((r.u32()? as i32).to_string())
            }
            Some(b'z') => {
                r.pos += 1;
                Ok(format_number(f64::from_le_bytes(r.bytes(8)?.try_into().unwrap())))
            }
            Some(b'G') => {
                r.pos += 1;
                let index = r.u16()?;
                self.reference(index)
            }
            _ => self.variable(r),
        }
    }

    fn param(&mut self, r: &mut Reader, ty: u8) -> Result<String, FnvScriptError> {
        if r.peek_u16() == Some(0xFFFF) {
            r.pos += 2;
            return Ok(wrap(self.nvse_expression(r)?));
        }
        let game = self.script.game;
        Ok(match ty {
            0 => {
                let len = usize::from(r.u16()?);
                string_argument(&String::from_utf8_lossy(r.bytes(len)?))
            }
            1 | 2 | 23 | 44 => self.numeric(r)?,
            5 | 10 | 18 | 28 | 41 | 51 | 52 | 55 => {
                let value = r.u16()?;
                let named = match ty {
                    5 => enum_name("av", game, value.into()).map(str::to_string),
                    10 => enum_name("anim", game, value.into()).map(str::to_string),
                    18 => ["Male", "Female"].get(usize::from(value)).map(|s| s.to_string()),
                    41 => enum_name("misc", game, value.into()).map(|s| format!("\"{s}\"")),
                    55 => ["None", "GooStart", "GooEnd", "DisintegrateStart", "DisintegrateEnd"].get(usize::from(value)).map(|s| s.to_string()),
                    _ => None,
                };
                named.unwrap_or_else(|| value.to_string())
            }
            8 => (r.u8()? as char).to_string(),
            32 => r.u8()?.to_string(),
            45 => self.variable(r)?,
            22 | 46 => return Err(err(format!("parameter type {ty} has no compiled form"))),
            _ => {
                if r.data.get(r.pos) == Some(&b'r') {
                    r.pos += 1;
                    let index = r.u16()?;
                    self.reference(index)?
                } else {
                    self.variable(r)?
                }
            }
        })
    }

    /// A command's arguments as source text (each preceded by a space).
    fn arguments(&mut self, command: &Command, opcode: u16, data: &[u8]) -> Result<String, FnvScriptError> {
        let mut r = Reader { data, pos: 0 };
        if data.is_empty() {
            return Ok(String::new());
        }
        let mut parse = command.parse;
        // xNVSE compiler override (`Begin _GameMode`, `_Func`): the GECK parser's arguments compiled as expressions.
        if matches!(parse, Parse::Geck | Parse::MessageBox) && r.peek_u16().is_some_and(|count| count > 0x7FFF) {
            r.pos += 2;
            parse = Parse::Expression;
        }
        let mut out = String::new();
        match parse {
            Parse::Geck | Parse::MessageBox => {
                let count = usize::from(r.u16()?);
                for index in 0..count {
                    let (ty, _) = *command.params.get(index)
                        .ok_or_else(|| err(format!("{} (0x{opcode:04X}) has more arguments than parameters", command.name)))?;
                    let value = self.param(&mut r, ty)?;
                    out.push(' ');
                    out.push_str(&value);
                }
                if parse == Parse::MessageBox && !r.done() {
                    for _ in 0..r.u16()? {
                        let value = self.numeric(&mut r)?;
                        out.push(' ');
                        out.push_str(&value);
                    }
                    // ShowMessage ends with its `duration` (u32, 0 when the source gives none).
                    if r.data.len() - r.pos == 4 {
                        let duration = r.u32()?;
                        if duration != 0 {
                            out.push_str(&format!(" {duration}"));
                        }
                    }
                }
            }
            Parse::Expression | Parse::Loop | Parse::Call => {
                if parse == Parse::Loop {
                    r.u32()?;
                }
                if parse == Parse::Call {
                    r.u8()?;
                    out = format!(" {}", wrap(self.nvse_expression(&mut r)?));
                }
                let count = r.u8()?;
                let args = (0..count).map(|_| self.nvse_expression(&mut r)).collect::<Result<Vec<_>, _>>()?;
                let several = args.len() > 1;
                for arg in args {
                    out.push(' ');
                    out.push_str(&if several { wrap(arg) } else { arg.0 });
                }
            }
            Parse::NoData => return Ok(String::new()),
            Parse::Function => return Err(err("xNVSE `Function {...}` parameter lists are not decompiled")),
            Parse::Unknown => return Err(err(format!("{} (0x{opcode:04X}) parameter layout is not bundled", command.name))),
        }
        if !r.done() {
            return Err(err(format!("{} (0x{opcode:04X}) leaves {} argument bytes unread", command.name, data.len() - r.pos)));
        }
        Ok(out)
    }

    fn call(&mut self, opcode: u16, receiver: Option<String>, data: &[u8]) -> Result<Operand, FnvScriptError> {
        let command = COMMANDS.get(&opcode).ok_or_else(|| unknown_opcode(opcode))?;
        let args = self.arguments(command, opcode, data)?;
        let prefix = receiver.map(|r| format!("{r}.")).unwrap_or_default();
        Ok((format!("{prefix}{}{args}", command.name), !args.is_empty()))
    }

    /// The GECK's postfix expression (`set`/`if`): `length u16` then text tokens and binary operands.
    fn vanilla_expression(&mut self, r: &mut Reader) -> Result<String, FnvScriptError> {
        let len = usize::from(r.u16()?);
        let mut e = Reader { data: r.bytes(len)?, pos: 0 };
        let mut stack: Vec<Operand> = Vec::new();
        let mut owner: Option<u16> = None;
        while !e.done() {
            let c = e.u8()?;
            match c {
                b'\0'..=b' ' => continue,
                b's' | b'l' | b'f' => {
                    let var = e.u16()?;
                    stack.push((match owner.take() {
                        Some(owner) => self.remote_var(owner, var)?,
                        None => self.local(var)?,
                    }, false));
                }
                b'G' | b'Z' => {
                    let index = e.u16()?;
                    stack.push((self.reference(index)?, false));
                }
                b'r' => owner = Some(e.u16()?),
                b'"' => {
                    let len = usize::from(e.u16()?);
                    stack.push((format!("\"{}\"", String::from_utf8_lossy(e.bytes(len)?)), false));
                }
                b'X' => {
                    let opcode = e.u16()?;
                    let len = usize::from(e.u16()?);
                    let data = e.bytes(len)?;
                    let receiver = owner.take().map(|index| self.reference(index)).transpose()?;
                    stack.push(self.call(opcode, receiver, data)?);
                }
                b'0'..=b'9' | b'.' => {
                    let start = e.pos - 1;
                    while e.data.get(e.pos).is_some_and(|b| b.is_ascii_digit() || *b == b'.') {
                        e.pos += 1;
                    }
                    stack.push((String::from_utf8_lossy(&e.data[start..e.pos]).into_owned(), false));
                }
                _ => {
                    let two = e.data.get(e.pos).filter(|next| matches!([c, **next], [b'&', b'&'] | [b'|', b'|'] | [b'=', b'='] | [b'!', b'='] | [b'<', b'='] | [b'>', b'=']));
                    let op = match two {
                        Some(next) => {
                            e.pos += 1;
                            format!("{}{}", c as char, *next as char)
                        }
                        None if matches!(c, b'+' | b'-' | b'*' | b'/' | b'%' | b'<' | b'>' | b'~') => (c as char).to_string(),
                        None => return Err(err(format!("unexpected expression byte 0x{c:02X}"))),
                    };
                    if op == "~" {
                        let operand = stack.pop().ok_or_else(|| err("negation without an operand"))?;
                        stack.push((format!("-{}", wrap(operand)), true));
                    } else {
                        let rhs = stack.pop().ok_or_else(|| err(format!("operator {op} without operands")))?;
                        let lhs = stack.pop().ok_or_else(|| err(format!("operator {op} without operands")))?;
                        stack.push((format!("{} {op} {}", wrap(lhs), wrap(rhs)), true));
                    }
                }
            }
        }
        // `getstage Q 110 != 1` compiles as `GetStage(Q) 110 1 !=`: the game reads the top value, the rest is dead.
        stack.pop().map(|(text, _)| text).ok_or_else(|| err("empty expression"))
    }

    /// One xNVSE expression argument: `length u16` (counting itself) then postfix tokens.
    fn nvse_expression(&mut self, r: &mut Reader) -> Result<Operand, FnvScriptError> {
        const OPERATORS: [(&str, u8); 45] = [
            (":=", 2), ("||", 2), ("&&", 2), (":", 2), ("==", 2), ("!=", 2), (">", 2), ("<", 2), (">=", 2), ("<=", 2),
            ("|", 2), ("&", 2), ("<<", 2), (">>", 2), ("+", 2), ("-", 2), ("*", 2), ("/", 2), ("%", 2), ("^", 2),
            ("-", 1), ("!", 1), ("(", 0), (")", 0), ("[", 2), ("]", 0), ("<-", 2), ("$", 1), ("+=", 2), ("*=", 2),
            ("/=", 2), ("^=", 2), ("-=", 2), ("#", 1), ("*", 1), ("->", 2), ("::", 2), ("&", 1), ("{", 0), ("}", 0),
            (".", 2), ("|=", 2), ("&=", 2), ("%=", 2), ("~", 1),
        ];
        let len = usize::from(r.u16()?).checked_sub(2).ok_or_else(|| err("xNVSE expression length below 2"))?;
        let mut e = Reader { data: r.bytes(len)?, pos: 0 };
        let mut stack: Vec<Operand> = Vec::new();
        while !e.done() {
            let code = e.u8()?;
            let operand = match code {
                b'B' | b'b' => e.u8()?.to_string(),
                b'I' | b'i' => e.u16()?.to_string(),
                b'L' | b'l' => e.u32()?.to_string(),
                b'Z' => format_number(f64::from(f32::from_le_bytes(e.bytes(4)?.try_into().unwrap()))),
                b'S' => {
                    let len = usize::from(e.u16()?);
                    format!("\"{}\"", String::from_utf8_lossy(e.bytes(len)?).replace('"', "%q").replace('\n', "%r"))
                }
                b'R' | b'G' => {
                    let index = e.u16()?;
                    self.reference(index)?
                }
                b'V' => {
                    let kind = e.u8()?;
                    let owner = e.u16()?;
                    let var = e.u16()?;
                    if owner == 0 {
                        if matches!(kind, 2 | 3) {
                            self.nvse_types.insert(var.into(), kind);
                        }
                        self.local(var)?
                    } else {
                        self.remote_var(owner, var)?
                    }
                }
                b'X' | b'x' => {
                    let owner = e.u16()?;
                    let opcode = e.u16()?;
                    let len = usize::from(e.u16()?).checked_sub(2).ok_or_else(|| err("xNVSE call length below 2"))?;
                    let data = e.bytes(len)?;
                    let receiver = if code == b'x' {
                        Some(wrap(stack.pop().ok_or_else(|| err("xNVSE call on an empty stack"))?))
                    } else if owner != 0 {
                        Some(self.reference(owner)?)
                    } else {
                        None
                    };
                    let call = self.call(opcode, receiver, data)?;
                    stack.push(call);
                    continue;
                }
                b'F' => return Err(err("xNVSE inline lambdas are not decompiled")),
                b'K' => return Err(err("xNVSE empty optional argument token")),
                _ => {
                    let (op, arity) = *OPERATORS.get(usize::from(code)).ok_or_else(|| err(format!("unknown xNVSE token 0x{code:02X}")))?;
                    let mut pop = || stack.pop().ok_or_else(|| err(format!("xNVSE operator {op} without operands")));
                    let value = match (op, arity) {
                        (_, 1) => format!("{op}{}", wrap(pop()?)),
                        ("[", 2) => {
                            let key = pop()?;
                            format!("{}[{}]", wrap(pop()?), key.0)
                        }
                        (_, 2) => {
                            let rhs = pop()?;
                            let lhs = pop()?;
                            if matches!(op, "." | "->") { format!("{}{op}{}", wrap(lhs), wrap(rhs)) } else { format!("{} {op} {}", wrap(lhs), wrap(rhs)) }
                        }
                        _ => return Err(err(format!("xNVSE grouping token {op} in compiled postfix"))),
                    };
                    stack.push((value, true));
                    continue;
                }
            };
            stack.push((operand, false));
        }
        match (stack.pop(), stack.is_empty()) {
            (Some(operand), true) => Ok(operand),
            _ => Err(err("xNVSE expression does not reduce to one value")),
        }
    }

    fn line(&mut self, opcode: u16, receiver: Option<u16>, data: &[u8]) -> Result<Option<String>, FnvScriptError> {
        let mut r = Reader { data, pos: 0 };
        let text = match opcode {
            0x10 => {
                let event = r.u16()?;
                r.u32()?;
                let block = EVENTS.get(&event).ok_or_else(|| err(format!("unknown Begin block type 0x{event:02X}")))?;
                if block.name == "Function" {
                    return Err(err("xNVSE `Begin Function` blocks are not decompiled"));
                }
                let args = self.arguments(block, event, &data[6..])?;
                r.pos = data.len();
                format!("Begin {}{args}", block.name)
            }
            0x11 => "End".into(),
            0x12..=0x14 | 0x1F => return Ok(None),
            0x15 => {
                let target = match data.first() {
                    Some(b'G') => {
                        r.pos = 1;
                        let index = r.u16()?;
                        self.reference(index)?
                    }
                    _ => self.variable(&mut r)?,
                };
                format!("set {target} to {}", self.vanilla_expression(&mut r)?)
            }
            0x16 | 0x18 => {
                r.u16()?;
                format!("{} {}", if opcode == 0x16 { "if" } else { "elseif" }, self.vanilla_expression(&mut r)?)
            }
            0x17 => {
                r.pos = data.len();
                "else".into()
            }
            0x19 => "endif".into(),
            0x1D => match self.script.name {
                Some(name) => format!("scn {name}"),
                None => return Ok(None),
            },
            0x1E => "return".into(),
            _ => {
                let receiver = receiver.map(|index| self.reference(index)).transpose()?;
                r.pos = data.len();
                self.call(opcode, receiver, data)?.0
            }
        };
        if !r.done() {
            return Err(err(format!("statement 0x{opcode:04X} leaves {} bytes unread", data.len() - r.pos)));
        }
        Ok(Some(text))
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 { format!("{}", value as i64) } else { format!("{value}") }
}

fn string_argument(text: &str) -> String {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        text.to_string()
    } else {
        format!("\"{text}\"")
    }
}

const DANGLING: char = '\u{1}';

/// Bytecode still naming a variable its owner's script no longer declares: the game finds no such variable, so a
/// write does nothing and a read is 0. The write stays as a comment.
fn settle_dangling(line: String) -> String {
    if !line.contains(DANGLING) {
        return line;
    }
    let lower = line.to_ascii_lowercase();
    if lower.starts_with(&format!("set {DANGLING}")) || lower.starts_with(&format!("let {DANGLING}")) {
        return format!("; {} (that variable no longer exists in its script: the game writes nothing)", line.replace(DANGLING, ""));
    }
    line.split(DANGLING).enumerate().map(|(i, part)| if i % 2 == 1 { "0" } else { part }).collect()
}

/// GECK source for `script`, ready for [`crate::parser::parse_script`]. Every opcode, block type, reference and
/// variable must resolve; the first that does not is the error, naming it.
pub fn decompile(script: &CompiledScript, remote: RemoteVar) -> Result<String, FnvScriptError> {
    let mut decompiler = Decompiler { script, remote, nvse_types: BTreeMap::new() };
    let mut r = Reader { data: script.data, pos: 0 };
    let mut lines = Vec::new();
    while !r.done() {
        let mut opcode = r.u16()?;
        let mut receiver = None;
        if opcode == 0x1C {
            receiver = Some(r.u16()?);
            opcode = r.u16()?;
        }
        let len = usize::from(r.u16()?);
        let data = r.bytes(len)?;
        if let Some(line) = decompiler.line(opcode, receiver, data)? {
            lines.push(settle_dangling(line));
        }
    }
    let mut out = String::new();
    let body_start = usize::from(lines.first().is_some_and(|line| line.starts_with("scn ")));
    if body_start == 1 {
        out.push_str(&lines[0]);
        out.push('\n');
    }
    let ref_vars: Vec<u32> = script.refs.iter().filter_map(|r| match r { ScriptRef::Local(var) => Some(*var), _ => None }).collect();
    for var in script.locals {
        let ty = match decompiler.nvse_types.get(&var.index) {
            Some(2) => "string_var",
            Some(_) => "array_var",
            None if ref_vars.contains(&var.index) => "ref",
            None if var.is_int => "short",
            None => "float",
        };
        out.push_str(&format!("{ty} {}\n", var.name));
    }
    for line in &lines[body_start..] {
        out.push_str(line);
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_remote(_: usize, _: u16) -> Option<String> {
        None
    }

    #[test]
    fn nova_terminal_print_and_vanilla_lines() {
        // AZSMARTArrayTerminalBBSSubmenu: xNVSE Print (0x1541) of the string "f", then `SetStage Q 10` and `set x to 1`.
        let mut data = vec![0x41, 0x15, 0x07, 0x00, 0x01, 0x06, 0x00, 0x53, 0x01, 0x00, 0x66];
        data.extend([0x39, 0x10, 0x0A, 0x00, 0x02, 0x00, b'r', 0x01, 0x00, b'n', 0x0A, 0x00, 0x00, 0x00]);
        data.extend([0x15, 0x00, 0x08, 0x00, b's', 0x01, 0x00, 0x03, 0x00, b' ', b'1', b' ']);
        let refs = [ScriptRef::Form("MyQuest".into())];
        let locals = [LocalVar { index: 1, name: "x".into(), is_int: true }];
        let script = CompiledScript { name: None, data: &data, refs: &refs, locals: &locals, game: Game::Fnv };
        assert_eq!(decompile(&script, &no_remote).unwrap(), "short x\nPrint \"f\"\nSetStage MyQuest 10\nset x to 1\n");
    }

    #[test]
    fn postfix_conditions_calls_on_refs_and_remote_variables() {
        // if GetStage MyQuest >= 10 && MyQuest.done == 0 ; player.AddItem Caps001 5
        let mut data = vec![0x16, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut expr = vec![b' ', b'X', 0x3A, 0x10, 0x05, 0x00, 0x01, 0x00, b'r', 0x01, 0x00, b' ', b'1', b'0', b' ', b'>', b'=', b' ', b'r', 0x01, 0x00, b's', 0x02, 0x00, b' ', b'0', b' ', b'=', b'=', b' ', b'&', b'&'];
        data.extend((expr.len() as u16).to_le_bytes());
        data.append(&mut expr);
        let len = (data.len() - 4) as u16;
        data[2..4].copy_from_slice(&len.to_le_bytes());
        data.extend([0x1C, 0x00, 0x02, 0x00, 0x02, 0x10, 0x0F, 0x00, 0x03, 0x00, b'r', 0x03, 0x00, b'n', 0x05, 0, 0, 0, b'n', 0, 0, 0, 0]);
        data.extend([0x19, 0x00, 0x00, 0x00]);
        let refs = [ScriptRef::Form("MyQuest".into()), ScriptRef::Form("player".into()), ScriptRef::Form("Caps001".into())];
        let remote = |index: usize, var: u16| (index == 0 && var == 2).then(|| "done".to_string());
        let script = CompiledScript { name: None, data: &data, refs: &refs, locals: &[], game: Game::Fnv };
        assert_eq!(
            decompile(&script, &remote).unwrap(),
            "if ((GetStage MyQuest) >= 10) && (MyQuest.done == 0)\nplayer.AddItem Caps001 5 0\nendif\n"
        );
    }

    /// Parsed source without the spelling the GECK compiles away: case, short command names, `10` vs `10.0`,
    /// `playerref`, and arguments past a command's parameters (the GECK drops them: `StopCombat player`).
    fn normalized(source: &str, shorts: &HashMap<String, String>) -> Result<String, String> {
        use crate::ast::{Expr, FunctionCall, LValue, Stmt, VarType};
        fn name(text: &mut String, shorts: &HashMap<String, String>) {
            *text = text.to_ascii_lowercase();
            if text == "playerref" {
                *text = "player".into();
            }
            if let Some(long) = shorts.get(text.as_str()) {
                *text = long.clone();
            }
        }
        fn call(c: &mut FunctionCall, shorts: &HashMap<String, String>) {
            name(&mut c.name, shorts);
            if let Some(command) = COMMANDS.values().find(|command| command.name.eq_ignore_ascii_case(&c.name)) && command.parse == Parse::Geck {
                c.args.truncate(command.params.len());
            }
            if let Some(r) = c.receiver.as_deref_mut() {
                expr(r, shorts);
            }
            c.args.iter_mut().for_each(|a| expr(a, shorts));
        }
        fn expr(e: &mut Expr, shorts: &HashMap<String, String>) {
            match e {
                Expr::Int(n) => *e = Expr::Float(*n as f64),
                Expr::Ident(text) => name(text, shorts),
                // `ShowWarning onHit` and `ShowWarning "onHit"` compile alike.
                Expr::String(text) => {
                    let mut text = text.clone();
                    name(&mut text, shorts);
                    *e = Expr::Ident(text);
                }
                Expr::Member { receiver, name: member } => {
                    expr(receiver, shorts);
                    name(member, shorts);
                }
                Expr::BinOp { lhs, rhs, .. } => {
                    expr(lhs, shorts);
                    expr(rhs, shorts);
                }
                Expr::UnaryOp { op, operand } => {
                    expr(operand, shorts);
                    if let (crate::ast::UnaryOp::Neg, Expr::Float(value)) = (*op, operand.as_ref()) {
                        *e = Expr::Float(-value);
                    }
                }
                Expr::Call(c) => call(c, shorts),
                _ => {}
            }
        }
        fn stmts(list: &mut [Stmt], shorts: &HashMap<String, String>) {
            for s in list {
                match s {
                    Stmt::Set { target, value } => {
                        match target {
                            LValue::Var(v) => name(v, shorts),
                            LValue::Member { receiver, name: member } => {
                                expr(receiver, shorts);
                                name(member, shorts);
                            }
                            LValue::Index { .. } => {}
                        }
                        expr(value, shorts);
                    }
                    Stmt::If { cond, then_branch, elif_branches, else_branch } => {
                        expr(cond, shorts);
                        stmts(then_branch, shorts);
                        for (c, body) in elif_branches {
                            expr(c, shorts);
                            stmts(body, shorts);
                        }
                        stmts(else_branch, shorts);
                    }
                    Stmt::Call(c) => call(c, shorts),
                    _ => {}
                }
            }
        }
        let mut script = crate::parser::parse_script(source).map_err(|e| e.to_string())?;
        let mut vars: Vec<String> = script.variables.iter().map(|v| {
            let ty = match v.ty {
                VarType::Int | VarType::Short | VarType::Long => "int",
                VarType::Float => "float",
                _ => "other",
            };
            format!("{ty} {}", v.name.to_ascii_lowercase())
        }).collect();
        vars.sort();
        for block in &mut script.blocks {
            name(&mut block.event, shorts);
            if block.event == "onpackageend" {
                block.event = "onpackagedone".into();
            }
            // The GECK compiles no argument a block type has no parameter for (`Begin ScriptEffectStart X`).
            if let Some(event) = EVENTS.values().find(|event| event.name.eq_ignore_ascii_case(&block.event)) {
                block.args.truncate(event.params.len());
            }
            block.args.iter_mut().for_each(|a| expr(a, shorts));
            stmts(&mut block.statements, shorts);
        }
        Ok(format!("{vars:?}{:?}", script.blocks))
    }

    /// Decompiles every block of `B21_SCDA_CORPUS` (JSONL: SCDA hex, SCTX, refs, locals) and compares the parse of
    /// the result with the parse of the shipped source.
    #[test]
    #[ignore = "reads a script corpus dump"]
    fn round_trip_corpus() {
        let path = std::env::var("B21_SCDA_CORPUS").unwrap();
        let game = if path.contains("fo3") { Game::Fo3 } else { Game::Fnv };
        let shorts: HashMap<String, String> = tsv(include_str!("data/geck_commands.tsv"))
            .filter(|f| f.len() > 4 && !f[4].is_empty() && f[4] != f[1])
            .map(|f| (f[4].to_ascii_lowercase(), f[1].to_ascii_lowercase()))
            .collect();
        let (mut total, mut same, mut failed) = (0, 0, BTreeMap::<String, usize>::new());
        let mut samples = Vec::new();
        for line in source_vfs::read_to_string(&path).unwrap().lines() {
            let block: serde_json::Value = serde_json::from_str(line).unwrap();
            let source = block["sctx"].as_str().filter(|s| !s.trim().is_empty());
            let data: Vec<u8> = (0..block["scda"].as_str().unwrap().len() / 2)
                .map(|i| u8::from_str_radix(&block["scda"].as_str().unwrap()[i * 2..i * 2 + 2], 16).unwrap()).collect();
            let refs: Vec<ScriptRef> = block["refs"].as_array().unwrap().iter().map(|r| match r.get("local") {
                Some(var) => ScriptRef::Local(var.as_u64().unwrap() as u32),
                None => ScriptRef::Form(r["eid"].as_str().unwrap().to_string()),
            }).collect();
            let locals: Vec<LocalVar> = block["locals"].as_array().unwrap().iter().map(|v| LocalVar {
                index: v["index"].as_u64().unwrap() as u32, name: v["name"].as_str().unwrap().to_string(), is_int: v["is_int"].as_bool().unwrap(),
            }).collect();
            let remote = |index: usize, var: u16| block["refs"][index]["vars"][var.to_string()].as_str().map(str::to_string);
            let script = CompiledScript { name: block["eid"].as_str().filter(|_| block["sig"] == "SCPT"), data: &data, refs: &refs, locals: &locals, game };
            let Some(source) = source else {
                let text = decompile(&script, &remote).and_then(|text| crate::parser::parse_script(&text).map(|_| text));
                println!("=== compiled-only {} {} {} block {}:\n{}", block["sig"], block["form"], block["eid"], block["block"], match text {
                    Ok(text) => text,
                    Err(e) => format!("ERROR {e}"),
                });
                continue;
            };
            let Ok(expected) = normalized(source, &shorts) else { continue };
            total += 1;
            let reason = match decompile(&script, &remote) {
                Err(e) => e.to_string(),
                Ok(text) => match normalized(&text, &shorts) {
                    Ok(actual) if actual == expected => {
                        same += 1;
                        continue;
                    }
                    Ok(actual) => {
                        let at = actual.bytes().zip(expected.bytes()).position(|(a, b)| a != b).unwrap_or(0);
                        samples.push(format!("{} {}: decompiled …{}…\n   source …{}…\n{text}",
                            block["sig"], block["form"], &actual[at.saturating_sub(60)..(at + 100).min(actual.len())], &expected[at.saturating_sub(60)..(at + 100).min(expected.len())]));
                        "differs".into()
                    }
                    Err(e) => format!("reparse: {e}"),
                },
            };
            if !reason.starts_with("differs") && samples.len() < 40 {
                samples.push(format!("{} {} {}: {reason}\n{}", block["sig"], block["form"], block["eid"], source.lines().take(25).collect::<Vec<_>>().join("\n")));
            }
            let key: String = reason.chars().take(70).collect();
            *failed.entry(key).or_default() += 1;
        }
        println!("{same} of {total} blocks round-trip ({:.2}%)", 100.0 * same as f64 / total as f64);
        let mut reasons: Vec<_> = failed.into_iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(&a.1));
        for (reason, count) in reasons.iter().take(25) {
            println!("{count:6} {reason}");
        }
        for sample in samples {
            println!("--- {sample}");
        }
    }

    /// Nova INFO 6034F9A: `Let AZMalpaisSniperQuest.<variable 6> := 66` after the quest script lost variable 6.
    #[test]
    fn writes_to_deleted_variables_become_comments_and_reads_zero() {
        let data = [0x39, 0x15, 0x0C, 0x00, 0x01, 0x0B, 0x00, 0x56, 0x01, 0x01, 0x00, 0x06, 0x00, 0x42, 0x42, 0x00,
            0x15, 0x00, 0x0E, 0x00, b'r', 0x01, 0x00, b's', 0x01, 0x00, 0x06, 0x00, b'r', 0x01, 0x00, b's', 0x06, 0x00];
        let refs = [ScriptRef::Form("AZMalpaisSniperQuest".into())];
        let remote = |_: usize, var: u16| (var == 1).then(|| "iEsteemCounter".to_string());
        let script = CompiledScript { name: None, data: &data, refs: &refs, locals: &[], game: Game::Fnv };
        let text = decompile(&script, &remote).unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), [
            "; Let AZMalpaisSniperQuest variable 6 := 66 (that variable no longer exists in its script: the game writes nothing)",
            "set AZMalpaisSniperQuest.iEsteemCounter to 0",
        ]);
    }
}
