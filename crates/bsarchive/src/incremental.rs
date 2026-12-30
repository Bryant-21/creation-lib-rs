//! FO4-family BA2 writers. `pack_fo4_direct` is the one-shot packer; the incremental writer compresses files into one append-only
//! spill file as they arrive and `finalize` assembles the same archive from it. Both share chunk planning, the keep/raw compression
//! choice, the DX10 fast path and entry sort order. The payload copy follows spill append order, so finalizing never random-reads the spill.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use libdeflater::{CompressionLvl, Compressor};
use rayon::prelude::*;
use regen_core::budget::{MemoryBudget, Permit};

use crate::pack::{
    FileEntry, allows_compression_for_path, normalize_archive_entry_path, should_keep_compressed,
};
use crate::pack_fo4_stream::{
    PackOptions, StreamedChunk, archive_front_size_counts, dds_metadata, fo4_compression_level,
    make_hash_and_name, plan_dx10_ranges, plan_gnrl_chunks_for_size, stream_zlib_payload,
    write_file_record_parts, write_header, write_wstring,
};
use crate::{Borrowed, CompressionResult, ReaderWithOptions as _, fo4};

mod growing;
pub use growing::{GrowingFo4Archive, PackedFile};

type PackResult<T> = Result<T, String>;

const DIRECT_PACK_BASE_MEMORY_BUDGET: usize = 256 * 1024 * 1024;
const DIRECT_PACK_TEXTURE_MEMORY_PER_WORKER: usize = 128 * 1024 * 1024;
const DIRECT_PACK_TEXTURE_MEMORY_CAP: usize = 2 * 1024 * 1024 * 1024;
const DIRECT_PACK_WRITE_BUFFER: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fo4WriterKind {
    /// `"fo4"` / `"fo4og"` / `"fo76"` archive types: GNRL, Zip, force_compress off.
    Gnrl,
    /// `"fo4dds"` / `"fo4ogdds"` / `"fo76dds"` archive types: DX10, Zip, force_compress on.
    Dx10,
}

#[derive(Clone, Copy, Debug)]
pub struct CompressionSettings {
    pub compress: bool,
    pub compression_level: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DirectPackStats {
    pub(crate) payload_bytes: u64,
    pub(crate) payload_write_calls: usize,
    pub(crate) writer_write_secs: f64,
    pub(crate) writer_flush_secs: f64,
    pub(crate) writer_idle_secs: f64,
    pub(crate) prepare_worker_secs: f64,
    pub(crate) source_open_worker_secs: f64,
    pub(crate) source_metadata_worker_secs: f64,
    pub(crate) source_close_worker_secs: f64,
    pub(crate) source_read_worker_secs: f64,
    pub(crate) compression_worker_secs: f64,
    pub(crate) fallback_worker_secs: f64,
    pub(crate) prepared_chunk_count: usize,
    pub(crate) fallback_file_count: usize,
    pub(crate) memory_budget_bytes: usize,
    pub(crate) peak_in_flight_bytes: usize,
    pub(crate) throttle_wait_secs: f64,
    pub(crate) throttle_wait_count: usize,
}

impl Default for CompressionSettings {
    /// Test-only default. Production uses `fo4_default_compression_level` / `for_writer_kind`.
    fn default() -> Self {
        Self {
            compress: true,
            compression_level: 9,
        }
    }
}

impl CompressionSettings {
    pub fn for_writer_kind(kind: Fo4WriterKind) -> Self {
        let compression_level = match kind {
            Fo4WriterKind::Dx10 => crate::pack_fo4_stream::DX10_COMPRESSION_LEVEL,
            Fo4WriterKind::Gnrl => crate::pack_fo4_stream::GNRL_COMPRESSION_LEVEL,
        };
        Self {
            compress: true,
            compression_level,
        }
    }
}

struct SpillChunk {
    spill_offset: u64,
    stored_len: u64,
    packed_len: u32,
    unpacked_len: u32,
    mips: Option<Range<u16>>,
}

struct SpillEntry {
    /// Case-preserved backslash rel path: the hash/name and the finalize sort key (`collect_entry_specs` sorts by it too).
    rel_backslash: String,
    header: fo4::FileHeader,
    chunks: Vec<SpillChunk>,
}

struct SpillFile {
    file: File,
    len: u64,
}

struct EntryEncoder {
    kind: Fo4WriterKind,
    opts: PackOptions,
}

struct PreparedEntry {
    rel_lower: String,
    rel_backslash: String,
    header: fo4::FileHeader,
    chunks: Vec<ChunkPlan>,
    payload: Vec<u8>,
}

pub struct PreparedIncrementalFo4Entry(PreparedEntry);

impl PreparedIncrementalFo4Entry {
    pub fn payload_len(&self) -> usize {
        self.0.payload.len()
    }

    pub fn chunk_count(&self) -> usize {
        self.0.chunks.len()
    }
}

/// A group of encoded entries that has not touched the live spill or entry index yet.
pub struct PreparedIncrementalFo4Batch {
    entries: Vec<PreparedEntry>,
}

/// The live-writer state change made by one prepared batch. Opaque: only for rolling the change back.
pub struct CommittedIncrementalFo4Batch {
    start_len: u64,
    end_len: u64,
    inserted_keys: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PrepareStats {
    elapsed: Duration,
    open_elapsed: Duration,
    metadata_elapsed: Duration,
    close_elapsed: Duration,
    source_read_elapsed: Duration,
    compression_elapsed: Duration,
    fallback_elapsed: Duration,
    fallback: bool,
}

struct DirectEntry {
    source_index: usize,
    header: fo4::FileHeader,
    chunks: Vec<StreamedChunk>,
}

/// The memory guard rides along so the in-flight budget is released only once the payload has been written.
struct QueuedDirectEntry<'a> {
    source_index: usize,
    header: fo4::FileHeader,
    chunk_plans: Vec<ChunkPlan>,
    payload: Vec<u8>,
    prepare_stats: PrepareStats,
    _memory_guard: Permit<'a>,
}

struct TimedReader<R> {
    inner: R,
    read_elapsed: Duration,
}

impl<R> TimedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            read_elapsed: Duration::ZERO,
        }
    }
}

impl<R: Read> Read for TimedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let result = self.inner.read(buffer);
        self.read_elapsed += started.elapsed();
        result
    }
}

fn stream_zlib_payload_timed<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    options: &PackOptions,
    stats: &mut PrepareStats,
) -> PackResult<u64> {
    let mut reader = TimedReader::new(reader);
    let started = Instant::now();
    let result = stream_zlib_payload(&mut reader, writer, options);
    let elapsed = started.elapsed();
    stats.source_read_elapsed += reader.read_elapsed;
    stats.compression_elapsed += elapsed.saturating_sub(reader.read_elapsed);
    result
}

fn copy_payload_timed<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    stats: &mut PrepareStats,
) -> PackResult<u64> {
    let mut reader = TimedReader::new(reader);
    let result = io::copy(&mut reader, writer).map_err(|e| e.to_string());
    stats.source_read_elapsed += reader.read_elapsed;
    result
}

fn open_source_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    options.open(path)
}

fn read_source_file(source: &mut File, source_size: u64) -> PackResult<Vec<u8>> {
    let capacity = usize::try_from(source_size)
        .ok()
        .and_then(|size| size.checked_add(1))
        .ok_or_else(|| "source file is too large to read".to_string())?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|e| e.to_string())?;
    source
        .take(capacity as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != source_size {
        return Err("source size changed during packing".to_string());
    }
    Ok(bytes)
}

thread_local! {
    static LIBDEFLATE_COMPRESSOR: std::cell::RefCell<Option<(i32, Compressor)>> =
        const { std::cell::RefCell::new(None) };
}

fn compress_zlib_payload(input: &[u8], output: &mut Vec<u8>, level: u32) -> PackResult<u64> {
    let level = i32::try_from(level)
        .map_err(|_| format!("invalid libdeflate compression level: {level}"))?;
    let compression_level = CompressionLvl::new(level)
        .map_err(|_| format!("invalid libdeflate compression level: {level}"))?;
    let output_start = output.len();
    LIBDEFLATE_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_none_or(|(current, _)| *current != level) {
            *slot = Some((level, Compressor::new(compression_level)));
        }
        let compressor = &mut slot.as_mut().expect("compressor was initialized").1;
        let output_bound = compressor.zlib_compress_bound(input.len());
        output.resize(output_start.saturating_add(output_bound), 0);
        match compressor.zlib_compress(input, &mut output[output_start..]) {
            Ok(compressed_len) => {
                output.truncate(output_start + compressed_len);
                Ok(compressed_len as u64)
            }
            Err(err) => {
                output.truncate(output_start);
                Err(format!("libdeflate compression failed: {err:?}"))
            }
        }
    })
}

/// Fixed by the worker count, never by free RAM (the pack takes the run's `MemoryBudget` instead).
fn direct_pack_memory_budget(worker_count: usize) -> usize {
    worker_count
        .max(1)
        .saturating_mul(DIRECT_PACK_TEXTURE_MEMORY_PER_WORKER)
        .clamp(DIRECT_PACK_BASE_MEMORY_BUDGET, DIRECT_PACK_TEXTURE_MEMORY_CAP)
}

pub(crate) fn io_at<'a>(step: &'a str, path: &'a Path) -> impl Fn(std::io::Error) -> String + 'a {
    move |error| format!("{step} {}: {error}", path.display())
}

