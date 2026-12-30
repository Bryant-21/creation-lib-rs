use crate::incremental::{DirectPackStats, io_at, pack_fo4_direct};
use crate::pack_fo4_stream::PackOptions;
use crate::{
    Borrowed, CompressionResult, ReaderWithOptions as _, containers::Bytes, fo4, tes4,
};
use bstr::BString;
use rayon::prelude::*;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

type PackResult<T> = Result<T, String>;

#[derive(Clone, Copy)]
enum PackKind {
    Tes4 {
        version: tes4::Version,
    },
    Fo4 {
        version: fo4::Version,
        format: fo4::Format,
        compression_format: fo4::CompressionFormat,
        force_compress: bool,
        xbox_profile: bool,
    },
}

pub struct FileEntry {
    pub rel_slash: String,
    pub rel_slash_lower: String,
    pub rel_backslash: String,
    pub rel_backslash_lower: String,
    pub full_path: PathBuf,
    pub source_size: Option<u64>,
}

impl FileEntry {
    fn normalize_direct_path(&mut self) -> PackResult<()> {
        let normalized = normalize_archive_entry_path(&self.rel_slash)?;
        if normalized != self.rel_slash {
            self.rel_slash_lower = normalized.to_ascii_lowercase();
            self.rel_backslash = normalized.replace('/', "\\");
            self.rel_backslash_lower = self.rel_backslash.to_ascii_lowercase();
            self.rel_slash = normalized;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct PackEntrySpec {
    pub source_path: PathBuf,
    pub archive_path: String,
    pub source_size: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct PackFilters {
    pub include_prefixes: Vec<String>,
    pub exclude_prefixes: Vec<String>,
}

impl PackFilters {
    pub fn new(include_prefixes: Vec<String>, exclude_prefixes: Vec<String>) -> Self {
        Self {
            include_prefixes: normalize_prefixes(include_prefixes),
            exclude_prefixes: normalize_prefixes(exclude_prefixes),
        }
    }

    pub fn matches(&self, rel_path: &str) -> bool {
        let rel_path = normalize_filter_path(rel_path);
        let included = self.include_prefixes.is_empty()
            || self
                .include_prefixes
                .iter()
                .any(|prefix| rel_path.starts_with(prefix));
        let excluded = self
            .exclude_prefixes
            .iter()
            .any(|prefix| rel_path.starts_with(prefix));
        included && !excluded
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompressionPolicy {
    Allow,
    Forbid,
}

pub fn pack_archive(
    source_dir: &Path,
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
    share_data: bool,
    manifest_path: Option<&Path>,
    jobs: Option<usize>,
    filters: PackFilters,
) -> PackResult<usize> {
    let playstation_profile = is_playstation_archive_type(archive_type);
    let kind = parse_pack_kind(archive_type)?;
    let mut entries = collect_files(source_dir, manifest_path, &filters)?;
    if matches!(kind, PackKind::Fo4 { .. }) && !share_data {
        // Directory enumeration and manifest matching use the original filesystem spelling.
        for entry in &mut entries {
            entry.normalize_direct_path()?;
        }
    }
    if playstation_profile {
        validate_playstation_audio(&entries)?;
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent).map_err(io_at("output dir", parent))?;
    }

    let run = || -> PackResult<()> {
        let mut out = fs::File::create(output_path).map_err(io_at("output create", output_path))?;
        match kind {
            PackKind::Tes4 { version } => {
                let (archive, options) =
                    build_tes4_archive(&entries, version, compress, compression_level, share_data)?;
                archive
                    .write(&mut out, &options)
                    .map_err(|err| err.to_string())?;
            }
            PackKind::Fo4 {
                version,
                format,
                compression_format,
                force_compress,
                xbox_profile,
            } if !share_data => {
                drop(out);
                pack_fo4_direct(
                    &entries,
                    output_path,
                    PackOptions {
                        version,
                        format,
                        compression_format,
                        compress,
                        compression_level,
                        force_compress,
                        xbox_profile,
                    },
                )?;
            }
            PackKind::Fo4 {
                version,
                format,
                compression_format,
                force_compress,
                xbox_profile,
            } => {
                let (archive, order) = build_fo4_archive(
                    &entries,
                    version,
                    format,
                    compression_format,
                    compress,
                    compression_level,
                    force_compress,
                    xbox_profile,
                    share_data,
                )?;
                let options = fo4::ArchiveOptions::builder()
                    .version(version)
                    .format(format)
                    .compression_format(compression_format)
                    .share_data(share_data)
                    .strings(true)
                    .build();
                archive
                    .write_in_order(&mut out, &options, &order)
                    .map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    };

    crate::worker_pool::install(jobs, run).map_err(|err| format!("rayon pool error: {err}"))??;

    Ok(entries.len())
}

pub fn pack_archive_entries(
    entries: &[PackEntrySpec],
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
    share_data: bool,
    manifest_path: Option<&Path>,
    jobs: Option<usize>,
) -> PackResult<usize> {
    pack_archive_entries_with_stats(
        entries,
        output_path,
        archive_type,
        compress,
        compression_level,
        share_data,
        manifest_path,
        jobs,
    )
    .map(|(file_count, _)| file_count)
}

pub fn pack_archive_entries_with_stats(
    entries: &[PackEntrySpec],
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
    share_data: bool,
    manifest_path: Option<&Path>,
    jobs: Option<usize>,
) -> PackResult<(usize, Option<DirectPackStats>)> {
    let playstation_profile = is_playstation_archive_type(archive_type);
    let kind = parse_pack_kind(archive_type)?;
    let mut entries = collect_entry_specs(entries)?;
    if let Some(manifest_path) = manifest_path {
        if manifest_path.is_file() {
            entries = apply_manifest(entries, manifest_path)?;
        }
    }
    if matches!(kind, PackKind::Fo4 { .. }) && !share_data {
        // Stripping a leading "./" in a plan can expose whitespace (including "./ ..").
        for entry in entries.iter_mut().filter(|entry| entry.rel_slash.starts_with(char::is_whitespace)) {
            entry.normalize_direct_path()?;
        }
    }
    if playstation_profile {
        validate_playstation_audio(&entries)?;
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent).map_err(io_at("output dir", parent))?;
    }

    let run = || -> PackResult<Option<DirectPackStats>> {
        let mut out = fs::File::create(output_path).map_err(io_at("output create", output_path))?;
        let direct_stats = match kind {
            PackKind::Tes4 { version } => {
                let (archive, options) =
                    build_tes4_archive(&entries, version, compress, compression_level, share_data)?;
                archive
                    .write(&mut out, &options)
                    .map_err(|err| err.to_string())?;
                None
            }
            PackKind::Fo4 {
                version,
                format,
                compression_format,
                force_compress,
                xbox_profile,
            } if !share_data => {
                drop(out);
                Some(pack_fo4_direct(
                    &entries,
                    output_path,
                    PackOptions {
                        version,
                        format,
                        compression_format,
                        compress,
                        compression_level,
                        force_compress,
                        xbox_profile,
                    },
                )?)
            }
            PackKind::Fo4 {
                version,
                format,
                compression_format,
                force_compress,
                xbox_profile,
            } => {
                let (archive, order) = build_fo4_archive(
                    &entries,
                    version,
                    format,
                    compression_format,
                    compress,
                    compression_level,
                    force_compress,
                    xbox_profile,
                    share_data,
                )?;
                let options = fo4::ArchiveOptions::builder()
                    .version(version)
                    .format(format)
                    .compression_format(compression_format)
                    .share_data(share_data)
                    .strings(true)
                    .build();
                archive
                    .write_in_order(&mut out, &options, &order)
                    .map_err(|err| err.to_string())?;
                None
            }
        };
        Ok(direct_stats)
    };

    let direct_stats = crate::worker_pool::install(jobs, run)
        .map_err(|err| format!("rayon pool error: {err}"))??;

    Ok((entries.len(), direct_stats))
}

/// `pack_archive_entries` a batch at a time (see [`GrowingFo4Archive`]): FO4-family archives only.
pub fn grow_archive_entries(
    entries: &[PackEntrySpec],
    output_path: &Path,
    archive_type: &str,
    compress: bool,
    compression_level: u32,
) -> PackResult<crate::incremental::GrowingFo4Archive> {
    let PackKind::Fo4 { version, format, compression_format, force_compress, xbox_profile } = parse_pack_kind(archive_type)? else {
        return Err(format!("{archive_type} archives cannot be packed in batches"));
    };
    let mut entries = collect_entry_specs(entries)?;
    for entry in entries.iter_mut().filter(|entry| entry.rel_slash.starts_with(char::is_whitespace)) {
        entry.normalize_direct_path()?;
    }
    let options = PackOptions { version, format, compression_format, compress, compression_level, force_compress, xbox_profile };
    crate::incremental::GrowingFo4Archive::create(output_path, entries, options)
}

fn parse_pack_kind(value: &str) -> PackResult<PackKind> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "tes4" | "oblivion" => Ok(PackKind::Tes4 {
            version: tes4::Version::v103,
        }),
        "fo3" | "fonv" | "tes5" | "skyrim" => Ok(PackKind::Tes4 {
            version: tes4::Version::v104,
        }),
        "sse" | "skyrimse" => Ok(PackKind::Tes4 {
            version: tes4::Version::v105,
        }),
        "fo76" | "fo4og" => Ok(PackKind::Fo4 {
            version: fo4::Version::v1,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: false,
            xbox_profile: false,
        }),
        "fo76dds" | "fo4ogdds" => Ok(PackKind::Fo4 {
            version: fo4::Version::v1,
            format: fo4::Format::DX10,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: true,
            xbox_profile: false,
        }),
        "fo4" => Ok(PackKind::Fo4 {
            version: fo4::Version::v8,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: false,
            xbox_profile: false,
        }),
        "fo4dds" => Ok(PackKind::Fo4 {
            version: fo4::Version::v8,
            format: fo4::Format::DX10,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: true,
            xbox_profile: false,
        }),
        "fo4xbox" => Ok(PackKind::Fo4 {
            version: fo4::Version::v8,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: false,
            xbox_profile: true,
        }),
        "fo4xboxdds" => Ok(PackKind::Fo4 {
            version: fo4::Version::v8,
            format: fo4::Format::DX10,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: true,
            xbox_profile: true,
        }),
        "fo4ps" | "fo4psdds" => Ok(PackKind::Fo4 {
            version: fo4::Version::v8,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: false,
            xbox_profile: false,
        }),
        // Asciim0v's Faster Archives layout: a Fallout 4 archive whose chunks are LZ4 frames.
        "fo4fasterarchives" | "fo4ogfasterarchives" => Ok(PackKind::Fo4 {
            version: if value.starts_with("fo4og") { fo4::Version::v1 } else { fo4::Version::v8 },
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::LZ4Frame,
            force_compress: false,
            xbox_profile: false,
        }),
        "fo4fasterarchivesdds" | "fo4ogfasterarchivesdds" => Ok(PackKind::Fo4 {
            version: if value.starts_with("fo4og") { fo4::Version::v1 } else { fo4::Version::v8 },
            format: fo4::Format::DX10,
            compression_format: fo4::CompressionFormat::LZ4Frame,
            force_compress: true,
            xbox_profile: false,
        }),
        "starfield" | "sf" => Ok(PackKind::Fo4 {
            version: fo4::Version::v2,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::Zip,
            force_compress: false,
            xbox_profile: false,
        }),
        "starfieldlz4" | "sflz4" => Ok(PackKind::Fo4 {
            version: fo4::Version::v3,
            format: fo4::Format::GNRL,
            compression_format: fo4::CompressionFormat::LZ4,
            force_compress: false,
            xbox_profile: false,
        }),
        "starfielddds" | "sfdds" => Ok(PackKind::Fo4 {
            version: fo4::Version::v3,
            format: fo4::Format::DX10,
            compression_format: fo4::CompressionFormat::LZ4,
            force_compress: true,
            xbox_profile: false,
        }),
        _ => Err(format!("unsupported archive type: {value}")),
    }
}

fn is_playstation_archive_type(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "fo4ps" | "fo4psdds"
    )
}

fn validate_playstation_audio(entries: &[FileEntry]) -> PackResult<()> {
    for entry in entries {
        if entry.rel_slash_lower.ends_with(".xwm") {
            return Err(format!(
                "PlayStation archives do not support XWM audio: {}",
                entry.rel_slash
            ));
        }
        if !entry.rel_slash_lower.ends_with(".fuz") {
            continue;
        }

        let bytes = fs::read(&entry.full_path).map_err(io_at("read", &entry.full_path))?;
        if bytes.len() < 12 || &bytes[..4] != b"FUZE" {
            return Err(format!(
                "invalid PlayStation FUZ container: {}",
                entry.rel_slash
            ));
        }
        let lip_size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let audio_offset = 12usize
            .checked_add(lip_size)
            .filter(|offset| *offset <= bytes.len())
            .ok_or_else(|| format!("invalid PlayStation FUZ lip size: {}", entry.rel_slash))?;
        let audio = &bytes[audio_offset..];
        let wave_format = riff_wave_format_tag(audio);
        if wave_format.is_none()
            || wave_format.is_some_and(|format| (0x0160..=0x0166).contains(&format))
            || wave_format == Some(0xfffe) && !crate::ps_audio::is_atrac9_wave(audio)
        {
            return Err(format!(
                "PlayStation FUZ must embed PCM WAV or ATRAC9 audio: {}",
                entry.rel_slash
            ));
        }
    }
    Ok(())
}

fn riff_wave_format_tag(payload: &[u8]) -> Option<u16> {
    if payload.len() < 12 || &payload[..4] != b"RIFF" || &payload[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    while offset.checked_add(8)? <= payload.len() {
        let chunk_size =
            u32::from_le_bytes(payload[offset + 4..offset + 8].try_into().ok()?) as usize;
        let chunk_data = offset.checked_add(8)?;
        let chunk_end = chunk_data.checked_add(chunk_size)?;
        if chunk_end > payload.len() {
            return None;
        }
        if &payload[offset..offset + 4] == b"fmt " && chunk_size >= 2 {
            return Some(u16::from_le_bytes(
                payload[chunk_data..chunk_data + 2].try_into().ok()?,
            ));
        }
        offset = chunk_end.checked_add(chunk_size & 1)?;
    }
    None
}

pub fn archive_type_default_level(archive_type: &str) -> u32 {
    match parse_pack_kind(archive_type) {
        Ok(PackKind::Fo4 { format, .. }) => {
            crate::pack_fo4_stream::fo4_default_compression_level(format)
        }
        // TES4/BSA has no DX10/GNRL split, so it uses the GNRL level.
        _ => crate::pack_fo4_stream::GNRL_COMPRESSION_LEVEL,
    }
}

pub fn archive_type_compression_codec(archive_type: &str) -> &'static str {
    match parse_pack_kind(archive_type) {
        Ok(PackKind::Fo4 {
            compression_format: fo4::CompressionFormat::LZ4,
            ..
        }) => "lz4",
        Ok(PackKind::Fo4 {
            compression_format: fo4::CompressionFormat::LZ4Frame,
            ..
        }) => "lz4frame",
        Ok(PackKind::Fo4 {
            format: fo4::Format::DX10,
            xbox_profile: false,
            ..
        }) => "libdeflate",
        _ => "zlib",
    }
}

fn normalize_filter_path(path: &str) -> String {
    let mut value = path.replace('\\', "/").to_ascii_lowercase();
    while value.starts_with('/') {
        value.remove(0);
    }
    while value.starts_with("./") {
        value.drain(..2);
    }
    value
}

fn normalize_prefixes(prefixes: Vec<String>) -> Vec<String> {
    let mut prefixes: Vec<_> = prefixes
        .into_iter()
        .filter_map(|prefix| {
            let mut value = normalize_filter_path(prefix.trim());
            if !value.is_empty() && !value.ends_with('/') {
                value.push('/');
            }
            (!value.is_empty()).then_some(value)
        })
        .collect();
    prefixes.sort();
    prefixes.dedup();
    prefixes
}

fn collect_files(
    source_dir: &Path,
    manifest_path: Option<&Path>,
    filters: &PackFilters,
) -> PackResult<Vec<FileEntry>> {
    if !source_dir.is_dir() {
        return Err(format!(
            "source directory not found: {}",
            source_dir.display()
        ));
    }

    let mut entries = Vec::new();
    for entry in WalkDir::new(source_dir) {
        let entry = entry.map_err(|err| err.to_string())?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(source_dir)
            .map_err(|err| err.to_string())?;
        let rel_slash = normalize_slashes(rel);
        let rel_slash_lower = rel_slash.to_ascii_lowercase();
        if !filters.matches(&rel_slash_lower) {
            continue;
        }
        let rel_backslash = rel_slash.replace('/', "\\");
        let rel_backslash_lower = rel_backslash.to_ascii_lowercase();
        entries.push(FileEntry {
            rel_slash,
            rel_slash_lower,
            rel_backslash,
            rel_backslash_lower,
            full_path: entry.path().to_path_buf(),
            source_size: None,
        });
    }
    if let Some(manifest_path) = manifest_path {
        if manifest_path.is_file() {
            return apply_manifest(entries, manifest_path);
        }
    }
    entries.sort_by(|a, b| a.rel_backslash.cmp(&b.rel_backslash));
    Ok(entries)
}

fn collect_entry_specs(entries: &[PackEntrySpec]) -> PackResult<Vec<FileEntry>> {
    let mut collected = Vec::with_capacity(entries.len());
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    for entry in entries {
        let rel_slash = normalize_archive_entry_path(&entry.archive_path)?;
        let rel_slash_lower = rel_slash.to_ascii_lowercase();
        if !seen.insert(rel_slash_lower.clone()) {
            return Err(format!(
                "duplicate archive path in planned entries: {rel_slash}"
            ));
        }
        let rel_backslash = rel_slash.replace('/', "\\");
        let rel_backslash_lower = rel_backslash.to_ascii_lowercase();
        collected.push(FileEntry {
            rel_slash,
            rel_slash_lower,
            rel_backslash,
            rel_backslash_lower,
            full_path: entry.source_path.clone(),
            source_size: entry.source_size,
        });
    }
    collected.sort_by(|a, b| a.rel_backslash.cmp(&b.rel_backslash));
    Ok(collected)
}

pub fn normalize_archive_entry_path(path: &str) -> PackResult<String> {
    let trimmed = path.trim();
    let rooted_path = trimmed.starts_with('/') || trimmed.starts_with('\\');
    let normalized = trimmed
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let unsafe_path = rooted_path
        || normalized.is_empty()
        || normalized.contains(':')
        || normalized
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if unsafe_path {
        return Err(format!("unsafe archive path: {path}"));
    }
    Ok(normalized)
}

fn normalize_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn apply_manifest(entries: Vec<FileEntry>, manifest_path: &Path) -> PackResult<Vec<FileEntry>> {
    let manifest = load_manifest_paths(manifest_path)?;
    let mut by_lower = HashMap::with_capacity(entries.len());
    for entry in entries {
        by_lower.insert(entry.rel_backslash_lower.clone(), entry);
    }

    let mut ordered = Vec::with_capacity(by_lower.len());
    for raw_path in manifest {
        let canonical_backslash = canonicalize_manifest_path(&raw_path);
        let canonical_backslash_lower = canonical_backslash.to_ascii_lowercase();
        if let Some(mut entry) = by_lower.remove(&canonical_backslash_lower) {
            entry.rel_backslash = canonical_backslash.clone();
            entry.rel_backslash_lower = canonical_backslash_lower;
            entry.rel_slash = canonical_backslash.replace('\\', "/");
            entry.rel_slash_lower = entry.rel_slash.to_ascii_lowercase();
            ordered.push(entry);
        }
    }

    let mut remaining: Vec<_> = by_lower.into_values().collect();
    remaining.sort_by(|a, b| a.rel_backslash.cmp(&b.rel_backslash));
    ordered.extend(remaining);
    Ok(ordered)
}

fn canonicalize_manifest_path(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = path
        .strip_prefix("Data\\")
        .or_else(|| path.strip_prefix("data\\"))
        .unwrap_or(&path);
    path.to_string()
}

fn load_manifest_paths(manifest_path: &Path) -> PackResult<Vec<String>> {
    let raw = fs::read_to_string(manifest_path).map_err(|err| err.to_string())?;
    let value: Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
    let Some(items) = value.as_array() else {
        return Err(format!(
            "archive manifest must be a JSON array: {}",
            manifest_path.display()
        ));
    };
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let Some(path) = item.as_str() else {
            return Err(format!(
                "archive manifest contains a non-string entry: {}",
                manifest_path.display()
            ));
        };
        paths.push(path.to_string());
    }
    Ok(paths)
}

fn split_tes4_path(path: &str) -> (String, String) {
    match path.rsplit_once('\\') {
        Some((dir, file)) if !dir.is_empty() => (dir.to_string(), file.to_string()),
        _ => (".".to_string(), path.to_string()),
    }
}

fn build_tes4_archive(
    entries: &[FileEntry],
    version: tes4::Version,
    compress: bool,
    compression_level: u32,
    share_data: bool,
) -> PackResult<(tes4::Archive<'static>, tes4::ArchiveOptions)> {
    let mut archive = tes4::Archive::new();
    let mut archive_types = tes4::ArchiveTypes::empty();
    let mut archive_flags =
        tes4::ArchiveFlags::DIRECTORY_STRINGS | tes4::ArchiveFlags::FILE_STRINGS;
    let compression_options = tes4::FileCompressionOptions::builder()
        .version(version)
        .zlib_level(compression_level)
        .build();

    struct Tes4Built {
        dir_name: String,
        file_name: String,
        file: tes4::File<'static>,
        types: tes4::ArchiveTypes,
        flags: tes4::ArchiveFlags,
        saw_pex: bool,
    }

    let built: Vec<Tes4Built> = entries
        .par_iter()
        .map(|entry| -> PackResult<Tes4Built> {
            let mut types = tes4::ArchiveTypes::empty();
            let mut flags = tes4::ArchiveFlags::empty();
            let mut saw_pex = false;
            infer_tes4_flags(&entry.rel_slash_lower, &mut types, &mut flags, &mut saw_pex);

            let bytes = fs::read(&entry.full_path).map_err(io_at("read", &entry.full_path))?;
            let mut file = <tes4::File as crate::CompressableFrom<Box<[u8]>>>::from_decompressed(
                bytes.into_boxed_slice(),
            );
            if compress && compression_policy(&entry.rel_slash_lower).allows_compression() {
                let compressed = file
                    .compress(&compression_options)
                    .map_err(|err| err.to_string())?;
                if should_keep_compressed(file.len(), compressed.len(), false) {
                    file = compressed;
                }
            }

            let (dir_name, file_name) = split_tes4_path(&entry.rel_backslash);
            Ok(Tes4Built {
                dir_name,
                file_name,
                file,
                types,
                flags,
                saw_pex,
            })
        })
        .collect::<PackResult<Vec<_>>>()?;

    let mut saw_pex = false;
    for item in built {
        archive_types.insert(item.types);
        archive_flags.insert(item.flags);
        saw_pex |= item.saw_pex;
        let dir_key = tes4::ArchiveKey::from(item.dir_name.as_str());
        let file_key = tes4::DirectoryKey::from(item.file_name.as_str());
        if let Some(directory) = archive.get_mut(&dir_key) {
            directory.insert(file_key, item.file);
        } else {
            let mut directory = tes4::Directory::new();
            directory.insert(file_key, item.file);
            archive.insert(dir_key, directory);
        }
    }

    if archive_types == tes4::ArchiveTypes::TEXTURES && version != tes4::Version::v105 {
        archive_flags.insert(tes4::ArchiveFlags::EMBEDDED_FILE_NAMES);
    }
    if archive_types.intersects(tes4::ArchiveTypes::MESHES) {
        archive_flags.insert(tes4::ArchiveFlags::RETAIN_STRINGS_DURING_STARTUP);
    }
    if archive_types.intersects(tes4::ArchiveTypes::SOUNDS | tes4::ArchiveTypes::VOICES) || saw_pex
    {
        archive_flags.insert(tes4::ArchiveFlags::RETAIN_FILE_NAMES);
    }
    if compress {
        archive_flags.insert(tes4::ArchiveFlags::COMPRESSED);
    }

    let options = tes4::ArchiveOptions::builder()
        .version(version)
        .flags(archive_flags)
        .share_data(share_data)
        .types(archive_types)
        .build();
    Ok((archive, options))
}

fn infer_tes4_flags(
    rel_path: &str,
    archive_types: &mut tes4::ArchiveTypes,
    archive_flags: &mut tes4::ArchiveFlags,
    saw_pex: &mut bool,
) {
    let ext = rel_path
        .rsplit_once('.')
        .map(|(_, ext)| format!(".{ext}"))
        .unwrap_or_default();

    if rel_path.starts_with("meshes/") {
        archive_types.insert(tes4::ArchiveTypes::MESHES);
    } else if rel_path.starts_with("textures/") {
        archive_types.insert(tes4::ArchiveTypes::TEXTURES);
    } else if rel_path.starts_with("sound/voice/") {
        archive_types.insert(tes4::ArchiveTypes::VOICES);
    } else if rel_path.starts_with("sound/") {
        archive_types.insert(tes4::ArchiveTypes::SOUNDS);
    } else if rel_path.starts_with("menus/") {
        archive_types.insert(tes4::ArchiveTypes::MENUS);
    } else if rel_path.starts_with("shaders/") {
        archive_types.insert(tes4::ArchiveTypes::SHADERS);
    } else if rel_path.starts_with("trees/") {
        archive_types.insert(tes4::ArchiveTypes::TREES);
    } else if rel_path.starts_with("fonts/") {
        archive_types.insert(tes4::ArchiveTypes::FONTS);
    } else {
        match ext.as_str() {
            ".nif" | ".lod" | ".bto" | ".btr" | ".btt" | ".dtl" | ".kf" | ".kfm" | ".hkx" => {
                archive_types.insert(tes4::ArchiveTypes::MESHES)
            }
            ".dds" => archive_types.insert(tes4::ArchiveTypes::TEXTURES),
            ".wav" | ".fuz" | ".lip" | ".mp3" | ".ogg" => {
                archive_types.insert(tes4::ArchiveTypes::SOUNDS)
            }
            ".xml" | ".txt" | ".htm" | ".bat" | ".scc" => {
                archive_types.insert(tes4::ArchiveTypes::MENUS)
            }
            ".spt" => archive_types.insert(tes4::ArchiveTypes::TREES),
            ".fnt" | ".tex" => archive_types.insert(tes4::ArchiveTypes::FONTS),
            _ => archive_types.insert(tes4::ArchiveTypes::MISC),
        }
    }

    if ext == ".pex" {
        *saw_pex = true;
        archive_flags.insert(tes4::ArchiveFlags::RETAIN_FILE_NAMES);
    }
}

fn build_fo4_archive(
    entries: &[FileEntry],
    _version: fo4::Version,
    format: fo4::Format,
    compression_format: fo4::CompressionFormat,
    compress: bool,
    compression_level: u32,
    force_compress: bool,
    xbox_profile: bool,
    _share_data: bool,
) -> PackResult<(fo4::Archive<'static>, Vec<fo4::FileHash>)> {
    let mut archive = fo4::Archive::new();
    let compression_level = if xbox_profile {
        fo4::CompressionLevel::FO4Xbox
    } else {
        fo4::CompressionLevel::Custom(compression_level)
    };
    let read_options = fo4::FileReadOptions::builder()
        .format(format)
        .compression_format(compression_format)
        .compression_level(compression_level)
        .compression_result(CompressionResult::Decompressed)
        .build();
    let chunk_options = fo4::ChunkCompressionOptions::builder()
        .compression_format(compression_format)
        .compression_level(compression_level)
        .build();

    let built: Vec<(fo4::ArchiveKey<'static>, fo4::File<'static>)> = entries
        .par_iter()
        .map(
            |entry| -> PackResult<(fo4::ArchiveKey<'static>, fo4::File<'static>)> {
                if format == fo4::Format::DX10 && !entry.rel_slash_lower.ends_with(".dds") {
                    return Err(format!(
                        "DX10 archives can only contain DDS files: {}",
                        entry.rel_slash
                    ));
                }

                let bytes = fs::read(&entry.full_path).map_err(io_at("read", &entry.full_path))?;
                let source_file = fo4::File::read(Borrowed(&bytes), &read_options)
                    .map_err(|err| err.to_string())?;
                let allow_compression =
                    compression_policy(&entry.rel_slash_lower).allows_compression();

                let mut chunks = Vec::with_capacity(source_file.len());
                for chunk in &source_file {
                    if force_compress || (compress && allow_compression) {
                        let compressed = chunk
                            .compress(&chunk_options)
                            .map_err(|err| err.to_string())?;
                        if should_keep_compressed(chunk.len(), compressed.len(), force_compress) {
                            chunks.push(compressed);
                            continue;
                        }
                    }
                    chunks.push(chunk.clone().into_owned());
                }

                let key = make_fo4_key(&entry.rel_backslash);
                Ok((
                    key,
                    fo4::File {
                        chunks,
                        header: source_file.header.clone(),
                    },
                ))
            },
        )
        .collect::<PackResult<Vec<_>>>()?;

    let mut order = Vec::with_capacity(built.len());
    for (key, file) in built {
        order.push(*key.hash());
        archive.insert(key, file);
    }

    Ok((archive, order))
}

pub fn should_keep_compressed(
    original_len: usize,
    compressed_len: usize,
    force_compress: bool,
) -> bool {
    force_compress || compressed_len.saturating_add(32) < original_len
}

pub fn allows_compression_for_path(rel_slash: &str) -> bool {
    compression_policy(rel_slash).allows_compression()
}

/// Audio payloads the engine streams straight out of the archive without inflating them. A compressed entry reads as silence
/// with nothing logged. Bethesda stores every one uncompressed.
const UNCOMPRESSED_AUDIO_EXTS: [&str; 3] = [".fuz", ".xwm", ".wav"];

fn compression_policy(rel_slash: &str) -> CompressionPolicy {
    let path = rel_slash.trim_start_matches("./");
    // Keyed on the payload, not the directory, so audio outside `sound/` and `music/` is not compressed either.
    if UNCOMPRESSED_AUDIO_EXTS
        .iter()
        .any(|ext| path.ends_with(ext))
    {
        return CompressionPolicy::Forbid;
    }
    if path.starts_with("sound/") || path.starts_with("music/") || path.starts_with("strings/") {
        CompressionPolicy::Forbid
    } else {
        CompressionPolicy::Allow
    }
}

impl CompressionPolicy {
    fn allows_compression(self) -> bool {
        matches!(self, Self::Allow)
    }
}

fn make_fo4_key(path_backslash: &str) -> fo4::ArchiveKey<'static> {
    let mut normalized = BString::from(path_backslash);
    let hash = fo4::hash_file_in_place(&mut normalized);
    fo4::ArchiveKey {
        hash,
        name: Bytes::from_owned(path_backslash.as_bytes().to_vec().into_boxed_slice()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader as _;
    use anyhow::Context as _;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let unique = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "bsarchive-native-pack-{}-{nanos}-{unique}",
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

    fn assert_dx10_dds_payload_matches(original: &[u8], extracted: &[u8]) {
        assert_eq!(extracted.len(), original.len());
        assert_eq!(&extracted[148..], &original[148..]);
    }

    #[test]
    fn fo76dds_pack_writes_v1_header_via_direct_writer() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        let texture_dir = source_dir.join("Textures");
        fs::create_dir_all(&texture_dir)?;
        let fixture = Path::new("data/fo4_dds_test").join("Fence006_1K_Roughness.dds");
        fs::copy(&fixture, texture_dir.join("texture.dds"))?;

        let archive_path = dir.path().join("out.ba2");
        let written = pack_archive(
            &source_dir,
            &archive_path,
            "fo76dds",
            true,
            4,
            false,
            None,
            Some(2),
            PackFilters::default(),
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(written, 1);

        let raw = fs::read(&archive_path)?;
        assert_eq!(&raw[0..4], b"BTDX");
        assert_eq!(u32::from_le_bytes(raw[4..8].try_into().unwrap()), 1);

        let (archive, options) = fo4::Archive::read(archive_path.as_path())?;
        assert_eq!(options.format(), fo4::Format::DX10);
        let write_options: fo4::FileWriteOptions = options.into();
        let original = fs::read(&fixture)?;
        let file = archive
            .get(&fo4::ArchiveKey::from("Textures\\texture.dds"))
            .expect("missing packed texture");
        let mut extracted = Vec::new();
        file.write(&mut extracted, &write_options)?;
        assert_dx10_dds_payload_matches(&original, &extracted);

        Ok(())
    }

    #[test]
    fn fo4_pack_skips_compression_for_wav_files() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        fs::create_dir_all(source_dir.join("sound"))?;
        fs::create_dir_all(source_dir.join("misc"))?;
        fs::write(source_dir.join("sound").join("test.wav"), vec![b'A'; 8192])?;
        fs::write(source_dir.join("misc").join("test.txt"), vec![b'B'; 8192])?;
        fs::write(source_dir.join("misc").join("tiny.bin"), b"tiny payload")?;

        let archive_path = dir.path().join("out.ba2");
        let written = pack_archive(
            &source_dir,
            &archive_path,
            "fo4",
            true,
            9,
            false,
            None,
            None,
            PackFilters::default(),
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(written, 3);

        let (archive, options) = fo4::Archive::read(archive_path.as_path())?;
        assert_eq!(options.version(), fo4::Version::v8);
        let tiny = archive
            .get(&fo4::ArchiveKey::from("misc/tiny.bin"))
            .expect("missing tiny file");
        assert!(tiny.iter().all(|chunk| !chunk.is_compressed()));
        let wav = archive
            .get(&fo4::ArchiveKey::from("sound/test.wav"))
            .expect("missing wav");
        assert!(wav.iter().all(|chunk| !chunk.is_compressed()));

        let txt = archive
            .get(&fo4::ArchiveKey::from("misc/test.txt"))
            .expect("missing txt");
        assert!(txt.iter().any(fo4::Chunk::is_compressed));

        Ok(())
    }

    #[test]
    fn starfield_lz4_pack_writes_v3_gnrl_lz4() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        fs::create_dir_all(source_dir.join("misc"))?;
        let payload: Vec<u8> = (0..8192u32).map(|i| (i % 7) as u8).collect();
        fs::write(source_dir.join("misc").join("test.txt"), &payload)?;

        let archive_path = dir.path().join("out.ba2");
        let written = pack_archive(
            &source_dir,
            &archive_path,
            "starfieldlz4",
            true,
            9,
            false,
            None,
            None,
            PackFilters::default(),
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(written, 1);

        let raw = fs::read(&archive_path)?;
        assert_eq!(&raw[0..4], b"BTDX");
        assert_eq!(u32::from_le_bytes(raw[4..8].try_into()?), 3);
        assert_eq!(&raw[8..12], b"GNRL");
        assert_eq!(u32::from_le_bytes(raw[32..36].try_into()?), 3);

        let (archive, options) = fo4::Archive::read(archive_path.as_path())?;
        assert_eq!(options.version(), fo4::Version::v3);
        assert_eq!(options.compression_format(), fo4::CompressionFormat::LZ4);
        let file = archive
            .get(&fo4::ArchiveKey::from("misc/test.txt"))
            .expect("missing txt");
        let chunk = file.iter().next().expect("missing chunk");
        assert!(chunk.is_compressed());
        let mut decompressed = Vec::new();
        chunk.decompress_into(&mut decompressed, &(&options).into())?;
        assert_eq!(decompressed, payload);
        Ok(())
    }

    #[test]
    fn faster_archives_pack_writes_fo4_archives_with_lz4_frame_chunks() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        fs::create_dir_all(source_dir.join("misc"))?;
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 7) as u8).collect();
        fs::write(source_dir.join("misc").join("test.txt"), &payload)?;

        for (archive_type, version) in [("fo4fasterarchives", 8u32), ("fo4ogfasterarchives", 1)] {
            let archive_path = dir.path().join(format!("{archive_type}.ba2"));
            pack_archive(&source_dir, &archive_path, archive_type, true, 9, false, None, None, PackFilters::default())
                .map_err(anyhow::Error::msg)?;
            let raw = fs::read(&archive_path)?;
            assert_eq!((&raw[0..4], u32::from_le_bytes(raw[4..8].try_into()?), &raw[8..12]), (&b"BTDX"[..], version, &b"GNRL"[..]));

            let (archive, options) = fo4::Archive::read(archive_path.as_path())?;
            assert_eq!(options.compression_format(), fo4::CompressionFormat::Zip);
            let file = archive.get(&fo4::ArchiveKey::from("misc/test.txt")).expect("missing txt");
            let chunk = file.iter().next().expect("missing chunk");
            assert!(chunk.is_compressed());
            assert_eq!(&chunk.as_bytes()[..4], &[0x04, 0x22, 0x4D, 0x18]);
            let mut decompressed = Vec::new();
            chunk.decompress_into(&mut decompressed, &(&options).into())?;
            assert_eq!(decompressed, payload);
        }
        Ok(())
    }

