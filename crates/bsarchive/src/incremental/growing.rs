//! A BA2 packed a batch at a time. It is a complete archive of the files so far after every batch,
//! so the caller can delete a batch's loose files before packing the next.
//! Nothing written for an earlier batch is rewritten: the front is reserved for every record and holds every file name, each batch appends
//! payload then records, and the header's file count goes last. An interrupted batch leaves the archive as the batch before it did.

use super::*;

const READ_AHEAD_BYTES: u64 = 256 << 20;
const READ_AHEAD_FILES: usize = 1024;

pub struct GrowingFo4Archive {
    file: File,
    encoder: EntryEncoder,
    entries: Vec<FileEntry>,
    packed: usize,
    names_at: u64,
    records_end: u64,
    payload_end: u64,
}

pub struct PackedFile {
    pub archive_path: String,
    pub source_path: PathBuf,
    pub size: u64,
}

fn io_text(what: &str) -> impl Fn(io::Error) -> String + '_ {
    move |error| format!("{what}: {error}")
}

impl GrowingFo4Archive {
    /// `entries` in archive order.
    pub(crate) fn create(output: &Path, entries: Vec<FileEntry>, opts: PackOptions) -> PackResult<Self> {
        let count = entries.len() as u64;
        // Four chunk slots a file, as `pack_fo4_direct` reserves.
        let names_at = archive_front_size_counts(count, count.saturating_mul(4), &opts)?;
        let records_start = archive_front_size_counts(0, 0, &opts)?;
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(output).map_err(io_at("archive create", output))?;
        let mut this =
            Self { file, encoder: EntryEncoder::from_options(opts), entries, packed: 0, names_at, records_end: records_start, payload_end: 0 };
        this.payload_end = this.write_names(names_at)?;
        this.write_count(names_at)?;
        Ok(this)
    }

    fn write_names(&mut self, at: u64) -> PackResult<u64> {
        self.file.seek(SeekFrom::Start(at)).map_err(io_text("name table seek"))?;
        let mut out = BufWriter::with_capacity(DIRECT_PACK_WRITE_BUFFER, &mut self.file);
        for entry in &self.entries {
            write_wstring(&mut out, &make_hash_and_name(&entry.rel_backslash).1)?;
        }
        out.flush().map_err(io_text("name table flush"))?;
        drop(out);
        self.file.stream_position().map_err(io_text("name table position"))
    }

    /// The step that makes everything written so far part of the archive.
    fn write_count(&mut self, names_at: u64) -> PackResult<()> {
        self.file.sync_data().map_err(io_text("archive sync"))?;
        let mut header = Vec::new();
        write_header(&mut header, &self.encoder.opts, self.packed, names_at)?;
        self.file.seek(SeekFrom::Start(0)).map_err(io_text("header seek"))?;
        self.file.write_all(&header).map_err(io_text("header write"))?;
        self.file.sync_data().map_err(io_text("archive sync"))
    }

    pub fn remaining(&self) -> usize {
        self.entries.len() - self.packed
    }

    /// Packs the next files, up to about `max_bytes` of them (one at least).
    pub fn pack_batch(&mut self, max_bytes: u64) -> PackResult<Vec<PackedFile>> {
        let mut batch = Vec::new();
        let mut records = Vec::new();
        let mut batch_bytes = 0u64;
        let mut next = self.packed;
        self.file.seek(SeekFrom::Start(self.payload_end)).map_err(io_text("payload seek"))?;
        while next < self.entries.len() && (batch.is_empty() || batch_bytes < max_bytes) {
            let mut sizes = Vec::new();
            let mut bytes = 0u64;
            for entry in self.entries[next..].iter().take(READ_AHEAD_FILES) {
                let size = fs::metadata(&entry.full_path).map_err(|e| format!("{}: {e}", entry.full_path.display()))?.len();
                if !sizes.is_empty() && bytes + size > READ_AHEAD_BYTES {
                    break;
                }
                bytes += size;
                sizes.push(size);
            }
            let encoder = &self.encoder;
            let prepared: Vec<_> = self.entries[next..next + sizes.len()]
                .par_iter()
                .zip(&sizes)
                .map(|(entry, size)| {
                    encoder
                        .prepare_file(entry, *size, &mut PrepareStats::default())
                        .map_err(|e| format!("{}: {e}", entry.full_path.display()))
                })
                .collect::<PackResult<_>>()?;
            for ((header, plans, payload), (entry, size)) in prepared.into_iter().zip(self.entries[next..].iter().zip(sizes)) {
                self.file.write_all(&payload).map_err(io_text("payload write"))?;
                let mut chunks = Vec::with_capacity(plans.len());
                for plan in plans {
                    chunks.push(StreamedChunk {
                        payload_offset: self.payload_end,
                        packed_len: plan.packed_len,
                        unpacked_len: plan.unpacked_len,
                        mips: plan.mips,
                    });
                    self.payload_end += plan.stored_len;
                }
                let (hash, _) = make_hash_and_name(&entry.rel_backslash);
                write_file_record_parts(&mut records, &hash, &header, &chunks, &self.encoder.opts)?;
                batch.push(PackedFile { archive_path: entry.rel_slash.clone(), source_path: entry.full_path.clone(), size });
                next += 1;
            }
            batch_bytes += bytes;
        }
        let records_end = self.records_end + records.len() as u64;
        if records_end > self.names_at {
            return Err("BA2 file records outgrew their reserved space".into());
        }
        self.file.seek(SeekFrom::Start(self.records_end)).map_err(io_text("record seek"))?;
        self.file.write_all(&records).map_err(io_text("record write"))?;
        self.records_end = records_end;
        self.packed = next;
        self.write_count(self.names_at)?;
        Ok(batch)
    }

