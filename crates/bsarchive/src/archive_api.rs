use crate::{
    FileFormat, Reader as _, fo4, guess_format,
    incremental::io_at,
    pack::{self, PackEntrySpec, PackFilters},
    tes4,
};
use rayon::prelude::*;
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

#[path = "mounted_archive.rs"]
mod mounted;
pub use mounted::{MountedArchive, StoredChunk, StoredFile, check_archive};

pub struct ExtractEvent {
    pub archive: String,
    pub completed: usize,
    pub total: usize,
    pub path: String,
}

pub struct ArchiveInfo {
    pub format: &'static str,
    pub version: u32,
    pub file_count: usize,
    pub compressed: bool,
}

enum OpenArchive {
    Tes4(tes4::Archive<'static>, tes4::ArchiveOptions),
    Fo4(fo4::Archive<'static>, fo4::ArchiveOptions),
}

pub struct ArchiveReader {
    inner: OpenArchive,
}

impl ArchiveReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        Ok(Self {
            inner: open_archive(path)?,
        })
    }

    pub fn visit_files(
        &self,
        file_paths: &[String],
        mut visitor: impl FnMut(&str, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        for file_path in file_paths {
            let bytes = self.inner.extract_file(file_path)?;
            visitor(file_path, &bytes)?;
        }
        Ok(())
    }

    pub fn list_files(&self) -> Vec<String> {
        self.inner.list_files()
    }

    pub fn list_files_with_sizes(&self) -> Vec<(String, u64)> {
        self.inner.list_files_with_sizes()
    }

    pub fn format(&self) -> &'static str {
        self.inner.format_name()
    }

    pub fn read_file(&self, file_path: &str) -> Result<Vec<u8>, String> {
        self.inner.extract_file(file_path)
    }

    /// Up to `len` leading bytes; a texture answers with its DDS header alone, without decompressing.
    pub fn read_head(&self, file_path: &str, len: usize) -> Result<Vec<u8>, String> {
        match &self.inner {
            OpenArchive::Fo4(archive, _) => {
                let key: fo4::ArchiveKey = normalize_lookup(file_path).as_bytes().into();
                if let Some(header) = archive
                    .get(&key)
                    .and_then(|file| file.dds_header().ok().flatten())
                {
                    return Ok(header[..len.min(header.len())].to_vec());
                }
            }
            // BSA members are one compressed stream: inflate only the bytes asked for, not the whole member.
            OpenArchive::Tes4(archive, options) => {
                let requested = normalize_lookup(file_path);
                let file = tes4_member(archive, &requested)
                    .ok_or_else(|| format!("file not found in archive: {file_path}"))?;
                return tes4_member_head(file, *options, len);
            }
        }
        let mut bytes = self.inner.extract_file(file_path)?;
        bytes.truncate(len);
        Ok(bytes)
    }
}

/// Keyed lookup of the `normalize_lookup`ed name, then a scan for names whose stored case or separators differ.
fn tes4_member<'archive>(
    archive: &'archive tes4::Archive<'static>,
    requested: &str,
) -> Option<&'archive tes4::File<'static>> {
    let (dir, name) = requested.rsplit_once('/').unwrap_or(("", requested));
    let keyed = archive
        .get(&tes4::ArchiveKey::from(dir.replace('/', "\\").as_bytes()))
        .and_then(|directory| directory.get(&tes4::DirectoryKey::from(name.as_bytes())));
    if keyed.is_some() {
        return keyed;
    }
    for (dir_key, directory) in archive {
        for (file_key, file) in directory {
            let rel = join_tes4_path(dir_key.name().to_string(), file_key.name().to_string());
            if normalize_lookup(&rel) == requested {
                return Some(file);
            }
        }
    }
    None
}

/// Chunks' inflated lengths plus room for a DDS header. Only a capacity hint.
fn fo4_member_len(file: &fo4::File<'_>) -> usize {
    file.iter()
        .map(|chunk| chunk.decompressed_len().unwrap_or(chunk.as_bytes().len()))
        .fold(148, usize::saturating_add)
}