pub struct IncrementalFo4Writer {
    encoder: EntryEncoder,
    spill_path: PathBuf,
    spill: Mutex<SpillFile>,
    /// Keyed by rel_slash_lower (the dedup space `collect_entry_specs` uses).
    entries: Mutex<HashMap<String, SpillEntry>>,
    /// In-place mode: the spill is the archive. Payload starts after this reserved front, and `seal`
    /// writes the header, records and name table around it.
    in_place_front: Option<u64>,
}

/// How many of `files` to encode before their ordered append. Every compressed payload is held until then, so the
/// source bytes are bounded too: 256 large textures are several GB. One file always goes, whatever its size.
fn replacing_chunk_len(files: &[(&str, &Path)]) -> usize {
    const FILES: usize = 256;
    const BYTES: u64 = 256 << 20;
    let mut bytes = 0u64;
    let fits = files.iter().take(FILES).take_while(|(_, path)| {
        bytes += fs::metadata(path).map_or(0, |meta| meta.len());
        bytes <= BYTES
    });
    fits.count().max(1)
}

impl IncrementalFo4Writer {
    pub fn new(
        spill_path: PathBuf,
        kind: Fo4WriterKind,
        settings: CompressionSettings,
    ) -> PackResult<Self> {
        if let Some(parent) = spill_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(io_at("spill dir", parent))?;
            }
        }
        let file = File::create(&spill_path).map_err(io_at("spill create", &spill_path))?;
        let encoder = EntryEncoder::new(kind, fo4::Version::v8, settings);
        Ok(Self {
            encoder,
            spill_path,
            spill: Mutex::new(SpillFile { file, len: 0 }),
            entries: Mutex::new(HashMap::new()),
            in_place_front: None,
        })
    }

    /// Chunks as LZ4 frames (Faster Archives) instead of zlib. Only before the first entry.
    pub fn with_lz4_frames(mut self) -> Self {
        self.encoder.opts.compression_format = fo4::CompressionFormat::LZ4Frame;
        self
    }

    /// A writer whose spill is the final archive. Payload is appended after a front region sized for
    /// `reserved_files` (4 chunk slots each, like `pack_fo4_direct`), so `seal` never copies payload.
    pub fn new_in_place(
        archive_path: PathBuf,
        kind: Fo4WriterKind,
        settings: CompressionSettings,
        reserved_files: u64,
        version: fo4::Version,
    ) -> PackResult<Self> {
        let mut writer = Self::new(archive_path, kind, settings)?;
        writer.encoder = EntryEncoder::new(kind, version, settings);
        let front = archive_front_size_counts(
            reserved_files,
            reserved_files.saturating_mul(4),
            &writer.encoder.opts,
        )?;
        let spill = writer.spill.get_mut().expect("spill mutex poisoned");
        spill.file.set_len(front).map_err(io_at("archive reserve", &writer.spill_path))?;
        spill
            .file
            .seek(SeekFrom::Start(front))
            .map_err(|e| format!("archive seek: {e}"))?;
        spill.len = front;
        writer.in_place_front = Some(front);
        Ok(writer)
    }

    pub fn is_in_place(&self) -> bool {
        self.in_place_front.is_some()
    }

    pub fn spill_path(&self) -> &Path {
        &self.spill_path
    }

    pub fn contains(&self, rel: &str) -> bool {
        let Ok(rel_slash) = normalize_archive_entry_path(rel) else {
            return false;
        };
        self.entries
            .lock()
            .expect("entries mutex poisoned")
            .contains_key(&rel_slash.to_ascii_lowercase())
    }

    /// Normalized (lowercase, forward-slash) rel paths streamed so far.
    pub fn rel_paths(&self) -> Vec<String> {
        self.entries
            .lock()
            .expect("entries mutex poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub fn entry_count(&self) -> usize {
        self.entries.lock().expect("entries mutex poisoned").len()
    }

    /// Case-preserved forward-slash rel path and unpacked byte length of every entry.
    pub fn entry_sizes(&self) -> Vec<(String, u64)> {
        self.entries
            .lock()
            .expect("entries mutex poisoned")
            .values()
            .map(|entry| {
                let size = entry.chunks.iter().map(|c| u64::from(c.unpacked_len)).sum();
                (entry.rel_backslash.replace('\\', "/"), size)
            })
            .collect()
    }

    /// Adds a file's bytes. `Ok(false)` if the rel path was already added (first-wins). Compression
    /// runs outside the spill lock, so this is callable from rayon threads.
    pub fn add_bytes(&self, rel: &str, bytes: &[u8]) -> PackResult<bool> {
        self.add_bytes_inner(rel, bytes, false)
    }

    /// Last-wins add: a later write of the same path replaces the indexed entry (its old payload
    /// stays in the spill as dead bytes).
    pub fn add_bytes_replacing(&self, rel: &str, bytes: &[u8]) -> PackResult<bool> {
        self.add_bytes_inner(rel, bytes, true)
    }

    pub fn add_file_replacing(&self, rel: &str, path: &Path) -> PackResult<bool> {
        let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        self.add_bytes_inner(rel, &bytes, true)
    }

    fn add_bytes_inner(&self, rel: &str, bytes: &[u8], replace: bool) -> PackResult<bool> {
        let rel_slash = normalize_archive_entry_path(rel)?;
        let rel_lower = rel_slash.to_ascii_lowercase();
        if !replace
            && self
                .entries
                .lock()
                .expect("entries mutex poisoned")
                .contains_key(&rel_lower)
        {
            return Ok(false);
        }
        let prepared = self.encoder.prepare_bytes(&rel_slash, bytes)?;
        self.append_prepared(prepared, replace)
    }

    /// `add_file_replacing` for each file in order: reads and compression run in parallel, the
    /// spill appends keep input order, so the spill matches the serial calls byte for byte.
    pub fn add_files_replacing(&self, files: &[(&str, &Path)]) -> PackResult<Vec<bool>> {
        let mut added = Vec::with_capacity(files.len());
        let mut rest = files;
        while !rest.is_empty() {
            let (chunk, later) = rest.split_at(replacing_chunk_len(rest));
            rest = later;
            let prepared = chunk
                .par_iter()
                .map(|(rel, path)| {
                    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
                    self.encoder.prepare_bytes(&normalize_archive_entry_path(rel)?, &bytes)
                })
                .collect::<Vec<_>>();
            for entry in prepared {
                added.push(self.append_prepared(entry?, true)?);
            }
        }
        Ok(added)
    }

    fn append_prepared(&self, prepared: PreparedEntry, replace: bool) -> PackResult<bool> {
        let base_offset = {
            let mut spill = self.spill.lock().expect("spill mutex poisoned");
            let offset = spill.len;
            spill
                .file
                .write_all(&prepared.payload)
                .map_err(io_at("spill write", &self.spill_path))?;
            spill.len += prepared.payload.len() as u64;
            offset
        };

        let mut chunks = Vec::with_capacity(prepared.chunks.len());
        let mut running = base_offset;
        for plan in prepared.chunks {
            chunks.push(SpillChunk {
                spill_offset: running,
                stored_len: plan.stored_len,
                packed_len: plan.packed_len,
                unpacked_len: plan.unpacked_len,
                mips: plan.mips,
            });
            running += plan.stored_len;
        }

        let mut entries = self.entries.lock().expect("entries mutex poisoned");
        if !replace && entries.contains_key(&prepared.rel_lower) {
            // Lost a concurrent first-wins race; the spilled bytes are unreferenced and harmless.
            return Ok(false);
        }
        entries.insert(
            prepared.rel_lower,
            SpillEntry {
                rel_backslash: prepared.rel_backslash,
                header: prepared.header,
                chunks,
            },
        );
        Ok(true)
    }

    /// Encodes `bytes` without touching the archive, so callers can prepare entries in parallel
    /// and [`append_entry`](Self::append_entry) them in order.
    pub fn prepare_entry(&self, rel: &str, bytes: &[u8]) -> PackResult<PreparedIncrementalFo4Entry> {
        self.encoder.prepare_bytes(&normalize_archive_entry_path(rel)?, bytes).map(PreparedIncrementalFo4Entry)
    }

    /// A member read with `MountedArchive::read_stored`, kept as stored: no recompression. The
    /// source archive's format must match this writer's.
    pub fn prepare_stored_entry(&self, rel: &str, stored: crate::archive_api::StoredFile) -> PackResult<PreparedIncrementalFo4Entry> {
        let rel_slash = normalize_archive_entry_path(rel)?;
        let matches = match (&stored.header, self.encoder.kind) {
            (fo4::FileHeader::GNRL, Fo4WriterKind::Gnrl) => true,
            (fo4::FileHeader::DX10(_), Fo4WriterKind::Dx10) => true,
            _ => false,
        };
        if !matches {
            return Err(format!("{rel_slash}: stored member does not match the archive format"));
        }
        let chunks = stored
            .chunks
            .into_iter()
            .map(|chunk| ChunkPlan {
                stored_len: u64::from(chunk.stored_len),
                packed_len: chunk.decompressed_len.map_or(0, |_| chunk.stored_len),
                unpacked_len: chunk.decompressed_len.unwrap_or(chunk.stored_len),
                mips: chunk.mips,
            })
            .collect();
        Ok(PreparedIncrementalFo4Entry(PreparedEntry {
            rel_lower: rel_slash.to_ascii_lowercase(),
            rel_backslash: rel_slash.replace('/', "\\"),
            header: stored.header,
            chunks,
            payload: stored.payload,
        }))
    }

    /// Appends a prepared entry; a later entry with the same path replaces an earlier one.
    pub fn append_entry(&self, entry: PreparedIncrementalFo4Entry) -> PackResult<bool> {
        self.append_prepared(entry.0, true)
    }

    pub fn add_file(&self, rel: &str, path: &Path) -> PackResult<bool> {
        if self.contains(rel) {
            return Ok(false);
        }
        let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        self.add_bytes(rel, &bytes)
    }

    pub fn prepare_bytes_batch(
        &self,
        entries: &[(&str, &[u8])],
    ) -> PackResult<PreparedIncrementalFo4Batch> {
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        let mut prepared = Vec::with_capacity(entries.len());
        for (rel, bytes) in entries {
            let entry = self.encoder.prepare_bytes(rel, bytes)?;
            if !seen.insert(entry.rel_lower.clone()) {
                return Err(format!("duplicate archive path in prepared batch: {rel}"));
            }
            prepared.push(entry);
        }

        let live = self.entries.lock().expect("entries mutex poisoned");
        if let Some(entry) = prepared
            .iter()
            .find(|entry| live.contains_key(&entry.rel_lower))
        {
            return Err(format!(
                "archive path already exists before prepared batch: {}",
                entry.rel_lower
            ));
        }
        Ok(PreparedIncrementalFo4Batch { entries: prepared })
    }

    /// Atomically appends a prepared batch. A failed spill write truncates back to the exact
    /// starting offset before returning.
    pub fn commit_prepared_batch(
        &self,
        batch: PreparedIncrementalFo4Batch,
    ) -> PackResult<CommittedIncrementalFo4Batch> {
        let mut live = self.entries.lock().expect("entries mutex poisoned");
        if let Some(entry) = batch
            .entries
            .iter()
            .find(|entry| live.contains_key(&entry.rel_lower))
        {
            return Err(format!(
                "archive path appeared before prepared batch commit: {}",
                entry.rel_lower
            ));
        }

        let mut spill = self.spill.lock().expect("spill mutex poisoned");
        let start_len = spill.len;
        let mut offsets = Vec::with_capacity(batch.entries.len());
        for entry in &batch.entries {
            offsets.push(spill.len);
            if let Err(error) = spill.file.write_all(&entry.payload) {
                let truncate = spill.file.set_len(start_len);
                let seek = spill.file.seek(SeekFrom::Start(start_len));
                spill.len = start_len;
                return Err(match (truncate, seek) {
                    (Ok(()), Ok(_)) => format!("spill batch write: {error}"),
                    (truncate, seek) => format!(
                        "spill batch write: {error}; rollback truncate={truncate:?} seek={seek:?}"
                    ),
                });
            }
            spill.len += entry.payload.len() as u64;
        }
        let end_len = spill.len;

        let mut inserted_keys = Vec::with_capacity(batch.entries.len());
        for (entry, base_offset) in batch.entries.into_iter().zip(offsets) {
            let mut chunks = Vec::with_capacity(entry.chunks.len());
            let mut running = base_offset;
            for plan in entry.chunks {
                chunks.push(SpillChunk {
                    spill_offset: running,
                    stored_len: plan.stored_len,
                    packed_len: plan.packed_len,
                    unpacked_len: plan.unpacked_len,
                    mips: plan.mips,
                });
                running += plan.stored_len;
            }
            inserted_keys.push(entry.rel_lower.clone());
            live.insert(
                entry.rel_lower,
                SpillEntry {
                    rel_backslash: entry.rel_backslash,
                    header: entry.header,
                    chunks,
                },
            );
        }
        Ok(CommittedIncrementalFo4Batch {
            start_len,
            end_len,
            inserted_keys,
        })
    }

    pub fn rollback_committed_batch(
        &self,
        committed: CommittedIncrementalFo4Batch,
    ) -> PackResult<()> {
        let mut live = self.entries.lock().expect("entries mutex poisoned");
        let mut spill = self.spill.lock().expect("spill mutex poisoned");
        if spill.len != committed.end_len {
            return Err(format!(
                "cannot rollback prepared batch after later spill writes: expected {}, got {}",
                committed.end_len, spill.len
            ));
        }
        if let Some(key) = committed
            .inserted_keys
            .iter()
            .find(|key| !live.contains_key(*key))
        {
            return Err(format!(
                "cannot rollback prepared batch with missing index entry: {key}"
            ));
        }
        spill
            .file
            .set_len(committed.start_len)
            .map_err(|error| format!("spill batch rollback truncate: {error}"))?;
        spill
            .file
            .seek(SeekFrom::Start(committed.start_len))
            .map_err(|error| format!("spill batch rollback seek: {error}"))?;
        spill.len = committed.start_len;
        for key in committed.inserted_keys {
            live.remove(&key);
        }
        Ok(())
    }

    /// Writes a complete BA2 containing exactly `ordered_rels`; the on-disk entry order is the
    /// one-shot packer's `rel_backslash` sort.
    pub fn finalize(&self, output: &Path, ordered_rels: &[&str]) -> PackResult<()> {
        self.finalize_with(output, ordered_rels, self.encoder.opts.version, false)
    }

    /// `finalize` with the output's header `version` (v1 and v8 share the record layout, so one spill serves OG and next-gen) and the
    /// payload order: spill append order (sequential read, bytes follow completion order) or `plan_order` (record order, so archive bytes
    /// do not depend on which job finished first, at the cost of seeking).
    pub fn finalize_with(
        &self,
        output: &Path,
        ordered_rels: &[&str],
        version: fo4::Version,
        plan_order: bool,
    ) -> PackResult<()> {
        let base = &self.encoder.opts;
        let opts = PackOptions {
            version,
            format: base.format,
            compression_format: base.compression_format,
            compress: base.compress,
            compression_level: base.compression_level,
            force_compress: base.force_compress,
            xbox_profile: base.xbox_profile,
        };
        let entries = self.entries.lock().expect("entries mutex poisoned");
        // Mirror collect_entry_specs' sort (pack.rs): order by rel_backslash.
        let selected = select_entries(&entries, ordered_rels)?;

        let chunk_count: u64 = selected.iter().map(|e| e.chunks.len() as u64).sum();
        let front = archive_front_size_counts(selected.len() as u64, chunk_count, &opts)?;

        let mut records: Vec<(fo4::FileHash, Vec<u8>, &fo4::FileHeader, Vec<StreamedChunk>)> =
            Vec::with_capacity(selected.len());
        let mut payloads = Vec::with_capacity(chunk_count as usize);
        for (record_index, entry) in selected.iter().enumerate() {
            let (hash, name) = make_hash_and_name(&entry.rel_backslash);
            let mut chunks = Vec::with_capacity(entry.chunks.len());
            for (chunk_index, chunk) in entry.chunks.iter().enumerate() {
                chunks.push(StreamedChunk {
                    payload_offset: 0,
                    packed_len: chunk.packed_len,
                    unpacked_len: chunk.unpacked_len,
                    mips: chunk.mips.clone(),
                });
                payloads.push(PayloadCopy {
                    spill_offset: chunk.spill_offset,
                    stored_len: chunk.stored_len,
                    record_index,
                    chunk_index,
                });
            }
            records.push((hash, name, &entry.header, chunks));
        }

        // Payload order in a BA2 is set by per-chunk offsets, not record order. Copy the append-only spill in append order, or a large texture
        // BA2 does hundreds of thousands of random seeks through a multi-GB spill file.
        if !plan_order {
            payloads.sort_by_key(|payload| payload.spill_offset);
        }
        let mut next_offset = front;
        for payload in &payloads {
            records[payload.record_index].3[payload.chunk_index].payload_offset = next_offset;
            next_offset = next_offset
                .checked_add(payload.stored_len)
                .ok_or_else(|| "BA2 payload offsets overflowed u64".to_string())?;
        }
        let string_table_offset = next_offset;

        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(io_at("output dir", parent))?;
            }
        }
        let out_file = File::create(output).map_err(io_at("output create", output))?;
        let mut out = BufWriter::with_capacity(DIRECT_PACK_WRITE_BUFFER, out_file);

        write_header(&mut out, &opts, selected.len(), string_table_offset)?;
        for (hash, _, header, chunks) in &records {
            write_file_record_parts(&mut out, hash, header, chunks, &opts)?;
        }

        // Copy stored bytes from the spill with one exact read per run of adjacent payloads (a buffered reader would refill a whole buffer
        // at every gap). `io::copy` reads straight into the `BufWriter`'s 16 MiB buffer.
        let mut spill = File::open(&self.spill_path).map_err(io_at("spill open", &self.spill_path))?;
        let mut copy_run = |start: u64, len: u64| -> PackResult<()> {
            spill.seek(SeekFrom::Start(start)).map_err(|e| format!("spill seek: {e}"))?;
            let copied = std::io::copy(&mut Read::by_ref(&mut spill).take(len), &mut out)
                .map_err(io_at("spill copy to", output))?;
            if copied != len {
                return Err(format!("spill short read: expected {len} bytes, got {copied}"));
            }
            Ok(())
        };
        let mut run: Option<(u64, u64)> = None;
        for payload in &payloads {
            run = match run {
                Some((start, len)) if start + len == payload.spill_offset => Some((start, len + payload.stored_len)),
                Some((start, len)) => {
                    copy_run(start, len)?;
                    Some((payload.spill_offset, payload.stored_len))
                }
                None => Some((payload.spill_offset, payload.stored_len)),
            };
        }
        if let Some((start, len)) = run {
            copy_run(start, len)?;
        }

        for (_, name, _, _) in &records {
            write_wstring(&mut out, name)?;
        }
        out.flush().map_err(io_at("output flush", output))?;
        Ok(())
    }
}