    #[test]
    fn fo4_texture_pack_streams_multiple_textures_with_jobs() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        let texture_dir = source_dir.join("Textures");
        fs::create_dir_all(&texture_dir)?;
        let fixture = Path::new("data/fo4_dds_test").join("Fence006_1K_Roughness.dds");
        for index in 0..8 {
            fs::copy(
                &fixture,
                texture_dir.join(format!("texture_{index:02}.dds")),
            )?;
        }

        let archive_path = dir.path().join("out.ba2");
        let written = pack_archive(
            &source_dir,
            &archive_path,
            "fo4dds",
            true,
            9,
            false,
            None,
            Some(2),
            PackFilters::default(),
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(written, 8);

        let (archive, options) = fo4::Archive::read(archive_path.as_path())?;
        assert_eq!(archive.len(), 8);
        let write_options: fo4::FileWriteOptions = options.into();
        let original = fs::read(&fixture)?;
        for index in 0..8 {
            let path = format!("Textures\\texture_{index:02}.dds");
            let file = archive
                .get(&fo4::ArchiveKey::from(path.as_str()))
                .with_context(|| format!("missing packed texture: {path}"))?;
            let mut extracted = Vec::new();
            file.write(&mut extracted, &write_options)?;
            assert_dx10_dds_payload_matches(&original, &extracted);
        }

        Ok(())
    }