fn tes4_member_head(
    file: &tes4::File<'_>,
    options: tes4::ArchiveOptions,
    len: usize,
) -> Result<Vec<u8>, String> {
    if !file.is_compressed() {
        let bytes = file.as_bytes();
        return Ok(bytes[..len.min(bytes.len())].to_vec());
    }
    let reader: Box<dyn Read + '_> = if options.version() == tes4::Version::v105 {
        Box::new(lzzzz::lz4f::ReadDecompressor::new(file.as_bytes()).map_err(|e| e.to_string())?)
    } else {
        Box::new(flate2::read::ZlibDecoder::new(file.as_bytes()))
    };
    let mut bytes = Vec::with_capacity(len.min(file.decompressed_len().unwrap_or(len)));
    reader
        .take(len as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

impl OpenArchive {
    fn extract_bounded(&self, requested_path: &str, limit: usize) -> Result<Vec<u8>, String> {
        let requested = normalize_lookup(requested_path);
        let oversized = || format!("Archive member exceeds the {limit}-byte preview limit");
        match self {
            Self::Tes4(archive, options) => {
                for (dir, directory) in archive {
                    for (name, file) in directory {
                        if normalize_lookup(&join_tes4_path(
                            dir.name().to_string(),
                            name.name().to_string(),
                        )) != requested
                        {
                            continue;
                        }
                        let size = file.decompressed_len().unwrap_or(file.as_bytes().len());
                        if size > limit {
                            return Err(oversized());
                        }
                        if !file.is_compressed() {
                            return Ok(file.as_bytes().to_vec());
                        }
                        let reader: Box<dyn Read + '_> = if options.version() == tes4::Version::v105
                        {
                            Box::new(
                                lzzzz::lz4f::ReadDecompressor::new(file.as_bytes())
                                    .map_err(|e| e.to_string())?,
                            )
                        } else {
                            Box::new(flate2::read::ZlibDecoder::new(file.as_bytes()))
                        };
                        let mut bytes = Vec::new();
                        reader
                            .take(limit as u64 + 1)
                            .read_to_end(&mut bytes)
                            .map_err(|e| e.to_string())?;
                        if bytes.len() > limit {
                            return Err(oversized());
                        }
                        if bytes.len() != size {
                            return Err("Archive member decompression size mismatch".into());
                        }
                        return Ok(bytes);
                    }
                }
            }
            Self::Fo4(archive, options) => {
                for (key, file) in archive {
                    if normalize_lookup(&key.name().to_string()) != requested {
                        continue;
                    }
                    let mut size = if options.format() == fo4::Format::DX10 {
                        148usize
                    } else {
                        0
                    };
                    for chunk in file {
                        size = size.saturating_add(
                            chunk.decompressed_len().unwrap_or(chunk.as_bytes().len()),
                        );
                        if size > limit {
                            return Err(oversized());
                        }
                    }
                    let mut bytes = Vec::with_capacity(size);
                    file.write(&mut bytes, &(*options).into())
                        .map_err(|e| e.to_string())?;
                    if bytes.len() > limit {
                        return Err(oversized());
                    }
                    return Ok(bytes);
                }
            }
        }
        Err(format!("file not found in archive: {requested_path}"))
    }

    fn file_count(&self) -> usize {
        match self {
            Self::Tes4(archive, _) => archive.values().map(|dir| dir.len()).sum(),
            Self::Fo4(archive, _) => archive.len(),
        }
    }

    fn format_name(&self) -> &'static str {
        match self {
            Self::Tes4(_, _) => "tes4",
            Self::Fo4(_, options) => match options.format() {
                fo4::Format::GNRL => "fo4_gnrl",
                fo4::Format::DX10 => "fo4_dx10",
                fo4::Format::GNMF => "fo4_gnmf",
            },
        }
    }

    fn version(&self) -> u32 {
        match self {
            Self::Tes4(_, options) => options.version() as u32,
            Self::Fo4(_, options) => options.version() as u32,
        }
    }

    fn compressed(&self) -> bool {
        match self {
            Self::Tes4(_, options) => options.flags().compressed(),
            Self::Fo4(archive, _) => archive
                .values()
                .flat_map(|file| file.iter())
                .any(fo4::Chunk::is_compressed),
        }
    }

    fn list_files(&self) -> Vec<String> {
        self.list_files_with_sizes().into_iter().map(|(name, _)| name).collect()
    }

    fn list_files_with_sizes(&self) -> Vec<(String, u64)> {
        match self {
            Self::Tes4(archive, _) => archive
                .iter()
                .flat_map(|(dir_key, directory)| {
                    directory.iter().map(move |(file_key, file)| {
                        let size = file.decompressed_len().unwrap_or(file.as_bytes().len());
                        (join_tes4_path(dir_key.name().to_string(), file_key.name().to_string()), size as u64)
                    })
                })
                .collect(),
            Self::Fo4(archive, _) => archive
                .iter()
                .map(|(key, file)| {
                    let header = file.dds_header().ok().flatten().map_or(0, |header| header.len());
                    let chunks: usize =
                        file.iter().map(|c| c.decompressed_len().unwrap_or(c.as_bytes().len())).sum();
                    (normalize_lookup(&key.name().to_string()), (header + chunks) as u64)
                })
                .collect(),
        }
    }

    fn extract_file(&self, requested_path: &str) -> Result<Vec<u8>, String> {
        let requested = normalize_lookup(requested_path);
        match self {
            Self::Tes4(archive, options) => {
                let write_options: tes4::FileCompressionOptions = (*options).into();
                let file = tes4_member(archive, &requested)
                    .ok_or_else(|| format!("file not found in archive: {requested_path}"))?;
                prefetch([file.as_bytes()]);
                // Inflate straight into the result; `File::write` goes through a temporary and copies the whole member.
                if !file.is_compressed() {
                    return Ok(file.as_bytes().to_vec());
                }
                let mut bytes = Vec::new();
                file.decompress_into(&mut bytes, &write_options)
                    .map_err(|err| err.to_string())?;
                Ok(bytes)
            }
            Self::Fo4(archive, options) => {
                let write_options: fo4::FileWriteOptions = (*options).into();
                let key: fo4::ArchiveKey = requested.as_bytes().into();
                let file = match archive.get(&key) {
                    Some(file) => {
                        prefetch(file.iter().map(|chunk| chunk.as_bytes()));
                        file
                    }
                    None => archive
                        .iter()
                        .find(|(key, _)| normalize_lookup(&key.name().to_string()) == requested)
                        .map(|(_, file)| file)
                        .ok_or_else(|| format!("file not found in archive: {requested_path}"))?,
                };
                let mut bytes = Vec::with_capacity(fo4_member_len(file));
                file.write_to_vec(&mut bytes, &write_options)
                    .map_err(|err| err.to_string())?;
                Ok(bytes)
            }
        }
    }
}

