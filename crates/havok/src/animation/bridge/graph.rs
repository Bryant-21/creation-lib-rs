//! What a Skyrim (Havok 2010) behaviour graph says about each clip, and its BSLookAtModifier chain.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::hkx::model::HkxFile;

/// One state around a clip, innermost first: the state's name and the events whose transitions enter it.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct StateLevel {
    pub state: String,
    pub events: Vec<String>,
    /// The state is its machine's start state: with every level a start state, the clip is what the graph idles on.
    pub start: bool,
}

/// Graph context of one animation file (keyed by lowercase file stem).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipContext {
    pub generators: BTreeSet<String>,
    /// Every chain of states leading to a generator of this clip, each innermost first.
    pub chains: Vec<Vec<StateLevel>>,
}

fn param<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|n| n.has_tag_name("hkparam") && n.attribute("name") == Some(name))
}

fn text<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    param(node, name).and_then(|n| n.text()).map(str::trim)
}

fn refs(node: roxmltree::Node<'_, '_>) -> Vec<String> {
    node.descendants()
        .filter(|n| n.has_tag_name("hkparam") && n.attribute("name") != Some("variableBindingSet"))
        .filter_map(|n| n.text())
        .flat_map(str::split_whitespace)
        .filter(|token| token.starts_with('#'))
        .map(str::to_string)
        .collect()
}

pub fn file_stem(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file.rsplit_once('.').map_or(file, |(base, _)| base).to_ascii_lowercase()
}

/// Key suffix of a clip a graph plays mirrored (Skyrim plays most right turns and right-side attacks as a mirrored left one).
pub const MIRRORED: &str = "_mirrored";

/// hkbClipGenerator FLAG_MIRROR.
fn is_mirrored(generator: roxmltree::Node<'_, '_>) -> bool {
    text(generator, "flags").and_then(|flags| flags.parse::<i64>().ok()).is_some_and(|flags| flags & 4 != 0)
}

/// A clip generator's key: its animation's lowercase file stem, plus [`MIRRORED`] when it plays the animation mirrored.
pub fn clip_key(animation: &str, mirrored: bool) -> String {
    let stem = file_stem(animation);
    if mirrored { stem + MIRRORED } else { stem }
}

/// Every clip generator's (key, animationName) in a behaviour graph's TagXML.
pub fn clip_animations(xml: &str) -> Result<BTreeSet<(String, String)>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some("hkbClipGenerator"))
        .filter_map(|n| text(n, "animationName").filter(|name| !name.is_empty()).map(|name| (clip_key(name, is_mirrored(n)), name.to_string())))
        .collect())
}

/// The character's hkbMirroredSkeletonInfo (TagXML of the character file), when it pairs every bone.
pub fn character_mirror(xml: &str) -> Result<Option<super::skyrim::Mirror>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let Some(info) = doc.descendants().find(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some("hkbMirroredSkeletonInfo")) else {
        return Ok(None);
    };
    let numbers = |name: &str| -> Vec<f32> {
        text(info, name).unwrap_or_default().split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter_map(|v| v.parse().ok()).collect()
    };
    let axis = numbers("mirrorAxis");
    let pairs = numbers("bonePairMap");
    if axis.len() < 3 || pairs.is_empty() || pairs.iter().any(|&pair| pair < 0.0) {
        return Ok(None);
    }
    Ok(Some(super::skyrim::Mirror { normal: [axis[0], axis[1], axis[2]], bone_pairs: pairs.iter().map(|&pair| pair as usize).collect() }))
}

/// Behaviour files this graph references (hkbBehaviorReferenceGenerator.behaviorName), as written.
pub fn behavior_references(xml: &str) -> Result<Vec<String>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some("hkbBehaviorReferenceGenerator"))
        .filter_map(|n| text(n, "behaviorName").map(str::to_string))
        .collect())
}

