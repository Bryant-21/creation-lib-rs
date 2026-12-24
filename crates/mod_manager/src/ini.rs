//! Parser with Python `configparser` semantics (interpolation off): delimiters `=`/`:`, `#`/`;`
//! full-line comments only, indented continuation lines, blank lines kept inside values, a
//! `[DEFAULT]` section merged into every section, no valueless keys. Error texts follow CPython's.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IniError(pub String);

impl fmt::Display for IniError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IniError {}

#[derive(Debug, Clone, Copy)]
pub struct IniOptions {
    pub strict: bool,
    pub preserve_case: bool,
    /// Name shown in error texts: `<string>` for `read_string`, `<???>` for an unnamed `read_file`.
    pub source: &'static str,
}

impl IniOptions {
    pub const fn read_string(strict: bool, preserve_case: bool) -> Self {
        Self {
            strict,
            preserve_case,
            source: "<string>",
        }
    }

    pub const fn read_file(strict: bool) -> Self {
        Self {
            strict,
            preserve_case: false,
            source: "<???>",
        }
    }
}

type Entries = Vec<(String, String)>;
type RawEntries = Vec<(String, Vec<String>)>;

#[derive(Debug, Default, Clone)]
pub struct Ini {
    defaults: Entries,
    sections: Vec<(String, Entries)>,
    preserve_case: bool,
}

const DEFAULT_SECTION: &str = "DEFAULT";

#[derive(Clone, Copy, PartialEq)]
enum Cursor {
    None,
    Defaults,
    Section(usize),
}

fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if nonprintable(c) => match c as u32 {
                code @ ..=0xff => out.push_str(&format!("\\x{code:02x}")),
                code @ ..=0xffff => out.push_str(&format!("\\u{code:04x}")),
                code => out.push_str(&format!("\\U{code:08x}")),
            },
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Approximates `str.isprintable()` for the characters that show up in INI files.
fn nonprintable(c: char) -> bool {
    c.is_control()
        || (c.is_whitespace() && c != ' ')
        || matches!(c as u32, 0xad | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 | 0xfeff)
}

fn set(entries: &mut RawEntries, key: String, value: Vec<String>) {
    match entries.iter_mut().find(|(name, _)| *name == key) {
        Some(slot) => slot.1 = value,
        None => entries.push((key, value)),
    }
}

impl Ini {
    pub fn parse(text: &str, options: IniOptions) -> Result<Self, IniError> {
        let source = py_repr(options.source);
        let mut defaults: RawEntries = Vec::new();
        let mut sections: Vec<(String, RawEntries)> = Vec::new();
        let mut cursor = Cursor::None;
        let mut section_name = String::new();
        let mut option: Option<String> = None;
        let mut indent_level = 0usize;
        let mut added_sections: Vec<String> = Vec::new();
        let mut added_options: Vec<(String, String)> = Vec::new();
        let mut errors: Vec<(usize, String)> = Vec::new();

        for (index, line) in text.split_inclusive('\n').enumerate() {
            let lineno = index + 1;
            let stripped = line.trim();
            let comment = stripped.starts_with('#') || stripped.starts_with(';');
            let value = if comment { "" } else { stripped };
            if value.is_empty() {
                if !comment
                    && let Some(name) = &option
                {
                    let entries = match cursor {
                        Cursor::Defaults => Some(&mut defaults),
                        Cursor::Section(i) => Some(&mut sections[i].1),
                        Cursor::None => None,
                    };
                    if let Some(entries) = entries
                        && let Some((_, parts)) = entries.iter_mut().find(|(k, _)| k == name)
                    {
                        parts.push(String::new());
                    }
                }
                continue;
            }
            let current_indent = line.len() - line.trim_start_matches(char::is_whitespace).len();
            let current_indent = line[..current_indent].chars().count();
            if cursor != Cursor::None
                && let Some(name) = &option
                && current_indent > indent_level
            {
                let entries = match cursor {
                    Cursor::Defaults => &mut defaults,
                    Cursor::Section(i) => &mut sections[i].1,
                    Cursor::None => unreachable!(),
                };
                if let Some((_, parts)) = entries.iter_mut().find(|(k, _)| k == name) {
                    parts.push(value.to_string());
                }
                continue;
            }
            indent_level = current_indent;
            let header = value
                .strip_prefix('[')
                .and_then(|rest| rest.rfind(']').filter(|&end| end > 0).map(|end| &rest[..end]));
            if let Some(header) = header {
                section_name = header.to_string();
                if let Some(position) = sections.iter().position(|(name, _)| name == header) {
                    if options.strict && added_sections.contains(&section_name) {
                        return Err(IniError(format!(
                            "While reading from {source} [line {lineno:>2}]: section {} already exists",
                            py_repr(header)
                        )));
                    }
                    cursor = Cursor::Section(position);
                    added_sections.push(section_name.clone());
                } else if header == DEFAULT_SECTION {
                    cursor = Cursor::Defaults;
                } else {
                    sections.push((section_name.clone(), Vec::new()));
                    cursor = Cursor::Section(sections.len() - 1);
                    added_sections.push(section_name.clone());
                }
                option = None;
            } else if cursor == Cursor::None {
                return Err(IniError(format!(
                    "File contains no section headers.\nfile: {source}, line: {lineno}\n{}",
                    py_repr(line)
                )));
            } else {
                let Some(at) = value.find(['=', ':']) else {
                    errors.push((lineno, py_repr(line)));
                    continue;
                };
                let name = value[..at].trim_end();
                if name.is_empty() {
                    errors.push((lineno, py_repr(line)));
                }
                let key = if options.preserve_case {
                    name.to_string()
                } else {
                    name.to_lowercase()
                };
                if options.strict
                    && added_options.contains(&(section_name.clone(), key.clone()))
                {
                    return Err(IniError(format!(
                        "While reading from {source} [line {lineno:>2}]: option {} in section {} already exists",
                        py_repr(&key),
                        py_repr(&section_name)
                    )));
                }
                added_options.push((section_name.clone(), key.clone()));
                let entries = match cursor {
                    Cursor::Defaults => &mut defaults,
                    Cursor::Section(i) => &mut sections[i].1,
                    Cursor::None => unreachable!(),
                };
                set(entries, key.clone(), vec![value[at + 1..].trim().to_string()]);
                option = Some(key);
            }
        }
        if !errors.is_empty() {
            let mut message = format!("Source contains parsing errors: {source}");
            for (lineno, line) in errors {
                message.push_str(&format!("\n\t[line {lineno:>2}]: {line}"));
            }
            return Err(IniError(message));
        }
        let join = |entries: RawEntries| -> Entries {
            entries
                .into_iter()
                .map(|(key, parts)| (key, parts.join("\n").trim_end().to_string()))
                .collect()
        };
        Ok(Self {
            defaults: join(defaults),
            sections: sections
                .into_iter()
                .map(|(name, entries)| (name, join(entries)))
                .collect(),
            preserve_case: options.preserve_case,
        })
    }