impl IncrementalFo4Writer {
    /// In-place mode only: make the spill file a valid archive of exactly `ordered_rels` by writing
    /// the name table at the payload end and the header and records into the reserved front. Later
    /// adds overwrite the name table, so the archive is only valid until the next add.
    pub fn seal(&self, ordered_rels: &[&str]) -> PackResult<()> {
        let Some(front) = self.in_place_front else {
            return Err("seal requires an in-place writer".to_string());
        };
        let entries = self.entries.lock().expect("entries mutex poisoned");
        let mut spill = self.spill.lock().expect("spill mutex poisoned");
        let selected = select_entries(&entries, ordered_rels)?;
        let chunk_count: u64 = selected.iter().map(|e| e.chunks.len() as u64).sum();
        let needed =
            archive_front_size_counts(selected.len() as u64, chunk_count, &self.encoder.opts)?;
        if needed > front {
            return Err(format!(
                "in-place BA2 front matter ({needed} bytes for {} files, {chunk_count} chunks) \
                 exceeds the reserved {front} bytes",
                selected.len()
            ));
        }
        let string_table_offset = spill.len;
        let file = &mut spill.file;
        file.seek(SeekFrom::Start(string_table_offset))
            .map_err(|e| format!("name table seek: {e}"))?;
        let mut out = BufWriter::new(&mut *file);
        for entry in &selected {
            let (_, name) = make_hash_and_name(&entry.rel_backslash);
            write_wstring(&mut out, &name)?;
        }
        out.flush().map_err(io_at("name table flush", &self.spill_path))?;
        drop(out);
        let end = file
            .stream_position()
            .map_err(|e| format!("name table position: {e}"))?;
        file.set_len(end).map_err(io_at("archive truncate", &self.spill_path))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("header seek: {e}"))?;
        let mut out = BufWriter::new(&mut *file);
        write_header(&mut out, &self.encoder.opts, selected.len(), string_table_offset)?;
        for entry in &selected {
            let (hash, _) = make_hash_and_name(&entry.rel_backslash);
            let chunks: Vec<StreamedChunk> = entry
                .chunks
                .iter()
                .map(|chunk| StreamedChunk {
                    payload_offset: chunk.spill_offset,
                    packed_len: chunk.packed_len,
                    unpacked_len: chunk.unpacked_len,
                    mips: chunk.mips.clone(),
                })
                .collect();
            write_file_record_parts(&mut out, &hash, &entry.header, &chunks, &self.encoder.opts)?;
        }
        out.flush().map_err(io_at("archive flush", &self.spill_path))?;
        drop(out);
        file.seek(SeekFrom::Start(string_table_offset))
            .map_err(|e| format!("append seek: {e}"))?;
        Ok(())
    }

    /// In-place mode only: seals to exactly `ordered_rels` and moves the archive to `output` when replaced entries, left-out entries and the
    /// unused front waste under a tenth of it. Returns the wasted bytes, and the writer then takes no more adds.
    /// `None`: nothing was done; copy with `finalize_with` instead.
    pub fn publish(&self, output: &Path, ordered_rels: &[&str]) -> PackResult<Option<u64>> {
        let Some(front) = self.in_place_front else {
            return Ok(None);
        };
        let wasted = {
            let entries = self.entries.lock().expect("entries mutex poisoned");
            let selected = select_entries(&entries, ordered_rels)?;
            let chunks = || selected.iter().flat_map(|entry| &entry.chunks);
            let needed =
                archive_front_size_counts(selected.len() as u64, chunks().count() as u64, &self.encoder.opts)?;
            let used = needed + chunks().map(|chunk| chunk.stored_len).sum::<u64>();
            let len = self.spill.lock().expect("spill mutex poisoned").len;
            let wasted = len.saturating_sub(used);
            if needed > front || wasted > used / 10 {
                return Ok(None);
            }
            wasted
        };
        self.seal(ordered_rels)?;
        let mut spill = self.spill.lock().expect("spill mutex poisoned");
        // Programs that refuse to share a file open for writing can read the archive from here on.
        spill.file = File::open(&self.spill_path).map_err(io_at("archive reopen", &self.spill_path))?;
        fs::rename(&self.spill_path, output)
            .map_err(|e| format!("archive rename to {}: {e}", output.display()))?;
        Ok(Some(wasted))
    }
}

