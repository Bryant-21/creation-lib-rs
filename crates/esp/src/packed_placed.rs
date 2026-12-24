use super::*;
use bytes::BytesMut;

#[derive(Default)]
pub(super) struct PlacedSlabs {
    remaining: BytesMut,
    scratch: Vec<u8>,
    slabs: BTreeMap<usize, (usize, Bytes)>,
}

impl PlacedSlabs {
    fn pack(&mut self, record: &mut ParsedRecord) {
        if !matches!(
            record.signature.as_str(),
            "REFR" | "ACHR" | "PGRE" | "PHZD" | "PMIS" | "PARW" | "PBAR" | "PBEA" | "PCON" | "PFLA"
        ) || record.flags & COMPRESSED_RECORD_FLAG != 0
            || record.raw_payload.is_some()
            || record.parse_error.is_some()
            || record.subrecords.is_empty()
            || record.subrecords.iter().any(|s| {
                s.semantic_type.is_some()
                    || s.signature.len() != 4
                    || s.signature == "XXXX"
                    || s.data.len() > u32::MAX as usize
            })
        {
            return;
        }
        self.scratch.clear();
        io::write_subrecords_uncompressed(&record.subrecords, &mut self.scratch);
        const SLAB_SIZE: usize = 64 * 1024;
        let (raw, new_capacity) = if self.scratch.len() > SLAB_SIZE {
            let raw = Bytes::from(std::mem::take(&mut self.scratch));
            let capacity = raw.len();
            (raw, Some(capacity))
        } else {
            let new_slab = self.remaining.capacity() < self.scratch.len();
            if new_slab {
                self.remaining = BytesMut::with_capacity(SLAB_SIZE);
            }
            let capacity = self.remaining.capacity();
            self.remaining.extend_from_slice(&self.scratch);
            (
                self.remaining.split().freeze(),
                new_slab.then_some(capacity),
            )
        };
        if let Some(capacity) = new_capacity {
            // Pin each slab so an unrelated raw payload can never reuse one of its addresses.
            let start = raw.as_ptr() as usize;
            self.slabs.insert(start, (start + capacity, raw.clone()));
        }
        record.raw_payload = Some(raw);
        record.subrecords = Vec::new();
    }

    fn owns(&self, raw: &Bytes) -> bool {
        let at = raw.as_ptr() as usize;
        self.slabs
            .range(..=at)
            .next_back()
            .is_some_and(|(_, (end, _))| at < *end)
    }

    fn restore(&self, items: &mut [ParsedItem]) {
        for item in items {
            match item {
                ParsedItem::Group(group) => self.restore(&mut group.children),
                ParsedItem::Record(record) => {
                    let Some(raw) = &record.raw_payload else {
                        continue;
                    };
                    if self.owns(raw) {
                        if record.subrecords.is_empty() {
                            record.subrecords =
                                io::parse_subrecords(raw).expect("framed by the ESP writer");
                        }
                        record.raw_payload = None;
                    }
                }
            }
        }
    }
}

/// FO76 record-track readers can borrow generated fields until the ordinary editable tree is needed.
pub struct PackedPlacedWindow(u64);

impl PackedPlacedWindow {
    pub fn open(handle: u64) -> Option<Self> {
        let mut store = plugin_handle_store().lock().ok()?;
        let slot = store.get_mut(&handle)?;
        if slot.packed_placed.is_some() {
            return None;
        }
        slot.packed_placed = Some(PlacedSlabs::default());
        Some(Self(handle))
    }
}

impl Drop for PackedPlacedWindow {
    fn drop(&mut self) {
        let mut store = plugin_handle_store()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = store.get_mut(&self.0)
            && let Some(packed) = slot.packed_placed.take()
        {
            packed.restore(&mut slot.parsed.root_items);
        }
    }
}

