use super::{ArchiveReader, OpenArchive, normalize_lookup, open_archive_file};
use crate::{containers::CompressableBytes, fo4};
use std::{collections::HashMap, fs::File, io, ops::Range, path::Path};

/// A member's chunks as the archive stores them, for copying into another BA2 without recompressing.
pub struct StoredFile {
    pub header: fo4::FileHeader,
    pub payload: Vec<u8>,
    pub chunks: Vec<StoredChunk>,
}

pub struct StoredChunk {
    pub stored_len: u32,
    /// `None` for a chunk stored uncompressed.
    pub decompressed_len: Option<u32>,
    /// DX10 mip range, end exclusive.
    pub mips: Option<Range<u16>>,
}

/// An archive's member descriptors, read by positional IO: no mapping outlives `open`.
pub struct MountedArchive(Storage);

enum Storage {
    Ba2 {
        source: File,
        format: fo4::Format,
        compression: fo4::ChunkCompressionOptions,
        files: Vec<Option<Member>>,
        chunks: Vec<Chunk>,
    },
    Other(ArchiveReader),
}

struct Member {
    chunks: Range<usize>,
    texture: Option<fo4::DX10Header>,
    header_probe: bool,
}

struct Chunk {
    offset: u64,
    stored: u32,
    decompressed: Option<u32>,
    mips: Option<Range<u16>>,
}

impl MountedArchive {
    pub fn open(path: &Path) -> Result<(Self, Vec<(String, u64)>), String> {
        let source = File::open(path).map_err(crate::incremental::io_at("open", path))?;
        let (archive, options) = match open_archive_file(&source)? {
            OpenArchive::Fo4(archive, options) if options.format() != fo4::Format::GNMF => (archive, options),
            inner => {
                let reader = ArchiveReader { inner };
                let names = reader.list_files_with_sizes();
                return Ok((Self(Storage::Other(reader)), names));
            }
        };
        // The normal parser validates offsets and resolves colliding archive records. Keep its
        // descriptors, then drop all mapped names and payload slices before processing any assets.
        let mut names = Vec::with_capacity(archive.len());
        let mut files = Vec::with_capacity(archive.len());
        let mut chunks = Vec::with_capacity(archive.len());
        let mut fallback_names = None;
        for (key, listed) in &archive {
            let name = normalize_lookup(&key.name().to_string());
            let header_len = listed.dds_header().ok().flatten().map_or(0, |h| h.len());
            let data_len: u64 = listed.iter().map(|c| c.decompressed_len().unwrap_or(c.len()) as u64).sum();
            // Match ArchiveReader's stored-hash lookup, including its first matching name fallback.
            let requested = name.trim_start_matches("./").trim_matches('/').trim_start_matches("./");
            let lookup = fo4::ArchiveKey::from(requested.as_bytes());
            let keyed = if key.hash() == lookup.hash() { Some(listed) } else { archive.get(&lookup) };
            let file = keyed.or_else(|| {
                let by_name = fallback_names.get_or_insert_with(|| {
                    let mut by_name = HashMap::with_capacity(archive.len());
                    for (key, file) in &archive {
                        by_name.entry(normalize_lookup(&key.name().to_string())).or_insert(file);
                    }
                    by_name
                });
                by_name.get(requested).copied()
            });
            names.push((name, header_len as u64 + data_len));
            let Some(file) = file else {
                files.push(None);
                continue;
            };
            let first = chunks.len();
            for chunk in file {
                chunks.push(Chunk {
                    offset: chunk.bytes.mapped_offset().ok_or("source chunk has no mapped offset")?,
                    stored: u32::try_from(chunk.len()).map_err(|e| e.to_string())?,
                    decompressed: chunk.decompressed_len().map(u32::try_from).transpose().map_err(|e| e.to_string())?,
                    mips: chunk.mips.as_ref().map(|mips| *mips.start()..mips.end().saturating_add(1)),
                });
            }
            files.push(Some(Member {
                chunks: first..chunks.len(),
                texture: match file.header {
                    fo4::FileHeader::DX10(header) => Some(header),
                    _ => None,
                },
                header_probe: keyed.is_some(),
            }));
        }
        let compression = fo4::FileWriteOptions::from(options).into();
        Ok((Self(Storage::Ba2 { source, format: options.format(), compression, files, chunks }), names))
    }

