//! `check-errors` checks that read another record's contents (xEdit `wbAliasToStr`,
//! `wbConditionQuestStageToStr`, `wbPerkDATAQuestStageToStr`, `wbREFRNavmeshTriangleToStr`):
//! an alias ID or quest stage must exist in its quest, a navmesh door link must name a NAVM,
//! an NPC's tint layer must be one of its race's (`wbTintLayerToStr`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::plugin_runtime::{
    ParsedItem, ParsedRecord, ensure_records_section, lazy_materialize_record, plugin_handle_store_ref,
};
use crate::validate_refs::{Link, LinkKind, LinkTarget};

const TOPIC_CHILDREN_GROUP: i32 = 7;
const HEADER_FLAG_LOCALIZED: u32 = 0x0000_0080;

/// What the checks need from a linked record.
pub(crate) struct LinkedRecord {
    signature: smol_str::SmolStr,
    /// xEdit `ShortName`: `EDID [SIG:FORMID]`.
    short_name: String,
    /// xEdit `Name`: `EDID "FULL" [SIG:FORMID]`.
    name: String,
    aliases: Vec<i64>,
    stages: Vec<i64>,
    qnam: Option<u32>,
    /// RACE tint layer option indices (TETI), male then female.
    tints: [Vec<i64>; 2],
}

/// A record's owning quest for alias checks: `None` when the record type has none.
pub(crate) type OwnerQuest = Option<Option<u32>>;

pub(crate) struct LinkedRecords<'a> {
    active: HashMap<u32, &'a ParsedRecord>,
    info_topic: HashMap<u32, u32>,
    /// Per master index of the active plugin: its store handle and its own file index.
    masters: Vec<Option<(u64, u8)>>,
    localized: bool,
    strings: Option<&'a HashMap<u32, String>>,
    cache: Mutex<HashMap<u32, Option<Arc<LinkedRecord>>>>,
}

fn zstring(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

fn u32_of(data: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(..4)?.try_into().ok()?))
}

fn collect_topics(items: &[ParsedItem], out: &mut HashMap<u32, u32>) {
    for item in items {
        if let ParsedItem::Group(group) = item {
            let dial = u32::from_le_bytes(group.label);
            for child in &group.children {
                if let ParsedItem::Record(info) = child
                    && group.group_type == TOPIC_CHILDREN_GROUP
                {
                    out.insert(info.form_id, dial);
                }
            }
            collect_topics(&group.children, out);
        }
    }
}

