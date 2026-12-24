//! FOMOD installer scripts: bounded decoding, normalized element tree, wizard evaluation, install plan,
//! source repairs and header decoration.
//!
//! The tree is an arena so normalization can rename, move and delete nodes. Node ids are document
//! order for parsed nodes, which breaks priority ties between install rules.

use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::op::Op;
use crate::package::{PackageIndex, installer_metadata, validate_destinations};
use crate::text::fold;
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub const MODES: [&str; 2] = ["mo2", "schema"];
/// Dependency element to the script extender id its version is supplied under.
pub const EXTENDERS: [(&str, &str); 4] = [
    ("foseDependency", "fose"),
    ("nvseDependency", "nvse"),
    ("skseDependency", "skse"),
    ("f4seDependency", "f4se"),
];

const XSI_SCHEMA: &str = "{http://www.w3.org/2001/XMLSchema-instance}noNamespaceSchemaLocation";
const MAX_XML: usize = 2 * 1024 * 1024;

const TYPES: &[&str] = &[
    "Required",
    "Optional",
    "Recommended",
    "NotUsable",
    "CouldBeUsable",
];
const GROUPS: &[&str] = &[
    "SelectAny",
    "SelectAll",
    "SelectExactlyOne",
    "SelectAtMostOne",
    "SelectAtLeastOne",
];
const DEPS: &[&str] = &[
    "dependencies",
    "fileDependency",
    "flagDependency",
    "gameDependency",
    "fommDependency",
    "foseDependency",
    "nvseDependency",
    "skseDependency",
    "f4seDependency",
];

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid(message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub text: String,
    pub label: &'static str,
    pub notices: Vec<String>,
}

static DOCTYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<!\s*(DOCTYPE|ENTITY)").unwrap());
static DECLARATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*<\?xml\s+[^?]*\?>").unwrap());
// Rust regex has no backreferences: the two quote styles are separate branches.
static ENCODING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bencoding\s*=\s*(?:'([^']+)'|"([^"]+)")"#).unwrap());

fn utf16(bytes: &[u8], big_endian: bool) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units = bytes.chunks_exact(2).map(|pair| {
        if big_endian {
            u16::from_be_bytes([pair[0], pair[1]])
        } else {
            u16::from_le_bytes([pair[0], pair[1]])
        }
    });
    char::decode_utf16(units)
        .collect::<std::result::Result<String, _>>()
        .ok()
}