    #[test]
    fn fo4_texture_pack_removes_temp_payloads_on_error() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        let texture_dir = source_dir.join("Textures");
        fs::create_dir_all(&texture_dir)?;
        fs::write(texture_dir.join("bad.dds"), b"DDS invalid")?;

        let archive_path = dir.path().join("out.ba2");
        let err = pack_archive(
            &source_dir,
            &archive_path,
            "fo4dds",
            true,
            9,
            false,
            None,
            None,
            PackFilters::default(),
        )
        .expect_err("invalid DDS should fail");
        assert!(!err.is_empty());

        let leftovers: Vec<_> = fs::read_dir(dir.path())?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".out.ba2.payload")
            })
            .collect();
        assert!(leftovers.is_empty(), "leftover temp payload files found");

        Ok(())
    }

    #[test]
    fn pack_entries_rejects_rooted_archive_paths() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_path = dir.path().join("source.txt");
        fs::write(&source_path, b"source")?;

        for archive_path in [
            "../bad.txt",
            "./ ..",
            "/Meshes/a.nif",
            "\\Meshes\\a.nif",
            "\\\\server\\share\\a.nif",
        ] {
            let err = pack_archive_entries(
                &[PackEntrySpec {
                    source_path: source_path.clone(),
                    archive_path: archive_path.to_string(),
                    source_size: None,
                }],
                &dir.path().join("out.ba2"),
                "fo4",
                true,
                9,
                false,
                None,
                None,
            )
            .expect_err("unsafe archive path should fail");
            assert!(err.contains("unsafe archive path"));
        }

        assert_eq!(
            normalize_archive_entry_path("./Meshes/a.nif").map_err(anyhow::Error::msg)?,
            "Meshes/a.nif"
        );
        Ok(())
    }

    #[test]
    fn pack_filters_include_and_exclude_matching_prefixes() {
        let filters = PackFilters::new(vec!["Textures\\".to_string()], Vec::new());

        assert!(filters.matches("textures/foo/bar.dds"));
        assert!(filters.matches("TEXTURES\\foo\\bar.dds"));
        assert!(!filters.matches("meshes/foo.nif"));

        let filters = PackFilters::new(Vec::new(), vec!["Textures/".to_string()]);
        assert!(!filters.matches("textures/foo/bar.dds"));
        assert!(filters.matches("meshes/foo.nif"));
    }

    #[test]
    fn pack_filters_preserve_manifest_order_for_remaining_files() -> anyhow::Result<()> {
        let dir = TestDir::new();
        let source_dir = dir.path().join("src");
        fs::create_dir_all(source_dir.join("Textures"))?;
        fs::create_dir_all(source_dir.join("Meshes"))?;
        fs::create_dir_all(source_dir.join("Misc"))?;
        fs::write(source_dir.join("Textures").join("a.dds"), b"dds")?;
        fs::write(source_dir.join("Meshes").join("b.nif"), b"nif")?;
        fs::write(source_dir.join("Misc").join("c.txt"), b"txt")?;
        let manifest_path = dir.path().join("manifest.json");
        fs::write(
            &manifest_path,
            r#"["Misc\\c.txt","Textures\\a.dds","Meshes\\b.nif"]"#,
        )?;

        let filters = PackFilters::new(Vec::new(), vec!["textures".to_string()]);
        let entries = collect_files(&source_dir, Some(&manifest_path), &filters)
            .map_err(anyhow::Error::msg)?;
        let paths: Vec<_> = entries
            .iter()
            .map(|entry| entry.rel_backslash.as_str())
            .collect();

        assert_eq!(paths, vec!["Misc\\c.txt", "Meshes\\b.nif"]);
        Ok(())
    }

    fn riff_wave_payload(format_tag: u16) -> Vec<u8> {
        let mut fmt = Vec::with_capacity(16);
        fmt.extend_from_slice(&format_tag.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&44_100u32.to_le_bytes());
        fmt.extend_from_slice(&88_200u32.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());

        let mut payload = b"RIFF".to_vec();
        payload.extend_from_slice(&(fmt.len() as u32 + 12).to_le_bytes());
        payload.extend_from_slice(b"WAVEfmt ");
        payload.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        payload.extend_from_slice(&fmt);
        payload
    }

    fn atrac9_wave_payload() -> Vec<u8> {
        let mut fmt = vec![0_u8; 40];
        fmt[..2].copy_from_slice(&0xfffe_u16.to_le_bytes());
        fmt[24..40].copy_from_slice(&[
            0xd2, 0x42, 0xe1, 0x47, 0xba, 0x36, 0x8d, 0x4d, 0x88, 0xfc, 0x61, 0x65, 0x4f, 0x8c,
            0x83, 0x6c,
        ]);
        let mut payload = b"RIFF".to_vec();
        payload.extend_from_slice(&(fmt.len() as u32 + 12).to_le_bytes());
        payload.extend_from_slice(b"WAVEfmt ");
        payload.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        payload.extend_from_slice(&fmt);
        payload
    }

    #[test]
    fn playstation_archive_audio_policy() -> anyhow::Result<()> {
        let fuz = |audio: Vec<u8>| {
            let mut fuz = b"FUZE\x01\x00\x00\x00\x03\x00\x00\x00LIP".to_vec();
            fuz.extend_from_slice(&audio);
            fuz
        };
        let cases: [(&str, Vec<u8>, Option<&str>); 4] = [
            ("Sound/test.xwm", b"xwm".to_vec(), Some("do not support XWM audio")),
            (
                "Sound/Voice/test.fuz",
                fuz(riff_wave_payload(0x0162)),
                Some("must embed PCM WAV or ATRAC9 audio"),
            ),
            ("Sound/Voice/test.fuz", fuz(riff_wave_payload(1)), None),
            ("Sound/Voice/test.fuz", fuz(atrac9_wave_payload()), None),
        ];
        for (rel, payload, expected_error) in cases {
            let dir = TestDir::new();
            let source_dir = dir.path().join("source");
            let source_file = source_dir.join(rel);
            fs::create_dir_all(source_file.parent().unwrap())?;
            fs::write(&source_file, payload)?;

            let result = pack_archive(
                &source_dir,
                &dir.path().join("out.ba2"),
                "fo4ps",
                true,
                6,
                false,
                None,
                None,
                PackFilters::default(),
            );
            match expected_error {
                Some(message) => assert!(result.unwrap_err().contains(message), "{rel}"),
                None => assert_eq!(result.map_err(anyhow::Error::msg)?, 1),
            }
        }
        Ok(())
    }
}