fn select_entries<'a>(
    entries: &'a HashMap<String, SpillEntry>,
    ordered_rels: &[&str],
) -> PackResult<Vec<&'a SpillEntry>> {
    let mut selected: Vec<&SpillEntry> = Vec::with_capacity(ordered_rels.len());
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(ordered_rels.len());
    for rel in ordered_rels {
        let rel_lower = normalize_archive_entry_path(rel)?.to_ascii_lowercase();
        if !seen.insert(rel_lower.clone()) {
            return Err(format!("duplicate archive path in finalize: {rel}"));
        }
        let entry = entries
            .get(&rel_lower)
            .ok_or_else(|| format!("finalize: rel path was never added: {rel}"))?;
        selected.push(entry);
    }
    selected.sort_by(|a, b| a.rel_backslash.cmp(&b.rel_backslash));
    Ok(selected)
}

impl EntryEncoder {
    fn new(kind: Fo4WriterKind, version: fo4::Version, settings: CompressionSettings) -> Self {
        let opts = PackOptions {
            version,
            format: match kind {
                Fo4WriterKind::Gnrl => fo4::Format::GNRL,
                Fo4WriterKind::Dx10 => fo4::Format::DX10,
            },
            compression_format: fo4::CompressionFormat::Zip,
            compress: settings.compress,
            compression_level: settings.compression_level,
            // "fo4dds" hardwires force_compress (pack.rs parse_pack_kind).
            force_compress: kind == Fo4WriterKind::Dx10,
            xbox_profile: false,
        };
        Self { kind, opts }
    }

    fn from_options(opts: PackOptions) -> Self {
        let kind = match opts.format {
            fo4::Format::DX10 => Fo4WriterKind::Dx10,
            _ => Fo4WriterKind::Gnrl,
        };
        Self { kind, opts }
    }

    /// Zip GNRL streams through zlib per chunk; Zip DX10 (non-Xbox) plans mip chunks from the DDS
    /// header. Everything else (LZ4, Xbox) goes through the generic `fo4::File` encoder.
    fn uses_fast_path(&self) -> bool {
        self.opts.compression_format == fo4::CompressionFormat::Zip
            && (self.kind == Fo4WriterKind::Gnrl || !self.opts.xbox_profile)
    }

    fn prepare_bytes(&self, rel: &str, bytes: &[u8]) -> PackResult<PreparedEntry> {
        let rel_slash = normalize_archive_entry_path(rel)?;
        let rel_lower = rel_slash.to_ascii_lowercase();
        let rel_backslash = rel_slash.replace('/', "\\");

        if self.kind == Fo4WriterKind::Dx10 && !rel_lower.ends_with(".dds") {
            return Err(format!(
                "DX10 archives can only contain DDS files: {rel_slash}"
            ));
        }

        let (header, chunk_plans, payload) = match self.kind {
            _ if !self.uses_fast_path() => self.build_fallback_from_bytes(&rel_lower, bytes)?,
            Fo4WriterKind::Gnrl => self.build_gnrl_from_bytes(&rel_lower, bytes)?,
            Fo4WriterKind::Dx10 => self
                .build_dx10_from_bytes(bytes)
                .or_else(|_| self.build_fallback_from_bytes(&rel_lower, bytes))?,
        };

        Ok(PreparedEntry {
            rel_lower,
            rel_backslash,
            header,
            chunks: chunk_plans,
            payload,
        })
    }

    fn prepare_file(
        &self,
        entry: &FileEntry,
        source_len: u64,
        stats: &mut PrepareStats,
    ) -> PackResult<(fo4::FileHeader, Vec<ChunkPlan>, Vec<u8>)> {
        let started = Instant::now();
        let rel_lower = &entry.rel_slash_lower;
        if self.kind == Fo4WriterKind::Dx10 && !rel_lower.ends_with(".dds") {
            return Err(format!(
                "DX10 archives can only contain DDS files: {}",
                entry.rel_slash
            ));
        }
        let opening = Instant::now();
        let mut source = open_source_file(&entry.full_path).map_err(|e| e.to_string())?;
        stats.open_elapsed = opening.elapsed();
        let prepared = if self.kind == Fo4WriterKind::Gnrl && self.uses_fast_path() {
            let ranges = plan_gnrl_chunks_for_size(source_len)?;
            let prepared = self.build_gnrl_from_reader(rel_lower, &mut source, &ranges, stats)?;
            let closing = Instant::now();
            drop(source);
            stats.close_elapsed = closing.elapsed();
            prepared
        } else {
            let read_started = Instant::now();
            let bytes = read_source_file(&mut source, source_len)?;
            stats.source_read_elapsed += read_started.elapsed();
            let closing = Instant::now();
            drop(source);
            stats.close_elapsed = closing.elapsed();
            let compression_started = Instant::now();
            let prepared = if self.uses_fast_path() {
                self.build_dx10_from_bytes(&bytes)
            } else {
                self.build_fallback_from_bytes(rel_lower, &bytes)
            };
            stats.compression_elapsed += compression_started.elapsed();
            match prepared {
                Ok(prepared) => prepared,
                Err(err) if !self.uses_fast_path() => return Err(err),
                Err(_) => {
                    let fallback_started = Instant::now();
                    let prepared = self.build_fallback_from_bytes(rel_lower, &bytes)?;
                    stats.fallback_elapsed += fallback_started.elapsed();
                    stats.fallback = true;
                    prepared
                }
            }
        };
        stats.elapsed = started.elapsed() + stats.metadata_elapsed;
        Ok(prepared)
    }