    /// Moves the name table to the end, where every other BA2 has it. Call once nothing remains.
    pub fn finish(mut self) -> PackResult<()> {
        if self.remaining() > 0 {
            return Err(format!("{} file(s) were never packed", self.remaining()));
        }
        let names_at = self.payload_end;
        self.write_names(names_at)?;
        self.write_count(names_at)
    }
}

#[cfg(test)]
mod tests {
    use crate::archive_api::ArchiveReader;
    use crate::pack::{PackEntrySpec, grow_archive_entries, pack_archive_entries};

    #[test]
    fn every_batch_leaves_a_readable_archive_and_the_result_matches_the_one_shot_packer() {
        let tmp = tempfile::tempdir().unwrap();
        let specs: Vec<PackEntrySpec> = (0..9u8)
            .map(|i| {
                let source_path = tmp.path().join(format!("{i}.bin"));
                std::fs::write(&source_path, vec![i; 3000 + usize::from(i)]).unwrap();
                PackEntrySpec { source_path, archive_path: format!("Meshes/{}.nif", 9 - i), source_size: None }
            })
            .collect();
        for archive_type in ["fo4og", "fo4", "starfieldlz4", "fo4fasterarchives"] {
            let (one_shot, grown) = (tmp.path().join("one.ba2"), tmp.path().join("grown.ba2"));
            pack_archive_entries(&specs, &one_shot, archive_type, true, 6, false, None, None).unwrap();
            let mut archive = grow_archive_entries(&specs, &grown, archive_type, true, 6).unwrap();
            let mut packed = 0;
            while archive.remaining() > 0 {
                // A stray write past the last batch is what an interrupted one leaves.
                packed += archive.pack_batch(1).unwrap().len();
                let reader = ArchiveReader::open(&grown).unwrap();
                assert_eq!(reader.list_files().len(), packed);
                for name in reader.list_files() {
                    assert!(reader.read_file(&name).unwrap().len() >= 3000);
                }
            }
            archive.finish().unwrap();
            let (a, b) = (ArchiveReader::open(&one_shot).unwrap(), ArchiveReader::open(&grown).unwrap());
            let names = a.list_files();
            assert_eq!(names, b.list_files(), "{archive_type}");
            assert_eq!(names.len(), 9);
            for name in names {
                assert_eq!(a.read_file(&name).unwrap(), b.read_file(&name).unwrap(), "{archive_type} {name}");
            }
        }
    }

    #[test]
    fn an_interrupted_batch_leaves_the_batch_before_it() {
        let tmp = tempfile::tempdir().unwrap();
        let specs: Vec<PackEntrySpec> = (0..1500u32)
            .map(|i| {
                let source_path = tmp.path().join(format!("{i}.bin"));
                std::fs::write(&source_path, i.to_le_bytes()).unwrap();
                PackEntrySpec { source_path, archive_path: format!("Meshes/{i:05}.nif"), source_size: None }
            })
            .collect();
        let path = tmp.path().join("a.ba2");
        let mut archive = grow_archive_entries(&specs, &path, "fo4og", true, 6).unwrap();
        let first = archive.pack_batch(1).unwrap().len();
        assert!(first < specs.len());
        std::fs::remove_file(&specs[1499].source_path).unwrap();
        assert!(archive.pack_batch(u64::MAX).is_err());
        drop(archive);
        let reader = ArchiveReader::open(&path).unwrap();
        assert_eq!(reader.list_files().len(), first);
        assert_eq!(reader.read_file("meshes/00007.nif").unwrap(), 7u32.to_le_bytes());
    }
}