pub fn clip_contexts(xml: &str) -> Result<BTreeMap<String, ClipContext>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let objects = doc
        .descendants()
        .filter(|n| n.has_tag_name("hkobject"))
        .filter_map(|n| Some((n.attribute("name")?, n)))
        .collect::<HashMap<_, _>>();
    let class = |id: &str| objects.get(id).and_then(|n| n.attribute("class")).unwrap_or_default();
    let event_names = doc
        .descendants()
        .find(|n| n.attribute("class") == Some("hkbBehaviorGraphStringData"))
        .and_then(|n| param(n, "eventNames"))
        .map(|n| n.children().filter(|c| c.is_element()).map(|c| c.text().unwrap_or_default().to_string()).collect::<Vec<_>>())
        .unwrap_or_default();
    // (event id, to-state id) of one transition array object.
    let transitions = |id: &str| -> Vec<(i64, i64)> {
        let Some(array) = objects.get(id).and_then(|n| param(*n, "transitions")) else { return Vec::new() };
        array
            .children()
            .filter(|n| n.has_tag_name("hkobject"))
            .filter_map(|n| Some((text(n, "eventId")?.parse().ok()?, text(n, "toStateId")?.parse().ok()?)))
            .collect()
    };

    let mut state_owner = BTreeMap::<String, String>::new();
    let machines = objects.iter().filter(|(_, node)| node.attribute("class") == Some("hkbStateMachine")).collect::<BTreeMap<_, _>>();
    for (&id, node) in machines {
        for state in text(*node, "states").unwrap_or_default().split_whitespace() {
            state_owner.entry(state.to_string()).or_insert_with(|| id.to_string());
        }
    }
    let entering_events = |state_id: &str| -> Vec<String> {
        let (Some(state), Some(machine)) = (objects.get(state_id), state_owner.get(state_id).and_then(|m| objects.get(m.as_str()))) else {
            return Vec::new();
        };
        let Some(target) = text(*state, "stateId").and_then(|v| v.parse::<i64>().ok()) else { return Vec::new() };
        let mut arrays = text(*machine, "wildcardTransitions").into_iter().map(str::to_string).collect::<Vec<_>>();
        for sibling in text(*machine, "states").unwrap_or_default().split_whitespace() {
            arrays.extend(objects.get(sibling).and_then(|n| text(*n, "transitions")).map(str::to_string));
        }
        let mut events = BTreeSet::new();
        for array in arrays {
            for (event, to) in transitions(&array) {
                if to == target && let Some(name) = usize::try_from(event).ok().and_then(|e| event_names.get(e)) {
                    events.insert(name.clone());
                }
            }
        }
        events.into_iter().collect()
    };

    let is_start = |state_id: &str| {
        let machine = state_owner.get(state_id).and_then(|m| objects.get(m.as_str()));
        let state = objects.get(state_id);
        machine.and_then(|m| text(*m, "startStateId")).is_some_and(|start| state.and_then(|s| text(*s, "stateId")) == Some(start))
    };

    // Per state: clips and state machines reached from its generator without crossing another state machine.
    let mut direct_clips = BTreeMap::<String, BTreeSet<String>>::new();
    // A state machine several states reuse (the netch's idle machine in both its calm and combat states) has a
    // chain through each of them.
    let mut machine_parent = HashMap::<String, BTreeSet<String>>::new();
    for state in state_owner.keys() {
        let Some(generator) = objects.get(state.as_str()).and_then(|n| text(*n, "generator")) else { continue };
        let mut stack = vec![generator.to_string()];
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            match class(&id) {
                "hkbStateMachine" => {
                    machine_parent.entry(id).or_default().insert(state.clone());
                }
                "hkbClipGenerator" => {
                    direct_clips.entry(state.clone()).or_default().insert(id);
                }
                _ => stack.extend(objects.get(id.as_str()).map(|n| refs(*n)).unwrap_or_default()),
            }
        }
    }

    let mut result = BTreeMap::<String, ClipContext>::new();
    for (&id, node) in &objects {
        if node.attribute("class") != Some("hkbClipGenerator") {
            continue;
        }
        let Some(animation) = text(*node, "animationName") else { continue };
        let context = result.entry(clip_key(animation, is_mirrored(*node))).or_default();
        context.generators.extend(text(*node, "name").map(str::to_string));
        for (state, _) in direct_clips.iter().filter(|(_, clips)| clips.contains(id)) {
            let mut chains = Vec::new();
            let mut pending = vec![(state.clone(), Vec::<StateLevel>::new())];
            while let Some((state, mut chain)) = pending.pop() {
                chain.push(StateLevel {
                    state: objects.get(state.as_str()).and_then(|n| text(*n, "name")).unwrap_or_default().to_string(),
                    events: entering_events(&state),
                    start: is_start(&state),
                });
                let parents = state_owner.get(&state).and_then(|machine| machine_parent.get(machine)).filter(|_| chain.len() <= 64);
                match parents {
                    Some(parents) if chains.len() + pending.len() < 256 => pending.extend(parents.iter().map(|parent| (parent.clone(), chain.clone()))),
                    _ => chains.push(chain),
                }
            }
            context.chains.extend(chains);
        }
    }
    for context in result.values_mut() {
        context.chains.sort();
        context.chains.dedup();
    }
    Ok(result)
}