    fn build_gnrl_from_bytes(
        &self,
        rel_slash_lower: &str,
        bytes: &[u8],
    ) -> PackResult<(fo4::FileHeader, Vec<ChunkPlan>, Vec<u8>)> {
        let ranges = plan_gnrl_chunks_for_size(bytes.len() as u64)?;
        let allow_compression = allows_compression_for_path(rel_slash_lower);
        let should_compress = self.opts.force_compress || (self.opts.compress && allow_compression);
        let mut plans = Vec::with_capacity(ranges.len());
        let mut payload = Vec::new();

        for range in ranges {
            let slice = &bytes[range.start as usize..range.end as usize];
            let unpacked_len: u32 = (range.end - range.start)
                .try_into()
                .map_err(|_| "GNRL chunk size exceeds u32".to_string())?;

            if should_compress {
                let mut compressed = Vec::new();
                stream_zlib_payload(slice, &mut compressed, &self.opts)?;
                if compressed.len() as u64 <= u64::from(u32::MAX)
                    && should_keep_compressed(
                        slice.len(),
                        compressed.len(),
                        self.opts.force_compress,
                    )
                {
                    plans.push(ChunkPlan {
                        stored_len: compressed.len() as u64,
                        packed_len: compressed.len() as u32,
                        unpacked_len,
                        mips: None,
                    });
                    payload.extend_from_slice(&compressed);
                    continue;
                }
            }

            plans.push(ChunkPlan {
                stored_len: slice.len() as u64,
                packed_len: 0,
                unpacked_len,
                mips: None,
            });
            payload.extend_from_slice(slice);
        }

        Ok((fo4::FileHeader::GNRL, plans, payload))
    }

    fn build_gnrl_from_reader(
        &self,
        rel_slash_lower: &str,
        source: &mut (impl Read + Seek),
        ranges: &[Range<u64>],
        stats: &mut PrepareStats,
    ) -> PackResult<(fo4::FileHeader, Vec<ChunkPlan>, Vec<u8>)> {
        let allow_compression = allows_compression_for_path(rel_slash_lower);
        let should_compress = self.opts.force_compress || (self.opts.compress && allow_compression);
        let mut plans = Vec::with_capacity(ranges.len());
        let mut payload = Vec::new();

        for (index, range) in ranges.iter().enumerate() {
            let range_len = range.end - range.start;
            // Reading one extra byte on the last chunk also detects growth after inventory.
            let read_limit = range_len + u64::from(index + 1 == ranges.len());
            let unpacked_len: u32 = range_len
                .try_into()
                .map_err(|_| "GNRL chunk size exceeds u32".to_string())?;
            let payload_start = payload.len();
            if should_compress {
                let mut chunk = source.by_ref().take(read_limit);
                let compressed_len =
                    stream_zlib_payload_timed(&mut chunk, &mut payload, &self.opts, stats)?;
                if read_limit - chunk.limit() != range_len {
                    return Err("source size changed during packing".to_string());
                }
                if compressed_len <= u64::from(u32::MAX)
                    && should_keep_compressed(
                        range_len as usize,
                        compressed_len as usize,
                        self.opts.force_compress,
                    )
                {
                    plans.push(ChunkPlan {
                        stored_len: compressed_len,
                        packed_len: compressed_len as u32,
                        unpacked_len,
                        mips: None,
                    });
                    continue;
                }
                payload.truncate(payload_start);
                source
                    .seek(SeekFrom::Start(range.start))
                    .map_err(|e| e.to_string())?;
            }

            let copied = copy_payload_timed(source.by_ref().take(read_limit), &mut payload, stats)?;
            if copied != range_len {
                return Err("source size changed during packing".to_string());
            }
            plans.push(ChunkPlan {
                stored_len: copied,
                packed_len: 0,
                unpacked_len,
                mips: None,
            });
        }
        Ok((fo4::FileHeader::GNRL, plans, payload))
    }

    fn build_dx10_from_bytes(
        &self,
        bytes: &[u8],
    ) -> PackResult<(fo4::FileHeader, Vec<ChunkPlan>, Vec<u8>)> {
        let (metadata, header_len) = dds_metadata(bytes)?;
        let (header, ranges) = plan_dx10_ranges(&metadata, header_len, bytes.len() as u64)?;
        let mut plans = Vec::with_capacity(ranges.len());
        let mut payload = Vec::new();

        for range in ranges {
            let slice = &bytes[range.bytes.start as usize..range.bytes.end as usize];
            let before = payload.len();
            compress_zlib_payload(slice, &mut payload, self.opts.compression_level)?;
            let compressed_len = payload.len() - before;
            let packed_len: u32 = compressed_len
                .try_into()
                .map_err(|_| "compressed DX10 chunk size exceeds u32".to_string())?;
            let unpacked_len: u32 = (range.bytes.end - range.bytes.start)
                .try_into()
                .map_err(|_| "DX10 chunk size exceeds u32".to_string())?;
            plans.push(ChunkPlan {
                stored_len: compressed_len as u64,
                packed_len,
                unpacked_len,
                mips: Some(range.mips),
            });
        }

        Ok((fo4::FileHeader::DX10(header), plans, payload))
    }

    fn build_fallback_from_bytes(
        &self,
        rel_slash_lower: &str,
        bytes: &[u8],
    ) -> PackResult<(fo4::FileHeader, Vec<ChunkPlan>, Vec<u8>)> {
        let compression_level = fo4_compression_level(&self.opts);
        let read_options = fo4::FileReadOptions::builder()
            .format(self.opts.format)
            .compression_format(self.opts.compression_format)
            .compression_level(compression_level)
            .compression_result(CompressionResult::Decompressed)
            .build();
        let chunk_options = fo4::ChunkCompressionOptions::builder()
            .compression_format(self.opts.compression_format)
            .compression_level(compression_level)
            .build();
        let source_file =
            fo4::File::read(Borrowed(bytes), &read_options).map_err(|err| err.to_string())?;
        let allow_compression = allows_compression_for_path(rel_slash_lower);
        let mut plans = Vec::with_capacity(source_file.len());
        let mut payload = Vec::new();

        for chunk in &source_file {
            let mips = chunk
                .mips
                .as_ref()
                .map(|mips| *mips.start()..mips.end().saturating_add(1));
            if self.opts.force_compress || (self.opts.compress && allow_compression) {
                let compressed = chunk
                    .compress(&chunk_options)
                    .map_err(|err| err.to_string())?;
                if should_keep_compressed(chunk.len(), compressed.len(), self.opts.force_compress) {
                    plans.push(ChunkPlan {
                        stored_len: compressed.len() as u64,
                        packed_len: compressed
                            .len()
                            .try_into()
                            .map_err(|_| "compressed chunk size exceeds u32".to_string())?,
                        unpacked_len: chunk
                            .len()
                            .try_into()
                            .map_err(|_| "chunk size exceeds u32".to_string())?,
                        mips,
                    });
                    payload.extend_from_slice(compressed.as_bytes());
                    continue;
                }
            }

            plans.push(ChunkPlan {
                stored_len: chunk.len() as u64,
                packed_len: 0,
                unpacked_len: chunk
                    .len()
                    .try_into()
                    .map_err(|_| "chunk size exceeds u32".to_string())?,
                mips,
            });
            payload.extend_from_slice(chunk.as_bytes());
        }

        let header = source_file.header.clone();
        Ok((header, plans, payload))
    }
}

