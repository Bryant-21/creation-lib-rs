use std::collections::HashMap;

use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

/// `BGSStandardSoundDef` (`SNDR.CNAM`).
const STANDARD_DESCRIPTOR: u32 = 0x1EEF_540A;

fn raw_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

/// Whether each of the plugin's Standard SNDRs loops (`LNAM` byte 1) and how many files it picks from.
fn standard_descriptors(sndrs: &[&RecordView]) -> HashMap<u32, (bool, usize)> {
    sndrs
        .iter()
        .filter(|sndr| sndr.subrecords_of("CNAM").next().and_then(|sub| raw_at(&sub.data, 0)) == Some(STANDARD_DESCRIPTOR))
        .filter_map(|sndr| {
            let loops = sndr.subrecords_of("LNAM").next().and_then(|sub| sub.data.get(1)).is_some_and(|b| *b != 0);
            Some((sndr.raw_form_id?, (loops, sndr.subrecords_of("ANAM").count())))
        })
        .collect()
}

/// `EquippedWeaponData::PlayFireSounds` starts a looping KSSM descriptor once per burst and loops one of
/// its files; a one-shot it plays, with a fresh reverb handle it then drops, on every shot. Every vanilla
/// looping KSSM descriptor (7 primaries, 90 reverb tails) is a single seamless file, and no vanilla
/// Standard one-shot primary has a looping tail. Descriptors in a master are not checked.
pub(super) fn scan_kssm_fire_descriptors(report: &mut RuntimeHazardReport, plugin_name: &str, kssms: &[&RecordView], sndrs: &[&RecordView]) {
    let descriptors = standard_descriptors(sndrs);
    for kssm in kssms {
        let primary = kssm.subrecords_of("DNAM").next().and_then(|sub| raw_at(&sub.data, 0));
        let tails: Vec<u32> = kssm.subrecords_of("RNAM").filter_map(|sub| raw_at(&sub.data, 4)).collect();
        let looped = primary.into_iter().chain(tails.iter().copied()).filter(|raw| descriptors.get(raw).is_some_and(|(loops, files)| *loops && *files > 1));
        for raw in looped {
            report.hazards.push(loader_hazard(
                plugin_name,
                kssm,
                "KSSM",
                Some(if Some(raw) == primary { "DNAM" } else { "RNAM" }),
                "fo4-kssm-looping-alternatives",
                format!("KSSM.{}", if Some(raw) == primary { "DNAM" } else { "RNAM" }),
                format!(
                    "{} plays SNDR {raw:08X}, a looping descriptor with {} files: FO4 starts it once per burst and loops one of them, so a set of single shots plays as one shot repeating",
                    record_label("KSSM", kssm),
                    descriptors[&raw].1
                ),
            ));
        }
        let one_shot = primary.and_then(|raw| descriptors.get(&raw)).is_some_and(|(loops, _)| !loops);
        if let Some(tail) = tails.iter().find(|raw| descriptors.get(raw).is_some_and(|(loops, _)| *loops)).filter(|_| one_shot) {
            report.hazards.push(loader_hazard(
                plugin_name,
                kssm,
                "KSSM",
                Some("RNAM"),
                "fo4-kssm-one-shot-with-looping-tail",
                "KSSM.RNAM".to_owned(),
                format!(
                    "{} fires a one-shot with looping reverb tail SNDR {tail:08X}: FO4 starts a new tail on every shot and never stops the last one",
                    record_label("KSSM", kssm)
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_view::SubrecordView;

    fn record(signature: &str, raw: u32, subrecords: Vec<SubrecordView>) -> RecordView {
        RecordView {
            signature: signature.to_owned(),
            form_id: Some(raw),
            raw_form_id: Some(raw),
            form_version: Some(131),
            editor_id: None,
            subrecords,
            children: None,
        }
    }

    fn sndr(raw: u32, loops: bool, files: usize) -> RecordView {
        let mut subrecords = vec![SubrecordView::new("CNAM", &STANDARD_DESCRIPTOR.to_le_bytes())];
        subrecords.extend((0..files).map(|i| SubrecordView::new("ANAM", format!("Shot{i}.wav\0").as_bytes())));
        subrecords.push(SubrecordView::new("LNAM", &[0, if loops { 8 } else { 0 }, 0, 0]));
        record("SNDR", raw, subrecords)
    }

    fn kssm(primary: u32, tails: &[u32]) -> RecordView {
        let mut subrecords = vec![SubrecordView::new("DNAM", &primary.to_le_bytes())];
        for tail in tails {
            subrecords.push(SubrecordView::new("RNAM", &[0u32.to_le_bytes(), tail.to_le_bytes()].concat()));
        }
        record("KSSM", 0x0100_0900, subrecords)
    }

    fn rules(kssm: RecordView, sndrs: &[RecordView]) -> Vec<String> {
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo4-target-shape");
        scan_kssm_fire_descriptors(&mut report, "P.esp", &[&kssm], &sndrs.iter().collect::<Vec<_>>());
        report.hazards.into_iter().map(|hazard| format!("{} {}", hazard.rule_id, hazard.subrecord_sig.unwrap())).collect()
    }

    #[test]
    fn fire_descriptors_loop_one_file_and_one_shots_keep_one_shot_tails() {
        let sndrs = [sndr(0x0100_0801, true, 3), sndr(0x0100_0802, true, 8), sndr(0x0100_0803, true, 1), sndr(0x0100_0804, false, 3), sndr(0x0100_0805, false, 8)];
        assert_eq!(rules(kssm(0x0100_0801, &[0x0100_0802]), &sndrs), ["fo4-kssm-looping-alternatives DNAM", "fo4-kssm-looping-alternatives RNAM"]);
        assert!(rules(kssm(0x0100_0803, &[0x0100_0803]), &sndrs).is_empty(), "a single-file loop with a looping tail is vanilla's auto-fire shape");
        assert!(rules(kssm(0x0100_0804, &[0x0100_0805]), &sndrs).is_empty(), "one-shots per shot");
        assert_eq!(rules(kssm(0x0100_0804, &[0x0100_0805, 0x0100_0803]), &sndrs), ["fo4-kssm-one-shot-with-looping-tail RNAM"]);
        assert!(rules(kssm(0x0000_1234, &[0x0000_5678]), &sndrs).is_empty(), "master descriptors are not checked");
    }
}