/// Decodes to UTF-8 text. `mo2` additionally accepts BOM-less UTF-16, Latin-1 and foreign
/// encoding declarations, each with a notice; `schema` accepts only UTF-8 and BOM-marked UTF-16.
pub fn decode(data: &[u8], mode: &str, op: &Op) -> Result<Decoded> {
    if !MODES.contains(&mode) {
        return Err(invalid("Choose a supported FOMOD compatibility policy."));
    }
    if data.len() > MAX_XML {
        return Err(invalid("FOMOD XML must be at most 2 MiB."));
    }
    let mo2 = mode == "mo2";
    let mut notices = Vec::new();
    let little_bom = data.starts_with(&[0xff, 0xfe]);
    let big_bom = data.starts_with(&[0xfe, 0xff]);
    let (decoded, mut label, utf8) = if little_bom || big_bom {
        (utf16(&data[2..], big_bom), "UTF-16", false)
    } else if mo2 && (data.starts_with(b"<\0") || data.starts_with(b"\0<")) {
        notices.push(
            "BOM-less UTF-16 compatibility decoding was used. Verify names and paths in Review."
                .into(),
        );
        let big = data.starts_with(b"\0<");
        (
            utf16(data, big),
            if big { "UTF-16 BE" } else { "UTF-16 LE" },
            false,
        )
    } else {
        let body = data.strip_prefix(&[0xef, 0xbb, 0xbf][..]).unwrap_or(data);
        (
            std::str::from_utf8(body).ok().map(str::to_owned),
            "UTF-8",
            true,
        )
    };
    let mut text = match decoded {
        Some(text) => text,
        None => {
            if !mo2 || !utf8 {
                return Err(invalid(
                    "FOMOD XML must use UTF-8 or BOM-marked UTF-16 encoding.",
                ));
            }
            label = "Latin-1";
            notices.push(
                "Legacy Latin-1 compatibility decoding was used. Verify names and paths in Review."
                    .into(),
            );
            data.iter().map(|&b| char::from(b)).collect()
        }
    };
    if text.contains('\0') {
        return Err(invalid("FOMOD XML contains invalid null characters."));
    }
    if DOCTYPE.is_match(&text) {
        return Err(invalid(
            "DTD and entity declarations are forbidden in installers.",
        ));
    }
    if let Some(declaration) = DECLARATION.find(&text) {
        let raw = declaration.as_str();
        if let Some(found) = ENCODING.captures(raw) {
            let name = fold(found.get(1).or_else(|| found.get(2)).unwrap().as_str());
            if !["utf-8", "utf-16", "utf-16le", "utf-16be"].contains(&name.as_str()) {
                if !mo2 {
                    return Err(invalid(
                        "Only UTF-8 and BOM-marked UTF-16 XML declarations are supported.",
                    ));
                }
                notices.push("The XML encoding declaration was normalized for compatibility. Verify names and paths in Review.".into());
            }
        }
        let normalized = ENCODING.replace_all(raw, regex::NoExpand("encoding=\"utf-8\""));
        text = format!("{normalized}{}", &text[declaration.end()..]);
    }
    op.hit("fomod_compatibility")?;
    Ok(Decoded {
        text,
        label,
        notices,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(usize);

#[derive(Debug, Clone)]
struct Node {
    tag: String,
    attributes: Vec<(String, String)>,
    text: Option<String>,
    children: Vec<NodeId>,
}

#[derive(Debug, Clone)]
pub struct Tree {
    nodes: Vec<Node>,
}

fn qualified(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(namespace) => format!("{{{namespace}}}{name}"),
        None => name.to_owned(),
    }
}

impl Tree {
    pub fn parse(xml: &str) -> Result<Self> {
        let document = roxmltree::Document::parse(xml)
            .map_err(|error| invalid(format!("Invalid FOMOD XML: {error}")))?;
        let mut tree = Tree { nodes: Vec::new() };
        let mut ids = vec![NodeId(usize::MAX); document.descendants().count()];
        for node in document
            .root_element()
            .descendants()
            .filter(|n| n.is_element())
        {
            let id = NodeId(tree.nodes.len());
            ids[node.id().get_usize()] = id;
            let mut text = String::new();
            for child in node.children() {
                if child.is_element() {
                    break;
                }
                if child.is_text() {
                    text.push_str(child.text().unwrap_or(""));
                }
            }
            tree.nodes.push(Node {
                tag: qualified(node.tag_name().namespace(), node.tag_name().name()),
                attributes: node
                    .attributes()
                    .map(|a| (qualified(a.namespace(), a.name()), a.value().to_owned()))
                    .collect(),
                text: (!text.is_empty()).then_some(text),
                children: Vec::new(),
            });
            if let Some(parent) = node.parent_element() {
                let parent = ids[parent.id().get_usize()];
                tree.nodes[parent.0].children.push(id);
            }
        }
        Ok(tree)
    }

    pub fn root(&self) -> NodeId {
        NodeId(0)
    }

    pub fn tag(&self, node: NodeId) -> &str {
        &self.nodes[node.0].tag
    }

    pub fn children(&self, node: NodeId) -> &[NodeId] {
        &self.nodes[node.0].children
    }

    pub fn text(&self, node: NodeId) -> Option<&str> {
        self.nodes[node.0].text.as_deref()
    }

    pub fn attribute(&self, node: NodeId, key: &str) -> Option<&str> {
        self.nodes[node.0]
            .attributes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn get<'a>(&'a self, node: NodeId, key: &str, default: &'a str) -> &'a str {
        self.attribute(node, key).unwrap_or(default)
    }

    pub fn has_attributes(&self, node: NodeId) -> bool {
        !self.nodes[node.0].attributes.is_empty()
    }

    pub fn find_all(&self, node: NodeId, tag: &str) -> Vec<NodeId> {
        self.children(node)
            .iter()
            .copied()
            .filter(|c| self.tag(*c) == tag)
            .collect()
    }

    pub fn find(&self, node: NodeId, path: &str) -> Option<NodeId> {
        path.split('/').try_fold(node, |at, tag| {
            self.children(at)
                .iter()
                .copied()
                .find(|c| self.tag(*c) == tag)
        })
    }

    /// Document-order walk of the subtree, `node` first.
    pub fn descendants(&self, node: NodeId) -> Vec<NodeId> {
        let mut order = Vec::new();
        let mut stack = vec![node];
        while let Some(at) = stack.pop() {
            order.push(at);
            stack.extend(self.children(at).iter().rev());
        }
        order
    }

    fn set_tag(&mut self, node: NodeId, tag: &str) {
        self.nodes[node.0].tag = tag.to_owned();
    }

    fn set_attribute(&mut self, node: NodeId, key: &str, value: &str) {
        let attributes = &mut self.nodes[node.0].attributes;
        match attributes.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value.to_owned(),
            None => attributes.push((key.to_owned(), value.to_owned())),
        }
    }

    fn remove_attribute(&mut self, node: NodeId, key: &str) {
        self.nodes[node.0].attributes.retain(|(k, _)| k != key);
    }

    fn remove_child(&mut self, parent: NodeId, child: NodeId) {
        self.nodes[parent.0].children.retain(|c| *c != child);
    }

    fn add_child(&mut self, parent: NodeId, tag: &str) -> NodeId {
        let id = NodeId(self.nodes.len());
        self.nodes.push(Node {
            tag: tag.to_owned(),
            attributes: Vec::new(),
            text: None,
            children: Vec::new(),
        });
        self.nodes[parent.0].children.push(id);
        id
    }

    fn append(&mut self, parent: NodeId, child: NodeId) {
        self.nodes[parent.0].children.push(child);
    }
}

fn required(tree: &Tree, node: NodeId, key: &str) -> Result<String> {
    tree.attribute(node, key)
        .map(str::to_owned)
        .ok_or_else(|| invalid(format!("FOMOD <{}> requires '{key}'.", tree.tag(node))))
}

fn one(tree: &Tree, node: NodeId, key: &str, must: bool) -> Result<Option<NodeId>> {
    let nodes = tree.find_all(node, key);
    if nodes.len() > 1 || (must && nodes.is_empty()) {
        return Err(invalid(format!(
            "FOMOD <{}> requires {} one <{key}>.",
            tree.tag(node),
            if must { "exactly" } else { "at most" }
        )));
    }
    Ok(nodes.first().copied())
}

fn choice(value: &str, choices: &[&str], label: &str) -> Result<()> {
    if !choices.contains(&value) {
        return Err(invalid(format!("Unsupported FOMOD {label}: {value:?}")));
    }
    Ok(())
}

fn boolean(value: &str) -> Result<bool> {
    let value = value.trim();
    choice(value, &["true", "false", "1", "0"], "boolean")?;
    Ok(matches!(value, "true" | "1"))
}

/// Python `str(int(value))`: surrounding whitespace, one sign, digits with single underscores.
fn integer(value: &str) -> Option<String> {
    let value = value.trim();
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    let digits = digits.trim_start_matches('0');
    Some(match (digits.is_empty(), negative) {
        (true, _) => "0".into(),
        (false, true) => format!("-{digits}"),
        (false, false) => digits.into(),
    })
}

fn version(value: &str) -> Result<Vec<String>> {
    if value.len() > 128
        || value.is_empty()
        || value
            .split('.')
            .any(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid(format!("Unsupported version value: {value:?}")));
    }
    Ok(value
        .split('.')
        .map(|v| {
            let v = v.trim_start_matches('0');
            if v.is_empty() { "0".into() } else { v.into() }
        })
        .collect())
}

fn grammar(tag: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match tag {
        "config" => (
            &[
                "moduleName",
                "moduleImage",
                "moduleDependencies",
                "requiredInstallFiles",
                "installSteps",
                "conditionalFileInstalls",
            ],
            &[],
        ),
        "moduleName" => (&[], &["position", "colour"]),
        "moduleImage" => (&[], &["path", "showImage", "showFade", "height"]),
        "moduleDependencies" | "dependencies" | "visible" => (DEPS, &["operator"]),
        "fileDependency" => (&[], &["file", "state"]),
        "flagDependency" => (&[], &["flag", "value"]),
        "gameDependency" | "fommDependency" | "foseDependency" | "nvseDependency"
        | "skseDependency" | "f4seDependency" => (&[], &["version"]),
        "requiredInstallFiles" | "files" => (&["file", "folder"], &[]),
        "file" | "folder" => (
            &[],
            &[
                "source",
                "destination",
                "alwaysInstall",
                "installIfUsable",
                "priority",
            ],
        ),
        "installSteps" => (&["installStep"], &["order"]),
        "installStep" => (&["visible", "optionalFileGroups"], &["name"]),
        "optionalFileGroups" => (&["group"], &["order"]),
        "group" => (&["plugins"], &["name", "type"]),
        "plugins" => (&["plugin"], &["order"]),
        "plugin" => (
            &[
                "description",
                "image",
                "files",
                "conditionFlags",
                "typeDescriptor",
            ],
            &["name"],
        ),
        "description" => (&[], &[]),
        "image" => (&[], &["path"]),
        "conditionFlags" => (&["flag"], &[]),
        "flag" | "type" | "defaultType" => (&[], &["name"]),
        "typeDescriptor" => (&["type", "dependencyType"], &[]),
        "dependencyType" => (&["defaultType", "patterns"], &[]),
        "patterns" => (&["pattern"], &[]),
        "pattern" => (&["dependencies", "type", "files"], &[]),
        "conditionalFileInstalls" => (&["patterns"], &[]),
        _ => return None,
    })
}