/// Members are slices of a memory map, and faulting a cold one in page by page is several times
/// slower than one large read. Ask Windows to read the member's whole range up front.
#[cfg(windows)]
fn prefetch<'a>(ranges: impl IntoIterator<Item = &'a [u8]>) {
    use windows_sys::Win32::System::Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let entries: Vec<WIN32_MEMORY_RANGE_ENTRY> = ranges
        .into_iter()
        .filter(|range| !range.is_empty())
        .map(|range| WIN32_MEMORY_RANGE_ENTRY { VirtualAddress: range.as_ptr() as *mut _, NumberOfBytes: range.len() })
        .collect();
    if !entries.is_empty() {
        // A hint only: on failure the reads fault the pages in as before.
        unsafe { PrefetchVirtualMemory(GetCurrentProcess(), entries.len(), entries.as_ptr(), 0) };
    }
}

#[cfg(not(windows))]
fn prefetch<'a>(_ranges: impl IntoIterator<Item = &'a [u8]>) {}

/// Overwrites the listed members of an FO4 general BA2 with `content` in place: the archive keeps its size and every other
/// member its bytes. Names are matched like lookups. Returns how many were replaced.
pub fn replace_members_in_place(archive: &Path, members: &HashSet<String>, content: &[u8]) -> Result<usize, String> {
    use crate::{CompressableFrom, fo4::{Chunk, ChunkCompressionOptions as CompressionOptions, CompressionFormat}};
    use std::{collections::BTreeSet, io::{Seek, SeekFrom, Write}};
    const RECORD: usize = 36;
    let fail = |error: std::io::Error| format!("{}: {error}", archive.display());
    let wanted: HashSet<String> = members.iter().map(|name| normalize_lookup(name)).collect();
    let mut file = fs::OpenOptions::new().read(true).write(true).open(archive).map_err(fail)?;
    let mut header = [0u8; 24];
    file.read_exact(&mut header).map_err(fail)?;
    let u32_at = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    let u64_at = |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    if &header[..4] != b"BTDX" || &header[8..12] != b"GNRL" {
        return Err(format!("{}: not a general FO4 archive", archive.display()));
    }
    let records_at = match u32_at(&header, 4) {
        2 => 32u64,
        3 => 36,
        _ => 24,
    };
    let mut format = CompressionFormat::Zip;
    if records_at == 36 {
        let mut extra = [0u8; 12];
        file.read_exact(&mut extra).map_err(fail)?;
        if u32_at(&extra, 8) == 3 {
            format = CompressionFormat::LZ4;
        }
    }
    let mut records = vec![0u8; u32_at(&header, 12) as usize * RECORD];
    file.seek(SeekFrom::Start(records_at)).map_err(fail)?;
    file.read_exact(&mut records).map_err(fail)?;
    file.seek(SeekFrom::Start(u64_at(&header, 16))).map_err(fail)?;
    let mut names = Vec::new();
    file.read_to_end(&mut names).map_err(fail)?;

    let mut offsets = BTreeSet::new();
    let mut rest = names.as_slice();
    for record in records.chunks_exact(RECORD) {
        let name = rest
            .split_first_chunk::<2>()
            .and_then(|(len, tail)| tail.split_at_checked(u16::from_le_bytes(*len) as usize))
            .ok_or_else(|| format!("{}: its name table is cut short", archive.display()))?;
        rest = name.1;
        if wanted.contains(&normalize_lookup(&String::from_utf8_lossy(name.0))) {
            offsets.insert(u64_at(record, 16));
        }
    }
    let mut replaced = Vec::new();
    for (index, record) in records.chunks_exact(RECORD).enumerate() {
        // Identical members may share their bytes, so whatever lies at a replaced offset changes with it.
        let (offset, packed, size) = (u64_at(record, 16), u32_at(record, 24), u32_at(record, 28));
        if !offsets.contains(&offset) || size == 0 {
            continue;
        }
        let stored = if packed > 0 && content.len() > packed as usize {
            let mut head = [0u8; 4];
            file.seek(SeekFrom::Start(offset)).and_then(|_| file.read_exact(&mut head)).map_err(fail)?;
            let format = if head == [0x04, 0x22, 0x4D, 0x18] { CompressionFormat::LZ4Frame } else { format };
            let options = CompressionOptions::builder().compression_format(format).build();
            let mut bytes = Vec::new();
            Chunk::from_decompressed(content).compress_into(&mut bytes, &options).map_err(|error| error.to_string())?;
            Some(bytes)
        } else {
            None
        };
        let bytes = stored.as_deref().unwrap_or(content);
        if record[13] != 1 || bytes.len() > if packed > 0 { packed } else { size } as usize {
            return Err(format!("{}: a member is too small to be replaced in place", archive.display()));
        }
        let sizes = [stored.as_ref().map_or(0, Vec::len), content.len()].map(|len| (len as u32).to_le_bytes()).concat();
        replaced.push((records_at + (index * RECORD) as u64 + 24, sizes, offset, bytes.to_vec()));
    }
    for (sizes_at, sizes, offset, bytes) in &replaced {
        for (at, part) in [(offset, bytes), (sizes_at, sizes)] {
            file.seek(SeekFrom::Start(*at)).map_err(fail)?;
            file.write_all(part).map_err(fail)?;
        }
    }
    file.sync_all().map_err(fail)?;
    Ok(replaced.len())
}