    pub fn sections(&self) -> impl Iterator<Item = &str> {
        self.sections.iter().map(|(name, _)| name.as_str())
    }

    pub fn has_section(&self, name: &str) -> bool {
        self.sections.iter().any(|(section, _)| section == name)
    }

    pub fn defaults(&self) -> &[(String, String)] {
        &self.defaults
    }

    /// Defaults first, section values overriding in place.
    pub fn items(&self, section: &str) -> Option<Entries> {
        let (_, own) = self.sections.iter().find(|(name, _)| name == section)?;
        let mut merged = self.defaults.clone();
        for (key, value) in own {
            match merged.iter_mut().find(|(name, _)| name == key) {
                Some(slot) => slot.1 = value.clone(),
                None => merged.push((key.clone(), value.clone())),
            }
        }
        Some(merged)
    }

    pub fn get(&self, section: &str, key: &str) -> Option<String> {
        let key = if self.preserve_case {
            key.to_string()
        } else {
            key.to_lowercase()
        };
        self.items(section)?
            .into_iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    }
}

impl Ini {
    pub fn add_section(&mut self, name: &str) {
        if !self.has_section(name) {
            self.sections.push((name.to_string(), Vec::new()));
        }
    }

    pub fn remove_section(&mut self, name: &str) -> bool {
        let before = self.sections.len();
        self.sections.retain(|(section, _)| section != name);
        self.sections.len() != before
    }

    /// Sets an option in the section itself (never in `[DEFAULT]`); the key is used as given.
    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        if let Some((_, entries)) = self.sections.iter_mut().find(|(name, _)| name == section) {
            match entries.iter_mut().find(|(name, _)| name == key) {
                Some(slot) => slot.1 = value.to_string(),
                None => entries.push((key.to_string(), value.to_string())),
            }
        }
    }

    /// Removes the section's own option only; a `[DEFAULT]` value of that name stays.
    pub fn remove_option(&mut self, section: &str, key: &str) -> bool {
        let Some((_, entries)) = self.sections.iter_mut().find(|(name, _)| name == section) else {
            return false;
        };
        let before = entries.len();
        entries.retain(|(name, _)| name != key);
        entries.len() != before
    }

    /// `ConfigParser.write` with spaces around `=`.
    pub fn write(&self) -> String {
        fn section(out: &mut String, name: &str, entries: &[(String, String)]) {
            out.push_str(&format!("[{name}]\n"));
            for (key, value) in entries {
                out.push_str(&format!("{key} = {}\n", value.replace('\n', "\n\t")));
            }
            out.push('\n');
        }
        let mut out = String::new();
        if !self.defaults.is_empty() {
            section(&mut out, DEFAULT_SECTION, &self.defaults);
        }
        for (name, entries) in &self.sections {
            section(&mut out, name, entries);
        }
        out
    }
}