impl NativePluginSlot {
    /// Only freshly packed fields. Legacy readers that skipped original lazy payloads must still skip them.
    pub fn packed_placed_payload<'a>(&self, record: &'a ParsedRecord) -> Option<&'a [u8]> {
        let raw = record.raw_payload.as_ref()?;
        self.packed_placed
            .as_ref()?
            .owns(raw)
            .then_some(raw.as_ref())
    }

    pub fn pack_placed_record(&mut self, mut record: ParsedRecord) -> ParsedRecord {
        if let Some(slabs) = &mut self.packed_placed {
            slabs.pack(&mut record);
        }
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(id: u32, flags: u32, size: usize) -> ParsedRecord {
        let sub = |sig: &str, data: Bytes| ParsedSubrecord {
            signature: sig.into(),
            data,
            semantic_type: None,
        };
        ParsedRecord {
            signature: "REFR".into(),
            form_id: id,
            flags,
            version_control: 1234,
            form_version: Some(131),
            version2: Some(7),
            subrecords: vec![
                sub("FULL", Bytes::copy_from_slice(&73u32.to_le_bytes())),
                sub("DATA", Bytes::new()),
                sub("DATA", Bytes::from_static(b"before")),
                sub("VMAD", vec![17; size].into()),
            ],
            raw_payload: None,
            parse_error: None,
        }
    }

    #[test]
    fn packed_placed_window_keeps_authoring_metadata_and_ambiguous_signatures() {
        let mut tagged = child(1, 0, 0);
        tagged.subrecords[0].semantic_type = Some("localized_string".to_string());
        let mut literal_prefix = child(2, 0, 0);
        literal_prefix.subrecords[0].signature = "XXXX".into();
        let mut nonstandard = child(3, 0, 0);
        nonstandard.subrecords[0].signature = "long_signature".into();
        let mut slabs = PlacedSlabs::default();
        for mut record in [
            tagged,
            literal_prefix,
            nonstandard,
            child(4, COMPRESSED_RECORD_FLAG, 3),
        ] {
            let signature = record.subrecords[0].signature.clone();
            let tag = record.subrecords[0].semantic_type.clone();
            slabs.pack(&mut record);
            assert!(record.raw_payload.is_none());
            assert_eq!(record.subrecords[0].signature, signature);
            assert_eq!(record.subrecords[0].semantic_type, tag);
        }
    }

    #[test]
    fn packed_placed_window_preserves_serialized_plugin_and_direct_edits() {
        fn build(packed: bool) -> [Vec<u8>; 3] {
            let handle = plugin_handle_new_native("Out.esm", Some("fo4")).unwrap();
            let guard = packed.then(|| PackedPlacedWindow::open(handle).unwrap());
            let (persistent, temporary) = {
                let mut store = plugin_handle_store().lock().unwrap();
                let slot = store.get_mut(&handle).unwrap();
                slot.parsed.header.flags |= TES4_FLAG_LOCALIZED;
                let large = slot.pack_placed_record(child(0x902, 0x400, 65536));
                assert_eq!(large.subrecords.is_empty(), packed);
                assert_eq!(effective_subrecords_for_record(&large)[3].data.len(), 65536);
                let small = slot.pack_placed_record(child(0x903, 0, 0));
                let mut same_id = child(0x903, COMPRESSED_RECORD_FLAG, 1024);
                same_id.raw_payload = Some(
                    compress_subrecords_payload(&same_id.subrecords)
                        .unwrap()
                        .into(),
                );
                same_id.subrecords.clear();
                let original_raw = slot.pack_placed_record(same_id);
                let mut original_plain = child(0x904, 0, 0);
                original_plain.subrecords.clear();
                original_plain.raw_payload = Some(Bytes::from_static(b"DATA\x02\x00ab"));
                (
                    vec![large],
                    vec![small, original_raw, slot.pack_placed_record(original_plain)],
                )
            };
            let cell = ParsedRecord {
                signature: "CELL".into(),
                subrecords: Vec::new(),
                ..child(0x901, 0, 0)
            };
            insert_interior_cell_with_children(handle, cell, persistent, temporary).unwrap();
            let before = plugin_handle_to_bytes_native(handle).unwrap();

            fn visit(items: &mut [ParsedItem], f: &mut impl FnMut(&mut ParsedRecord)) {
                for item in items {
                    match item {
                        ParsedItem::Group(g) => visit(&mut g.children, f),
                        ParsedItem::Record(r) => f(r),
                    }
                }
            }
            {
                let mut store = plugin_handle_store().lock().unwrap();
                visit(
                    &mut store.get_mut(&handle).unwrap().parsed.root_items,
                    &mut |r| {
                        if r.form_id == 0x902 {
                            r.subrecords = effective_subrecords_for_record(r).into_owned();
                            r.raw_payload = None;
                            r.subrecords[2].data = Bytes::from_static(b"repair");
                            r.subrecords.remove(1);
                        }
                    },
                );
            }
            let during = plugin_handle_to_bytes_native(handle).unwrap();
            drop(guard);
            {
                let mut store = plugin_handle_store().lock().unwrap();
                visit(
                    &mut store.get_mut(&handle).unwrap().parsed.root_items,
                    &mut |r| {
                        if r.form_id == 0x903 && r.flags & COMPRESSED_RECORD_FLAG == 0 {
                            assert!(r.raw_payload.is_none());
                            r.subrecords[2].data = Bytes::from_static(b"ordinary edit");
                        }
                        if r.flags & COMPRESSED_RECORD_FLAG != 0 || r.form_id == 0x904 {
                            assert!(r.subrecords.is_empty() && r.raw_payload.is_some());
                        }
                    },
                );
            }
            let after = plugin_handle_to_bytes_native(handle).unwrap();
            plugin_handle_store().lock().unwrap().remove(&handle);
            assert_ne!(before, during);
            assert_ne!(during, after);
            [before, during, after]
        }
        assert_eq!(build(true), build(false));
    }
}
