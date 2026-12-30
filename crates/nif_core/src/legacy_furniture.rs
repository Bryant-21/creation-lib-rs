//! A legacy `BSFurnitureMarker` entry is the spot an actor walks to, facing `Orientation` (milliradians); its `Position Ref 1`
//! names the marker NIF (`markers\furnituremarkerNN.nif`) whose `MarkerTarget` is the pose the actor plays into from there.
//! An FO4 marker is that end pose, one per seat or bed, so spots of one model that end in the same pose are one marker.
//! The engine reads the FURN's `SNAM` and the CK shows the NIF's `BSFurnitureMarkerNode`; both come from [`fo4_markers`].

use std::f32::consts::{PI, TAU};

use crate::model::{NifBlock, NifFile};
use crate::operations::access::{array, field, field_num, vec3_lenient};

pub const SIT: u16 = 1;
pub const SLEEP: u16 = 2;
pub const LEAN: u16 = 4;

pub const FRONT: u16 = 1;
pub const BEHIND: u16 = 2;
pub const RIGHT: u16 = 4;
pub const LEFT: u16 = 8;

/// Spots of one animation whose end poses are closer than this are one seat (the closest distinct seats in the
/// shipped models, couch and bench places, stand about 45 apart).
const MERGE_DISTANCE: f32 = 35.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LegacyMarker {
    pub offset: [f32; 3],
    pub heading: f32,
    pub kind: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fo4Marker {
    pub offset: [f32; 3],
    /// Radians, in `[0, 2π)`.
    pub heading: f32,
    pub animation: u16,
    pub entry: u16,
    /// The legacy entries this marker came from, bit `i` for entry `i` (the source FURN enables entries by bit).
    pub sources: u32,
}

/// Per legacy marker type: animation, then its `MarkerTarget` seen from the spot (right, forward, turn in degrees),
/// and the side the actor comes from in FO4's terms (a bed's side is the sleeper's). Frame beds (1, 2) drop the
/// target's 10.55 sideways; the pod chair (16) turns the actor out of the pod, not 85° as its target.
const POSES: [(u8, u16, f32, f32, f32, u16); 15] = [
    (1, SLEEP, 0.0, 69.03, 0.0, LEFT),
    (2, SLEEP, 0.0, 68.25, 180.0, RIGHT),
    (3, SLEEP, 2.27, 55.89, -90.0, LEFT),
    (4, SLEEP, 2.27, 55.89, 90.0, RIGHT),
    (5, SLEEP, 2.27, 61.66, -90.0, LEFT),
    (6, SLEEP, 2.27, 48.99, 90.0, RIGHT),
    (11, SIT, 0.05, 51.62, -90.0, LEFT),
    (12, SIT, 0.11, 51.31, 90.0, RIGHT),
    (13, SIT, 0.24, 55.07, 0.0, BEHIND),
    (14, SIT, -0.07, 55.01, 180.0, FRONT),
    (STOOL, SIT, -18.95, 47.2, 0.0, BEHIND),
    (16, SIT, -29.14, 87.46, 180.0, FRONT),
    (17, SIT, -0.07, 55.01, 180.0, FRONT),
    (18, SIT, -1.43, 35.53, 180.0, FRONT),
    (19, LEAN, -4.53, 23.95, 180.0, FRONT),
];

/// A legacy stool's seat is 47.2 above its marker and the seat of FO4's bar stool pose 54, so its sitter hung over the stool.
const STOOL: u8 = 15;
const STOOL_POSE_DROP: f32 = 6.8;

/// The remaining types (work, bar, rail and lean markers) are used where the actor stands.
const IN_PLACE: (u16, f32, f32, f32, u16) = (LEAN, 0.0, 0.0, 0.0, FRONT);

fn pose(kind: u8) -> (u16, f32, f32, f32, u16) {
    POSES.iter().find(|row| row.0 == kind).map_or(IN_PLACE, |row| (row.1, row.2, row.3, row.4, row.5))
}

pub fn animation(kind: u8) -> u16 {
    pose(kind).0
}

pub fn entry_side(kind: u8) -> u16 {
    pose(kind).4
}

/// A `MODL` path as the conversion keys source furniture models: lowercase, `/`, no `meshes/` root.
pub fn model_key(path: &str) -> String {
    let lower = path.trim_end_matches('\0').replace('\\', "/").to_ascii_lowercase();
    lower.strip_prefix("meshes/").unwrap_or(&lower).to_string()
}

/// The entries of the model's `BSFurnitureMarker`, in the order the source FURN's marker bits number them.
pub fn legacy_markers(nif: &NifFile) -> Vec<LegacyMarker> {
    nif.blocks.iter().find(|block| block.type_name == "BSFurnitureMarker").map(block_markers).unwrap_or_default()
}

pub fn block_markers(block: &NifBlock) -> Vec<LegacyMarker> {
    array(block.get_field("Positions"))
        .iter()
        .map(|position| LegacyMarker {
            offset: vec3_lenient(field(position, "Offset")).map(|v| v as f32),
            heading: field_num(position, "Orientation").unwrap_or(0.0) as f32 / 1000.0,
            kind: field_num(position, "Position Ref 1").unwrap_or(0.0) as u8,
        })
        .collect()
}

/// The positions of a Skyrim or FO4 model's `BSFurnitureMarkerNode`, in the order the FURN's marker bits number them.
pub fn node_markers(nif: &NifFile) -> Vec<Fo4Marker> {
    let positions = nif.blocks.iter().find(|block| block.type_name == "BSFurnitureMarkerNode").map(|block| array(block.get_field("Positions"))).unwrap_or_default();
    positions
        .iter()
        .enumerate()
        .map(|(i, position)| Fo4Marker {
            offset: vec3_lenient(field(position, "Offset")).map(|v| v as f32),
            heading: field_num(position, "Heading").unwrap_or(0.0) as f32,
            animation: field_num(position, "Animation Type").unwrap_or(0.0) as u16,
            entry: field_num(position, "Entry Properties").unwrap_or(0.0) as u16,
            sources: 1u32.checked_shl(i as u32).unwrap_or(0),
        })
        .collect()
}

fn turn_between(a: f32, b: f32) -> f32 {
    ((a - b + PI).rem_euclid(TAU) - PI).abs()
}

/// One FO4 marker per end pose, in the order of the first entry ending there. Merged spots average their
/// positions and pool their sides; a bed's spots merge whatever way they face (both sides of a single bed).
pub fn fo4_markers(legacy: &[LegacyMarker]) -> Vec<Fo4Marker> {
    let mut markers: Vec<(Fo4Marker, f32)> = Vec::new();
    for (index, marker) in legacy.iter().enumerate() {
        let (animation, right, forward, turn, entry) = pose(marker.kind);
        let (sin, cos) = marker.heading.sin_cos();
        let (x, y) = (marker.offset[0] + right * cos + forward * sin, marker.offset[1] - right * sin + forward * cos);
        let z = marker.offset[2] - if marker.kind == STOOL { STOOL_POSE_DROP } else { 0.0 };
        let heading = (marker.heading + turn.to_radians()).rem_euclid(TAU);
        let heading = if heading < TAU { heading } else { 0.0 };
        let source = 1u32.checked_shl(index as u32).unwrap_or(0);
        let same_seat = |other: &Fo4Marker| {
            other.animation == animation
                && (other.offset[0] - x).hypot(other.offset[1] - y) < MERGE_DISTANCE
                && (animation == SLEEP || turn_between(other.heading, heading) < 45f32.to_radians())
        };
        match markers.iter_mut().find(|(other, _)| same_seat(other)) {
            Some((other, count)) => {
                other.offset[0] = (other.offset[0] * *count + x) / (*count + 1.0);
                other.offset[1] = (other.offset[1] * *count + y) / (*count + 1.0);
                other.entry |= entry;
                other.sources |= source;
                *count += 1.0;
            }
            None => markers.push((Fo4Marker { offset: [x, y, z], heading, animation, entry, sources: source }, 1.0)),
        }
    }
    markers.into_iter().map(|(marker, _)| marker).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NifValue;

    fn spot(x: f32, y: f32, degrees: f32, kind: u8) -> LegacyMarker {
        LegacyMarker { offset: [x, y, -30.0], heading: degrees.to_radians(), kind }
    }

    fn near(a: f32, b: f32, tolerance: f32) -> bool {
        (a - b).abs() <= tolerance
    }

    #[test]
    fn a_front_entry_sits_on_the_seat_facing_out() {
        let [seat] = fo4_markers(&[spot(0.0, 55.0, 180.0, 14)])[..] else { panic!("one seat") };
        assert!(near(seat.offset[0], 0.07, 0.01) && near(seat.offset[1], -0.01, 0.01) && seat.offset[2] == -30.0, "{seat:?}");
        assert!(near(seat.heading, 0.0, 1e-4) || near(seat.heading, TAU, 1e-4), "faces the way the actor came from: {seat:?}");
        assert_eq!((seat.animation, seat.entry, seat.sources), (SIT, FRONT, 1));
    }

    #[test]
    fn a_stool_puts_its_sitter_down_on_its_seat() {
        let [stool] = fo4_markers(&[spot(0.0, 0.0, 0.0, STOOL)])[..] else { panic!("one seat") };
        assert!(near(stool.offset[2] + 54.0, -30.0 + 47.2, 0.01), "FO4's pose sits at the stool's height: {stool:?}");
    }

    #[test]
    fn a_chair_entered_from_three_sides_is_one_seat() {
        // Spots 51-55 from the seat at the origin, facing it from its front (-Y side is its back: the seat faces +Y).
        let markers = fo4_markers(&[spot(-51.62, 0.0, 90.0, 11), spot(51.31, 0.0, 270.0, 12), spot(0.0, 55.01, 180.0, 14)]);
        let [seat] = markers[..] else { panic!("one seat: {markers:?}") };
        assert!(seat.offset[0].abs() < 0.2 && seat.offset[1].abs() < 0.2, "{seat:?}");
        assert!(turn_between(seat.heading, 0.0) < 0.01, "{seat:?}");
        assert_eq!((seat.entry, seat.sources), (LEFT | RIGHT | FRONT, 0b111));
    }

    #[test]
    fn a_single_bed_from_both_sides_is_one_sleeper_and_a_double_bed_two() {
        let [single] = fo4_markers(&[spot(-69.0, 0.0, 90.0, 1), spot(68.25, 0.0, 270.0, 2)])[..] else { panic!("one sleeper") };
        assert!(single.offset[0].abs() < 0.5 && single.offset[1].abs() < 0.5, "{single:?}");
        assert!(turn_between(single.heading, 90f32.to_radians()) < 0.01, "heads across the bed as SleepBed.nif: {single:?}");
        assert_eq!((single.animation, single.entry), (SLEEP, LEFT | RIGHT));
        let double = fo4_markers(&[spot(-125.3, -18.8, 90.0, 1), spot(119.0, -12.6, 270.0, 2)]);
        assert_eq!(double.len(), 2, "{double:?}");
        assert_eq!((double[0].entry, double[1].entry), (LEFT, RIGHT), "the -Y side enters from the left, as vanilla's");
        assert!(double[0].offset[0] < -50.0 && double[1].offset[0] > 50.0, "{double:?}");
    }

    #[test]
    fn a_floor_bed_lies_along_its_marker() {
        let [bed] = fo4_markers(&[spot(-55.89, 2.27, 90.0, 3), spot(55.89, -2.27, 270.0, 4)])[..] else { panic!("one sleeper") };
        assert!(bed.offset[0].abs() < 0.1 && bed.offset[1].abs() < 0.1, "{bed:?}");
        assert!(turn_between(bed.heading, 0.0) < 0.01, "MarkerSleep01 lies along +Y: {bed:?}");
        assert_eq!(bed.entry, LEFT | RIGHT);
    }

    #[test]
    fn wall_leans_turn_their_back_to_the_wall_and_work_markers_stay_put() {
        let [lean] = fo4_markers(&[spot(0.0, 0.0, 0.0, 19)])[..] else { panic!() };
        assert!(near(lean.offset[0], -4.53, 0.01) && near(lean.offset[1], 23.95, 0.01) && turn_between(lean.heading, PI) < 0.01, "{lean:?}");
        let [work] = fo4_markers(&[spot(3.0, 4.0, 30.0, 22)])[..] else { panic!() };
        assert_eq!((work.offset[0], work.offset[1], work.animation), (3.0, 4.0, LEAN));
        assert!(near(work.heading, 30f32.to_radians(), 1e-5));
    }

    #[test]
    fn legacy_block_fields_are_read() {
        let mut block = NifBlock::new(0, "BSFurnitureMarker");
        block.set_field(
            "Positions",
            NifValue::Array(vec![NifValue::Struct(indexmap::IndexMap::from([
                ("Offset".to_string(), NifValue::Vec3([1.0, 2.0, 3.0])),
                ("Orientation".to_string(), NifValue::UInt(1571)),
                ("Position Ref 1".to_string(), NifValue::UInt(11)),
                ("Position Ref 2".to_string(), NifValue::UInt(11)),
            ]))]),
        );
        assert_eq!(block_markers(&block), [LegacyMarker { offset: [1.0, 2.0, 3.0], heading: 1.571, kind: 11 }]);
        assert_eq!(model_key("Meshes\\Furniture\\Hotel\\HotelChair01F.NIF\0"), "furniture/hotel/hotelchair01f.nif");
    }
}