fn open_archive(path: &Path) -> Result<OpenArchive, String> {
    let file = fs::File::open(path).map_err(io_at("open", path))?;
    open_archive_file(&file)
}

fn open_archive_file(mut file: &fs::File) -> Result<OpenArchive, String> {
    let format = guess_format(&mut file).ok_or_else(|| "unsupported archive format".to_string())?;
    match format {
        FileFormat::TES4 => {
            let (archive, options) = tes4::Archive::read(file).map_err(|err| err.to_string())?;
            Ok(OpenArchive::Tes4(archive, options))
        }
        FileFormat::FO4 => {
            let (archive, options) = fo4::Archive::read(file).map_err(|err| err.to_string())?;
            Ok(OpenArchive::Fo4(archive, options))
        }
    }
}

#[derive(Default)]
struct ExtractionBuffers {
    bytes: Vec<u8>,
    directories: HashSet<PathBuf>,
}

/// Attempts per file: antivirus or another worker writing the same path can deny a write for a few ms,
/// and aborting loses every later file in the archive.
const WRITE_ATTEMPTS: u32 = 3;

fn write_with_retries(
    out_path: &Path,
    mut write: impl FnMut() -> std::io::Result<()>,
) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        let Err(err) = write() else { return Ok(()) };
        if attempt == WRITE_ATTEMPTS {
            // A failed write has already truncated the file, and an empty .hkx/.nif reads downstream as a real asset.
            let _ = fs::remove_file(out_path);
            return Err(format!(
                "{}: {err} (after {attempt} attempts)",
                out_path.display()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20 * u64::from(attempt)));
        attempt += 1;
    }
}