/// One bone of a BSLookAtModifier chain (index into the behaviour's animation skeleton).
#[derive(Debug, Clone, PartialEq)]
pub struct LookAtBone {
    pub index: i16,
    pub forward: [f32; 3],
    pub limit: f32,
    pub on_gain: f32,
    pub off_gain: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LookAt {
    pub limit: f32,
    pub threshold: f32,
    pub bones: Vec<LookAtBone>,
}

fn f32_at(bytes: &[u8], offset: usize) -> Result<f32, String> {
    bytes.get(offset..offset + 4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| "BSLookAtModifier out of bounds".to_string())
}

fn string_list(node: Option<roxmltree::Node<'_, '_>>) -> Vec<String> {
    node.map(|n| n.children().filter(|c| c.is_element()).map(|c| c.text().unwrap_or_default().trim().to_string()).collect()).unwrap_or_default()
}

pub fn character_properties(xml: &str) -> Result<HashMap<String, i64>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let class = |name: &str| doc.descendants().find(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some(name));
    let names = string_list(class("hkbCharacterStringData").and_then(|n| param(n, "characterPropertyNames")));
    let values = class("hkbCharacterData")
        .and_then(|n| text(n, "characterPropertyValues"))
        .and_then(|id| doc.descendants().find(|n| n.has_tag_name("hkobject") && n.attribute("name") == Some(id)))
        .and_then(|n| param(n, "wordVariableValues"))
        .map(|list| list.children().filter(|n| n.has_tag_name("hkobject")).map(|n| text(n, "value").and_then(|v| v.parse().ok()).unwrap_or(0)).collect::<Vec<i64>>())
        .unwrap_or_default();
    Ok(names.into_iter().zip(values).collect())
}

