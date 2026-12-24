use serde_json::{Value, json};

use crate::error::{EspError, EspResult};

pub const FO76_TO_FO4_PROFILE: &str = "fo76-to-fo4";
pub const FO4_TARGET_SHAPE_PROFILE: &str = "fo4-target-shape";

pub(super) fn validate_profile(profile: &str) -> EspResult<()> {
    if profile == FO76_TO_FO4_PROFILE || profile == FO4_TARGET_SHAPE_PROFILE {
        return Ok(());
    }
    Err(EspError::value(format!(
        "Unsupported runtime hazard profile '{profile}'; expected one of: {FO76_TO_FO4_PROFILE}, {FO4_TARGET_SHAPE_PROFILE}"
    )))
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeHazard {
    pub rule_id: String,
    pub message: String,
    pub plugin_name: String,
    pub form_id: Option<u32>,
    pub record_sig: Option<String>,
    pub subrecord_sig: Option<String>,
    pub path: Option<String>,
    pub severity: String,
    pub category: String,
}

impl RuntimeHazard {
    pub fn to_json(&self) -> Value {
        json!({
            "severity": self.severity,
            "category": self.category,
            "rule_id": self.rule_id,
            "plugin": self.plugin_name,
            "form_id": self.form_id,
            "form_id_hex": self.form_id.map(|id| format!("{id:08X}")),
            "record_sig": self.record_sig,
            "subrecord_sig": self.subrecord_sig,
            "path": self.path,
            "message": self.message,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeHazardReport {
    pub plugin_name: String,
    pub game: String,
    pub profile: String,
    pub hazards: Vec<RuntimeHazard>,
}

impl RuntimeHazardReport {
    pub fn new(plugin_name: &str, game: &str, profile: &str) -> Self {
        Self {
            plugin_name: plugin_name.to_owned(),
            game: game.to_owned(),
            profile: profile.to_owned(),
            hazards: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.hazards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hazards.is_empty()
    }

    pub fn to_json(&self, max_hazards: Option<usize>) -> Value {
        let shown = max_hazards.map_or(self.hazards.len(), |max| max.min(self.hazards.len()));
        json!({
            "plugin": self.plugin_name,
            "game": self.game,
            "profile": self.profile,
            "hazard_count": self.hazards.len(),
            "displayed_hazard_count": shown,
            "omitted_hazard_count": self.hazards.len() - shown,
            "hazards": self.hazards[..shown].iter().map(RuntimeHazard::to_json).collect::<Vec<_>>(),
        })
    }
}