/// `output_dir` with the archive member `rel` pushed one component at a time. Member names come from the
/// archive, so a `..` part or a drive (`C:`) would otherwise land outside `output_dir`, and a leading separator
/// would replace it; empty and `.` parts are dropped.
fn extracted_file_path(output_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut out_path = output_dir.to_path_buf();
    let mut has_name = false;
    for part in rel.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err(format!("unsafe archive path: {rel}")),
            part if part.contains(':') => return Err(format!("unsafe archive path: {rel}")),
            part => {
                out_path.push(part);
                has_name = true;
            }
        }
    }
    if has_name {
        Ok(out_path)
    } else {
        Err(format!("unsafe archive path: {rel}"))
    }
}

fn write_extracted_file(
    output_dir: &Path,
    rel: &str,
    buffers: &mut ExtractionBuffers,
) -> Result<(), String> {
    let out_path = extracted_file_path(output_dir, rel)?;
    if let Some(parent) = out_path.parent() {
        if !buffers.directories.contains(parent) {
            fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
            buffers.directories.insert(parent.to_owned());
        }
    }
    write_with_retries(&out_path, || fs::write(&out_path, &buffers.bytes))
}

fn report_extract_progress(
    progress: Option<&(dyn Fn(&ExtractEvent) -> bool + Sync)>,
    archive_name: &str,
    completed: usize,
    total: usize,
    rel_path: &str,
) -> Result<(), String> {
    let Some(progress) = progress else {
        return Ok(());
    };
    if completed != total && completed != 1 && completed % 1000 != 0 {
        return Ok(());
    }
    let event = ExtractEvent {
        archive: archive_name.to_owned(),
        completed,
        total,
        path: rel_path.to_owned(),
    };
    if progress(&event) {
        Ok(())
    } else {
        Err("extraction cancelled".to_string())
    }
}

