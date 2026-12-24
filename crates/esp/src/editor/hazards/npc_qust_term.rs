use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::{RecordView, SubrecordView};
use std::collections::HashSet;

const TERM_MARKER_ROW_VERSION: u32 = 125;
const TERM_MARKER_ROW_SIZE: usize = 24;
/// The story-event types Fallout4.esm has an SMEN root for (conv_world `STARFIELD_SM_EVENT_ROOTS`).
const FO4_STORY_EVENTS: [&[u8; 4]; 17] = [
    b"ADCR", b"ADIA", b"AHEL", b"AIPL", b"AOBJ", b"ASSU", b"CLOC", b"HACK", b"IRON", b"KILL", b"LCLD", b"LEVL", b"LOCK", b"OAAT", b"REMP", b"SCPT", b"TMEE",
];

/// Hold Position (01D415) and Hold Position Until Engaged (1860A8): their only procedure acts on a combat controller.
const COMBAT_ONLY_PACKAGE_TEMPLATES: [u32; 2] = [0x01_D415, 0x18_60A8];

/// Raw `PKID` targets of every NPC_, for [`scan_combat_only_package_runs_as_normal`].
pub(super) fn npc_package_ids<'a>(npcs: impl IntoIterator<Item = &'a RecordView>) -> HashSet<u32> {
    npcs.into_iter()
        .flat_map(|npc| npc.subrecords_of("PKID"))
        .filter_map(|sub| sub.data.get(..4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes"))))
        .collect()
}

pub(super) fn scan_combat_only_package_runs_as_normal(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    record: &RecordView,
    npc_package_ids: &HashSet<u32>,
) {
    if !record.raw_form_id.is_some_and(|raw| npc_package_ids.contains(&raw)) {
        return;
    }
    // Fallout4.esm is master 0 of every converted output.
    let Some(template) = record
        .subrecords_of("PKCU")
        .next()
        .and_then(|sub| sub.data.get(4..8))
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
        .filter(|raw| raw >> 24 == 0 && COMBAT_ONLY_PACKAGE_TEMPLATES.contains(&(raw & 0x00FF_FFFF)))
    else {
        return;
    };
    report.hazards.push(loader_hazard(
        plugin_name,
        record,
        "PACK",
        Some("PKCU"),
        "fo4-combat-only-package-in-npc-pkid",
        "PACK.PKCU".to_owned(),
        format!(
            "{} is on template {:06X} in an NPC_ PKID list, which only holds position in combat and never moves the actor out of combat",
            record_label("PACK", record),
            template & 0x00FF_FFFF
        ),
    ));
}

/// HDPT types FO4 animates with the face (Face, FacialHair, Eyebrows, Teeth): every vanilla Face,
/// Teeth and FacialHair part has a Tri part, as do the extra parts of Face, Eyes and FacialHair.
const FACE_DRIVEN_HEAD_PART_TYPES: [(u32, &str); 4] = [(1, "Face"), (4, "FacialHair"), (6, "Eyebrows"), (8, "Teeth")];
const TRI_EXTRA_PART_PARENT_TYPES: [u32; 3] = [1, 2, 4];

fn u32_of(record: &RecordView, sig: &str) -> Option<u32> {
    record.subrecords_of(sig).next()?.data.get(..4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

/// Raw `PNAM` head parts of every NPC_, for [`scan_face_parts_without_tri`].
pub(super) fn npc_head_part_ids<'a>(npcs: impl IntoIterator<Item = &'a RecordView>) -> HashSet<u32> {
    npcs.into_iter()
        .flat_map(|npc| npc.subrecords_of("PNAM"))
        .filter_map(|sub| sub.data.get(..4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes"))))
        .collect()
}

/// `BSFaceGenUtils::PrepareHeadGeometry` loads a head part's morphs only from its Tri part, and the
/// face animates nothing else, so a worn face part without one never moves when the NPC talks.
pub(super) fn scan_face_parts_without_tri(
    report: &mut RuntimeHazardReport,
    plugin_name: &str,
    head_parts: &[&RecordView],
    worn: &HashSet<u32>,
) {
    let is_worn = |part: &RecordView| part.raw_form_id.is_some_and(|raw| worn.contains(&raw));
    let extras: HashSet<u32> = head_parts
        .iter()
        .filter(|part| is_worn(part) && u32_of(part, "PNAM").is_some_and(|kind| TRI_EXTRA_PART_PARENT_TYPES.contains(&kind)))
        .flat_map(|part| part.subrecords_of("HNAM"))
        .filter_map(|sub| sub.data.get(..4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes"))))
        .collect();
    for part in head_parts {
        let kind = u32_of(part, "PNAM");
        let driven = FACE_DRIVEN_HEAD_PART_TYPES.iter().find(|(id, _)| Some(*id) == kind).map(|(_, name)| *name).filter(|_| is_worn(part));
        let Some(role) = driven.or_else(|| part.raw_form_id.filter(|raw| extras.contains(raw)).map(|_| "extra")) else { continue };
        let non_empty = |sub: &SubrecordView| sub.data.first().is_some_and(|b| *b != 0);
        let has_model = part.subrecords_of("MODL").next().is_some_and(non_empty);
        let has_tri = part.subrecords.windows(2).any(|pair| {
            pair[0].signature == "NAM0" && pair[0].data.get(..4) == Some(&1u32.to_le_bytes()[..]) && pair[1].signature == "NAM1" && non_empty(&pair[1])
        });
        if !has_model || has_tri {
            continue;
        }
        report.hazards.push(loader_hazard(
            plugin_name,
            part,
            "HDPT",
            Some("NAM0"),
            "fo4-face-part-without-tri",
            "HDPT.NAM0".to_owned(),
            format!(
                "{} is a worn {role} head part with no Tri part, so it stays still while the face talks and emotes",
                record_label("HDPT", part)
            ),
        ));
    }
}

pub(super) fn scan_npc_template_self_slots(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let Some(form_id) = record.form_id().filter(|id| *id != 0) else { return };
    for sub in record.subrecords_of("TPTA") {
        for (slot, bytes) in sub.data.chunks_exact(4).enumerate() {
            if u32::from_le_bytes(bytes.try_into().expect("4 bytes")) != form_id {
                continue;
            }
            report.hazards.push(loader_hazard(
                plugin_name,
                record,
                "NPC_",
                Some("TPTA"),
                "fo76-to-fo4-npc-template-self-slot",
                format!("NPC_.TPTA[{slot}]"),
                format!(
                    "{} has TPTA slot {slot} pointing back to itself; FO4 can loop while resolving actor templates",
                    record_label("NPC_", record)
                ),
            ));
        }
    }
}

pub(super) fn scan_qust_event_alias_fill(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let mut after_anchor = false;
    let mut current_alias: Option<u32> = None;
    let mut ordinal: i64 = -1;
    for sub in &record.subrecords {
        match sub.signature.as_str() {
            "ANAM" => {
                after_anchor = true;
                current_alias = None;
                ordinal = -1;
            }
            _ if !after_anchor => {}
            "ALST" => {
                ordinal += 1;
                current_alias = sub.data.get(..4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
            }
            "ALFE" if !sub.data.get(..4).is_some_and(|code| FO4_STORY_EVENTS.iter().any(|e| e.as_slice() == code)) => {
                let alias = match (current_alias, ordinal) {
                    (Some(id), _) => format!("Alias[{id}]"),
                    (None, o) if o >= 0 => format!("AliasOrdinal[{o}]"),
                    _ => "Alias[unknown]".to_owned(),
                };
                report.hazards.push(loader_hazard(
                    plugin_name,
                    record,
                    "QUST",
                    Some("ALFE"),
                    "fo76-to-fo4-qust-event-alias-fill",
                    format!("QUST.{alias}.ALFE"),
                    format!(
                        "{} fills {alias} from story event {}, which Fallout4.esm has no root for, so the alias never fills",
                        record_label("QUST", record),
                        String::from_utf8_lossy(&sub.data)
                    ),
                ));
            }
            _ => {}
        }
    }
}

pub(super) fn scan_term_marker_parameters(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let Some(version) = record.form_version.filter(|v| *v >= TERM_MARKER_ROW_VERSION) else { return };
    for (occurrence, sub) in record.subrecords_of("SNAM").enumerate() {
        if sub.data.len() % TERM_MARKER_ROW_SIZE == 0 {
            continue;
        }
        report.hazards.push(loader_hazard(
            plugin_name,
            record,
            "TERM",
            Some("SNAM"),
            "fo4-loader-term-snam-row-stride",
            format!("TERM.SNAM[{occurrence}]"),
            format!(
                "{} has {}-byte SNAM at form version {version}; FO4 expects 24-byte marker-parameter rows",
                record_label("TERM", record),
                sub.data.len()
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_view::SubrecordView;

    fn view(sig: &str, raw: u32, subrecords: Vec<SubrecordView>) -> RecordView {
        RecordView { signature: sig.to_owned(), form_id: Some(raw & 0xFF_FFFF), raw_form_id: Some(raw), form_version: Some(131), editor_id: None, subrecords, children: None }
    }

    fn combat_only_hazards(template: u32, listed: bool) -> usize {
        let mut pkcu = 1u32.to_le_bytes().to_vec();
        pkcu.extend(template.to_le_bytes());
        let pack = view("PACK", 0x0100_0800, vec![SubrecordView::new("PKCU", &pkcu)]);
        let npc = view("NPC_", 0x0100_0900, vec![SubrecordView::new("PKID", &(if listed { 0x0100_0800u32 } else { 0x0100_0801 }).to_le_bytes())]);
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo4-target-shape");
        scan_combat_only_package_runs_as_normal(&mut report, "P.esp", &pack, &npc_package_ids([&npc]));
        report.hazards.len()
    }

    fn head_part(raw: u32, kind: u32, model: &str, tri: Option<&str>, extras: &[u32]) -> RecordView {
        let mut subrecords = vec![SubrecordView::new("MODL", format!("{model}\0").as_bytes()), SubrecordView::new("PNAM", &kind.to_le_bytes())];
        subrecords.extend(extras.iter().map(|extra| SubrecordView::new("HNAM", &extra.to_le_bytes())));
        if let Some(tri) = tri {
            subrecords.push(SubrecordView::new("NAM0", &1u32.to_le_bytes()));
            subrecords.push(SubrecordView::new("NAM1", format!("{tri}\0").as_bytes()));
        }
        view("HDPT", raw, subrecords)
    }

    fn face_part_hazards(parts: &[RecordView], worn: &[u32]) -> Vec<u32> {
        let npc = view("NPC_", 0x0100_0900, worn.iter().map(|part| SubrecordView::new("PNAM", &part.to_le_bytes())).collect());
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo4-target-shape");
        scan_face_parts_without_tri(&mut report, "P.esp", &parts.iter().collect::<Vec<_>>(), &npc_head_part_ids([&npc]));
        report.hazards.iter().map(|hazard| hazard.form_id.unwrap()).collect()
    }

    #[test]
    fn worn_face_parts_without_a_tri_are_hazards() {
        let beard = head_part(0x0100_0801, 4, "Beard.nif", None, &[0x0100_0803]);
        let brows = head_part(0x0100_0802, 6, "Brows.nif", Some("Anim\\Brows.tri"), &[]);
        let hairline = head_part(0x0100_0803, 0, "Hairline.nif", None, &[]);
        let hair = head_part(0x0100_0804, 3, "Hair.nif", None, &[0x0100_0805]);
        let hair_extra = head_part(0x0100_0805, 0, "HairLine.nif", None, &[]);
        let no_beard = head_part(0x0100_0806, 4, "", None, &[]);
        let unworn = head_part(0x0100_0807, 6, "Brows.nif", None, &[]);
        let parts = [beard, brows, hairline, hair, hair_extra, no_beard, unworn];
        assert_eq!(
            face_part_hazards(&parts, &[0x0100_0801, 0x0100_0802, 0x0100_0804, 0x0100_0806]),
            [0x801, 0x803],
            "a worn beard and its extra part move with the face; hair, a model-less part and an unworn one don't"
        );
    }

    #[test]
    fn combat_only_templates_are_hazards_only_in_an_npc_package_list() {
        assert_eq!(combat_only_hazards(0x0001_D415, true), 1);
        assert_eq!(combat_only_hazards(0x0018_60A8, true), 1);
        assert_eq!(combat_only_hazards(0x0001_D415, false), 0, "a combat override is not in any PKID");
        assert_eq!(combat_only_hazards(0x0000_2CB0, true), 0);
    }

    fn hazards(event: &[u8; 4]) -> usize {
        let record = RecordView {
            signature: "QUST".to_owned(),
            form_id: Some(0x800),
            raw_form_id: Some(0x800),
            form_version: Some(131),
            editor_id: None,
            subrecords: vec![
                SubrecordView::new("ANAM", &[0; 4]),
                SubrecordView::new("ALST", &[1, 0, 0, 0]),
                SubrecordView::new("ALFE", event),
                SubrecordView::new("ALFD", b"R1\0\0"),
            ],
            children: None,
        };
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo76-to-fo4");
        scan_qust_event_alias_fill(&mut report, "P.esp", &record);
        report.hazards.len()
    }

    #[test]
    fn only_event_fills_fo4_has_no_root_for_are_hazards() {
        assert_eq!(hazards(b"SCPT"), 0);
        assert_eq!(hazards(b"ADIA"), 0);
        assert_eq!(hazards(b"CRFT"), 1);
    }
}