/// Objects the character switches off: a node whose `enable` is bound to a character property the character sets to 0,
/// and every modifier of a switched-off hkbModifierList. Skyrim's shared quadruped behaviour carries one look-at chain per
/// species this way (`BearModifierList` on `IsBear`, `MammothModifierList` on `IsMammoth`, ...).
fn switched_off(xml: &str, character: &HashMap<String, i64>) -> Result<BTreeSet<String>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let names = string_list(doc.descendants().find(|n| n.attribute("class") == Some("hkbBehaviorGraphStringData")).and_then(|n| param(n, "characterPropertyNames")));
    let objects = doc.descendants().filter(|n| n.has_tag_name("hkobject")).filter_map(|n| Some((n.attribute("name")?, n))).collect::<HashMap<_, _>>();
    let is_off = |binding: roxmltree::Node<'_, '_>| {
        text(binding, "memberPath") == Some("enable")
            && text(binding, "bindingType") == Some("BINDING_TYPE_CHARACTER_PROPERTY")
            && text(binding, "variableIndex").and_then(|i| i.parse::<usize>().ok()).and_then(|i| names.get(i)).and_then(|name| character.get(name)) == Some(&0)
    };
    let mut off = objects
        .iter()
        .filter(|(_, node)| {
            let bindings = text(**node, "variableBindingSet").and_then(|id| objects.get(id)).and_then(|set| param(*set, "bindings"));
            bindings.is_some_and(|list| list.children().filter(|b| b.has_tag_name("hkobject")).any(is_off))
        })
        .map(|(id, _)| id.to_string())
        .collect::<BTreeSet<_>>();
    let mut pending = off.iter().cloned().collect::<Vec<_>>();
    while let Some(id) = pending.pop() {
        let Some(list) = objects.get(id.as_str()).filter(|n| n.attribute("class") == Some("hkbModifierList")) else { continue };
        for modifier in text(*list, "modifiers").unwrap_or_default().split_whitespace() {
            if off.insert(modifier.to_string()) {
                pending.push(modifier.to_string());
            }
        }
    }
    Ok(off)
}

/// First enabled BSLookAtModifier with bones that the character does not switch off (`xml` is this file's TagXML),
/// read from the 64-bit Havok 2010 layout. The shared class table
/// carries the FO4 member layout, so the modifier's own fields are read from the source bytes:
/// limitAngleDegrees 0x78, limitAngleThresholdDegrees 0x7C, onGain 0x84, offGain 0x88, useBoneGains 0x8C;
/// BSLookAtModifierBoneData (stride 64): index i16 0, fwdAxisLS 16, limitAngleDegrees 32, onGain 36, offGain 40, enabled 44.
pub fn look_at(hkx: &HkxFile, xml: &str, character: &HashMap<String, i64>) -> Result<Option<LookAt>, String> {
    let bytes = hkx.source_bytes();
    let off = switched_off(xml, character)?;
    for (index, object) in hkx.objects().iter().enumerate() {
        if object.class_name != "BSLookAtModifier" {
            continue;
        }
        // The TagXML writer's object id (a packfile stores no names).
        let id = object.name.clone().filter(|name| !name.is_empty()).unwrap_or_else(|| format!("#{:04}", index + 1));
        if off.contains(&id) {
            continue;
        }
        let enabled = !object.members.iter().any(|m| m.name == "enable" && m.value == crate::hkx::types::HkxValue::Bool(false));
        let Some(source) = hkx.array_sources().iter().find(|s| s.object_index == index && s.member_path.last().is_some_and(|p| p == "bones")) else {
            continue;
        };
        if !enabled || source.content_length == 0 || source.content_length % 64 != 0 {
            continue;
        }
        let base = object.offset;
        let use_bone_gains = bytes.get(base + 0x8C).copied().unwrap_or(0) != 0;
        let (on_gain, off_gain) = (f32_at(bytes, base + 0x84)?, f32_at(bytes, base + 0x88)?);
        let mut bones = Vec::new();
        for element in (source.content_offset..source.content_offset + source.content_length).step_by(64) {
            if bytes.get(element + 44).copied().unwrap_or(0) == 0 {
                continue;
            }
            let bone_index = i16::from_le_bytes(bytes[element..element + 2].try_into().unwrap());
            bones.push(LookAtBone {
                index: bone_index,
                forward: [f32_at(bytes, element + 16)?, f32_at(bytes, element + 20)?, f32_at(bytes, element + 24)?],
                limit: f32_at(bytes, element + 32)?,
                on_gain: if use_bone_gains { f32_at(bytes, element + 36)? } else { on_gain },
                off_gain: if use_bone_gains { f32_at(bytes, element + 40)? } else { off_gain },
            });
        }
        if bones.is_empty() {
            continue;
        }
        return Ok(Some(LookAt { limit: f32_at(bytes, base + 0x78)?, threshold: f32_at(bytes, base + 0x7C)?, bones }));
    }
    Ok(None)
}
