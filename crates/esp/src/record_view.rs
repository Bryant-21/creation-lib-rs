use std::borrow::Cow;

use crate::error::{EspError, EspResult};
use crate::plugin_runtime::{plugin_handle_inspection_records_native, plugin_handle_master_names_no_py};

const LOCAL_FORM_INDEX: u32 = 0xFF;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubrecordView {
    pub signature: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordView {
    pub signature: String,
    pub form_id: Option<u32>,
    pub raw_form_id: Option<u32>,
    pub form_version: Option<u32>,
    pub editor_id: Option<String>,
    pub subrecords: Vec<SubrecordView>,
    /// `None` for a leaf (no children field); `Some(vec![])` is a container with no children.
    pub children: Option<Vec<RecordView>>,
}

impl SubrecordView {
    pub fn new(signature: &str, data: &[u8]) -> Self {
        Self { signature: signature.to_owned(), data: data.to_vec() }
    }
}

impl RecordView {
    pub fn form_id(&self) -> Option<u32> {
        self.form_id
    }

    /// Cached `editor_id`, else the first EDID subrecord up to its NUL (lossy UTF-8); `None` when absent or empty.
    pub fn editor_id(&self) -> Option<Cow<'_, str>> {
        if let Some(editor_id) = self.editor_id.as_deref() {
            return Some(Cow::Borrowed(editor_id));
        }
        let edid = self.subrecords.iter().find(|sub| sub.signature == "EDID")?;
        let end = edid.data.iter().position(|b| *b == 0).unwrap_or(edid.data.len());
        Some(String::from_utf8_lossy(&edid.data[..end])).filter(|text| !text.is_empty())
    }

    pub fn label(&self) -> String {
        let form = match self.form_id() {
            Some(id) => format!("0x{id:08X}"),
            None => "unknown form".to_owned(),
        };
        match self.editor_id() {
            Some(editor_id) => format!("{} {form} {editor_id}", self.signature),
            None => format!("{} {form}", self.signature),
        }
    }

    pub fn subrecords_of<'a>(&'a self, sig: &'a str) -> impl Iterator<Item = &'a SubrecordView> {
        self.subrecords.iter().filter(move |sub| sub.signature == sig)
    }

    pub fn has_any(&self, sigs: &[&str]) -> bool {
        self.subrecords.iter().any(|sub| sigs.contains(&sub.signature.as_str()))
    }

    /// Leaf records in document order: a record with a children list yields only its descendants,
    /// so an empty list yields nothing.
    pub fn flatten(&self) -> Vec<&RecordView> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a RecordView>) {
        match &self.children {
            None => out.push(self),
            Some(children) => {
                for child in children {
                    child.collect_leaves(out);
                }
            }
        }
    }
}

/// Index-only record load. `form_id` is the object id for master/local owners (the diagnostic
/// convention of the hazard scanner); `raw_form_id` keeps the load-order byte.
pub fn inspection_records(
    handle: u64,
    signatures: &[&str],
    subrecord_signatures: &[&str],
) -> EspResult<Vec<RecordView>> {
    let rows = plugin_handle_inspection_records_native(
        handle,
        signatures.iter().map(|s| (*s).to_owned()).collect(),
        subrecord_signatures.iter().map(|s| (*s).to_owned()).collect(),
    )?;
    let master_count = plugin_handle_master_names_no_py(handle).map_err(EspError::value)?.len() as u32;
    Ok(rows
        .into_iter()
        .map(|(signature, raw, form_version, subrecords)| {
            let index = raw >> 24;
            let form_id = if index <= master_count || index == LOCAL_FORM_INDEX { raw & 0x00FF_FFFF } else { raw };
            let mut view = RecordView {
                signature,
                form_id: Some(form_id),
                raw_form_id: Some(raw),
                form_version: form_version.map(u32::from),
                editor_id: None,
                subrecords: subrecords
                    .into_iter()
                    .map(|(signature, data)| SubrecordView { signature, data: data.to_vec() })
                    .collect(),
                children: None,
            };
            view.editor_id = view.editor_id().map(Cow::into_owned);
            view
        })
        .collect())
}

/// `model.py::FormRef`; `plugin: None` means local (index 0xFF) or null.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormRef {
    pub plugin: Option<String>,
    pub object_id: u32,
    pub raw: Option<u32>,
    pub missing_index: Option<u8>,
}

impl FormRef {
    pub fn new(plugin: Option<&str>, object_id: u32) -> Self {
        Self { plugin: plugin.map(str::to_owned), object_id: object_id & 0x00FF_FFFF, raw: None, missing_index: None }
    }

    pub fn null() -> Self {
        Self { plugin: None, object_id: 0, raw: Some(0), missing_index: None }
    }

    pub fn local(object_id: u32) -> Self {
        let object_id = object_id & 0x00FF_FFFF;
        Self { plugin: None, object_id, raw: Some((LOCAL_FORM_INDEX << 24) | object_id), missing_index: None }
    }

