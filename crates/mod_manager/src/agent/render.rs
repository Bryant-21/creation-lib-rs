//! JSON for controller values that have no `Serialize` of their own (indexes, previews with pixels,
//! bounded caches). Lookup tables, trees and raw pixels are left out.

use super::to_value;
use crate::archive_index::{Archive, ArchiveIndex};
use crate::combined_data;
use crate::conflicts::FileIndex;
use crate::controller::{FieldReview, GroupReview, NameReview, Recent};
use crate::error::Result;
use crate::installer_preview::{Preview, PreviewKind};
use crate::nexus_state::State;
use serde::Serialize;
use serde_json::{Map, Value, json};

pub fn file_index(index: &FileIndex) -> Result<Value> {
    Ok(json!({
        "profile_id": index.profile_id,
        "profile_name": index.profile_name,
        "files": to_value(&index.files)?,
        "issues": index.issues,
        "signature": to_value(&index.signature)?,
        "unavailable_mod_ids": index.unavailable_mod_ids,
    }))
}

fn archive(archive: &Archive) -> Result<Value> {
    Ok(json!({
        "name": archive.name,
        "provider": to_value(&archive.provider)?,
        "selected": archive.selected,
        "activation": archive.activation,
        "reason": archive.reason,
        "rank": archive.rank,
        "members": archive.members,
        "format": archive.format,
    }))
}

pub fn archive_index(index: &ArchiveIndex) -> Result<Value> {
    let archives = index.archives.iter().map(|a| archive(a)).collect::<Result<Vec<_>>>()?;
    let members = index
        .members
        .iter()
        .map(|member| {
            let archives = member.archives.iter().map(|a| archive(a)).collect::<Result<Vec<_>>>()?;
            Ok(json!({"path": member.path, "archives": archives}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "profile_id": index.profile_id,
        "archives": archives,
        "members": members,
        "issues": index.issues,
        "signature": to_value(&index.signature)?,
        "effective_ini": index.effective_ini,
        "plugin_signature": to_value(&index.plugin_signature)?,
    }))
}

fn candidate(candidate: &combined_data::Candidate) -> Result<Value> {
    Ok(json!({
        "kind": candidate.kind.as_str(),
        "provider": to_value(&candidate.provider)?,
        "archive": candidate.archive.as_deref().map(archive).transpose()?,
    }))
}

pub fn combined_index(index: &combined_data::Index) -> Result<Value> {
    let files = index
        .entries()
        .map(|entry| {
            let archives = entry.archives.iter().map(|a| archive(a)).collect::<Result<Vec<_>>>()?;
            Ok(json!({
                "path": entry.path,
                "loose": to_value(&entry.loose)?,
                "archives": archives,
                "winner": entry.winner.as_ref().map(candidate).transpose()?,
                "reason": entry.reason,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "profile_id": index.profile_id,
        "files": files,
        "loose": file_index(&index.loose)?,
        "archives": archive_index(&index.archives)?,
        "settings": index.settings,
        "issues": index.issues,
    }))
}

/// The bounded preview of one member; `pixels` becomes `image_shape` (height, width, channels).
pub fn preview(preview: &Preview) -> Value {
    let kind = match preview.kind {
        PreviewKind::Text => "text",
        PreviewKind::Hex => "hex",
        PreviewKind::Image => "image",
    };
    let mut result = json!({
        "source": preview.source,
        "bytes": preview.bytes,
        "kind": kind,
        "text": preview.text,
        "truncated": preview.truncated,
    });
    if let Some(pixels) = &preview.pixels {
        result["image_shape"] = json!([pixels.height(), pixels.width(), 3]);
    }
    result
}

pub fn nexus_state(state: &State) -> Value {
    let files: Vec<Value> = state
        .files
        .iter()
        .map(|f| json!({"id": f.id, "name": f.name, "version": f.version, "category": f.category}))
        .collect();
    json!({
        "game": state.game,
        "mod_id": state.mod_id,
        "files": files,
        "updates": state.updates,
        "endorsement": state.endorsement,
        "tracked": state.tracked,
    })
}

/// Oldest to newest, keyed by what the read was about.
pub fn recent<V: Serialize>(cache: &Recent<V>) -> Result<Value> {
    let mut result = Map::new();
    for key in cache.keys() {
        if let Some(value) = cache.get(key) {
            result.insert(key.to_owned(), to_value(value)?);
        }
    }
    Ok(Value::Object(result))
}

pub fn name_review(review: &NameReview) -> Value {
    json!({
        "profile_id": review.profile_id,
        "mod_id": review.mod_id,
        "name": review.name,
        "expected": review.expected,
    })
}

pub fn field_review(review: &FieldReview) -> Value {
    json!({
        "library_id": review.library_id,
        "profile_id": review.profile_id,
        "mod_id": review.mod_id,
        "field": review.field,
        "value": review.value,
        "expected": review.expected,
    })
}

pub fn group_review(review: &GroupReview) -> Value {
    json!({
        "library_id": review.library_id,
        "profile_id": review.profile_id,
        "original": review.original,
        "affected": review.affected,
        "expected": review.expected,
    })
}

/// `{shape, dtype}` of each decoded image.
pub fn images(cache: &Recent<image::RgbImage>) -> Value {
    let mut result = Map::new();
    for key in cache.keys() {
        if let Some(image) = cache.get(key) {
            result.insert(key.to_owned(), json!({"shape": [image.height(), image.width(), 3], "dtype": "uint8"}));
        }
    }
    Value::Object(result)
}