fn extract_tes4_archive(
    archive: &tes4::Archive<'static>,
    options: &tes4::ArchiveOptions,
    archive_name: &str,
    output_dir: &Path,
    workers: usize,
    progress: Option<&(dyn Fn(&ExtractEvent) -> bool + Sync)>,
) -> Result<usize, String> {
    let write_options: tes4::FileCompressionOptions = (*options).into();
    let entries: Vec<(String, &tes4::File<'static>)> = archive
        .iter()
        .flat_map(|(dir_key, directory)| {
            directory.iter().map(move |(file_key, file)| {
                (
                    join_tes4_path(dir_key.name().to_string(), file_key.name().to_string()),
                    file,
                )
            })
        })
        .collect();
    let total = entries.len();
    let completed = AtomicUsize::new(0);

    let extract_entry = |buffers: &mut ExtractionBuffers,
                         (rel, file): &(String, &tes4::File<'static>)|
     -> Result<(), String> {
        buffers.bytes.clear();
        if file.is_compressed() {
            file.decompress_into(&mut buffers.bytes, &write_options)
                .map_err(|err| err.to_string())?;
        } else {
            buffers.bytes.extend_from_slice(file.as_bytes());
        }
        write_extracted_file(output_dir, rel, buffers)?;
        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
        report_extract_progress(progress, archive_name, done, total, rel)
    };

    if workers > 1 && total > 1 {
        crate::worker_pool::install(Some(workers), || {
            entries
                .par_iter()
                .try_for_each_init(ExtractionBuffers::default, extract_entry)
        })
        .map_err(|err| format!("rayon pool error: {err}"))??;
    } else {
        let mut buffers = ExtractionBuffers::default();
        for entry in &entries {
            extract_entry(&mut buffers, entry)?;
        }
    }
    Ok(total)
}

fn extract_fo4_archive(
    archive: &fo4::Archive<'static>,
    options: &fo4::ArchiveOptions,
    archive_name: &str,
    output_dir: &Path,
    workers: usize,
    progress: Option<&(dyn Fn(&ExtractEvent) -> bool + Sync)>,
) -> Result<usize, String> {
    let write_options: fo4::FileWriteOptions = (*options).into();
    let entries: Vec<(String, &fo4::File<'static>)> = archive
        .iter()
        .map(|(key, file)| (normalize_lookup(&key.name().to_string()), file))
        .collect();
    let total = entries.len();
    let completed = AtomicUsize::new(0);

    let extract_entry = |buffers: &mut ExtractionBuffers,
                         (rel, file): &(String, &fo4::File<'static>)|
     -> Result<(), String> {
        buffers.bytes.clear();
        file.write_to_vec(&mut buffers.bytes, &write_options)
            .map_err(|err| err.to_string())?;
        write_extracted_file(output_dir, rel, buffers)?;
        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
        report_extract_progress(progress, archive_name, done, total, rel)
    };

    if workers > 1 && total > 1 {
        crate::worker_pool::install(Some(workers), || {
            entries
                .par_iter()
                .try_for_each_init(ExtractionBuffers::default, extract_entry)
        })
        .map_err(|err| format!("rayon pool error: {err}"))??;
    } else {
        let mut buffers = ExtractionBuffers::default();
        for entry in &entries {
            extract_entry(&mut buffers, entry)?;
        }
    }
    Ok(total)
}

fn normalize_lookup(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .to_ascii_lowercase()
}

fn join_tes4_path(dir: String, file: String) -> String {
    let dir = normalize_lookup(&dir);
    let file = normalize_lookup(&file);
    if dir.is_empty() || dir == "." {
        file
    } else {
        format!("{dir}/{file}")
    }
}

fn list_archive_impl(path: &Path) -> Result<Vec<String>, String> {
    let archive = open_archive(path)?;
    Ok(archive.list_files())
}

pub fn list_archive_files(path: &Path) -> Result<Vec<String>, String> {
    list_archive_impl(path)
}

pub fn extract_archive_impl(
    archive: &Path,
    output_dir: &Path,
    workers: usize,
    progress: Option<&(dyn Fn(&ExtractEvent) -> bool + Sync)>,
) -> Result<usize, String> {
    let opened = open_archive(archive)?;
    fs::create_dir_all(output_dir).map_err(io_at("output dir", output_dir))?;
    let workers = workers.max(1);
    let archive_name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archive");
    match opened {
        OpenArchive::Tes4(archive, options) => extract_tes4_archive(
            &archive,
            &options,
            archive_name,
            output_dir,
            workers,
            progress,
        ),
        OpenArchive::Fo4(archive, options) => extract_fo4_archive(
            &archive,
            &options,
            archive_name,
            output_dir,
            workers,
            progress,
        ),
    }
}

pub fn extract_one_impl(archive: &Path, file_path: &str) -> Result<Vec<u8>, String> {
    let archive = open_archive(archive)?;
    archive.extract_file(file_path)
}

pub fn extract_one_bounded(
    archive: &Path,
    file_path: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if limit == 0 || limit > 8 * 1024 * 1024 {
        return Err("Preview limit must be between 1 byte and 8 MiB".to_string());
    }
    open_archive(archive)?.extract_bounded(file_path, limit)
}

/// Opens the archive once for all requested members, so a sparse cache does not reopen a multi-gigabyte BA2 per member.
pub fn visit_archive_files(
    archive_path: &Path,
    file_paths: &[String],
    mut visitor: impl FnMut(&str, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    ArchiveReader::open(archive_path)?.visit_files(file_paths, |path, bytes| visitor(path, bytes))
}

pub fn archive_info(path: &Path) -> Result<ArchiveInfo, String> {
    let archive = open_archive(path)?;
    Ok(ArchiveInfo {
        format: archive.format_name(),
        version: archive.version(),
        file_count: archive.file_count(),
        compressed: archive.compressed(),
    })
}

pub fn archive_entry_count(path: &Path) -> Result<usize, String> {
    let file = fs::File::open(path).map_err(io_at("open", path))?;
    let mut header = Vec::with_capacity(36);
    file.take(36)
        .read_to_end(&mut header)
        .map_err(|err| err.to_string())?;
    match guess_format(&mut header.as_slice()) {
        Some(FileFormat::TES4) => {
            tes4::Archive::entry_count_from_header(&header).map_err(|err| err.to_string())
        }
        Some(FileFormat::FO4) => {
            fo4::Archive::entry_count_from_header(&header).map_err(|err| err.to_string())
        }
        None => Err("unsupported archive format".to_string()),
    }
}

pub fn pack_archive_impl(
    source_dir: &Path,
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
    share_data: bool,
    manifest_path: Option<&Path>,
    jobs: Option<usize>,
    include_prefixes: Vec<String>,
    exclude_prefixes: Vec<String>,
) -> Result<usize, String> {
    let filters = PackFilters::new(include_prefixes, exclude_prefixes);
    pack::pack_archive(
        source_dir,
        output_path,
        archive_type,
        compress,
        compression_level,
        share_data,
        manifest_path,
        jobs,
        filters,
    )
    .map_err(|err| err.to_string())
}

pub fn pack_archive_entries_impl(
    entries: Vec<(String, String)>,
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
    share_data: bool,
    manifest_path: Option<&Path>,
    jobs: Option<usize>,
) -> Result<usize, String> {
    let entries: Vec<PackEntrySpec> = entries
        .into_iter()
        .map(|(source_path, archive_path)| PackEntrySpec {
            source_path: PathBuf::from(source_path),
            archive_path,
            source_size: None,
        })
        .collect();
    pack::pack_archive_entries(
        &entries,
        output_path,
        archive_type,
        compress,
        compression_level,
        share_data,
        manifest_path,
        jobs,
    )
    .map_err(|err| err.to_string())
}

#[cfg(test)]
mod write_retry_tests {
    use super::*;

    #[test]
    fn extracted_member_names_stay_inside_the_output_folder() {
        let out = Path::new("out");
        assert_eq!(
            extracted_file_path(out, "meshes/weapons/gun.nif").unwrap(),
            out.join("meshes").join("weapons").join("gun.nif")
        );
        assert_eq!(extracted_file_path(out, "/textures/./a.dds").unwrap(), out.join("textures").join("a.dds"));
        for unsafe_name in ["../evil.dll", "meshes/../../evil.dll", "..\\..\\evil.dll", "c:/evil.dll", "C:evil.dll", "", "/"] {
            assert!(extracted_file_path(out, unsafe_name).is_err(), "{unsafe_name:?}");
        }

        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join("extract");
        let mut buffers = ExtractionBuffers::default();
        buffers.bytes.extend_from_slice(b"payload");
        assert!(write_extracted_file(&output_dir, "../escaped.txt", &mut buffers).is_err());
        assert!(!temp.path().join("escaped.txt").exists());
    }

    #[test]
    fn an_exhausted_write_leaves_no_empty_file_and_names_the_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wpnreload.hkx");
        let mut attempts = 0;
        let error = write_with_retries(&path, || {
            attempts += 1;
            // fs::write truncates before it writes, so every failed attempt leaves an empty file.
            fs::write(&path, b"")?;
            Err(std::io::Error::from_raw_os_error(32))
        })
        .unwrap_err();

        assert_eq!(attempts, WRITE_ATTEMPTS);
        assert!(error.contains("wpnreload.hkx"), "{error}");
        assert!(error.contains("after 3 attempts"), "{error}");
        assert!(!path.exists(), "a zero-byte file must not survive: {error}");
    }
}