pub(crate) fn pack_fo4_direct(
    entries: &[FileEntry],
    output_path: &Path,
    opts: PackOptions,
) -> PackResult<DirectPackStats> {
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(io_at("output dir", parent))?;
        }
    }

    let encoder = EntryEncoder::from_options(opts);
    let holds_whole_source = !encoder.uses_fast_path() || encoder.kind == Fo4WriterKind::Dx10;
    let reserved_chunk_count = entries
        .len()
        .checked_mul(4)
        .ok_or_else(|| "BA2 reserved chunk count overflowed usize".to_string())?;
    let payload_start = archive_front_size_counts(
        entries.len() as u64,
        reserved_chunk_count as u64,
        &encoder.opts,
    )?;
    let file = File::create(output_path).map_err(io_at("output create", output_path))?;
    file.set_len(payload_start)
        .map_err(io_at("output reserve", output_path))?;

    let memory_budget_bytes = direct_pack_memory_budget(crate::worker_pool::current_worker_count());
    let memory_budget = MemoryBudget::new(memory_budget_bytes as u64);

    // Sequential appends keep NTFS from zero-filling gaps; buffering avoids one synchronous WriteFile per DDS payload.
    let (mut direct_entries, next_offset, mut file, mut stats) = std::thread::scope(
        |scope| -> PackResult<(Vec<DirectEntry>, u64, BufWriter<File>, DirectPackStats)> {
            let (tx, rx) = std::sync::mpsc::channel::<QueuedDirectEntry<'_>>();
            let writer = scope.spawn(
                move || -> PackResult<(Vec<DirectEntry>, u64, BufWriter<File>, DirectPackStats)> {
                    let mut writer = BufWriter::with_capacity(DIRECT_PACK_WRITE_BUFFER, file);
                    writer
                        .seek(SeekFrom::Start(payload_start))
                        .map_err(|e| format!("output seek: {e}"))?;
                    let mut next_offset = payload_start;
                    let mut written_entries = Vec::with_capacity(entries.len());
                    let mut payload_bytes = 0u64;
                    let mut payload_write_calls = 0usize;
                    let mut writer_write_elapsed = Duration::ZERO;
                    let mut writer_idle_elapsed = Duration::ZERO;
                    let mut prepare_worker_elapsed = Duration::ZERO;
                    let mut open_worker_elapsed = Duration::ZERO;
                    let mut metadata_worker_elapsed = Duration::ZERO;
                    let mut close_worker_elapsed = Duration::ZERO;
                    let mut source_read_worker_elapsed = Duration::ZERO;
                    let mut compression_worker_elapsed = Duration::ZERO;
                    let mut fallback_worker_elapsed = Duration::ZERO;
                    let mut prepared_chunk_count = 0usize;
                    let mut fallback_file_count = 0usize;
                    loop {
                        let idle_started = Instant::now();
                        let item = match rx.recv() {
                            Ok(item) => item,
                            Err(_) => {
                                writer_idle_elapsed += idle_started.elapsed();
                                break;
                            }
                        };
                        writer_idle_elapsed += idle_started.elapsed();
                        prepare_worker_elapsed += item.prepare_stats.elapsed;
                        open_worker_elapsed += item.prepare_stats.open_elapsed;
                        metadata_worker_elapsed += item.prepare_stats.metadata_elapsed;
                        close_worker_elapsed += item.prepare_stats.close_elapsed;
                        source_read_worker_elapsed += item.prepare_stats.source_read_elapsed;
                        compression_worker_elapsed += item.prepare_stats.compression_elapsed;
                        fallback_worker_elapsed += item.prepare_stats.fallback_elapsed;
                        prepared_chunk_count = prepared_chunk_count
                            .checked_add(item.chunk_plans.len())
                            .ok_or_else(|| {
                                "BA2 prepared chunk count overflowed usize".to_string()
                            })?;
                        fallback_file_count += usize::from(item.prepare_stats.fallback);
                        let write_started = Instant::now();
                        writer
                            .write_all(&item.payload)
                            .map_err(io_at("archive payload write", output_path))?;
                        writer_write_elapsed += write_started.elapsed();
                        payload_bytes = payload_bytes
                            .checked_add(item.payload.len() as u64)
                            .ok_or_else(|| "BA2 payload byte count overflowed u64".to_string())?;
                        payload_write_calls += 1;
                        let mut chunks = Vec::with_capacity(item.chunk_plans.len());
                        for chunk in item.chunk_plans {
                            chunks.push(StreamedChunk {
                                payload_offset: next_offset,
                                packed_len: chunk.packed_len,
                                unpacked_len: chunk.unpacked_len,
                                mips: chunk.mips,
                            });
                            next_offset = next_offset
                                .checked_add(chunk.stored_len)
                                .ok_or_else(|| "BA2 payload offsets overflowed u64".to_string())?;
                        }
                        written_entries.push(DirectEntry {
                            source_index: item.source_index,
                            header: item.header,
                            chunks,
                        });
                    }
                    let flush_started = Instant::now();
                    writer
                        .flush()
                        .map_err(io_at("archive payload flush", output_path))?;
                    let writer_flush_secs = flush_started.elapsed().as_secs_f64();
                    Ok((
                        written_entries,
                        next_offset,
                        writer,
                        DirectPackStats {
                            payload_bytes,
                            payload_write_calls,
                            writer_write_secs: writer_write_elapsed.as_secs_f64(),
                            writer_flush_secs,
                            writer_idle_secs: writer_idle_elapsed.as_secs_f64(),
                            prepare_worker_secs: prepare_worker_elapsed.as_secs_f64(),
                            source_open_worker_secs: open_worker_elapsed.as_secs_f64(),
                            source_metadata_worker_secs: metadata_worker_elapsed.as_secs_f64(),
                            source_close_worker_secs: close_worker_elapsed.as_secs_f64(),
                            source_read_worker_secs: source_read_worker_elapsed.as_secs_f64(),
                            compression_worker_secs: compression_worker_elapsed.as_secs_f64(),
                            fallback_worker_secs: fallback_worker_elapsed.as_secs_f64(),
                            prepared_chunk_count,
                            fallback_file_count,
                            ..DirectPackStats::default()
                        },
                    ))
                },
            );

            let pack_result = crate::worker_pool::install(None, || {
                entries
                    .par_iter()
                    .enumerate()
                    .try_for_each(|(source_index, entry)| -> PackResult<()> {
                        let mut prepare_stats = PrepareStats::default();
                        let source_len = match entry.source_size {
                            Some(source_size) => source_size,
                            None => {
                                let started = Instant::now();
                                let size = entry
                                    .full_path
                                    .metadata()
                                    .map_err(|e| format!("stat {}: {e}", entry.full_path.display()))?
                                    .len();
                                prepare_stats.metadata_elapsed = started.elapsed();
                                size
                            }
                        };
                        let source_memory = usize::try_from(source_len).unwrap_or(usize::MAX);
                        let requested_memory = if holds_whole_source {
                            source_memory.saturating_mul(2)
                        } else {
                            source_memory
                                .saturating_add((source_len / 8).try_into().unwrap_or(usize::MAX))
                        }
                        .saturating_add(1024 * 1024);
                        let memory_guard = memory_budget.acquire(requested_memory as u64);
                        let (header, chunk_plans, payload) = encoder
                            .prepare_file(entry, source_len, &mut prepare_stats)
                            .map_err(|e| format!("read {}: {e}", entry.full_path.display()))?;
                        tx.send(QueuedDirectEntry {
                            source_index,
                            header,
                            chunk_plans,
                            payload,
                            prepare_stats,
                            _memory_guard: memory_guard,
                        })
                        .map_err(|_| "archive payload writer stopped".to_string())
                    })
            })
            .map_err(|error| format!("rayon pool error: {error}"))?;
            drop(tx);
            let writer_result = writer
                .join()
                .map_err(|_| "archive payload writer panicked".to_string())?;
            match (pack_result, writer_result) {
                (_, Err(err)) => Err(err),
                (Err(err), _) => Err(err),
                (Ok(()), Ok(written)) => Ok(written),
            }
        },
    )?;
    let budget_stats = memory_budget.stats();
    stats.memory_budget_bytes = memory_budget_bytes;
    stats.peak_in_flight_bytes = usize::try_from(budget_stats.peak_in_flight).unwrap_or(usize::MAX);
    stats.throttle_wait_secs = budget_stats.waited.as_secs_f64();
    stats.throttle_wait_count = usize::try_from(budget_stats.waits).unwrap_or(usize::MAX);

    if entries.windows(2).all(|pair| pair[0].rel_backslash < pair[1].rel_backslash) {
        direct_entries.sort_unstable_by_key(|entry| entry.source_index);
    } else {
        // A manifest can change input order and spelling; the BA2 tables use the final spelling.
        direct_entries.sort_by_key(|entry| &entries[entry.source_index].rel_backslash);
    }
    let string_table_offset = next_offset;

    let actual_chunk_count: u64 = direct_entries
        .iter()
        .map(|entry| entry.chunks.len() as u64)
        .sum();
    let actual_front = archive_front_size_counts(
        direct_entries.len() as u64,
        actual_chunk_count,
        &encoder.opts,
    )?;
    if actual_front > payload_start {
        return Err(format!(
            "BA2 front matter ({actual_front} bytes, {actual_chunk_count} chunks) exceeds the \
             reserved region ({payload_start} bytes, {reserved_chunk_count} chunk slots); \
             refusing to overwrite payload"
        ));
    }

    file.seek(SeekFrom::Start(string_table_offset))
        .map_err(|e| format!("string table seek: {e}"))?;
    for entry in &direct_entries {
        write_wstring(&mut file, entries[entry.source_index].rel_backslash.as_bytes())?;
    }

    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("header seek: {e}"))?;
    write_header(
        &mut file,
        &encoder.opts,
        direct_entries.len(),
        string_table_offset,
    )?;
    let mut hash_path = bstr::BString::default();
    for entry in &direct_entries {
        hash_path.clear();
        hash_path.extend_from_slice(entries[entry.source_index].rel_backslash.as_bytes());
        let hash = fo4::hash_file_in_place(&mut hash_path);
        write_file_record_parts(
            &mut file,
            &hash,
            &entry.header,
            &entry.chunks,
            &encoder.opts,
        )?;
    }
    file.flush().map_err(io_at("output flush", output_path))?;
    Ok(stats)
}