    pub fn from_raw(raw: u32, plugin_name: &str, masters: &[String]) -> Self {
        if raw == 0 {
            return Self::null();
        }
        let index = (raw >> 24) as usize;
        let base = Self { plugin: None, object_id: raw & 0x00FF_FFFF, raw: Some(raw), missing_index: None };
        if index == LOCAL_FORM_INDEX as usize {
            return base;
        }
        let name = masters.get(index).map(String::as_str).or((index == masters.len()).then_some(plugin_name));
        match name {
            Some(name) => Self { plugin: Some(name.to_owned()), ..base },
            None => Self { missing_index: Some(index as u8), ..base },
        }
    }

    pub fn to_raw(&self, target_plugin_name: &str, masters: &mut Vec<String>, add_missing: bool) -> EspResult<u32> {
        if self.object_id == 0 {
            return Ok(0);
        }
        let object_id = self.object_id & 0x00FF_FFFF;
        let Some(plugin) = self.plugin.as_deref() else {
            return Ok((LOCAL_FORM_INDEX << 24) | object_id);
        };
        if plugin.eq_ignore_ascii_case(target_plugin_name) {
            return Ok(((masters.len() as u32 & 0xFF) << 24) | object_id);
        }
        if let Some(index) = masters.iter().position(|m| m.eq_ignore_ascii_case(plugin)) {
            return Ok(((index as u32 & 0xFF) << 24) | object_id);
        }
        if !add_missing {
            return Err(EspError::key(format!("Missing master for FormRef: {plugin}")));
        }
        masters.push(plugin.to_owned());
        Ok((((masters.len() as u32 - 1) & 0xFF) << 24) | object_id)
    }
}

pub fn normalize_form_id(raw: u32, plugin_name: &str, masters: &[String]) -> FormRef {
    FormRef::from_raw(raw, plugin_name, masters)
}

pub fn encode_form_ref(
    form_ref: &FormRef,
    plugin_name: &str,
    masters: &mut Vec<String>,
    add_missing: bool,
) -> EspResult<u32> {
    form_ref.to_raw(plugin_name, masters, add_missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masters() -> Vec<String> {
        vec!["Fallout4.esm".into(), "DLCRobot.esm".into()]
    }

    fn record(form_id: Option<u32>, subs: &[(&str, &[u8])]) -> RecordView {
        RecordView {
            signature: "WEAP".into(),
            form_id,
            raw_form_id: form_id,
            form_version: None,
            editor_id: None,
            subrecords: subs.iter().map(|(s, d)| SubrecordView::new(s, d)).collect(),
            children: None,
        }
    }

    #[test]
    fn subrecord_queries_and_flatten() {
        let mut parent = record(Some(1), &[]);
        parent.children = Some(vec![record(Some(2), &[("DATA", b"a"), ("DATA", b"b")]), record(Some(3), &[])]);
        let leaves = parent.flatten();
        assert_eq!(leaves.iter().map(|r| r.form_id).collect::<Vec<_>>(), [Some(2), Some(3)]);
        assert_eq!(leaves[0].subrecords_of("DATA").count(), 2);
        assert!(leaves[0].has_any(&["XXXX", "DATA"]));
        assert!(!leaves[1].has_any(&["DATA"]));
    }

    #[test]
    fn from_raw_matches_python() {
        let m = masters();
        assert_eq!(FormRef::from_raw(0, "Mod.esp", &m), FormRef::null());
        assert_eq!(FormRef::from_raw(0x01000800, "Mod.esp", &m).plugin.as_deref(), Some("DLCRobot.esm"));
        assert_eq!(FormRef::from_raw(0x02000800, "Mod.esp", &m).plugin.as_deref(), Some("Mod.esp"));
        let missing = FormRef::from_raw(0x05000800, "Mod.esp", &m);
        assert_eq!((missing.plugin, missing.missing_index), (None, Some(5)));
        assert_eq!(FormRef::from_raw(0xFF000800, "Mod.esp", &m), FormRef::local(0x800));
    }

    #[test]
    fn encode_round_trip_and_missing_master() {
        let mut m = masters();
        let r = normalize_form_id(0x01000800, "Mod.esp", &m);
        assert_eq!(encode_form_ref(&r, "Mod.esp", &mut m, false).unwrap(), 0x01000800);
        let own = FormRef::new(Some("mod.ESP"), 0x10);
        assert_eq!(encode_form_ref(&own, "Mod.esp", &mut m, false).unwrap(), 0x02000010);
        let other = FormRef::new(Some("New.esm"), 0x20);
        assert!(encode_form_ref(&other, "Mod.esp", &mut m, false).is_err());
        assert_eq!(encode_form_ref(&other, "Mod.esp", &mut m, true).unwrap(), 0x02000020);
        assert_eq!(m.len(), 3);
        assert_eq!(encode_form_ref(&FormRef::local(7), "Mod.esp", &mut m, false).unwrap(), 0xFF000007);
        assert_eq!(encode_form_ref(&FormRef::null(), "Mod.esp", &mut m, false).unwrap(), 0);
    }
}