/// Maps the legacy schemas onto the current element names and shapes; returns the schema version.
fn normalize(tree: &mut Tree) -> Result<u8> {
    let root = tree.root();
    let schema = tree.get(root, XSI_SCHEMA, "").to_owned();
    let mut version = if tree.find(root, "moduleDependancies").is_some() {
        1
    } else if tree.find(root, "optionalFileGroups").is_some() {
        3
    } else {
        5
    };
    if !schema.is_empty() {
        let lower = schema.to_ascii_lowercase();
        let stem = lower
            .strip_suffix(".xsd")
            .ok_or_else(|| invalid(format!("Unsupported FOMOD schema: {schema}")))?;
        let mut valid = false;
        'schema: for suffix in ["modconfig", "moduleconfig", "xmlscript"] {
            if stem.ends_with(suffix) {
                valid = true;
                break;
            }
            for value in ["1.0", "2.0", "3.0", "4.0", "5.0", "5.1"] {
                if stem.ends_with(&format!("{suffix}{value}")) {
                    version = value.as_bytes()[0] - b'0';
                    valid = true;
                    break 'schema;
                }
            }
        }
        if !valid {
            return Err(invalid(format!("Unsupported FOMOD schema: {schema}")));
        }
        tree.remove_attribute(root, XSI_SCHEMA);
    }
    if version <= 3 {
        let mut allowed = BTreeSet::from([
            "moduleName",
            "moduleDependencies",
            "moduleDependancies",
            "requiredInstallFiles",
            "optionalFileGroups",
        ]);
        if version >= 2 {
            allowed.insert("conditionalFileInstalls");
        }
        if version == 3 {
            allowed.insert("moduleImage");
        }
        for child in tree.children(root) {
            if !allowed.contains(tree.tag(*child)) {
                return Err(invalid(format!(
                    "Unsupported root construct for FOMOD {version}.0."
                )));
            }
        }
    }
    for node in tree.descendants(root) {
        let name = tree.tag(node).to_owned();
        if version == 1
            && [
                "conditionFlags",
                "conditionalFileInstalls",
                "flagDependency",
            ]
            .contains(&name.as_str())
        {
            return Err(invalid(
                "Condition flags and conditional installs require FOMOD 2.0 or later.",
            ));
        }
        let alias = match name.as_str() {
            "moduleDependancies" => "moduleDependencies",
            "dependancies" => "dependencies",
            "dependancy" | "fileDependancy" => "fileDependency",
            "dependancyType" => "dependencyType",
            "falloutDependancy" | "falloutDependency" => "gameDependency",
            "fommDependancy" => "fommDependency",
            "foseDependancy" => "foseDependency",
            _ => &name,
        };
        if alias != name {
            tree.set_tag(node, alias);
        }
        if version <= 2
            && ["plugins", "optionalFileGroups"].contains(&alias)
            && tree.attribute(node, "order").is_some()
        {
            return Err(invalid("Ordering attributes require FOMOD 3.0 or later."));
        }
    }
    if version <= 2
        && let Some(dependencies) = tree.find(root, "moduleDependencies")
    {
        if tree.has_attributes(dependencies) {
            return Err(invalid(
                "Legacy module dependencies use an implicit And operator.",
            ));
        }
        for child in tree.children(dependencies).to_vec() {
            if tree.tag(child) == "fileDependency" {
                if tree.attribute(child, "state").is_some() {
                    return Err(invalid(
                        "Legacy module file dependencies implicitly require Active state.",
                    ));
                }
                tree.set_attribute(child, "state", "Active");
            }
        }
    }
    if let Some(groups) = tree.find(root, "optionalFileGroups") {
        if version >= 4 || tree.find_all(root, "optionalFileGroups").len() != 1 {
            return Err(invalid(
                "Flat optionalFileGroups are only supported for FOMOD 1–3.",
            ));
        }
        tree.remove_child(root, groups);
        if version <= 2 {
            tree.set_attribute(groups, "order", "Explicit");
        }
        let steps = tree.add_child(root, "installSteps");
        tree.set_attribute(steps, "order", "Explicit");
        let step = tree.add_child(steps, "installStep");
        tree.set_attribute(step, "name", "Installation options");
        tree.append(step, groups);
    }
    Ok(version)
}

