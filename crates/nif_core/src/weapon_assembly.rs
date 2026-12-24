//! FO4 weapon default build: one NIF in FO4 space from a WEAP's base model and the part NIFs its default object
//! template's OMODs carry. Each part's root is re-created under the parent connect point ("P-X") that matches one
//! of its child points ("C-X"), with the point's transform; its own parent points then open.

use crate::bone_edit::quat_util::quat_to_matrix;
use crate::model::{NifFile, NifValue};
use crate::operations::access::{field_num, ref_list, vec3};
use crate::operations::copy::copy_blocks;
use crate::operations::nif_file_ext::Transform;

struct OpenPoint {
    name: String,
    node: usize,
    transform: Transform,
}

fn text(value: Option<&NifValue>) -> Option<&str> {
    match value? {
        NifValue::String(s) | NifValue::Char(s) => Some(s.trim_end_matches('\0')),
        _ => None,
    }
}

fn name_of(nif: &NifFile, id: usize) -> Option<&str> {
    text(nif.blocks.get(id)?.get_field("Name"))
}

pub(crate) fn root_of(nif: &NifFile) -> usize {
    nif.header.footer_roots.first().map_or(0, |r| (*r).max(0) as usize)
}

/// `P-Grip` / `c-MeleeMod` -> `Grip` / `MeleeMod` (vanilla mixes the prefix case).
fn point_suffix(name: &str) -> &str {
    let prefixed = name.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("P-") || p.eq_ignore_ascii_case("C-"));
    if prefixed { &name[2..] } else { name }
}

/// The named block a connect point hangs off; an empty parent name is the root.
fn named(nif: &NifFile, parent: &str) -> Option<usize> {
    (!parent.is_empty()).then(|| nif.blocks.iter().position(|b| text(b.get_field("Name")) == Some(parent)))?
}

fn point_transform(point: &NifValue) -> Transform {
    let NifValue::Struct(f) = point else { return Transform::IDENTITY };
    // The reader gives `Struct { w, x, y, z }` / `Struct { x, y, z }`; built blocks the compact forms.
    let [w, x, y, z] = match f.get("Rotation") {
        Some(NifValue::Quaternion(q)) => q.map(f64::from),
        Some(q @ NifValue::Struct(_)) => ["w", "x", "y", "z"].map(|c| field_num(q, c).unwrap_or(if c == "w" { 1.0 } else { 0.0 })),
        _ => [1.0, 0.0, 0.0, 0.0],
    };
    let translation = f.get("Translation").and_then(vec3).unwrap_or([0.0; 3]);
    let scale = match f.get("Scale") {
        Some(NifValue::Float(s)) if *s != 0.0 => *s,
        _ => 1.0,
    };
    Transform { rotation: quat_to_matrix([x, y, z, w]), translation, scale }
}

/// `(point name, parent node name, transform)` of the file's `BSConnectPoint::Parents`.
pub(crate) fn parent_points(nif: &NifFile) -> Vec<(String, String, Transform)> {
    let Some(cpa) = nif.blocks.iter().find(|b| b.type_name == "BSConnectPoint::Parents") else { return Vec::new() };
    let Some(NifValue::Array(points)) = cpa.get_field("Connect Points") else { return Vec::new() };
    points
        .iter()
        .filter_map(|p| {
            let NifValue::Struct(f) = p else { return None };
            Some((text(f.get("Name"))?.to_string(), text(f.get("Parent")).unwrap_or_default().to_string(), point_transform(p)))
        })
        .collect()
}

pub(crate) fn child_points(nif: &NifFile) -> Vec<String> {
    let Some(cpt) = nif.blocks.iter().find(|b| b.type_name == "BSConnectPoint::Children") else { return Vec::new() };
    match cpt.get_field("Point Name") {
        Some(NifValue::Array(names)) => names.iter().filter_map(|n| text(Some(n))).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn push_child(nif: &mut NifFile, parent: usize, child: usize) {
    let block = &mut nif.blocks[parent];
    let mut children = ref_list(block.get_field("Children"));
    children.push(child as i32);
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children.into_iter().map(NifValue::Ref).collect()));
}

fn set_transform(nif: &mut NifFile, id: usize, t: &Transform) {
    let block = &mut nif.blocks[id];
    block.set_field("Translation", NifValue::Vec3(t.translation.map(|v| v as f32)));
    block.set_field("Rotation", NifValue::Matrix33(t.rotation.map(|row| row.map(|v| v as f32))));
    block.set_field("Scale", NifValue::Float(t.scale));
}

