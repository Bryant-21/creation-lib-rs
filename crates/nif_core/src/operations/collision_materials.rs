//! Bethesda Havok collision material helpers. Option names, values and display text come from the `nif.xml` enums, so
//! labels are derived at runtime.

use std::collections::HashMap;
use std::sync::OnceLock;

use mk_core::game_profiles::GameProfile;

const DEFAULT_ENUM: &str = "Fallout4HavokMaterial";
const DEFAULT_MATERIAL: &str = "Material__GenericMaster";
const NONE_ALIASES: [&str; 6] = ["", "none", "<none>", "null", "nullmaterial", "invalidmaterial"];
const NIF_XML: &str = include_str!("../../schema/nif.xml");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterialOption {
    pub name: String,
    pub label: String,
    pub value: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CollisionMaterial {
    Crc(i64),
    Name(String),
}

impl From<i64> for CollisionMaterial {
    fn from(crc: i64) -> Self {
        Self::Crc(crc)
    }
}

impl From<&str> for CollisionMaterial {
    fn from(name: &str) -> Self {
        Self::Name(name.to_string())
    }
}

fn enum_name(profile: Option<&GameProfile>) -> &str {
    profile
        .map(|p| p.physics_material_enum)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_ENUM)
}

fn short_label(name: &str, text: &str) -> String {
    if name == "<None>" {
        return "NullMaterial".into();
    }
    if !text.is_empty() && text != "Invalid Material" && text != name {
        return text.into();
    }
    for prefix in ["Material__", "Material_", "Material"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.into();
        }
    }
    name.into()
}

fn all_enums() -> &'static HashMap<String, Vec<MaterialOption>> {
    static ENUMS: OnceLock<HashMap<String, Vec<MaterialOption>>> = OnceLock::new();
    ENUMS.get_or_init(|| {
        let options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let document = roxmltree::Document::parse_with_options(NIF_XML, options)
            .expect("embedded nif.xml parses");
        let mut enums = HashMap::new();
        for element in document
            .descendants()
            .filter(|n| n.has_tag_name("enum") && n.attribute("name").is_some())
        {
            let name = element.attribute("name").unwrap_or_default().to_string();
            if enums.contains_key(&name) {
                continue;
            }
            let options = element
                .children()
                .filter(|n| n.has_tag_name("option"))
                .filter_map(|option| {
                    let value = option.attribute("value")?.parse::<i64>().ok()?;
                    let option_name = option.attribute("name").filter(|n| !n.is_empty())?;
                    let text = option.text().map(str::trim).unwrap_or_default();
                    Some(MaterialOption {
                        name: option_name.to_string(),
                        label: short_label(option_name, text),
                        value,
                    })
                })
                .collect();
            enums.insert(name, options);
        }
        enums
    })
}

fn options_for_enum(name: &str) -> &'static [MaterialOption] {
    let enums = all_enums();
    enums
        .get(name)
        .or_else(|| enums.get(DEFAULT_ENUM))
        .map_or(&[], Vec::as_slice)
}

/// Material options for the profile's enum: NullMaterial and Generic first,
/// then alphabetical by label.
pub fn get_collision_material_options(profile: Option<&GameProfile>) -> Vec<MaterialOption> {
    let mut options = options_for_enum(enum_name(profile)).to_vec();
    options.sort_by_key(|o| {
        let pinned = match o.label.as_str() {
            "NullMaterial" => 0,
            "Generic" => 1,
            _ => 2,
        };
        (pinned, o.label.to_lowercase(), o.name.to_lowercase())
    });
    options
}

fn alias_key(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn lookup_for_enum(name: &str) -> HashMap<String, i64> {
    let mut lookup = HashMap::new();
    for option in options_for_enum(name) {
        let stripped = option.name.strip_prefix("Material").unwrap_or(&option.name);
        for alias in [option.name.as_str(), option.label.as_str(), stripped] {
            lookup.insert(alias_key(alias), option.value);
        }
        if option.value == 0 {
            for alias in NONE_ALIASES {
                lookup.insert(alias_key(alias), option.value);
            }
        }
    }
    lookup
}

/// Resolve a material name, label or number; `Ok(None)` means "no material".
pub fn resolve_collision_material(
    material: Option<&CollisionMaterial>,
    profile: Option<&GameProfile>,
) -> Result<Option<i64>, String> {
    let Some(material) = material else {
        return Ok(None);
    };
    let text = match material {
        CollisionMaterial::Crc(crc) => return Ok(Some(*crc)),
        CollisionMaterial::Name(text) => text.trim(),
    };
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16)
            .map(Some)
            .map_err(|_| format!("Unknown collision material: '{text}'"));
    }
    let digits = text.trim_start_matches('-');
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse()
            .map(Some)
            .map_err(|_| format!("Unknown collision material: '{text}'"));
    }
    lookup_for_enum(enum_name(profile))
        .get(&alias_key(text))
        .copied()
        .map(Some)
        .ok_or_else(|| format!("Unknown collision material: '{text}'"))
}

pub fn default_collision_material(profile: Option<&GameProfile>) -> i64 {
    resolve_collision_material(Some(&CollisionMaterial::from(DEFAULT_MATERIAL)), profile)
        .ok()
        .flatten()
        .unwrap_or(0)
}

/// Display label such as `WeaponPistol (4146539321)`.
pub fn format_collision_material(
    material: Option<&CollisionMaterial>,
    profile: Option<&GameProfile>,
) -> Result<Option<String>, String> {
    let Some(value) = resolve_collision_material(material, profile)? else {
        return Ok(None);
    };
    Ok(Some(
        options_for_enum(enum_name(profile))
            .iter()
            .find(|o| o.value == value)
            .map_or_else(
                || format!("0x{value:08X} ({value})"),
                |o| format!("{} ({value})", o.label),
            ),
    ))
}

/// Enum token such as `MaterialWeaponPistol`.
pub fn collision_material_type_name(
    material: Option<&CollisionMaterial>,
    profile: Option<&GameProfile>,
) -> Result<Option<String>, String> {
    let Some(value) = resolve_collision_material(material, profile)? else {
        return Ok(None);
    };
    Ok(Some(
        options_for_enum(enum_name(profile))
            .iter()
            .find(|o| o.value == value)
            .map_or_else(
                || format!("0x{value:08X}"),
                |o| {
                    if o.name == "<None>" {
                        "NullMaterial".into()
                    } else {
                        o.name.clone()
                    }
                },
            ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::game_profiles::{FO4, PROFILES};

    /// A profile enum missing from nif.xml silently falls back to Fallout 4's list.
    #[test]
    fn every_profile_names_enums_that_exist_in_nif_xml() {
        for profile in PROFILES {
            for name in [profile.physics_material_enum, profile.collision_layer_enum] {
                assert!(
                    all_enums().contains_key(name),
                    "{}: {name:?} is not a nif.xml enum",
                    profile.id
                );
            }
        }
    }

    #[test]
    fn numeric_and_named_materials_resolve() {
        let fo4 = Some(&FO4);
        assert_eq!(
            resolve_collision_material(Some(&CollisionMaterial::Crc(123)), fo4),
            Ok(Some(123))
        );
        assert_eq!(
            resolve_collision_material(Some(&"0x10".into()), fo4),
            Ok(Some(16))
        );
        assert_eq!(resolve_collision_material(None, fo4), Ok(None));
        assert_eq!(
            resolve_collision_material(Some(&"none".into()), fo4),
            Ok(Some(0))
        );
        assert!(resolve_collision_material(Some(&"definitely-not-a-material".into()), fo4).is_err());
    }

}