fn validate(tree: &Tree, node: NodeId, depth: usize, count: &mut usize) -> Result<()> {
    *count += 1;
    if depth > 40 || *count > 30000 {
        return Err(invalid(
            "FOMOD XML nesting or element count exceeds the safety limit.",
        ));
    }
    let name = tree.tag(node);
    let (allowed, attributes) =
        grammar(name).ok_or_else(|| invalid(format!("Unsupported FOMOD element: <{name}>")))?;
    for (attribute, _) in &tree.nodes[node.0].attributes {
        if !attributes.contains(&attribute.as_str()) {
            return Err(invalid(format!(
                "Unsupported FOMOD attribute: {name}.{attribute}"
            )));
        }
    }
    for &child in tree.children(node) {
        let child_name = tree.tag(child);
        if !allowed.contains(&child_name) {
            return Err(invalid(format!(
                "Unexpected FOMOD <{child_name}> inside <{name}>."
            )));
        }
        validate(tree, child, depth + 1, count)?;
    }
    if [
        "config",
        "installStep",
        "group",
        "plugin",
        "dependencyType",
        "conditionalFileInstalls",
    ]
    .contains(&name)
    {
        for child in allowed {
            one(tree, node, child, false)?;
        }
    }
    if let Some(order) = tree.attribute(node, "order") {
        choice(order, &["Explicit", "Ascending", "Descending"], "order")?;
    }
    if ["moduleDependencies", "dependencies", "visible"].contains(&name) {
        choice(
            tree.get(node, "operator", "And"),
            &["And", "Or"],
            "dependency operator",
        )?;
    }
    if ["group", "plugin", "installStep", "flag"].contains(&name) {
        required(tree, node, "name")?;
    }
    match name {
        "group" => {
            choice(&required(tree, node, "type")?, GROUPS, "group type")?;
            one(tree, node, "plugins", true)?;
        }
        "plugin" => {
            one(tree, node, "typeDescriptor", true)?;
        }
        "typeDescriptor" => {
            if tree.children(node).len() != 1 {
                return Err(invalid(
                    "A typeDescriptor must contain exactly one type or dependencyType.",
                ));
            }
        }
        "type" | "defaultType" => choice(&required(tree, node, "name")?, TYPES, "plugin type")?,
        "dependencyType" | "conditionalFileInstalls" => {
            let dynamic = name == "dependencyType";
            if dynamic {
                one(tree, node, "defaultType", true)?;
            }
            let patterns = one(tree, node, "patterns", true)?.unwrap();
            for &pattern in tree.children(patterns) {
                one(tree, pattern, "dependencies", true)?;
                one(tree, pattern, if dynamic { "type" } else { "files" }, true)?;
                if tree
                    .find(pattern, if dynamic { "files" } else { "type" })
                    .is_some()
                {
                    return Err(invalid(if dynamic {
                        "Type patterns cannot contain install files."
                    } else {
                        "Conditional file patterns cannot contain plugin types."
                    }));
                }
            }
        }
        "fileDependency" => {
            relative_path(&required(tree, node, "file")?, false)?;
            choice(
                &required(tree, node, "state")?,
                &["Active", "Inactive", "Missing"],
                "dependency state",
            )?;
        }
        "flagDependency" => {
            required(tree, node, "flag")?;
            required(tree, node, "value")?;
        }
        "gameDependency" | "fommDependency" | "foseDependency" | "nvseDependency"
        | "skseDependency" | "f4seDependency" => {
            version(&required(tree, node, "version")?)?;
        }
        "file" | "folder" => {
            relative_path(&required(tree, node, "source")?, true)?;
            relative_path(tree.get(node, "destination", ""), true)?;
            for key in ["alwaysInstall", "installIfUsable"] {
                boolean(tree.get(node, key, "false"))?;
            }
            integer(tree.get(node, "priority", "0"))
                .ok_or_else(|| invalid("FOMOD file priority must be an integer."))?;
        }
        "image" | "moduleImage" => {
            relative_path(tree.get(node, "path", ""), true)?;
            if name == "moduleImage" {
                for key in ["showImage", "showFade"] {
                    boolean(tree.get(node, key, "true"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Normalizes and validates; returns `(schema version, module name, header image path)`.
fn prepare(tree: &mut Tree) -> Result<(u8, String, String)> {
    let root = tree.root();
    if tree.tag(root) != "config" {
        return Err(invalid(
            "Only declarative ModuleConfig XML is supported; executable installers cannot run here.",
        ));
    }
    let version = normalize(tree)?;
    validate(tree, root, 0, &mut 0)?;
    let title = one(tree, root, "moduleName", true)?.unwrap();
    let name = tree.text(title).unwrap_or("").trim();
    let name = if name.is_empty() {
        "Untitled mod"
    } else {
        name
    };
    let image = match one(tree, root, "moduleImage", false)? {
        Some(image) if boolean(tree.get(image, "showImage", "true"))? => {
            tree.get(image, "path", "").to_owned()
        }
        _ => String::new(),
    };
    Ok((version, name.to_owned(), image))
}

/// Canonical mutable file states (`Active`/`Inactive`/`Missing` by folded path) with a revision
/// counter that moves only when the content does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileStates {
    values: BTreeMap<String, String>,
    revision: u64,
}

impl FileStates {
    pub fn new<N: AsRef<str>, S: AsRef<str>>(
        values: impl IntoIterator<Item = (N, S)>,
    ) -> Result<Self> {
        let mut states = Self::default();
        for (name, state) in values {
            let (key, state) = Self::entry(name.as_ref(), state.as_ref())?;
            states.values.insert(key, state);
        }
        Ok(states)
    }

    fn entry(name: &str, state: &str) -> Result<(String, String)> {
        choice(state, &["Active", "Inactive", "Missing"], "file state")?;
        Ok((Self::key(name)?, state.to_owned()))
    }

    pub fn key(name: &str) -> Result<String> {
        Ok(fold(&relative_path(name, false)?))
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn set(&mut self, name: &str, state: &str) -> Result<()> {
        let (key, state) = Self::entry(name, state)?;
        if self.values.get(&key) != Some(&state) {
            self.values.insert(key, state);
            self.revision += 1;
        }
        Ok(())
    }

    pub fn delete(&mut self, name: &str) -> Result<()> {
        self.pop(name)?
            .ok_or_else(|| invalid(format!("Unknown FOMOD file state: {name}")))
            .map(drop)
    }

    pub fn update<N: AsRef<str>, S: AsRef<str>>(
        &mut self,
        values: impl IntoIterator<Item = (N, S)>,
    ) -> Result<()> {
        for (name, state) in values {
            self.set(name.as_ref(), state.as_ref())?;
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        if !self.values.is_empty() {
            self.values.clear();
            self.revision += 1;
        }
    }

    pub fn pop(&mut self, name: &str) -> Result<Option<String>> {
        let removed = self.values.remove(&Self::key(name)?);
        if removed.is_some() {
            self.revision += 1;
        }
        Ok(removed)
    }

    pub fn set_default(&mut self, name: &str, state: &str) -> Result<()> {
        if !self.values.contains_key(&Self::key(name)?) {
            self.set(name, state)?;
        }
        Ok(())
    }
}

/// What the installer may know about the game and the profile. `complete: false` makes a file
/// with no recorded state undecidable instead of `Missing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    pub files: FileStates,
    pub game_version: String,
    pub fomm_version: String,
    pub complete: bool,
    pub extender_versions: BTreeMap<String, String>,
}

impl Default for Environment {
    fn default() -> Self {
        Self {
            files: FileStates::default(),
            game_version: String::new(),
            fomm_version: String::new(),
            complete: true,
            extender_versions: BTreeMap::new(),
        }
    }
}

impl Environment {
    pub fn new<N: AsRef<str>, S: AsRef<str>>(
        files: impl IntoIterator<Item = (N, S)>,
    ) -> Result<Self> {
        Ok(Self {
            files: FileStates::new(files)?,
            ..Self::default()
        })
    }
}

pub type Flags = BTreeMap<String, String>;
/// Selected option ids by group id. A group with no entry takes its defaults.
pub type Choices = BTreeMap<String, BTreeSet<String>>;

/// Whether a dependency element holds. `None` is an absent condition: always true. A condition
/// that cannot be decided is an error, and only when it could change the answer.
pub fn matches(
    tree: &Tree,
    node: Option<NodeId>,
    environment: &Environment,
    flags: &Flags,
) -> Result<bool> {
    let Some(node) = node else { return Ok(true) };
    let name = tree.tag(node);
    match name {
        "dependencies" | "visible" | "moduleDependencies" => {
            let conjunction = tree.get(node, "operator", "And") == "And";
            let mut unresolved = None;
            for &child in tree.children(node) {
                match matches(tree, Some(child), environment, flags) {
                    Ok(value) if value != conjunction => return Ok(value),
                    Ok(_) => {}
                    Err(error) => unresolved = Some(error),
                }
            }
            match unresolved {
                Some(error) => Err(error),
                None => Ok(conjunction),
            }
        }
        "fileDependency" => {
            let file = tree.get(node, "file", "");
            let state = environment.files.get(&FileStates::key(file)?);
            if state.is_none() && !environment.complete {
                return Err(invalid(format!(
                    "File state is unknown: {file}. Set it explicitly in Dependency environment."
                )));
            }
            Ok(state.unwrap_or("Missing") == tree.get(node, "state", ""))
        }
        "flagDependency" => Ok(flags
            .get(tree.get(node, "flag", ""))
            .map_or("", String::as_str)
            == tree.get(node, "value", "")),
        "gameDependency" | "fommDependency" | "foseDependency" | "nvseDependency"
        | "skseDependency" | "f4seDependency" => {
            let available = match name {
                "gameDependency" => environment.game_version.as_str(),
                "fommDependency" => environment.fomm_version.as_str(),
                _ => environment
                    .extender_versions
                    .get(name.trim_end_matches("Dependency"))
                    .map_or("", String::as_str),
            };
            if available.is_empty() {
                return Err(invalid(format!(
                    "Cannot evaluate {name}; supply an explicit version in the installer environment."
                )));
            }
            let actual = version(available)?;
            let wanted = version(tree.get(node, "version", ""))?;
            for index in 0..actual.len().max(wanted.len()) {
                let a = actual.get(index).map_or("0", String::as_str);
                let b = wanted.get(index).map_or("0", String::as_str);
                let order = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
                if !order.is_eq() {
                    return Ok(order.is_gt());
                }
            }
            Ok(true)
        }
        _ => Err(invalid(format!("Unsupported dependency: {name}"))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OptionView {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub selected: bool,
    pub image: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub options: Vec<OptionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepView {
    pub name: String,
    pub groups: Vec<GroupView>,
}

/// One `<file>`/`<folder>` install declaration chosen by the evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub folder: bool,
    pub source: String,
    /// Declared destination, which defaults to the source.
    pub destination: String,
    /// `str(int(priority))`: compared as a number without bounds.
    pub priority: String,
    document_order: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub steps: Vec<StepView>,
    pub flags: Flags,
    pub errors: Vec<String>,
    pub rules: Vec<Rule>,
}

impl Evaluation {
    pub fn can_advance(&self, index: usize) -> bool {
        let Some(step) = self.steps.get(index) else {
            return false;
        };
        step.groups.iter().all(|group| {
            let selected: Vec<_> = group.options.iter().filter(|o| o.selected).collect();
            let count = selected.len();
            !selected.iter().any(|o| o.kind == "NotUsable")
                && !match group.kind.as_str() {
                    "SelectExactlyOne" => count != 1,
                    "SelectAtMostOne" => count > 1,
                    "SelectAtLeastOne" => count == 0,
                    "SelectAll" => count != group.options.len(),
                    _ => false,
                }
        })
    }
}

fn rule(tree: &Tree, node: NodeId) -> Rule {
    let source = tree.get(node, "source", "");
    Rule {
        folder: tree.tag(node) == "folder",
        source: source.to_owned(),
        destination: tree.get(node, "destination", source).to_owned(),
        priority: integer(tree.get(node, "priority", "0")).expect("priority validated at parse"),
        document_order: node.0,
    }
}

fn rules(tree: &Tree, node: NodeId) -> Vec<Rule> {
    tree.children(node).iter().map(|c| rule(tree, *c)).collect()
}

/// Children named `child`, in document order for `Explicit` and otherwise sorted by name
/// (folded unless `sensitive`).
fn ordered(tree: &Tree, node: Option<NodeId>, child: &str, sensitive: bool) -> Vec<NodeId> {
    let Some(node) = node else { return vec![] };
    let values = tree.find_all(node, child);
    let order = tree.get(node, "order", "Ascending");
    if order == "Explicit" {
        return values;
    }
    let mut keyed: Vec<_> = values
        .into_iter()
        .map(|v| {
            let name = tree.get(v, "name", "");
            (
                if sensitive {
                    name.to_owned()
                } else {
                    fold(name)
                },
                v,
            )
        })
        .collect();
    keyed.sort_by(|a, b| {
        if order == "Descending" {
            b.0.cmp(&a.0)
        } else {
            a.0.cmp(&b.0)
        }
    });
    keyed.into_iter().map(|(_, v)| v).collect()
}

fn option_type(
    tree: &Tree,
    plugin: NodeId,
    environment: &Environment,
    flags: &Flags,
) -> Result<String> {
    let descriptor = tree.find(plugin, "typeDescriptor").unwrap();
    if let Some(value) = tree.find(descriptor, "type") {
        return Ok(tree.get(value, "name", "").to_owned());
    }
    let dynamic = tree.find(descriptor, "dependencyType").unwrap();
    for &pattern in tree.children(tree.find(dynamic, "patterns").unwrap()) {
        if matches(tree, tree.find(pattern, "dependencies"), environment, flags)? {
            let kind = tree.find(pattern, "type").unwrap();
            return Ok(tree.get(kind, "name", "").to_owned());
        }
    }
    let default = tree.find(dynamic, "defaultType").unwrap();
    Ok(tree.get(default, "name", "").to_owned())
}

#[derive(Default)]
struct GroupResult {
    views: Vec<GroupView>,
    flags: Flags,
    rules: Vec<Rule>,
    errors: Vec<String>,
    unresolved: Vec<Error>,
}

#[allow(clippy::too_many_arguments)]
fn groups(
    tree: &Tree,
    step: NodeId,
    step_index: usize,
    choices: &Choices,
    environment: &Environment,
    flags: &Flags,
    mo2: bool,
    op: &Op,
) -> Result<GroupResult> {
    let mut result = GroupResult::default();
    let group_nodes = ordered(tree, tree.find(step, "optionalFileGroups"), "group", mo2);
    for (group_index, group) in group_nodes.into_iter().enumerate() {
        op.check()?;
        let group_id = format!("{step_index}:{group_index}");
        let plugins = ordered(tree, tree.find(group, "plugins"), "plugin", mo2);
        let mut kind = tree.get(group, "type", "").to_owned();
        if mo2 && plugins.len() == 1 {
            if ["SelectExactlyOne", "SelectAtLeastOne"].contains(&kind.as_str()) {
                kind = "SelectAll".into();
            } else if kind == "SelectAtMostOne" {
                kind = "SelectAny".into();
            }
        }
        let mut options = vec![];
        for (index, plugin) in plugins.into_iter().enumerate() {
            op.check()?;
            op.hit("fomod.plugin")?;
            let option = if mo2 && kind == "SelectAll" {
                "Required".into()
            } else {
                match option_type(tree, plugin, environment, flags) {
                    Ok(value) => value,
                    Err(error) => {
                        result.unresolved.push(error);
                        "NotUsable".into()
                    }
                }
            };
            options.push((format!("{group_id}:{index}"), plugin, option));
        }
        let usable: BTreeSet<_> = options
            .iter()
            .filter(|v| v.2 != "NotUsable")
            .map(|v| v.0.clone())
            .collect();
        let mut selected = choices.get(&group_id).cloned().unwrap_or_default();
        selected.extend(
            options
                .iter()
                .filter(|v| v.2 == "Required")
                .map(|v| v.0.clone()),
        );
        let name = tree.get(group, "name", "").to_owned();
        if kind == "SelectAll" {
            selected = usable.clone();
            if usable.len() != options.len() {
                result
                    .errors
                    .push(format!("{name}: SelectAll contains an unavailable option."));
            }
        } else if !choices.contains_key(&group_id) {
            let recommended: Vec<_> = options
                .iter()
                .filter(|v| v.2 == "Recommended")
                .map(|v| v.0.clone())
                .collect();
            if mo2 {
                if kind == "SelectAtMostOne" && selected.is_empty() {
                    selected.extend(recommended.last().cloned());
                } else if ["SelectExactlyOne", "SelectAtLeastOne"].contains(&kind.as_str())
                    && selected.is_empty()
                {
                    let fallback = options
                        .iter()
                        .find(|v| v.2 == "Optional")
                        .or_else(|| options.iter().find(|v| v.2 == "CouldBeUsable"))
                        .map(|v| v.0.clone());
                    selected.extend(recommended.first().cloned().or(fallback));
                } else if kind == "SelectAny" {
                    selected.extend(recommended);
                }
            } else {
                if ["SelectExactlyOne", "SelectAtMostOne"].contains(&kind.as_str())
                    && selected.is_empty()
                {
                    selected.extend(recommended.first().cloned());
                } else if ["SelectAny", "SelectAtLeastOne"].contains(&kind.as_str()) {
                    selected.extend(recommended);
                }
                if ["SelectExactlyOne", "SelectAtLeastOne"].contains(&kind.as_str())
                    && selected.is_empty()
                {
                    selected.extend(
                        options
                            .iter()
                            .find(|v| v.2 != "NotUsable")
                            .map(|v| v.0.clone()),
                    );
                }
            }
        }
        if !selected.is_subset(&usable) {
            result.errors.push(format!(
                "{name}: selection contains an unavailable or unknown option."
            ));
        }
        if (kind == "SelectExactlyOne" && selected.len() != 1)
            || (kind == "SelectAtMostOne" && selected.len() > 1)
            || (kind == "SelectAtLeastOne" && selected.is_empty())
        {
            result.errors.push(format!(
                "{name}: {kind} selection requirement is not satisfied."
            ));
        }
        let mut views = vec![];
        for (id, plugin, option) in options {
            op.check()?;
            let chosen = selected.contains(&id);
            views.push(OptionView {
                name: tree.get(plugin, "name", "").to_owned(),
                description: tree
                    .find(plugin, "description")
                    .and_then(|d| tree.text(d))
                    .unwrap_or("")
                    .to_owned(),
                kind: option.clone(),
                selected: chosen,
                image: tree
                    .find(plugin, "image")
                    .map_or("", |i| tree.get(i, "path", ""))
                    .to_owned(),
                id,
            });
            if let Some(files) = tree.find(plugin, "files") {
                for &file in tree.children(files) {
                    op.check()?;
                    if chosen
                        || boolean(tree.get(file, "alwaysInstall", "false"))?
                        || (option != "NotUsable"
                            && boolean(tree.get(file, "installIfUsable", "false"))?)
                    {
                        result.rules.push(rule(tree, file));
                    }
                }
            }
            if chosen && let Some(conditions) = tree.find(plugin, "conditionFlags") {
                for &flag in tree.children(conditions) {
                    let flag_name = tree.get(flag, "name", "").to_owned();
                    let value = tree.text(flag).unwrap_or("");
                    if mo2 {
                        if !flag_name.is_empty() {
                            result
                                .flags
                                .entry(flag_name)
                                .or_insert_with(|| value.trim().to_owned());
                        }
                    } else {
                        result.flags.insert(flag_name, value.to_owned());
                    }
                }
            }
        }
        result.views.push(GroupView {
            id: group_id,
            name,
            kind,
            options: views,
        });
    }
    Ok(result)
}

/// A declared source the package does not hold, with every destination that wanted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    pub source: String,
    pub folder: bool,
    pub destinations: Vec<String>,
}

fn missing_sources(
    package: &PackageIndex,
    rules: &[Rule],
    op: &Op,
) -> Result<BTreeMap<(String, bool), Vec<String>>> {
    let mut result = BTreeMap::<(String, bool), Vec<String>>::new();
    for rule in rules {
        op.check()?;
        if rule.source.is_empty() {
            continue;
        }
        let source = format!("{}{}", package.prefix, relative_path(&rule.source, false)?);
        if !package.available(&source, rule.folder) {
            result
                .entry((source, rule.folder))
                .or_default()
                .push(rule.destination.clone());
        }
    }
    Ok(result)
}

pub fn missing(package: &PackageIndex, evaluation: &Evaluation, op: &Op) -> Result<Vec<Missing>> {
    Ok(missing_sources(package, &evaluation.rules, op)?
        .into_iter()
        .map(|((source, folder), destinations)| Missing {
            source,
            folder,
            destinations,
        })
        .collect())
}

/// Checks explicit `original -> replacement` bindings against the current declarations and
/// returns them keyed by folded original.
pub fn validate_repairs(
    package: &PackageIndex,
    evaluation: &Evaluation,
    bindings: &BTreeMap<String, String>,
    op: &Op,
) -> Result<BTreeMap<String, String>> {
    let known: BTreeMap<String, bool> = missing_sources(package, &evaluation.rules, op)?
        .into_keys()
        .map(|(source, folder)| (fold(&source), folder))
        .collect();
    if bindings.len() > 10000 {
        return Err(invalid(
            "Installer source repair exceeds 10,000 explicit bindings.",
        ));
    }
    let mut result = BTreeMap::new();
    for (original, replacement) in bindings {
        op.check()?;
        let key = fold(&relative_path(original, false)?);
        let folder = known.get(&key).ok_or_else(|| {
            invalid("A source repair refers to a changed or available declaration. Remove it and review again.")
        })?;
        let replacement = relative_path(replacement, false)?;
        if installer_metadata(&replacement) || !package.available(&replacement, *folder) {
            return Err(invalid(
                "Replacement must be an existing payload of the same file/folder kind inside this package.",
            ));
        }
        if result.insert(key, replacement).is_some() {
            return Err(invalid(
                "Duplicate source repair ignoring Windows filename case.",
            ));
        }
    }
    Ok(result)
}

fn plan_rules(
    rules: &[Rule],
    prefix: &str,
    files: &BTreeMap<String, String>,
    bindings: &BTreeMap<String, String>,
    op: &Op,
) -> Result<BTreeMap<String, String>> {
    let mut sorted: Vec<&Rule> = rules.iter().collect();
    // Negative priorities first, then by magnitude as digit strings (arbitrary size), then by
    // document order so equal priorities resolve the way the XML reads.
    sorted.sort_by(|a, b| {
        let (negative_a, negative_b) = (a.priority.starts_with('-'), b.priority.starts_with('-'));
        let order = negative_b.cmp(&negative_a).then_with(|| {
            let order = a
                .priority
                .len()
                .cmp(&b.priority.len())
                .then_with(|| a.priority.cmp(&b.priority));
            if negative_a { order.reverse() } else { order }
        });
        order.then_with(|| a.document_order.cmp(&b.document_order))
    });
    let mut result = BTreeMap::new();
    for rule in sorted {
        op.check()?;
        if rule.source.is_empty() {
            continue;
        }
        let original = format!("{prefix}{}", relative_path(&rule.source, false)?);
        let source = bindings.get(&fold(&original)).unwrap_or(&original);
        let mut destination = relative_path(&rule.destination, true)?;
        let mut pairs = vec![];
        if rule.folder {
            let folder_prefix = if source.is_empty() {
                String::new()
            } else {
                format!("{}/", source.trim_end_matches('/'))
            };
            let folded_prefix = fold(&folder_prefix);
            for name in files.values() {
                op.check()?;
                if fold(name).starts_with(&folded_prefix) {
                    let suffix: String = name.chars().skip(folder_prefix.chars().count()).collect();
                    let directory = if destination.is_empty() {
                        String::new()
                    } else {
                        format!("{destination}/")
                    };
                    pairs.push((name.clone(), format!("{directory}{suffix}")));
                }
            }
            if pairs.is_empty() {
                return Err(invalid(format!(
                    "Installer folder is missing or empty: {source}"
                )));
            }
        } else {
            let name = files
                .get(&fold(source))
                .ok_or_else(|| invalid(format!("Installer file is missing: {source}")))?;
            if destination.is_empty() || rule.destination.ends_with(['/', '\\']) {
                let directory = if destination.is_empty() {
                    String::new()
                } else {
                    format!("{destination}/")
                };
                destination = format!("{directory}{}", original.rsplit('/').next().unwrap());
            }
            pairs.push((name.clone(), destination));
        }
        for (name, target) in pairs {
            op.check()?;
            let target = relative_path(&target, false)?;
            result.insert(fold(&target), (target, name));
        }
    }
    let plan: BTreeMap<_, _> = result.into_values().collect();
    validate_destinations(&plan.keys().cloned().collect::<Vec<_>>())?;
    if plan.is_empty() {
        return Err(invalid("The selected installer options produce no files."));
    }
    Ok(plan)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decoration {
    pub position: String,
    /// RGBA, 0..=1.
    pub colour: Option<[f64; 4]>,
    pub image: String,
    pub fade: bool,
    pub height: i64,
}

impl Default for Decoration {
    fn default() -> Self {
        Self {
            position: "Left".into(),
            colour: None,
            image: String::new(),
            fade: true,
            height: -1,
        }
    }
}

fn decoration(tree: &Tree) -> Result<Decoration> {
    let root = tree.root();
    let mut result = Decoration::default();
    let title = tree.find(root, "moduleName").unwrap();
    let position = tree.get(title, "position", "Left");
    if !["Left", "Right", "RightOfImage"].contains(&position) {
        return Err(invalid(
            "Installer title position must be Left, Right or RightOfImage.",
        ));
    }
    result.position = position.to_owned();
    if let Some(colour) = tree.attribute(title, "colour") {
        if ![6, 8].contains(&colour.len()) || !colour.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid(
                "Installer title colour must contain RGB or ARGB hexadecimal bytes.",
            ));
        }
        let mut values: Vec<f64> = (0..colour.len())
            .step_by(2)
            .map(|i| f64::from(u8::from_str_radix(&colour[i..i + 2], 16).unwrap()) / 255.0)
            .collect();
        if values.len() == 3 {
            values.push(1.0);
        } else {
            values.rotate_left(1);
        }
        result.colour = Some([values[0], values[1], values[2], values[3]]);
    }
    if let Some(image) = tree.find(root, "moduleImage") {
        result.height = integer(tree.get(image, "height", "-1"))
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| invalid("Installer header image height must be an integer."))?;
        let visible = ["true", "1"].contains(&tree.get(image, "showImage", "true"));
        let source = tree.get(image, "path", "");
        result.image = if visible {
            relative_path(
                if source.is_empty() {
                    "fomod/screenshot.png"
                } else {
                    source
                },
                false,
            )?
        } else {
            String::new()
        };
        result.fade = ["true", "1"].contains(&tree.get(image, "showFade", "true"));
    }
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct Fomod {
    pub compatibility: String,
    pub encoding: String,
    pub notices: Vec<String>,
    pub version: u8,
    pub name: String,
    pub image: String,
    pub decoration: Decoration,
    tree: Tree,
}

impl Fomod {
    pub fn new(data: &[u8], compatibility: &str) -> Result<Self> {
        Self::open(data, compatibility, &Op::none())
    }

    pub fn open(data: &[u8], compatibility: &str, op: &Op) -> Result<Self> {
        let decoded = decode(data, compatibility, op)?;
        let mut tree = Tree::parse(&decoded.text)?;
        let (version, name, image) = prepare(&mut tree)?;
        let decoration = decoration(&tree)?;
        Ok(Self {
            compatibility: compatibility.to_owned(),
            encoding: decoded.label.to_owned(),
            notices: decoded.notices,
            version,
            name,
            image,
            decoration,
            tree,
        })
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Whether `<moduleDependencies>` holds; absent means yes.
    pub fn module_dependencies_hold(
        &self,
        environment: &Environment,
        flags: &Flags,
    ) -> Result<bool> {
        let node = self.tree.find(self.tree.root(), "moduleDependencies");
        matches(&self.tree, node, environment, flags)
    }

    /// The `file` of every `<fileDependency>`, as written.
    pub fn file_dependencies(&self) -> Vec<&str> {
        self.tree
            .descendants(self.tree.root())
            .into_iter()
            .filter(|n| self.tree.tag(*n) == "fileDependency")
            .map(|n| self.tree.get(n, "file", ""))
            .collect()
    }

    /// Tags of the version conditions this script uses (`gameDependency` and the extenders).
    pub fn version_dependencies(&self) -> BTreeSet<String> {
        self.tree
            .descendants(self.tree.root())
            .into_iter()
            .map(|n| self.tree.tag(n))
            .filter(|t| *t == "gameDependency" || EXTENDERS.iter().any(|(e, _)| e == t))
            .map(str::to_owned)
            .collect()
    }

    pub fn evaluate(
        &self,
        choices: &Choices,
        environment: &Environment,
        op: &Op,
    ) -> Result<Evaluation> {
        op.check()?;
        let tree = &self.tree;
        let root = tree.root();
        let mo2 = self.compatibility == "mo2";
        let mut flags = Flags::new();
        let mut steps = vec![];
        let mut errors = vec![];
        if !matches(
            tree,
            tree.find(root, "moduleDependencies"),
            environment,
            &flags,
        )? {
            return Err(invalid(
                "This package's module dependencies are not satisfied.",
            ));
        }
        let mut chosen = tree
            .find(root, "requiredInstallFiles")
            .map_or_else(Vec::new, |required| rules(tree, required));
        let step_nodes = ordered(tree, tree.find(root, "installSteps"), "installStep", mo2);
        for (index, step) in step_nodes.into_iter().enumerate() {
            op.check()?;
            if !matches(tree, tree.find(step, "visible"), environment, &flags)? {
                continue;
            }
            let mut seed = Flags::new();
            let mut seen = BTreeSet::new();
            let mut stable = None;
            for _ in 0..64 {
                op.check()?;
                let mut context = flags.clone();
                if !mo2 {
                    context.extend(seed.clone());
                }
                let mut evaluated =
                    groups(tree, step, index, choices, environment, &context, mo2, op)?;
                if mo2 || evaluated.flags == seed {
                    if !evaluated.unresolved.is_empty() {
                        return Err(evaluated.unresolved.remove(0));
                    }
                    stable = Some(evaluated);
                    break;
                }
                if !seen.insert(evaluated.flags.clone()) {
                    return Err(invalid(
                        "FOMOD contains cyclic option-type/flag dependencies; no deterministic installation can be planned.",
                    ));
                }
                seed = evaluated.flags;
            }
            let evaluated = stable.ok_or_else(|| {
                invalid("FOMOD option-type/flag resolution exceeds the 64-pass limit.")
            })?;
            chosen.extend(evaluated.rules);
            errors.extend(evaluated.errors);
            flags.extend(evaluated.flags);
            steps.push(StepView {
                name: tree.get(step, "name", "").to_owned(),
                groups: evaluated.views,
            });
        }
        if let Some(conditional) = tree.find(root, "conditionalFileInstalls/patterns") {
            for &pattern in tree.children(conditional) {
                op.check()?;
                if matches(tree, tree.find(pattern, "dependencies"), environment, &flags)? {
                    chosen.extend(rules(tree, tree.find(pattern, "files").unwrap()));
                }
            }
        }
        Ok(Evaluation {
            steps,
            flags,
            errors,
            rules: chosen,
        })
    }

    /// Destination to package member for the selected options. `repairs` rebinds declared
    /// sources the package does not hold (see [`validate_repairs`]).
    pub fn plan(
        &self,
        package: &PackageIndex,
        choices: &Choices,
        environment: &Environment,
        repairs: &BTreeMap<String, String>,
        op: &Op,
    ) -> Result<BTreeMap<String, String>> {
        let evaluation = self.evaluate(choices, environment, op)?;
        op.check()?;
        if !evaluation.errors.is_empty() {
            return Err(invalid(evaluation.errors.join("\n")));
        }
        let bindings = if repairs.is_empty() {
            BTreeMap::new()
        } else {
            validate_repairs(package, &evaluation, repairs, op)?
        };
        plan_rules(
            &evaluation.rules,
            &package.prefix,
            &package.files(),
            &bindings,
            op,
        )
    }
}