fn attach(out: &mut NifFile, part: &NifFile, at: &OpenPoint) -> Vec<OpenPoint> {
    let proot = root_of(part);
    let node = out.add_block("NiNode", None);
    let name = name_of(part, proot).unwrap_or_default().to_string();
    out.blocks[node].set_field("Name", NifValue::String(name));
    out.blocks[node].set_field("Flags", part.blocks[proot].get_field("Flags").cloned().unwrap_or(NifValue::UInt(14)));
    out.blocks[node].set_field("Children", NifValue::Array(Vec::new()));
    out.blocks[node].set_field("Num Children", NifValue::UInt(0));
    out.blocks[node].set_field("Collision Object", NifValue::Ref(-1));
    set_transform(out, node, &at.transform);
    push_child(out, at.node, node);

    let children: Vec<usize> = ref_list(part.blocks[proot].get_field("Children")).into_iter().filter(|r| *r >= 0).map(|r| r as usize).collect();
    let mut ids = copy_blocks(part, &children, out, Some(node));
    if let Some(collision) = part.ref_index(proot, "Collision Object") {
        let copied = copy_blocks(part, &[collision], out, None);
        if let Some(&new) = copied.get(&collision) {
            out.blocks[new].set_field("Target", NifValue::Ref(node as i32));
            out.blocks[node].set_field("Collision Object", NifValue::Ref(new as i32));
        }
        ids.extend(copied);
    }
    ids.insert(proot, node);
    parent_points(part)
        .into_iter()
        .map(|(name, parent, transform)| {
            let src = named(part, &parent);
            let node = src.and_then(|s| ids.get(&s).copied()).unwrap_or(node);
            OpenPoint { name, node, transform }
        })
        .collect()
}

/// `base` with every attachable `parts` NIF merged in; the second value names the parts no open
/// connect point accepted (left out).
pub fn assemble_default_build(base: &NifFile, parts: &[(String, NifFile)]) -> (NifFile, Vec<String>) {
    let mut out = base.clone();
    let mut open: Vec<OpenPoint> = parent_points(base)
        .into_iter()
        .map(|(name, parent, transform)| {
            let node = named(base, &parent).unwrap_or(root_of(base));
            OpenPoint { name, node, transform }
        })
        .collect();
    let mut pending: Vec<&(String, NifFile)> = parts.iter().collect();
    loop {
        let before = pending.len();
        pending.retain(|(_, part)| {
            let wants = child_points(part);
            let Some(at) = open.iter().position(|p| wants.iter().any(|c| point_suffix(c).eq_ignore_ascii_case(point_suffix(&p.name)))) else {
                return true;
            };
            let point = open.remove(at);
            let opened = attach(&mut out, part, &point);
            open.extend(opened);
            false
        });
        if pending.len() == before {
            break;
        }
    }
    (out, pending.into_iter().map(|(path, _)| path.clone()).collect())
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;

    fn cp_parents(nif: &mut NifFile, points: &[(&str, &str, [f32; 3])]) {
        let rows = points
            .iter()
            .map(|(name, parent, t)| {
                let mut f = IndexMap::new();
                f.insert("Parent".into(), NifValue::String(parent.to_string()));
                f.insert("Name".into(), NifValue::String(name.to_string()));
                f.insert("Rotation".into(), NifValue::Quaternion([1.0, 0.0, 0.0, 0.0]));
                f.insert("Translation".into(), NifValue::Vec3(*t));
                f.insert("Scale".into(), NifValue::Float(1.0));
                NifValue::Struct(f)
            })
            .collect();
        let id = nif.add_block("BSConnectPoint::Parents", None);
        nif.blocks[id].set_field("Connect Points", NifValue::Array(rows));
    }

    fn cp_children(nif: &mut NifFile, names: &[&str]) {
        let id = nif.add_block("BSConnectPoint::Children", None);
        nif.blocks[id].set_field("Point Name", NifValue::Array(names.iter().map(|n| NifValue::String(n.to_string())).collect()));
    }

    fn named_root(name: &str) -> NifFile {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field("Name", NifValue::String(name.into()));
        nif
    }

    #[test]
    fn parts_chain_through_their_connect_points() {
        let mut base = named_root("Dummy");
        cp_parents(&mut base, &[("P-Receiver", "Dummy", [0.0; 3])]);
        let mut receiver = named_root("Receiver");
        cp_children(&mut receiver, &["C-Receiver"]);
        cp_parents(&mut receiver, &[("P-Barrel", "Receiver", [0.0, 10.0, 0.0])]);
        let shape = receiver.add_block("BSTriShape", None);
        push_child(&mut receiver, 0, shape);
        let mut barrel = named_root("Barrel");
        cp_children(&mut barrel, &["C-Barrel"]);
        let mut stray = named_root("Stray");
        cp_children(&mut stray, &["C-Nothing"]);

        // The barrel comes first but can only attach once the receiver opened P-Barrel.
        let parts = [("barrel".to_string(), barrel), ("receiver".to_string(), receiver), ("stray".to_string(), stray)];
        let (out, left) = assemble_default_build(&base, &parts);
        assert_eq!(left, ["stray"]);
        let barrel = out.blocks.iter().position(|b| text(b.get_field("Name")) == Some("Barrel")).unwrap();
        let world = out.world_transform(barrel);
        assert_eq!(world.translation, [0.0, 10.0, 0.0]);
        let receiver = out.blocks.iter().position(|b| text(b.get_field("Name")) == Some("Receiver")).unwrap();
        assert!(ref_list(out.blocks[receiver].get_field("Children")).iter().any(|c| out.blocks[*c as usize].type_name == "BSTriShape"));
    }
}
