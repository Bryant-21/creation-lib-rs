pub mod creature_ragdoll;
pub mod fo76;
pub mod skyrim_animation;
pub mod skyrim_fx;
pub mod templates;
pub mod version;

use crate::error::HavokError;

pub use skyrim_animation::reemit_skyrim_2010_animation_asset_to_fo4;
pub use templates::fo4_weapon_psd_object_template;
pub use version::{
    HavokVersion, all_versions, detect_version_id, get_version, get_version_by_name,
    get_version_chain, parse_target_version,
};

pub fn route_name(source: u8, target: u8, source_format: &str) -> &'static str {
    if source == target {
        "noop"
    } else if source_format == "tagfile" && source == 56 && target == 53 {
        "tag0-fo76-to-fo4"
    } else if source_format == "packfile" {
        "packfile-version-conversion"
    } else {
        "tagfile-version-conversion"
    }
}

pub fn conversion_not_implemented(source: u8, target: u8, source_format: &str) -> HavokError {
    let route = route_name(source, target, source_format).to_string();
    HavokError::ConversionNotImplemented {
        source_version: source,
        target_version: target,
        route,
        reason: "only FO76 (2015) to FO4 (2014) conversion is supported".to_string(),
    }
}
