use super::model_info::{loader_hazard, record_label};
use super::types::RuntimeHazardReport;
use crate::record_view::RecordView;

const SHADOW_SPOTLIGHT: u32 = 0x400;
/// The smallest near clip on any of Fallout4.esm's 206 shadow lights.
const MIN_SHADOW_NEAR_CLIP: f32 = 1.0;

/// A shadow spotlight gets a perspective `BSShadowFrustumLight` whose near plane is `DATA`+24
/// (`ShadowSceneNode::AddLight`). `InitializeData`'s 0.001 squeezes every depth past one unit into the
/// last thousandth of the shadow map's range, so the cone shadows the surfaces it should light.
pub(super) fn scan_shadow_spotlight_near_clip(report: &mut RuntimeHazardReport, plugin_name: &str, record: &RecordView) {
    let Some(data) = record.subrecords_of("DATA").next().map(|sub| sub.data.as_slice()).filter(|d| d.len() >= 28) else {
        return;
    };
    let flags = u32::from_le_bytes(data[12..16].try_into().expect("4 bytes"));
    let near_clip = f32::from_le_bytes(data[24..28].try_into().expect("4 bytes"));
    if flags & SHADOW_SPOTLIGHT == 0 || near_clip >= MIN_SHADOW_NEAR_CLIP {
        return;
    }
    report.hazards.push(loader_hazard(
        plugin_name,
        record,
        "LIGH",
        Some("DATA"),
        "fo4-shadow-spotlight-near-clip",
        "LIGH.DATA.NearClip".to_owned(),
        format!(
            "{} is a shadow spotlight with near clip {near_clip}; below {MIN_SHADOW_NEAR_CLIP} its shadow depth range collapses and the light shadows what it should light",
            record_label("LIGH", record)
        ),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_view::SubrecordView;

    fn hazards(flags: u32, near_clip: f32) -> usize {
        let mut data = vec![0u8; 64];
        data[12..16].copy_from_slice(&flags.to_le_bytes());
        data[24..28].copy_from_slice(&near_clip.to_le_bytes());
        let record = RecordView {
            signature: "LIGH".to_owned(),
            form_id: Some(0x800),
            raw_form_id: Some(0x800),
            form_version: Some(131),
            editor_id: None,
            subrecords: vec![SubrecordView::new("DATA", &data)],
            children: None,
        };
        let mut report = RuntimeHazardReport::new("P.esp", "fo4", "fo4-target-shape");
        scan_shadow_spotlight_near_clip(&mut report, "P.esp", &record);
        report.hazards.len()
    }

    #[test]
    fn only_shadow_spotlights_below_the_vanilla_near_clip_are_hazards() {
        assert_eq!(hazards(0x1 | 0x400, 0.001), 1, "InitializeData's near clip");
        assert_eq!(hazards(0x400, 7.2174), 0);
        assert_eq!(hazards(0x4000, 0.001), 0, "a non-shadow spotlight has no shadow frustum");
        assert_eq!(hazards(0x1000, 0.0), 0, "omni shadows are paraboloid, without a near plane");
    }
}