    /// `GNRL` or `DX10` for a BA2; `None` for a BSA.
    pub fn ba2_format(&self) -> Option<fo4::Format> {
        match &self.0 {
            Storage::Ba2 { format, .. } => Some(*format),
            Storage::Other(_) => None,
        }
    }

    /// Chunks member `index` is stored in (0 for a BSA or an unreadable row).
    pub fn chunk_count(&self, index: u32) -> usize {
        match &self.0 {
            Storage::Ba2 { files, .. } => files.get(index as usize).and_then(Option::as_ref).map_or(0, |member| member.chunks.len()),
            Storage::Other(_) => 0,
        }
    }

    /// Member `index` (a row of `open`'s list) exactly as stored; `None` for a BSA or an unreadable row.
    pub fn read_stored(&self, index: u32) -> Result<Option<StoredFile>, String> {
        let Storage::Ba2 { source, files, chunks, .. } = &self.0 else { return Ok(None) };
        let Some(member) = files.get(index as usize).and_then(Option::as_ref) else { return Ok(None) };
        let chunks = &chunks[member.chunks.clone()];
        let mut payload = vec![0; chunks.iter().map(|chunk| chunk.stored as usize).sum()];
        let mut stored = Vec::with_capacity(chunks.len());
        let mut at = 0;
        for chunk in chunks {
            let len = chunk.stored as usize;
            read_range(source, chunk.offset, &mut payload[at..at + len]).map_err(|e| e.to_string())?;
            at += len;
            stored.push(StoredChunk { stored_len: chunk.stored, decompressed_len: chunk.decompressed, mips: chunk.mips.clone() });
        }
        let header = member.texture.map_or(fo4::FileHeader::GNRL, fo4::FileHeader::DX10);
        Ok(Some(StoredFile { header, payload, chunks: stored }))
    }

    pub fn read(&self, index: u32, key: &str, head: Option<usize>) -> Result<Vec<u8>, String> {
        let (source, compression, member, chunks) = match &self.0 {
            Storage::Ba2 { source, compression, files, chunks, .. } => {
                let member = files[index as usize].as_ref().ok_or_else(|| format!("file not found in archive: {key}"))?;
                (source, compression, member, &chunks[member.chunks.clone()])
            }
            Storage::Other(reader) => return match head {
                Some(len) => reader.read_head(key, len),
                None => reader.read_file(key),
            },
        };
        let mut bytes = if let Some(texture) = member.texture {
            let mut header = fo4::File::dx10_header(texture).map_err(|e| e.to_string())?.into_vec();
            if let Some(len) = head.filter(|_| member.header_probe) {
                header.truncate(len);
                return Ok(header);
            }
            header
        } else {
            Vec::new()
        };
        let mut packed = Vec::new();
        for chunk in chunks {
            let stored = chunk.stored as usize;
            if let Some(decompressed) = chunk.decompressed {
                packed.resize(stored, 0);
                read_range(source, chunk.offset, &mut packed).map_err(|e| e.to_string())?;
                let data = fo4::Chunk {
                    bytes: CompressableBytes::from_borrowed(&packed, Some(decompressed as usize)),
                    mips: None,
                };
                data.decompress_into(&mut bytes, compression).map_err(|e| e.to_string())?;
            } else {
                let start = bytes.len();
                bytes.resize(start + stored, 0);
                read_range(source, chunk.offset, &mut bytes[start..]).map_err(|e| e.to_string())?;
            }
        }
        if let Some(len) = head {
            bytes.truncate(len);
        }
        Ok(bytes)
    }
}

/// Unpacks members from all over the archive. The game shows leftover video memory for a texture it cannot unpack and
/// reports nothing, so damage has to be found here.
pub fn check_archive(path: &Path) -> Result<(), String> {
    const SAMPLES: usize = 500;
    let (archive, names) = MountedArchive::open(path)?;
    for index in (0..names.len()).step_by(names.len().div_ceil(SAMPLES).max(1)) {
        let name = &names[index].0;
        archive.read(index as u32, name, None).map_err(|error| format!("{name}: {error}"))?;
    }
    Ok(())
}

fn read_range(file: &File, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
    while !out.is_empty() {
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, out, offset);
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, out, offset);
        match read {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                offset += n as u64;
                out = &mut out[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
