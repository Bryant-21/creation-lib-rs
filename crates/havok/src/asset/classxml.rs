//! Rebuilds the bundled class descriptors (`resources/classxml`) from the reflection tables in
//! Fallout4.exe. The executable stores no class signatures but computes them from those tables at run
//! time; [`class_signature`] does the same, and the dump checks it against every signature the game's
//! own packfiles carry.
//!
//! The executable keeps member and enum tables as static data but builds each class record at
//! start-up: a short routine per class loads the record's fields into argument registers and stack
//! slots and calls one shared constructor. [`run`] follows just the instruction forms those routines
//! use.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use crate::error::{HavokError, HavokResult};
use crate::hkx::packfile::{HKX_MAGIC, parse_classnames, parse_header, parse_sections};

#[derive(Debug, Default)]
pub struct ClassDump {
    pub classes: usize,
    pub packfiles: usize,
    /// Classes whose computed signature equals the one the game's packfiles give.
    pub checked: usize,
    /// Classes the game's packfiles give more than one signature, so they check nothing.
    pub conflicting: Vec<String>,
    /// Start addresses of class set-up routines the decoder could not follow.
    pub undecoded: Vec<u64>,
}

/// Dump every class Fallout4.exe describes into `out_dir` (which must be empty or absent). Every
/// signature is checked against the hk_2014 packfiles in `.hkx` and `.nif` files under
/// `game_data`; a mismatch fails the dump.
pub fn dump_fo4_classxml(exe: &Path, game_data: &Path, out_dir: &Path) -> HavokResult<ClassDump> {
    if std::fs::read_dir(out_dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(invalid(format!(
            "output directory is not empty: {}",
            out_dir.display()
        )));
    }
    let mut image = Image::parse(std::fs::read(exe).map_err(io(exe, "read"))?)?;
    let ctor = find_class_ctor(&image)?;
    let (classes, undecoded) = decode_classes(&image, ctor);
    image.patched = member_enum_fixups(&image, &classes);
    let (signatures, conflicting, packfiles) = collect_signatures(game_data)?;

    let by_address: HashMap<u64, &RawClass> =
        classes.iter().map(|class| (class.this, class)).collect();
    let mut by_name: BTreeMap<&str, &RawClass> = BTreeMap::new();
    for class in &classes {
        let kept = by_name.entry(class.name.as_str()).or_insert(class);
        // The executable carries older copies of its reflection classes beside the current ones.
        if (class.version, class.size) > (kept.version, kept.size) {
            *kept = class;
        }
    }
    let names = MemberNames::new(&image, &by_name)?;
    check_reflection_layout(&image, &by_name)?;

    std::fs::create_dir_all(out_dir).map_err(io(out_dir, "create_dir_all"))?;
    let mut index = BTreeMap::new();
    let mut checked = 0;
    let mut mismatched = Vec::new();
    for (name, class) in &by_name {
        let signature = class_signature(&image, class, &by_address, &names)?;
        match signatures.get(*name) {
            Some(&game) if game == signature => checked += 1,
            Some(&game) => mismatched.push(format!(
                "{name} ({signature:#010x}, game files {game:#010x})"
            )),
            None => {}
        }
        let xml = class_xml(&image, class, &by_address, &names, signature)?;
        let file = format!("{name}_{}.xml", class.version);
        std::fs::write(out_dir.join(&file), xml).map_err(io(out_dir, "write"))?;
        index.insert(name.to_string(), file);
    }
    if !mismatched.is_empty() {
        return Err(invalid(format!(
            "computed signatures differ from the game's packfiles: {}",
            mismatched.join(", ")
        )));
    }
    let index_json = serde_json::to_string_pretty(&index).expect("index serializes");
    std::fs::write(out_dir.join("_index.json"), index_json).map_err(io(out_dir, "write"))?;

    Ok(ClassDump {
        classes: by_name.len(),
        packfiles,
        checked,
        conflicting,
        undecoded,
    })
}

fn invalid(message: impl Into<String>) -> HavokError {
    HavokError::InvalidInput(message.into())
}

fn io<'a>(path: &'a Path, operation: &'static str) -> impl Fn(std::io::Error) -> HavokError + 'a {
    move |source| HavokError::Io {
        path: path.display().to_string(),
        operation,
        source,
    }
}

struct Section {
    va: u64,
    len: u64,
    raw: usize,
    code: bool,
}

struct Image {
    bytes: Vec<u8>,
    sections: Vec<Section>,
    /// Function ranges from the exception directory, sorted by start.
    functions: Vec<(u64, u64)>,
    /// Pointers the start-up code writes over static data.
    patched: HashMap<u64, u64>,
}