struct ChunkPlan {
    stored_len: u64,
    packed_len: u32,
    unpacked_len: u32,
    mips: Option<Range<u16>>,
}

struct PayloadCopy {
    spill_offset: u64,
    stored_len: u64,
    record_index: usize,
    chunk_index: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{PackEntrySpec, pack_archive_entries};
    use crate::archive_api::{extract_one_impl, list_archive_files};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "bsarchive-incremental-{tag}-{}-{nanos}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("failed to create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// (abs path, archive rel path) fixtures: tiny text + 2 MB pseudo-random
    /// blob + an empty file + a sound file (compression-forbidden path).
    fn build_gnrl_fixture_tree(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut blob = vec![0u8; 2 * 1024 * 1024];
        let mut state = 0x1234_5678_u32;
        for b in blob.iter_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *b = (state >> 24) as u8;
        }
        let files = vec![
            ("Misc/readme.txt", b"hello ba2 world".to_vec()),
            ("Meshes/Generated/a.nif", blob),
            ("Misc/empty.bin", Vec::new()),
            ("Sound/fx/s.xwm", vec![b'S'; 4096]),
        ];
        let mut out = Vec::new();
        for (rel, bytes) in files {
            let abs = dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(&abs, &bytes).unwrap();
            out.push((abs, rel.to_string()));
        }
        out
    }

    fn oneshot_pack(files: &[(PathBuf, String)], output: &Path, archive_type: &str) {
        let specs: Vec<PackEntrySpec> = files
            .iter()
            .map(|(abs, rel)| PackEntrySpec {
                source_path: abs.clone(),
                archive_path: rel.clone(),
                source_size: fs::metadata(abs).ok().map(|metadata| metadata.len()),
            })
            .collect();
        pack_archive_entries(&specs, output, archive_type, true, 9, false, None, None)
            .expect("one-shot pack");
    }

    fn assert_archives_equivalent(oneshot: &Path, incr: &Path, files: &[(PathBuf, String)]) {
        assert_eq!(
            list_archive_files(oneshot).unwrap(),
            list_archive_files(incr).unwrap()
        );
        for (_, rel) in files {
            assert_eq!(
                extract_one_impl(oneshot, rel).unwrap(),
                extract_one_impl(incr, rel).unwrap(),
                "extracted bytes differ for {rel}"
            );
        }
    }

    #[test]
    fn direct_gnrl_seeks_only_to_reread_a_rejected_chunk() {
        struct Source {
            data: io::Cursor<Vec<u8>>,
            seeks: Vec<u64>,
        }
        impl Read for Source {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.data.read(buf)
            }
        }
        impl Seek for Source {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                let pos = self.data.seek(pos)?;
                self.seeks.push(pos);
                Ok(pos)
            }
        }

        let mut bytes = vec![42; 8192];
        bytes[4096..4100].copy_from_slice(b"keep");
        let mut source = Source {
            data: io::Cursor::new(bytes),
            seeks: Vec::new(),
        };
        let encoder = EntryEncoder::new(Fo4WriterKind::Gnrl, fo4::Version::v1, CompressionSettings::default());
        let ranges = [0..4096, 4096..4100, 4100..8192];
        let (_, plans, payload) = encoder
            .build_gnrl_from_reader("meshes/object.nif", &mut source, &ranges, &mut PrepareStats::default())
            .unwrap();
        assert_eq!(source.seeks, [4096]);
        assert!(plans[0].packed_len > 0 && plans[2].packed_len > 0);
        assert_eq!(plans[1].packed_len, 0);
        let middle = plans[0].stored_len as usize;
        assert_eq!(&payload[middle..middle + 4], b"keep");
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(&payload[..middle]).read_to_end(&mut decoded).unwrap();
        decoded.extend_from_slice(b"keep");
        flate2::read::ZlibDecoder::new(&payload[middle + 4..]).read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, *source.data.get_ref());
    }

    #[test]
    fn direct_pack_rejects_changed_source_sizes() {
        let tmp = TestDir::new("stale-size");
        let source = tmp.path().join("source");
        fs::write(&source, [7; 256]).unwrap();
        for (kind, path) in [
            ("fo4", "meshes/chunk.nif"),
            ("fo4", "sound/chunk.xwm"),
            ("fo4dds", "textures/chunk.dds"),
        ] {
            for expected in [255, 257] {
                let specs = [PackEntrySpec {
                    source_path: source.clone(),
                    archive_path: path.into(),
                    source_size: Some(expected),
                }];
                let error = pack_archive_entries(&specs, &tmp.path().join("out.ba2"), kind, true, 6, false, None, Some(1))
                    .unwrap_err();
                assert!(error.contains("source size changed"), "{kind} {expected}: {error}");
                assert!(error.contains(source.to_str().unwrap()), "{error}");
            }
        }
    }

    #[test]
    fn incremental_gnrl_archive_matches_oneshot_pack() {
        let tmp = TestDir::new("gnrl");
        let files = build_gnrl_fixture_tree(tmp.path());

        let oneshot = tmp.path().join("oneshot.ba2");
        oneshot_pack(&files, &oneshot, "fo4");

        let w = IncrementalFo4Writer::new(
            tmp.path().join("spill.bin"),
            Fo4WriterKind::Gnrl,
            CompressionSettings::default(),
        )
        .unwrap();
        // Arrival order is the reverse of the final order: add() must be order-free.
        for (abs, rel) in files.iter().rev() {
            assert!(w.add_file(rel, abs).unwrap());
        }
        assert!(!w.add_file(&files[0].1, &files[0].0).unwrap());
        assert_eq!(w.entry_count(), files.len());

        let incr = tmp.path().join("incr.ba2");
        let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
        w.finalize(&incr, &order).unwrap();

        assert_archives_equivalent(&oneshot, &incr, &files);
    }

    #[test]
    fn lz4_frame_archives_match_the_oneshot_pack() {
        let dds = PathBuf::from("data/fo4_dds_test/Fence006_1K_Roughness.dds");
        for (kind, archive_type) in [(Fo4WriterKind::Gnrl, "fo4ogfasterarchives"), (Fo4WriterKind::Dx10, "fo4ogfasterarchivesdds")] {
            let tmp = TestDir::new("lz4-frames");
            let files = if archive_type.ends_with("dds") {
                vec![(dds.clone(), "Textures/Fence006_1K_Roughness.dds".to_string())]
            } else {
                let text = tmp.path().join("text.txt");
                fs::write(&text, b"hello ba2 world ".repeat(20_000)).unwrap();
                vec![(text, "Misc/text.txt".to_string())]
            };
            let oneshot = tmp.path().join("oneshot.ba2");
            oneshot_pack(&files, &oneshot, archive_type);
            let w = IncrementalFo4Writer::new(tmp.path().join("spill.bin"), kind, CompressionSettings::default())
                .unwrap()
                .with_lz4_frames();
            for (abs, rel) in &files {
                assert!(w.add_file(rel, abs).unwrap());
            }
            let incr = tmp.path().join("incr.ba2");
            let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
            w.finalize(&incr, &order).unwrap();

            assert_archives_equivalent(&oneshot, &incr, &files);
            assert!(fs::read(&incr).unwrap().windows(4).any(|w| w == [0x04, 0x22, 0x4D, 0x18]), "{archive_type}");
        }
    }

    #[test]
    fn a_replacing_chunk_is_bounded_by_bytes_and_takes_at_least_one_file() {
        let tmp = TestDir::new("chunk-bytes");
        let paths: Vec<PathBuf> = [100u64, 100, 100, 300, 1]
            .iter()
            .enumerate()
            .map(|(index, mib)| {
                let path = tmp.path().join(index.to_string());
                fs::File::create(&path).unwrap().set_len(mib << 20).unwrap();
                path
            })
            .collect();
        let files: Vec<(&str, &Path)> = paths.iter().map(|path| ("x", path.as_path())).collect();
        assert_eq!([0, 2, 3, 4].map(|from| replacing_chunk_len(&files[from..])), [2, 1, 1, 1]);
        assert_eq!(replacing_chunk_len(&vec![files[4]; 300]), 256);
    }

    #[test]
    fn batched_replacing_adds_match_serial_spill_bytes() {
        let tmp = TestDir::new("batch-replace");
        let files = build_gnrl_fixture_tree(tmp.path());
        let adds: Vec<(&str, &Path)> = files
            .iter()
            .chain(std::iter::once(&files[0]))
            .map(|(abs, rel)| (rel.as_str(), abs.as_path()))
            .collect();
        let writer = |name: &str| {
            IncrementalFo4Writer::new(tmp.path().join(name), Fo4WriterKind::Gnrl, CompressionSettings::default()).unwrap()
        };
        let serial = writer("serial.bin");
        let serial_added: Vec<bool> =
            adds.iter().map(|(rel, abs)| serial.add_file_replacing(rel, abs).unwrap()).collect();
        let batched = writer("batched.bin");
        assert_eq!(batched.add_files_replacing(&adds).unwrap(), serial_added);
        let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
        serial.finalize(&tmp.path().join("serial.ba2"), &order).unwrap();
        batched.finalize(&tmp.path().join("batched.ba2"), &order).unwrap();
        assert_eq!(fs::read(tmp.path().join("serial.bin")).unwrap(), fs::read(tmp.path().join("batched.bin")).unwrap());
        assert_eq!(fs::read(tmp.path().join("serial.ba2")).unwrap(), fs::read(tmp.path().join("batched.ba2")).unwrap());
    }

    #[test]
    fn incremental_dx10_archive_matches_oneshot_pack() {
        let fixture = Path::new("data/fo4_dds_test/Fence006_1K_Roughness.dds");
        assert!(
            fixture.is_file(),
            "missing DDS fixture: {}",
            fixture.display()
        );
        let tmp = TestDir::new("dx10");
        let abs = tmp.path().join("Fence006_1K_Roughness.dds");
        fs::copy(fixture, &abs).unwrap();
        let files = vec![(abs, "Textures/Fence006_1K_Roughness.dds".to_string())];

        let oneshot = tmp.path().join("oneshot.ba2");
        oneshot_pack(&files, &oneshot, "fo4dds");

        let w = IncrementalFo4Writer::new(
            tmp.path().join("spill.bin"),
            Fo4WriterKind::Dx10,
            CompressionSettings::default(),
        )
        .unwrap();
        for (abs, rel) in &files {
            assert!(w.add_file(rel, abs).unwrap());
        }
        let incr = tmp.path().join("incr.ba2");
        let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
        w.finalize(&incr, &order).unwrap();

        assert_archives_equivalent(&oneshot, &incr, &files);
    }

    #[test]
    fn in_place_archive_matches_oneshot_after_reseal_and_replace() {
        let tmp = TestDir::new("inplace");
        let files = build_gnrl_fixture_tree(tmp.path());
        let archive = tmp.path().join("inplace.ba2");
        let w = IncrementalFo4Writer::new_in_place(
            archive.clone(),
            Fo4WriterKind::Gnrl,
            CompressionSettings::default(),
            16,
            fo4::Version::v1,
        )
        .unwrap();
        let (first, rest) = files.split_at(2);
        for (abs, rel) in first {
            assert!(w.add_file(rel, abs).unwrap());
        }
        let first_order: Vec<&str> = first.iter().map(|(_, rel)| rel.as_str()).collect();
        w.seal(&first_order).unwrap();
        let oneshot_first = tmp.path().join("oneshot_first.ba2");
        oneshot_pack(first, &oneshot_first, "fo4");
        assert_archives_equivalent(&oneshot_first, &archive, first);

        // A later loose write of an already-sealed path must win.
        fs::write(&first[0].0, b"rewritten after seal").unwrap();
        assert!(w.add_file_replacing(&first[0].1, &first[0].0).unwrap());
        for (abs, rel) in rest {
            assert!(w.add_file(rel, abs).unwrap());
        }
        let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
        w.seal(&order).unwrap();
        let oneshot = tmp.path().join("oneshot.ba2");
        oneshot_pack(&files, &oneshot, "fo4");
        assert_archives_equivalent(&oneshot, &archive, &files);
        assert_eq!(&fs::read(&archive).unwrap()[4..8], &1u32.to_le_bytes(), "OG header version");
    }

    #[test]
    fn stored_members_copy_into_a_new_archive_unchanged() {
        let tmp = TestDir::new("storedcopy");
        let dds = tmp.path().join("Fence006_1K_Roughness.dds");
        fs::copy("data/fo4_dds_test/Fence006_1K_Roughness.dds", &dds).unwrap();
        let cases = [
            (Fo4WriterKind::Gnrl, build_gnrl_fixture_tree(tmp.path())),
            (Fo4WriterKind::Dx10, vec![(dds, "Textures/Fence006_1K_Roughness.dds".to_string())]),
        ];
        for (kind, files) in cases {
            let pack = |name: &str| IncrementalFo4Writer::new_in_place(tmp.path().join(name), kind, CompressionSettings::for_writer_kind(kind), 8, fo4::Version::v1).unwrap();
            let rels: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
            let source = pack("source.ba2");
            for (abs, rel) in &files {
                source.add_file(rel, abs).unwrap();
            }
            source.seal(&rels).unwrap();
            drop(source);
            let (mounted, names) = crate::archive_api::MountedArchive::open(&tmp.path().join("source.ba2")).unwrap();
            let copy = pack("copy.ba2");
            for (index, (name, _)) in names.iter().enumerate() {
                let stored = mounted.read_stored(index as u32).unwrap().unwrap();
                // listed names are lowercase; the original case keeps the name tables equal
                let rel = rels.iter().find(|rel| rel.eq_ignore_ascii_case(name)).unwrap();
                copy.append_entry(copy.prepare_stored_entry(rel, stored).unwrap()).unwrap();
            }
            copy.seal(&rels).unwrap();
            drop(copy);
            assert_archives_equivalent(&tmp.path().join("source.ba2"), &tmp.path().join("copy.ba2"), &files);
            assert!(fs::read(tmp.path().join("source.ba2")).unwrap() == fs::read(tmp.path().join("copy.ba2")).unwrap(), "{kind:?}: archive bytes differ");
        }
    }

    #[test]
    fn an_archive_whose_data_never_reached_the_disk_is_reported() {
        let tmp = TestDir::new("checkarchive");
        let path = tmp.path().join("textures.ba2");
        let rel = "Textures/Fence006_1K_Roughness.dds";
        let dds = Path::new("data/fo4_dds_test/Fence006_1K_Roughness.dds");
        let kind = Fo4WriterKind::Dx10;
        let writer = IncrementalFo4Writer::new_in_place(path.clone(), kind, CompressionSettings::for_writer_kind(kind), 8, fo4::Version::v1).unwrap();
        writer.add_file(rel, dds).unwrap();
        writer.seal(&[rel]).unwrap();
        drop(writer);
        crate::archive_api::check_archive(&path).unwrap();

        let mut bytes = fs::read(&path).unwrap();
        let data = u64::from_le_bytes(bytes[48..56].try_into().unwrap()) as usize;
        let names = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        bytes[data..names].fill(0);
        fs::write(&path, &bytes).unwrap();
        let error = crate::archive_api::check_archive(&path).unwrap_err();
        assert!(error.contains("fence006_1k_roughness.dds"), "{error}");
    }

    #[test]
    fn an_archive_that_cannot_be_created_is_named() {
        let taken = tempfile::tempdir().unwrap();
        let settings = CompressionSettings::for_writer_kind(Fo4WriterKind::Gnrl);
        let error = IncrementalFo4Writer::new(taken.path().to_path_buf(), Fo4WriterKind::Gnrl, settings).err().unwrap();
        assert!(error.contains(&taken.path().display().to_string()), "{error}");
    }

    #[test]
    fn in_place_seal_rejects_front_overflow() {
        let tmp = TestDir::new("inplaceoverflow");
        let files = build_gnrl_fixture_tree(tmp.path());
        let w = IncrementalFo4Writer::new_in_place(
            tmp.path().join("inplace.ba2"),
            Fo4WriterKind::Gnrl,
            CompressionSettings::default(),
            1,
            fo4::Version::v8,
        )
        .unwrap();
        for (abs, rel) in &files {
            w.add_file(rel, abs).unwrap();
        }
        let order: Vec<&str> = files.iter().map(|(_, rel)| rel.as_str()).collect();
        let err = w.seal(&order).unwrap_err();
        assert!(err.contains("exceeds the reserved"), "{err}");
    }

    #[test]
    fn prepared_batch_has_no_visibility_and_rollback_restores_spill() {
        let tmp = TestDir::new("prepared-batch");
        let spill = tmp.path().join("spill.bin");
        let w = IncrementalFo4Writer::new(
            spill.clone(),
            Fo4WriterKind::Gnrl,
            CompressionSettings::default(),
        )
        .unwrap();
        let prepared = w
            .prepare_bytes_batch(&[
                ("Meshes/a.nif", b"a".as_slice()),
                ("Meshes/b.nif", b"b".as_slice()),
            ])
            .unwrap();
        assert_eq!(w.entry_count(), 0);
        assert_eq!(fs::metadata(&spill).unwrap().len(), 0);

        let committed = w.commit_prepared_batch(prepared).unwrap();
        assert_eq!(w.entry_count(), 2);
        assert!(fs::metadata(&spill).unwrap().len() > 0);

        w.rollback_committed_batch(committed).unwrap();
        assert_eq!(w.entry_count(), 0);
        assert_eq!(fs::metadata(&spill).unwrap().len(), 0);
    }

    #[test]
    fn finalize_subset_membership() {
        let tmp = TestDir::new("subset");
        let files = build_gnrl_fixture_tree(tmp.path());
        let w = IncrementalFo4Writer::new(
            tmp.path().join("spill.bin"),
            Fo4WriterKind::Gnrl,
            CompressionSettings::default(),
        )
        .unwrap();
        for (abs, rel) in &files {
            w.add_file(rel, abs).unwrap();
        }
        // Finalize only two of the four: one spill can feed multiple shards.
        let incr = tmp.path().join("subset.ba2");
        w.finalize(&incr, &["Misc/readme.txt", "Sound/fx/s.xwm"])
            .unwrap();
        let listed = list_archive_files(&incr).unwrap();
        assert_eq!(listed.len(), 2);

        let oneshot = tmp.path().join("subset_oneshot.ba2");
        let subset: Vec<(PathBuf, String)> = files
            .iter()
            .filter(|(_, rel)| rel == "Misc/readme.txt" || rel == "Sound/fx/s.xwm")
            .cloned()
            .collect();
        oneshot_pack(&subset, &oneshot, "fo4");
        assert_archives_equivalent(&oneshot, &incr, &subset);
    }

}