impl<'a> LinkedRecords<'a> {
    pub(crate) fn new(
        active_records: &[&'a ParsedRecord],
        root_items: &'a [ParsedItem],
        masters: Vec<Option<(u64, u8)>>,
        localized: bool,
        strings: Option<&'a HashMap<u32, String>>,
    ) -> Self {
        let mut info_topic = HashMap::new();
        collect_topics(root_items, &mut info_topic);
        let mut active = HashMap::with_capacity(active_records.len());
        for record in active_records {
            active.entry(record.form_id).or_insert(*record);
        }
        Self {
            active,
            info_topic,
            masters,
            localized,
            strings,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// A master's record with its FULL, read from that master's own string tables.
    fn materialize(&self, raw: u32) -> Option<(ParsedRecord, String)> {
        let &(handle, own_index) = self.masters.get((raw >> 24) as usize)?.as_ref()?;
        let probe = (u32::from(own_index) << 24) | (raw & 0x00FF_FFFF);
        let mut store = plugin_handle_store_ref().lock().unwrap();
        let slot = store.get_mut(&handle)?;
        let record = lazy_materialize_record(slot, probe).or_else(|| {
            let records = ensure_records_section(slot);
            records.record(&slot.parsed, probe).cloned()
        })?;
        let full = record.subrecords.iter().find(|s| s.signature == "FULL").and_then(|s| {
            if slot.parsed.header.flags & HEADER_FLAG_LOCALIZED == 0 {
                return Some(zstring(&s.data));
            }
            let strings = slot.strings_ref();
            let id = u32_of(&s.data)?;
            strings.resolve("en", id).or_else(|| strings.resolve(&strings.default_language, id))
        });
        Some((record, full.unwrap_or_default()))
    }

    fn own_full(&self, record: &ParsedRecord) -> String {
        record
            .subrecords
            .iter()
            .find(|s| s.signature == "FULL")
            .and_then(|s| match self.localized {
                true => u32_of(&s.data).and_then(|id| self.strings?.get(&id).cloned()),
                false => Some(zstring(&s.data)),
            })
            .unwrap_or_default()
    }

    fn summarize(&self, record: &ParsedRecord, full: String) -> LinkedRecord {
        let sub = |sig: &str| record.subrecords.iter().find(|s| s.signature == sig);
        let editor_id = sub("EDID").map(|s| zstring(&s.data)).unwrap_or_default();
        // shortcut: the FormID prints as stored, which is xEdit's load-order FormID when the
        // masters load in the plugin's master order.
        let id = format!("[{}:{:08X}]", record.signature, record.form_id);
        let short_name = if editor_id.is_empty() { id.clone() } else { format!("{editor_id} {id}") };
        let mut name = editor_id;
        if !full.is_empty() {
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(&format!("\"{}\"", full.replace('"', "\"\"")));
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(&id);
        let ints = |sigs: &[&str], width: usize| -> Vec<i64> {
            record
                .subrecords
                .iter()
                .filter(|s| sigs.contains(&s.signature.as_str()) && s.data.len() >= width)
                .map(|s| if width == 2 { i64::from(u16::from_le_bytes([s.data[0], s.data[1]])) } else { i64::from(u32_of(&s.data).unwrap_or(0) as i32) })
                .collect()
        };
        let is_quest = record.signature == "QUST";
        let mut tints = [Vec::new(), Vec::new()];
        if record.signature == "RACE" {
            // The tint groups follow the head data marker of their sex (MNAM male, FNAM female).
            let mut female = false;
            for s in &record.subrecords {
                match s.signature.as_str() {
                    "MNAM" => female = false,
                    "FNAM" => female = true,
                    "TETI" if s.data.len() >= 4 => tints[usize::from(female)].push(i64::from(u16::from_le_bytes([s.data[2], s.data[3]]))),
                    _ => {}
                }
            }
        }
        LinkedRecord {
            signature: record.signature.clone(),
            short_name,
            name,
            aliases: if is_quest { ints(&["ALST", "ALLS"], 4) } else { Vec::new() },
            stages: if is_quest { ints(&["INDX"], 2) } else { Vec::new() },
            qnam: sub("QNAM").and_then(|s| u32_of(&s.data)),
            tints,
        }
    }

    /// The winning version of the record a raw FormID names, as the active plugin sees it.
    fn get(&self, raw: u32) -> Option<Arc<LinkedRecord>> {
        if raw == 0 {
            return None;
        }
        if let Some(hit) = self.cache.lock().unwrap().get(&raw) {
            return hit.clone();
        }
        let linked = match self.active.get(&raw) {
            Some(record) => Some(self.summarize(record, self.own_full(record))),
            None => self.materialize(raw).map(|(r, full)| self.summarize(&r, full)),
        }
        .map(Arc::new);
        self.cache.lock().unwrap().insert(raw, linked.clone());
        linked
    }

    /// `wbConditionQuestOverlay` / `wbConditionAliasToStr`: the quest a record belongs to.
    pub(crate) fn owner_quest(&self, record: &ParsedRecord) -> OwnerQuest {
        let qnam = |sig: &str| record.subrecords.iter().find(|s| s.signature == sig).and_then(|s| u32_of(&s.data));
        match record.signature.as_str() {
            "QUST" => Some(Some(record.form_id)),
            // A scene's action packages are PNAMs too; its quest is the record-level PNAM after them.
            "SCEN" => Some(record.subrecords.iter().rev().find(|s| s.signature == "PNAM").and_then(|s| u32_of(&s.data))),
            "PACK" => Some(qnam("QNAM")),
            "INFO" => Some(self.info_topic.get(&record.form_id).and_then(|&dial| self.get(dial)).and_then(|d| d.qnam)),
            _ => None,
        }
    }

    /// The xEdit warning for one link, if any.
    pub(crate) fn check(&self, link: &Link, owner: OwnerQuest) -> Option<String> {
        let target = || match link.target {
            LinkTarget::Owner => owner.map(|o| o.unwrap_or(0)),
            LinkTarget::FormId(raw) => Some(raw),
            LinkTarget::Missing => Some(0),
        };
        let not_quest = |r: &LinkedRecord| format!("<Warning: \"{}\" is not a Quest record>", r.short_name);
        match link.kind {
            LinkKind::Alias => {
                // FO4 aliases -1 (None) and -2 (Player) need no quest.
                if matches!(link.value, -1 | -2) {
                    return None;
                }
                let unresolved = || Some(format!("<Warning: Could not resolve alias [{}]>", link.value));
                let Some(quest) = self.get(target()?) else { return unresolved() };
                if quest.signature != "QUST" {
                    return Some(not_quest(&quest));
                }
                (!quest.aliases.contains(&link.value))
                    .then(|| format!("<Warning: Quest Alias [{}] not found in \"{}\">", link.value, quest.name))
            }
            LinkKind::ConditionStage | LinkKind::PerkStage => {
                let unresolved = if matches!(link.kind, LinkKind::PerkStage) { "Quest" } else { "Parameter 1" };
                let Some(quest) = target().and_then(|raw| self.get(raw)) else {
                    return Some(format!("<Warning: Could not resolve {unresolved}>"));
                };
                if quest.signature != "QUST" {
                    return Some(not_quest(&quest));
                }
                (!quest.stages.contains(&link.value))
                    .then(|| format!("<Warning: Quest Stage [{}] not found in \"{}\">", link.value, quest.name))
            }
            // shortcut: a NAVM's triangle count is not checked (xEdit's "Navmesh triangle [N] not found").
            LinkKind::NavmeshTriangle => {
                let navmesh = self.get(target()?)?;
                (navmesh.signature != "NAVM")
                    .then(|| format!("<Warning: \"{}\" is not a Navmesh record>", navmesh.short_name))
            }
            LinkKind::TintLayer { female } => {
                let unresolved = || Some(format!("<Warning: Could not resolve tint layer index {}>", link.value));
                let Some(race) = target().and_then(|raw| self.get(raw)) else { return unresolved() };
                (!race.tints[usize::from(female)].contains(&link.value))
                    .then(|| format!("<Tint Layer Index [{}] not found in {}>", link.value, race.name))
            }
        }
    }
}