impl Image {
    fn parse(bytes: Vec<u8>) -> HavokResult<Self> {
        let bad = |what: &str| invalid(format!("not a 64-bit PE image: {what}"));
        let u16_at = |o: usize| {
            bytes
                .get(o..o + 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
        };
        let u32_at = |o: usize| {
            bytes
                .get(o..o + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let pe = u32_at(0x3c).ok_or_else(|| bad("DOS header"))? as usize;
        if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err(bad("PE signature"));
        }
        let count = u16_at(pe + 6).ok_or_else(|| bad("COFF header"))? as usize;
        let optional_size = u16_at(pe + 20).ok_or_else(|| bad("COFF header"))? as usize;
        let optional = pe + 24;
        if u16_at(optional) != Some(0x20b) {
            return Err(bad("optional header"));
        }
        let base = bytes
            .get(optional + 24..optional + 32)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
            .ok_or_else(|| bad("image base"))?;
        let exceptions = optional + 112 + 3 * 8;
        let (pdata_rva, pdata_size) = u32_at(exceptions)
            .zip(u32_at(exceptions + 4))
            .ok_or_else(|| bad("exception directory"))?;
        let mut sections = Vec::new();
        for i in 0..count {
            let header = optional + optional_size + i * 40;
            let field = |o: usize| u32_at(header + o).ok_or_else(|| bad("section table"));
            let (virtual_size, va, raw_size, raw) = (field(8)?, field(12)?, field(16)?, field(20)?);
            sections.push(Section {
                va: base + u64::from(va),
                len: u64::from(virtual_size.min(raw_size)),
                raw: raw as usize,
                code: field(36)? & 0x2000_0000 != 0,
            });
        }
        let mut image = Self {
            bytes,
            sections,
            functions: Vec::new(),
            patched: HashMap::new(),
        };
        let pdata = image
            .slice(base + u64::from(pdata_rva), pdata_size as usize)
            .ok_or_else(|| bad("exception directory"))?;
        let mut functions: Vec<(u64, u64)> = pdata
            .chunks_exact(12)
            .map(|entry| {
                let rva =
                    |o: usize| u64::from(u32::from_le_bytes(entry[o..o + 4].try_into().unwrap()));
                (base + rva(0), base + rva(4))
            })
            .collect();
        functions.sort_unstable();
        image.functions = functions;
        Ok(image)
    }

    fn slice(&self, va: u64, len: usize) -> Option<&[u8]> {
        let section = self
            .sections
            .iter()
            .find(|s| va >= s.va && va < s.va + s.len)?;
        if va - section.va + len as u64 > section.len {
            return None;
        }
        let start = section.raw + (va - section.va) as usize;
        self.bytes.get(start..start + len)
    }

    fn code_sections(&self) -> impl Iterator<Item = (u64, &[u8])> {
        self.sections
            .iter()
            .filter(|s| s.code)
            .filter_map(|s| Some((s.va, self.bytes.get(s.raw..s.raw + s.len as usize)?)))
    }

    fn function_at(&self, va: u64) -> Option<(u64, u64)> {
        let index = self
            .functions
            .partition_point(|&(start, _)| start <= va)
            .checked_sub(1)?;
        let (start, end) = self.functions[index];
        (va < end).then_some((start, end))
    }

    fn u64(&self, va: u64) -> Option<u64> {
        if let Some(value) = self.patched.get(&va) {
            return Some(*value);
        }
        self.slice(va, 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn u32(&self, va: u64) -> Option<u32> {
        self.slice(va, 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn u16(&self, va: u64) -> Option<u16> {
        self.slice(va, 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn u8(&self, va: u64) -> Option<u8> {
        self.slice(va, 1).map(|b| b[0])
    }

    /// A NUL-terminated name. Names go into XML attributes unescaped, so anything outside
    /// printable ASCII or containing a quote, `&` or `<` is rejected.
    fn name(&self, va: u64) -> Option<&str> {
        let section = self
            .sections
            .iter()
            .find(|s| va >= s.va && va < s.va + s.len)?;
        let rest = self.slice(va, (section.va + section.len - va) as usize)?;
        let text = &rest[..rest.iter().position(|&b| b == 0)?];
        let printable = text
            .iter()
            .all(|&b| (0x20..0x7f).contains(&b) && !b"'&<".contains(&b));
        (printable && !text.is_empty()).then(|| std::str::from_utf8(text).unwrap())
    }

    fn name_or_err(&self, va: u64, what: &str) -> HavokResult<&str> {
        self.name(va)
            .ok_or_else(|| invalid(format!("unreadable {what} name at {va:#x}")))
    }
}

fn rip_disp(code: &[u8], at: usize) -> i64 {
    i64::from(i32::from_le_bytes(code[at..at + 4].try_into().unwrap()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Val {
    Imm(u64),
    /// Relative to the stack pointer at the start of the decoded code.
    Stack(i64),
}

enum Base {
    Rip,
    Reg(usize),
    Absolute,
}

enum Rm {
    Reg(usize),
    Mem(Base, i64),
}

const RSP: usize = 4;
/// rax, rcx, rdx and r8-r11: a call may change them.
const VOLATILE: [usize; 7] = [0, 1, 2, 8, 9, 10, 11];
/// rcx, rdx, r8, r9, then the ten stack arguments from rsp+0x20.
type CallArgs = [Option<u64>; 14];

/// Decode `code` (at address `va`) until `ret`, `int3`, or `on_call` returns true, tracking the
/// registers and stack slots the class set-up routines write. `load` reads static data. Any
/// instruction outside the supported forms stops decoding with its address as the error.
fn run(
    code: &[u8],
    va: u64,
    load: &dyn Fn(u64) -> Option<u64>,
    on_call: &mut dyn FnMut(u64, &CallArgs) -> bool,
) -> Result<(), u64> {
    let mut regs: [Option<Val>; 16] = [None; 16];
    regs[RSP] = Some(Val::Stack(0));
    let mut stack: HashMap<i64, u64> = HashMap::new();
    let mut ip = 0;
    while ip < code.len() {
        let at = va + ip as u64;
        let byte = |p: usize| code.get(p).copied().ok_or(at);
        let mut p = ip;
        let rex = if (0x40..=0x4f).contains(&byte(p)?) {
            p += 1;
            code[p - 1]
        } else {
            0
        };
        let wide = rex & 8 != 0;
        let width = |value: u64| if wide { value } else { value & 0xffff_ffff };
        let op = byte(p)?;
        p += 1;
        match op {
            0xc3 | 0xcc => return Ok(()),
            0xe8 => {
                let rel = rip_disp(code.get(..p + 4).ok_or(at)?, p);
                p += 4;
                let target = (va + p as u64).wrapping_add_signed(rel);
                let rsp = match regs[RSP] {
                    Some(Val::Stack(offset)) => offset,
                    _ => return Err(at),
                };
                let mut args: CallArgs = [None; 14];
                for (slot, reg) in args.iter_mut().zip([1, 2, 8, 9]) {
                    *slot = match regs[reg] {
                        Some(Val::Imm(value)) => Some(value),
                        _ => None,
                    };
                }
                for (k, slot) in args[4..].iter_mut().enumerate() {
                    *slot = stack.get(&(rsp + 0x20 + 8 * k as i64)).copied();
                }
                if on_call(target, &args) {
                    return Ok(());
                }
                for reg in VOLATILE {
                    regs[reg] = None;
                }
            }
            0x50..=0x57 | 0x58..=0x5f => {
                let reg = usize::from(op & 7) | usize::from(rex & 1) << 3;
                let Some(Val::Stack(rsp)) = regs[RSP] else {
                    return Err(at);
                };
                if op < 0x58 {
                    match regs[reg] {
                        Some(Val::Imm(value)) => stack.insert(rsp - 8, value),
                        _ => stack.remove(&(rsp - 8)),
                    };
                    regs[RSP] = Some(Val::Stack(rsp - 8));
                } else {
                    regs[reg] = stack.get(&rsp).map(|&value| Val::Imm(value));
                    regs[RSP] = Some(Val::Stack(rsp + 8));
                }
            }
            0xb8..=0xbf => {
                let reg = usize::from(op - 0xb8) | usize::from(rex & 1) << 3;
                let len = if wide { 8 } else { 4 };
                let imm = code.get(p..p + len).ok_or(at)?;
                p += len;
                let mut buf = [0u8; 8];
                buf[..len].copy_from_slice(imm);
                regs[reg] = Some(Val::Imm(u64::from_le_bytes(buf)));
            }
            0x89 | 0x8b | 0x8d | 0x31 | 0x33 | 0xc7 | 0x81 | 0x83 => {
                let (reg, rm, len) = modrm(code, p, rex).ok_or(at)?;
                p += len;
                let imm_len = match op {
                    0xc7 | 0x81 => 4,
                    0x83 => 1,
                    _ => 0,
                };
                let imm = match imm_len {
                    4 => i64::from(i32::from_le_bytes(
                        code.get(p..p + 4).ok_or(at)?.try_into().unwrap(),
                    )),
                    1 => i64::from(byte(p)? as i8),
                    _ => 0,
                };
                p += imm_len;
                let next = va + p as u64;
                let address = |base: &Base, disp: i64| match base {
                    Base::Rip => Some(Val::Imm(next.wrapping_add_signed(disp))),
                    Base::Absolute => Some(Val::Imm(disp as u64)),
                    Base::Reg(r) => match regs[*r]? {
                        Val::Imm(value) => Some(Val::Imm(value.wrapping_add_signed(disp))),
                        Val::Stack(offset) => Some(Val::Stack(offset + disp)),
                    },
                };
                match (op, rm) {
                    (0x8d, Rm::Mem(base, disp)) => {
                        regs[reg] = match address(&base, disp) {
                            Some(Val::Imm(value)) => Some(Val::Imm(width(value))),
                            stack_address if wide => stack_address,
                            _ => None,
                        };
                    }
                    (0x89, Rm::Reg(dst)) | (0x8b, Rm::Reg(dst)) => {
                        let (dst, src) = if op == 0x89 { (dst, reg) } else { (reg, dst) };
                        regs[dst] = match regs[src] {
                            Some(Val::Imm(value)) => Some(Val::Imm(width(value))),
                            stack_value if wide => stack_value,
                            _ => None,
                        };
                    }
                    (0x89, Rm::Mem(base, disp)) | (0xc7, Rm::Mem(base, disp)) => {
                        let value = match (op, regs[reg]) {
                            (0xc7, _) if reg == 0 => Some(width(imm as u64)),
                            (0xc7, _) => return Err(at),
                            (_, Some(Val::Imm(value))) => Some(width(value)),
                            _ => None,
                        };
                        // Stores to static data are the start-up code's own business, not an argument.
                        if let Some(Val::Stack(offset)) = address(&base, disp) {
                            match value {
                                Some(value) => stack.insert(offset, value),
                                None => stack.remove(&offset),
                            };
                        }
                    }
                    (0x8b, Rm::Mem(base, disp)) => {
                        regs[reg] = match address(&base, disp) {
                            Some(Val::Stack(offset)) => {
                                stack.get(&offset).map(|&value| Val::Imm(width(value)))
                            }
                            Some(Val::Imm(addr)) => load(addr).map(|value| Val::Imm(width(value))),
                            None => None,
                        };
                    }
                    (0xc7, Rm::Reg(dst)) if reg == 0 => {
                        regs[dst] = Some(Val::Imm(width(imm as u64)))
                    }
                    (0x31 | 0x33, Rm::Reg(other)) if other == reg => regs[reg] = Some(Val::Imm(0)),
                    (0x81 | 0x83, Rm::Reg(RSP)) if reg == 0 || reg == 5 => {
                        let Some(Val::Stack(rsp)) = regs[RSP] else {
                            return Err(at);
                        };
                        regs[RSP] = Some(Val::Stack(if reg == 0 { rsp + imm } else { rsp - imm }));
                    }
                    _ => return Err(at),
                }
            }
            _ => return Err(at),
        }
        ip = p;
    }
    Ok(())
}

/// The ModRM operand at `p`: the reg field, the r/m operand, and the bytes used. Indexed
/// addressing is not used by the class set-up routines and returns `None`.
fn modrm(code: &[u8], p: usize, rex: u8) -> Option<(usize, Rm, usize)> {
    let byte = *code.get(p)?;
    let (mode, reg, rm) = (
        byte >> 6,
        usize::from((byte >> 3) & 7) | usize::from(rex & 4) << 1,
        byte & 7,
    );
    if mode == 3 {
        return Some((reg, Rm::Reg(usize::from(rm) | usize::from(rex & 1) << 3), 1));
    }
    let mut len = 1;
    let base = if rm == 4 {
        let sib = *code.get(p + 1)?;
        len += 1;
        if ((sib >> 3) & 7) | (rex & 2) << 2 != 4 {
            return None;
        }
        match sib & 7 {
            5 if mode == 0 => Base::Absolute,
            b => Base::Reg(usize::from(b) | usize::from(rex & 1) << 3),
        }
    } else if rm == 5 && mode == 0 {
        Base::Rip
    } else {
        Base::Reg(usize::from(rm) | usize::from(rex & 1) << 3)
    };
    let disp = match (mode, &base) {
        (0, Base::Rip | Base::Absolute) | (2, _) => {
            let disp = rip_disp(code.get(..p + len + 4)?, p + len);
            len += 4;
            disp
        }
        (1, _) => {
            len += 1;
            i64::from(*code.get(p + len - 1)? as i8)
        }
        _ => 0,
    };
    Some((reg, Rm::Mem(base, disp), len))
}

struct RawClass {
    this: u64,
    name: String,
    parent: u64,
    size: u64,
    interfaces: u64,
    enums: u64,
    num_enums: u64,
    members: u64,
    num_members: u64,
    version: u64,
}

const MEMBER_SIZE: u64 = 40;
const ENUM_SIZE: u64 = 40;
const ENUM_ITEM_SIZE: u64 = 16;

/// The constructor every class set-up routine calls: the routine that builds the class named
/// `hkClass` loads that name into rdx and then calls it.
fn find_class_ctor(image: &Image) -> HavokResult<u64> {
    let mut names = HashSet::new();
    for section in image.sections.iter().filter(|s| !s.code) {
        let Some(data) = image
            .bytes
            .get(section.raw..section.raw + section.len as usize)
        else {
            continue;
        };
        for (at, window) in data.windows(9).enumerate() {
            if window == b"\0hkClass\0" {
                names.insert(section.va + at as u64 + 1);
            }
        }
    }
    let mut calls: BTreeMap<u64, usize> = BTreeMap::new();
    for (va, code) in image.code_sections() {
        for at in 0..code.len().saturating_sub(7) {
            // lea rdx, [rip+disp32]
            if code[at..at + 3] != [0x48, 0x8d, 0x15] {
                continue;
            }
            let target = (va + at as u64 + 7).wrapping_add_signed(rip_disp(code, at + 3));
            if names.contains(&target) {
                let load = |addr: u64| image.u64(addr);
                let _ = run(&code[at..], va + at as u64, &load, &mut |callee, _| {
                    *calls.entry(callee).or_default() += 1;
                    true
                });
            }
        }
    }
    calls
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(ctor, _)| ctor)
        .ok_or_else(|| invalid("no routine builds the class named hkClass"))
}

fn decode_classes(image: &Image, ctor: u64) -> (Vec<RawClass>, Vec<u64>) {
    let mut routines = BTreeSet::new();
    for (va, code) in image.code_sections() {
        for at in 0..code.len().saturating_sub(5) {
            if code[at] == 0xe8
                && (va + at as u64 + 5).wrapping_add_signed(rip_disp(code, at + 1)) == ctor
            {
                routines.extend(image.function_at(va + at as u64));
            }
        }
    }
    let load = |addr: u64| image.u64(addr);
    let mut classes = Vec::new();
    let mut undecoded = Vec::new();
    for (start, end) in routines {
        let Some(code) = image.slice(start, (end - start) as usize) else {
            undecoded.push(start);
            continue;
        };
        let mut complete = true;
        let result = run(code, start, &load, &mut |callee, args| {
            if callee != ctor {
                return false;
            }
            let class = args
                .iter()
                .all(Option::is_some)
                .then(|| (*args).map(Option::unwrap))
                .and_then(|a| {
                    Some(RawClass {
                        this: a[0],
                        name: image.name(a[1])?.to_string(),
                        parent: a[2],
                        size: a[3] & 0xffff_ffff,
                        interfaces: a[5] & 0xffff_ffff,
                        enums: a[6],
                        num_enums: a[7] & 0xffff_ffff,
                        members: a[8],
                        num_members: a[9] & 0xffff_ffff,
                        version: a[13] & 0xffff_ffff,
                    })
                });
            match class {
                Some(class) => classes.push(class),
                None => complete = false,
            }
            // Each routine builds one class; what follows the call is not part of it.
            true
        });
        if result.is_err() || !complete {
            undecoded.push(start);
        }
    }
    (classes, undecoded)
}

/// Some member records get their enum pointer at start-up, copied from a pointer variable:
/// `mov reg, [rip+variable]` then one or more `mov [rip+member.enum], reg`.
fn member_enum_fixups(image: &Image, classes: &[RawClass]) -> HashMap<u64, u64> {
    let fields: HashSet<u64> = classes
        .iter()
        .flat_map(|class| (0..class.num_members).map(move |i| class.members + i * MEMBER_SIZE + 16))
        .filter(|&field| image.u64(field) == Some(0))
        .collect();
    let mut patched = HashMap::new();
    for (va, code) in image.code_sections() {
        for at in 7..code.len().saturating_sub(7) {
            let (rex, op, modrm) = (code[at], code[at + 1], code[at + 2]);
            if rex & 0xfb != 0x48 || op != 0x89 || modrm & 0xc7 != 0x05 {
                continue;
            }
            let field = (va + at as u64 + 7).wrapping_add_signed(rip_disp(code, at + 3));
            if !fields.contains(&field) {
                continue;
            }
            let mut load = at - 7;
            while load >= 7 && code[load..load + 3] == [rex, 0x89, modrm] {
                load -= 7;
            }
            if code[load..load + 3] != [rex, 0x8b, modrm] {
                continue;
            }
            let variable = (va + load as u64 + 7).wrapping_add_signed(rip_disp(code, load + 3));
            if let Some(value) = image.u64(variable).filter(|&value| value != 0) {
                patched.insert(field, value);
            }
        }
    }
    patched
}

struct MemberNames {
    types: HashMap<u8, String>,
    flags: Vec<(String, u16)>,
    enum_type: u8,
    flags_type: u8,
    pointer_type: u8,
    zero_type: u8,
    serialize_ignored: u16,
}

impl MemberNames {
    fn new(image: &Image, classes: &BTreeMap<&str, &RawClass>) -> HavokResult<Self> {
        let member = classes
            .get("hkClassMember")
            .ok_or_else(|| invalid("no hkClassMember class"))?;
        let mut types = HashMap::new();
        let mut flags = Vec::new();
        for i in 0..member.num_enums {
            let (name, items, _) = read_enum(image, member.enums + i * ENUM_SIZE)?;
            match name {
                "Type" => {
                    for (item, value) in items.into_iter().rev() {
                        types.insert(value as u8, item.to_string());
                    }
                }
                "FlagValues" => {
                    flags = items
                        .into_iter()
                        .map(|(item, value)| (item.to_string(), value as u16))
                        .collect()
                }
                _ => {}
            }
        }
        let type_value = |name: &str| {
            types
                .iter()
                .find(|(_, item)| item.as_str() == name)
                .map(|(value, _)| *value)
                .ok_or_else(|| invalid(format!("hkClassMember has no {name} type")))
        };
        let (enum_type, flags_type) = (type_value("TYPE_ENUM")?, type_value("TYPE_FLAGS")?);
        let (pointer_type, zero_type) = (type_value("TYPE_POINTER")?, type_value("TYPE_ZERO")?);
        let serialize_ignored = flags
            .iter()
            .find(|(item, _)| item == "SERIALIZE_IGNORED")
            .map(|(_, value)| *value)
            .ok_or_else(|| invalid("hkClassMember has no SERIALIZE_IGNORED flag"))?;
        Ok(Self {
            types,
            flags,
            enum_type,
            flags_type,
            pointer_type,
            zero_type,
            serialize_ignored,
        })
    }

    /// The width in bits of an integer member type, from its name (`TYPE_UINT32` is 32).
    fn storage_bits(&self, value: u8) -> HavokResult<u16> {
        let name = self.type_name(value)?;
        let digits = name.trim_start_matches(|c: char| !c.is_ascii_digit());
        digits
            .parse()
            .map_err(|_| invalid(format!("enum storage type {name} is not an integer")))
    }

    fn type_name(&self, value: u8) -> HavokResult<&str> {
        self.types
            .get(&value)
            .map(String::as_str)
            .ok_or_else(|| invalid(format!("unknown member type {value}")))
    }

    fn flags(&self, value: u16) -> HavokResult<String> {
        if value == 0 {
            if let Some((name, _)) = self.flags.iter().find(|(_, v)| *v == 0) {
                return Ok(name.clone());
            }
        }
        let mut names = Vec::new();
        let mut covered = 0;
        for (name, bits) in &self.flags {
            if *bits != 0 && value & bits == *bits && covered & bits == 0 {
                names.push(name.as_str());
                covered |= bits;
            }
        }
        if covered != value {
            return Err(invalid(format!("member flags {value:#x} have no names")));
        }
        Ok(names.join(" | "))
    }
}

fn read_enum(image: &Image, va: u64) -> HavokResult<(&str, Vec<(&str, i32)>, u32)> {
    let field = |o: u64| {
        image
            .u64(va + o)
            .ok_or_else(|| invalid(format!("unreadable enum at {va:#x}")))
    };
    let name = image.name_or_err(field(0)?, "enum")?;
    let items = field(8)?;
    let count = image
        .u32(va + 16)
        .ok_or_else(|| invalid(format!("unreadable enum at {va:#x}")))?;
    let flags = image.u32(va + 32).unwrap_or(0);
    let mut values = Vec::new();
    for i in 0..u64::from(count) {
        let item = items + i * ENUM_ITEM_SIZE;
        let value = image
            .u32(item)
            .ok_or_else(|| invalid(format!("unreadable enum item at {item:#x}")))?
            as i32;
        let item_name = image.name_or_err(image.u64(item + 8).unwrap_or(0), "enum item")?;
        values.push((item_name, value));
    }
    Ok((name, values, flags))
}

/// The fixed record layouts above must be the ones the executable describes for its own
/// reflection classes.
fn check_reflection_layout(image: &Image, classes: &BTreeMap<&str, &RawClass>) -> HavokResult<()> {
    let expected: [(&str, u64, &[(&str, u16)]); 3] = [
        (
            "hkClassMember",
            MEMBER_SIZE,
            &[
                ("name", 0),
                ("class", 8),
                ("enum", 16),
                ("type", 24),
                ("subtype", 25),
                ("cArraySize", 26),
                ("flags", 28),
                ("offset", 30),
            ],
        ),
        (
            "hkClassEnum",
            ENUM_SIZE,
            &[("name", 0), ("items", 8), ("flags", 32)],
        ),
        (
            "hkClassEnumItem",
            ENUM_ITEM_SIZE,
            &[("value", 0), ("name", 8)],
        ),
    ];
    for (class_name, size, fields) in expected {
        let class = classes
            .get(class_name)
            .ok_or_else(|| invalid(format!("no {class_name} class")))?;
        let members: HashMap<&str, u16> = (0..class.num_members)
            .filter_map(|i| {
                let member = class.members + i * MEMBER_SIZE;
                Some((image.name(image.u64(member)?)?, image.u16(member + 30)?))
            })
            .collect();
        let matches = fields
            .iter()
            .all(|(name, offset)| members.get(name) == Some(offset));
        if class.size != size || !matches {
            return Err(invalid(format!(
                "{class_name} does not have the expected record layout"
            )));
        }
    }
    Ok(())
}

/// A class signature as the executable computes it: an inverted CRC-32 (reflected, polynomial
/// 0xEDB88320, seeded with all ones) over the hashed description of the class and then of each of
/// its parents.
fn class_signature(
    image: &Image,
    class: &RawClass,
    by_address: &HashMap<u64, &RawClass>,
    names: &MemberNames,
) -> HavokResult<u32> {
    let mut crc = Crc(u32::MAX);
    hash_chain(&mut crc, image, class, by_address, names, 0)?;
    Ok(!crc.0)
}

struct Crc(u32);

impl Crc {
    fn bytes(&mut self, data: &[u8]) {
        for &byte in data {
            self.0 ^= u32::from(byte);
            for _ in 0..8 {
                self.0 = if self.0 & 1 != 0 {
                    (self.0 >> 1) ^ 0xedb8_8320
                } else {
                    self.0 >> 1
                };
            }
        }
    }

    fn u16(&mut self, value: u16) {
        self.bytes(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }
}

fn hash_chain(
    crc: &mut Crc,
    image: &Image,
    class: &RawClass,
    by_address: &HashMap<u64, &RawClass>,
    names: &MemberNames,
    depth: usize,
) -> HavokResult<()> {
    if depth > 64 {
        return Err(invalid(format!(
            "{} nests or inherits too deeply",
            class.name
        )));
    }
    let mut current = Some(class);
    while let Some(c) = current {
        hash_class(crc, image, c, by_address, names, depth + 1)?;
        current = by_address.get(&c.parent).copied();
    }
    Ok(())
}

/// One class: interface count, its enums, then each member (an embedded struct's own classes
/// first, then the member's enum, name and type), with the enum and member counts after each list.
fn hash_class(
    crc: &mut Crc,
    image: &Image,
    class: &RawClass,
    by_address: &HashMap<u64, &RawClass>,
    names: &MemberNames,
    depth: usize,
) -> HavokResult<()> {
    crc.u32(class.interfaces as u32);
    for i in 0..class.num_enums {
        hash_enum(crc, image, class.enums + i * ENUM_SIZE)?;
    }
    crc.u32(class.num_enums as u32);
    for i in 0..class.num_members {
        let at = class.members + i * MEMBER_SIZE;
        let unreadable = || invalid(format!("unreadable member of {} at {at:#x}", class.name));
        let qword = |o: u64| image.u64(at + o).ok_or_else(unreadable);
        let byte = |o: u64| image.u8(at + o).ok_or_else(unreadable);
        let word = |o: u64| image.u16(at + o).ok_or_else(unreadable);
        let (kind, subtype, array, raw_flags) = (byte(24)?, byte(25)?, word(26)?, word(28)?);
        let (mut hashed_kind, mut hashed_subtype, mut flags, mut extra) =
            (u16::from(kind), u16::from(subtype), raw_flags, 0);
        if kind == names.enum_type || kind == names.flags_type {
            flags ^= names.storage_bits(subtype)?;
            hashed_subtype = 0;
        }
        if flags & names.serialize_ignored != 0 {
            flags ^= names.serialize_ignored;
            extra = hashed_subtype;
            hashed_subtype = hashed_kind;
            hashed_kind = u16::from(names.zero_type);
        }
        let member_class = qword(8)?;
        if member_class != 0 && kind != names.pointer_type && subtype != names.pointer_type {
            let nested = by_address.get(&member_class).ok_or_else(|| {
                invalid(format!(
                    "{} refers to an unknown class at {member_class:#x}",
                    class.name
                ))
            })?;
            hash_chain(crc, image, nested, by_address, names, depth)?;
        }
        let member_enum = qword(16)?;
        if member_enum != 0 {
            hash_enum(crc, image, member_enum)?;
        }
        crc.bytes(image.name_or_err(qword(0)?, "member")?.as_bytes());
        crc.u16(hashed_kind);
        crc.u16(hashed_subtype);
        if extra != 0 {
            crc.u16(extra);
        }
        crc.u16(array);
        crc.u16(flags);
    }
    crc.u32(class.num_members as u32);
    Ok(())
}

/// An enum: its name, each item's name and value, then the item count.
fn hash_enum(crc: &mut Crc, image: &Image, va: u64) -> HavokResult<()> {
    let (name, items, _) = read_enum(image, va)?;
    crc.bytes(name.as_bytes());
    for (item, value) in &items {
        crc.bytes(item.as_bytes());
        crc.u32(*value as u32);
    }
    crc.u32(items.len() as u32);
    Ok(())
}

fn class_xml(
    image: &Image,
    class: &RawClass,
    by_address: &HashMap<u64, &RawClass>,
    names: &MemberNames,
    signature: u32,
) -> HavokResult<String> {
    let class_name = |va: u64| {
        by_address.get(&va).map(|c| c.name.as_str()).ok_or_else(|| {
            invalid(format!(
                "{} refers to an unknown class at {va:#x}",
                class.name
            ))
        })
    };
    let mut virtual_class = false;
    let mut ancestor = Some(class);
    for _ in 0..64 {
        let Some(c) = ancestor else { break };
        virtual_class |= c.interfaces > 0;
        ancestor = by_address.get(&c.parent).copied();
    }
    let tag = if virtual_class { "class" } else { "struct" };

    let mut xml = format!(
        "<{tag} name='{}' version='{}' signature='{signature:#010x}'",
        class.name, class.version
    );
    if class.parent != 0 {
        let _ = write!(xml, " parent='{}'", class_name(class.parent)?);
    }
    xml.push_str(">\n");
    if class.num_enums > 0 {
        xml.push_str("\t<enums>\n");
        for i in 0..class.num_enums {
            let (name, items, flags) = read_enum(image, class.enums + i * ENUM_SIZE)?;
            let _ = writeln!(xml, "\t\t<enum name='{name}' flags='{flags:08x}'>");
            for (item, value) in items {
                let _ = writeln!(xml, "\t\t\t<enumitem name='{item}' value='{value}'/>");
            }
            xml.push_str("\t\t</enum>\n");
        }
        xml.push_str("\t</enums>\n");
    }
    xml.push_str("\t<members>\n");
    for i in 0..class.num_members {
        let at = class.members + i * MEMBER_SIZE;
        let unreadable = || invalid(format!("unreadable member of {} at {at:#x}", class.name));
        let name = image.name_or_err(image.u64(at).ok_or_else(unreadable)?, "member")?;
        let _ = write!(xml, "\t\t<member name='{name}'");
        let member_class = image.u64(at + 8).ok_or_else(unreadable)?;
        if member_class != 0 {
            let _ = write!(xml, " ctype='{}'", class_name(member_class)?);
        }
        let member_enum = image.u64(at + 16).ok_or_else(unreadable)?;
        if member_enum != 0 {
            let _ = write!(xml, " etype='{}'", read_enum(image, member_enum)?.0);
        }
        let byte = |o: u64| image.u8(at + o).ok_or_else(unreadable);
        let word = |o: u64| image.u16(at + o).ok_or_else(unreadable);
        let _ = writeln!(
            xml,
            " offset='{}' vtype='{}' vsubtype='{}' arrsize='{}' flags='{}'/>",
            word(30)?,
            names.type_name(byte(24)?)?,
            names.type_name(byte(25)?)?,
            word(26)? as i16,
            names.flags(word(28)?)?,
        );
    }
    xml.push_str("\t</members>\n");
    let _ = writeln!(xml, "</{tag}>");
    Ok(xml)
}

/// Class signatures from every hk_2014 packfile in `.hkx` files, and embedded in `.nif` files,
/// under `dir`. Returns the signatures, the classes the files disagree on, and the packfile count.
fn collect_signatures(dir: &Path) -> HavokResult<(HashMap<String, u32>, Vec<String>, usize)> {
    let mut seen: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut packfiles = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        for entry in std::fs::read_dir(&path).map_err(io(&path, "read_dir"))? {
            let entry = entry.map_err(io(&path, "read_dir"))?;
            let file = entry.path();
            if entry.file_type().map_err(io(&file, "file_type"))?.is_dir() {
                pending.push(file);
                continue;
            }
            let extension = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            if !extension.eq_ignore_ascii_case("hkx") && !extension.eq_ignore_ascii_case("nif") {
                continue;
            }
            let data = std::fs::read(&file).map_err(io(&file, "read"))?;
            for start in data
                .windows(HKX_MAGIC.len())
                .enumerate()
                .filter(|(_, w)| *w == HKX_MAGIC)
                .map(|(at, _)| at)
            {
                let blob = &data[start..];
                let Ok(header) = parse_header(blob) else {
                    continue;
                };
                if !header.version_name.starts_with("hk_2014") {
                    continue;
                }
                let Ok(sections) = parse_sections(blob, &header) else {
                    continue;
                };
                let Some(section) = sections.iter().find(|s| s.name == "__classnames__") else {
                    continue;
                };
                let Ok(entries) = parse_classnames(blob, section) else {
                    continue;
                };
                packfiles += 1;
                for entry in entries {
                    seen.entry(entry.name).or_default().insert(entry.signature);
                }
            }
        }
    }
    let mut signatures = HashMap::new();
    let mut conflicting = Vec::new();
    for (name, values) in seen {
        match values.len() {
            1 => {
                signatures.insert(name, *values.first().unwrap());
            }
            _ => conflicting.push(name),
        }
    }
    Ok((signatures, conflicting, packfiles))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A set-up routine in the shape the game uses: fields go to rdx/r8/r9 and the stack
    /// slots from rsp+0x20, some through a zeroed register, then the constructor is called.
    #[test]
    fn run_collects_constructor_arguments() {
        let va = 0x1000;
        let mut code = vec![
            0x48, 0x83, 0xec, 0x78, // sub rsp, 0x78
            0xc7, 0x44, 0x24, 0x68, 5, 0, 0, 0, // mov dword [rsp+0x68], 5
            0x33, 0xc9, // xor ecx, ecx
            0x89, 0x4c, 0x24, 0x60, // mov dword [rsp+0x60], ecx
            0x48, 0x8d, 0x15, 0x10, 0, 0, 0, // lea rdx, [rip+0x10]
            0x41, 0xb9, 0x48, 0x01, 0, 0, // mov r9d, 0x148
            0x4c, 0x8b, 0x05, 0x20, 0, 0, 0, // mov r8, [rip+0x20]
        ];
        let parent_slot = va + code.len() as u64 + 0x20;
        for slot in (0x20..0x60).step_by(8) {
            code.extend([0x48, 0x89, 0x4c, 0x24, slot]); // mov qword [rsp+slot], rcx
        }
        code.extend([0x48, 0x8d, 0x0d, 0x00, 0x01, 0, 0]); // lea rcx, [rip+0x100]
        let this = va + code.len() as u64 + 0x100;
        code.extend([0xe8, 0x00, 0x10, 0, 0, 0x48, 0x83, 0xc4, 0x78, 0xc3]); // call; add rsp, 0x78; ret
        let ctor = va + code.len() as u64 - 5 + 0x1000;
        let name = va + 25 + 0x10;

        let load = |addr: u64| (addr == parent_slot).then_some(0xabc);
        let mut calls = Vec::new();
        run(&code, va, &load, &mut |callee, args| {
            calls.push((callee, *args));
            false
        })
        .unwrap();

        let mut expected: CallArgs = [Some(0); 14];
        expected[..4].copy_from_slice(&[Some(this), Some(name), Some(0xabc), Some(0x148)]);
        expected[13] = Some(5);
        assert_eq!(calls, vec![(ctor, expected)]);
        assert_eq!(
            run(&[0x0f, 0x0b], va, &load, &mut |_, _| false),
            Err(va),
            "ud2 is not supported"
        );
    }
}
