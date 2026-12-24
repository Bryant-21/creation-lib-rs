use crate::{
    containers::Bytes,
    derive,
    fo4::{
        self, Chunk, CompressionFormat, DX10Header, Error, File, FileHash, FileHeader, Format,
        GNMFHeader, Hash, Result, Version,
    },
    io::{Endian, Sink, Source},
    protocols::WString,
};
use bstr::BString;
use std::{
    collections::{BTreeSet, HashMap},
    hash::{DefaultHasher, Hasher},
    io::Write,
};

pub(crate) mod constants {
    use crate::cc;

    pub(crate) const MAGIC: u32 = cc::make_four(b"BTDX");

    pub(crate) const GNRL: u32 = cc::make_four(b"GNRL");
    pub(crate) const DX10: u32 = cc::make_four(b"DX10");
    pub(crate) const GNMF: u32 = cc::make_four(b"GNMF");

    pub(crate) const HEADER_SIZE_V1: usize = 0x18;
    pub(crate) const HEADER_SIZE_V2: usize = 0x20;
    pub(crate) const HEADER_SIZE_V3: usize = 0x24;

    pub(crate) const FILE_HEADER_SIZE_GNRL: u16 = 0x10;
    pub(crate) const FILE_HEADER_SIZE_DX10: u16 = 0x18;
    pub(crate) const FILE_HEADER_SIZE_GNMF: u16 = 0x30;

    pub(crate) const CHUNK_SIZE_GNRL: usize = 0x14;
    pub(crate) const CHUNK_SIZE_DX10: usize = 0x18;
    pub(crate) const CHUNK_SIZE_GNMF: usize = 0x18;

    pub(crate) const CHUNK_SENTINEL: u32 = 0xBAAD_F00D;
}

struct Offsets {
    strings: usize,
}

struct PayloadPlan {
    offsets: Vec<u64>,
    unique_indices: Vec<usize>,
    data_size: usize,
}

#[derive(Clone, Copy)]
struct SerializedChunkData<'this, 'bytes> {
    chunk: &'this Chunk<'bytes>,
}

impl SerializedChunkData<'_, '_> {
    fn eq_payload(&self, other: &Self) -> bool {
        self.chunk.decompressed_len() == other.chunk.decompressed_len()
            && self.chunk.as_bytes() == other.chunk.as_bytes()
    }

    fn signature(&self) -> (usize, u64) {
        let mut hasher = DefaultHasher::new();
        if let Some(len) = self.chunk.decompressed_len() {
            hasher.write_u8(1);
            hasher.write_usize(len);
        } else {
            hasher.write_u8(0);
        }
        hasher.write(self.chunk.as_bytes());
        (self.chunk.len(), hasher.finish())
    }
}

impl Offsets {
    #[must_use]
    pub fn new(archive: &Archive, options: Options, data_size: usize) -> Self {
        let chunks_offset = match options.version {
            Version::v1 | Version::v7 | Version::v8 => constants::HEADER_SIZE_V1,
            Version::v2 => constants::HEADER_SIZE_V2,
            Version::v3 => constants::HEADER_SIZE_V3,
        };

        let file_data_offset = {
            let (file_header_size, chunk_size) = match options.format {
                Format::GNRL => (constants::FILE_HEADER_SIZE_GNRL, constants::CHUNK_SIZE_GNRL),
                Format::DX10 => (constants::FILE_HEADER_SIZE_DX10, constants::CHUNK_SIZE_DX10),
                Format::GNMF => (constants::FILE_HEADER_SIZE_GNMF, constants::CHUNK_SIZE_GNMF),
            };
            let chunks_count: usize = archive.values().map(File::len).sum();
            chunks_offset
                + (archive.len() * usize::from(file_header_size))
                + (chunks_count * chunk_size)
        };

        let strings_offset = { file_data_offset + data_size };

        Self {
            strings: strings_offset,
        }
    }
}

struct Header {
    version: Version,
    format: Format,
    file_count: u32,
    string_table_offset: u64,
    compression_format: CompressionFormat,
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(transparent)]
pub struct OptionsBuilder(Options);

impl OptionsBuilder {
    #[must_use]
    pub fn build(self) -> Options {
        self.0
    }

    #[must_use]
    pub fn compression_format(mut self, compression_format: CompressionFormat) -> Self {
        self.0.compression_format = compression_format;
        self
    }

    #[must_use]
    pub fn format(mut self, format: Format) -> Self {
        self.0.format = format;
        self
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn share_data(mut self, share_data: bool) -> Self {
        self.0.share_data = share_data;
        self
    }

    #[must_use]
    pub fn strings(mut self, strings: bool) -> Self {
        self.0.strings = strings;
        self
    }

    #[must_use]
    pub fn version(mut self, version: Version) -> Self {
        self.0.version = version;
        self
    }
}

/// Options for writing an archive.
///
/// ```rust
/// use bsarchive_native::fo4::{ArchiveOptions, CompressionFormat, Format, Version};
///
/// // Write an archive for FO4/FO76, GNRL format
/// let _ = ArchiveOptions::builder()
///     .format(Format::GNRL)
///     .version(Version::v1)
///     .compression_format(CompressionFormat::Zip)
///     .build();
///
/// // Write an archive for FO4/FO76, DX10 format
/// let _ = ArchiveOptions::builder()
///     .format(Format::DX10)
///     .version(Version::v1)
///     .compression_format(CompressionFormat::Zip)
///     .build();
///
/// // Write an archive for SF, GNRL format
/// let _ = ArchiveOptions::builder()
///     .format(Format::GNRL)
///     .version(Version::v2)
///     .compression_format(CompressionFormat::Zip)
///     .build();
///
/// // Write an archive for SF, DX10 format
/// let _ = ArchiveOptions::builder()
///     .format(Format::DX10)
///     .version(Version::v3)
///     .compression_format(CompressionFormat::LZ4)
///     .build();
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    format: Format,
    version: Version,
    compression_format: CompressionFormat,
    strings: bool,
    share_data: bool,
}

impl Options {
    #[must_use]
    pub fn builder() -> OptionsBuilder {
        OptionsBuilder::new()
    }

    #[must_use]
    pub fn compression_format(&self) -> CompressionFormat {
        self.compression_format
    }

    #[must_use]
    pub fn format(&self) -> Format {
        self.format
    }

    #[must_use]
    pub fn strings(&self) -> bool {
        self.strings
    }

    #[must_use]
    pub fn share_data(&self) -> bool {
        self.share_data
    }

    #[must_use]
    pub fn version(&self) -> Version {
        self.version
    }
}

derive::key!(Key: FileHash);

impl Key<'_> {
    #[must_use]
    fn hash_in_place(name: &mut BString) -> FileHash {
        fo4::hash_file_in_place(name)
    }
}

type ReadResult<T> = (T, Options);
derive::archive! {
    Archive => ReadResult
    Map: (Key: FileHash) => File
}

impl<'bytes> Archive<'bytes> {
    pub fn write<Out>(&self, stream: &mut Out, options: &Options) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        self.write_impl(stream, options, None)
    }

    pub fn write_in_order<Out>(
        &self,
        stream: &mut Out,
        options: &Options,
        order: &[FileHash],
    ) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        self.write_impl(stream, options, Some(order))
    }

    fn ordered_entries<'this>(
        &'this self,
        order: Option<&[FileHash]>,
    ) -> Vec<(&'this Key<'bytes>, &'this File<'bytes>)> {
        let Some(order) = order else {
            return self.iter().collect();
        };

        let mut entries = Vec::with_capacity(self.len());
        let mut seen = BTreeSet::new();
        for hash in order {
            // A hash listed twice must still write one record: the header counts unique files.
            if !seen.insert(*hash) {
                continue;
            }
            if let Some((key, file)) = self.get_key_value(hash) {
                entries.push((key, file));
            }
        }

        for (key, file) in self {
            if !seen.contains(key.hash()) {
                entries.push((key, file));
            }
        }

        entries
    }

    fn write_impl<Out>(
        &self,
        stream: &mut Out,
        options: &Options,
        order: Option<&[FileHash]>,
    ) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        let entries = self.ordered_entries(order);
        let payloads: Vec<_> = entries
            .iter()
            .flat_map(|(_, file)| file.iter())
            .map(|chunk| SerializedChunkData { chunk })
            .collect();
        let payload_plan = self.make_payload_plan(&payloads, *options)?;
        let mut sink = Sink::new(stream);
        let (header, _offsets) = self.make_header(*options, payload_plan.data_size)?;
        Self::write_header(&mut sink, &header)?;

        let mut chunk_index = 0usize;
        for (key, file) in &entries {
            Self::write_file(
                &mut sink,
                &header,
                &payload_plan,
                &mut chunk_index,
                key.hash(),
                file,
            )?;
        }

        for &index in &payload_plan.unique_indices {
            sink.write_bytes(payloads[index].chunk.as_bytes())?;
        }

        if options.strings {
            for (key, _) in entries {
                sink.write_protocol::<WString>(key.name(), Endian::Little)?;
            }
        }

        Ok(())
    }

    fn make_header(&self, options: Options, data_size: usize) -> Result<(Header, Offsets)> {
        let offsets = Offsets::new(self, options, data_size);
        Ok((
            Header {
                version: options.version,
                format: options.format,
                file_count: self.len().try_into()?,
                string_table_offset: if options.strings {
                    offsets.strings as u64
                } else {
                    0
                },
                compression_format: options.compression_format,
            },
            offsets,
        ))
    }

    fn make_payload_plan(
        &self,
        payloads: &[SerializedChunkData<'_, 'bytes>],
        options: Options,
    ) -> Result<PayloadPlan> {
        let mut next_offset = match options.version {
            Version::v1 | Version::v7 | Version::v8 => constants::HEADER_SIZE_V1,
            Version::v2 => constants::HEADER_SIZE_V2,
            Version::v3 => constants::HEADER_SIZE_V3,
        };
        let (file_header_size, chunk_size) = match options.format {
            Format::GNRL => (constants::FILE_HEADER_SIZE_GNRL, constants::CHUNK_SIZE_GNRL),
            Format::DX10 => (constants::FILE_HEADER_SIZE_DX10, constants::CHUNK_SIZE_DX10),
            Format::GNMF => (constants::FILE_HEADER_SIZE_GNMF, constants::CHUNK_SIZE_GNMF),
        };
        let files_len = self.len();
        let chunks_count = payloads.len();
        next_offset += (files_len * usize::from(file_header_size)) + (chunks_count * chunk_size);

        let base_offset = next_offset;
        let mut offsets = Vec::with_capacity(payloads.len());
        let mut unique_indices = Vec::with_capacity(payloads.len());
        let mut seen: HashMap<(usize, u64), Vec<usize>> = HashMap::new();

        for (index, payload) in payloads.iter().enumerate() {
            let signature = payload.signature();
            let existing = if options.share_data {
                seen.get(&signature).and_then(|candidates| {
                    candidates
                        .iter()
                        .copied()
                        .find(|&candidate| payload.eq_payload(&payloads[candidate]))
                })
            } else {
                None
            };

            let offset = if let Some(existing) = existing {
                offsets[existing]
            } else {
                let offset: u64 = next_offset.try_into()?;
                next_offset = next_offset
                    .checked_add(payload.chunk.len())
                    .ok_or(Error::IntegralOverflow)?;
                unique_indices.push(index);
                if options.share_data {
                    seen.entry(signature).or_default().push(index);
                }
                offset
            };

            offsets.push(offset);
        }

        Ok(PayloadPlan {
            offsets,
            unique_indices,
            data_size: next_offset - base_offset,
        })
    }

    fn write_chunk<Out>(
        sink: &mut Sink<Out>,
        header: &Header,
        data_offset: u64,
        chunk: &Chunk<'bytes>,
    ) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        let (compressed_size, decompressed_size): (u32, u32) =
            if let Some(decompressed_len) = chunk.decompressed_len() {
                (chunk.len().try_into()?, decompressed_len.try_into()?)
            } else {
                (0, chunk.len().try_into()?)
            };
        sink.write(
            &(data_offset, compressed_size, decompressed_size),
            Endian::Little,
        )?;

        match (header.format, &chunk.mips) {
            (Format::GNRL, None) => (),
            (Format::DX10 | Format::GNMF, Some(mips)) => {
                sink.write(&(*mips.start(), *mips.end()), Endian::Little)?;
            }
            _ => {
                return Err(Error::FormatMismatch);
            }
        }

        sink.write(&constants::CHUNK_SENTINEL, Endian::Little)?;
        Ok(())
    }

    fn write_file<Out>(
        sink: &mut Sink<Out>,
        header: &Header,
        payload_plan: &PayloadPlan,
        chunk_index: &mut usize,
        hash: &FileHash,
        file: &File<'bytes>,
    ) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        Self::write_hash(sink, hash)?;

        let chunk_count: u8 = file.len().try_into()?;
        let chunk_size = match header.format {
            Format::GNRL => constants::FILE_HEADER_SIZE_GNRL,
            Format::DX10 => constants::FILE_HEADER_SIZE_DX10,
            Format::GNMF => constants::FILE_HEADER_SIZE_GNMF,
        };
        sink.write(&(0u8, chunk_count, chunk_size), Endian::Little)?;

        match (header.format, &file.header) {
            (Format::GNRL, FileHeader::GNRL) => (),
            (Format::DX10, FileHeader::DX10(x)) => {
                sink.write(
                    &(
                        x.height,
                        x.width,
                        x.mip_count,
                        x.format,
                        x.flags,
                        x.tile_mode,
                    ),
                    Endian::Little,
                )?;
            }
            (Format::GNMF, FileHeader::GNMF(x)) => {
                sink.write(&x.metadata, Endian::Little)?;
            }
            (_, _) => {
                return Err(Error::FormatMismatch);
            }
        }

        for chunk in file {
            Self::write_chunk(sink, header, payload_plan.offsets[*chunk_index], chunk)?;
            *chunk_index += 1;
        }

        Ok(())
    }

    fn write_hash<Out>(sink: &mut Sink<Out>, hash: &Hash) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        sink.write(&(hash.file, hash.extension, hash.directory), Endian::Little)?;
        Ok(())
    }

    fn write_header<Out>(sink: &mut Sink<Out>, header: &Header) -> Result<()>
    where
        Out: ?Sized + Write,
    {
        let format = match header.format {
            Format::GNRL => constants::GNRL,
            Format::DX10 => constants::DX10,
            Format::GNMF => constants::GNMF,
        };

        sink.write(
            &(
                constants::MAGIC,
                header.version as u32,
                format,
                header.file_count,
                header.string_table_offset,
            ),
            Endian::Little,
        )?;

        if matches!(header.version, Version::v2 | Version::v3) {
            sink.write(&1u64, Endian::Little)?;
        }

        if header.version == Version::v3 {
            let format: u32 = match header.compression_format {
                CompressionFormat::Zip | CompressionFormat::LZ4Frame => 0,
                CompressionFormat::LZ4 => 3,
            };
            sink.write(&format, Endian::Little)?;
        }

        Ok(())
    }

    fn do_read<In>(source: &mut In) -> Result<ReadResult<Self>>
    where
        In: ?Sized + Source<'bytes>,
    {
        let header = Self::read_header(source)?;
        let mut map = Map::default();
        let mut strings: usize = header.string_table_offset.try_into()?;
        for _ in 0..header.file_count {
            let (key, value) = Self::read_file(source, &header, &mut strings)?;
            map.insert(key, value);
        }

        Ok((
            Self { map },
            Options {
                format: header.format,
                version: header.version,
                compression_format: header.compression_format,
                strings: header.string_table_offset != 0,
                share_data: false,
            },
        ))
    }

    fn read_chunk<In>(source: &mut In, header: &Header) -> Result<Chunk<'bytes>>
    where
        In: ?Sized + Source<'bytes>,
    {
        let (data_offset, compressed_size, decompressed_size): (u64, u32, u32) =
            source.read(Endian::Little)?;
        let mips = match header.format {
            Format::GNRL => None,
            Format::DX10 | Format::GNMF => {
                let (mip_first, mip_last) = source.read(Endian::Little)?;
                Some(mip_first..=mip_last)
            }
        };

        let sentinel = source.read(Endian::Little)?;
        if sentinel != constants::CHUNK_SENTINEL {
            return Err(Error::InvalidChunkSentinel(sentinel));
        }

        let bytes = source.save_restore_position(|source| -> Result<Bytes<'bytes>> {
            source.seek_absolute(data_offset.try_into()?)?;
            let len = if compressed_size == 0 {
                decompressed_size
            } else {
                compressed_size
            };
            let bytes = source.read_bytes(len as usize)?;
            Ok(bytes)
        })??;
        let decompressed_len = (compressed_size != 0).then_some(decompressed_size as usize);
        let bytes = bytes.into_compressable(decompressed_len);

        Ok(Chunk { bytes, mips })
    }

    fn read_file<In>(
        source: &mut In,
        header: &Header,
        strings: &mut usize,
    ) -> Result<(Key<'bytes>, File<'bytes>)>
    where
        In: ?Sized + Source<'bytes>,
    {
        let name = if *strings == 0 {
            Bytes::default()
        } else {
            source.save_restore_position(|source| -> Result<Bytes<'bytes>> {
                source.seek_absolute(*strings)?;
                let name = source.read_protocol::<WString>(Endian::Little)?;
                *strings = source.stream_position();
                Ok(name)
            })??
        };

        let hash = Self::read_hash(source)?;
        let (_, chunk_count, chunk_size): (u8, u8, u16) = source.read(Endian::Little)?;
        if !matches!(
            (header.format, chunk_size),
            (Format::GNRL, constants::FILE_HEADER_SIZE_GNRL)
                | (Format::DX10, constants::FILE_HEADER_SIZE_DX10)
                | (Format::GNMF, constants::FILE_HEADER_SIZE_GNMF)
        ) {
            return Err(Error::InvalidChunkSize(chunk_size));
        }

        let file_header = match header.format {
            Format::GNRL => FileHeader::GNRL,
            Format::DX10 => {
                let (height, width, mip_count, format, flags, tile_mode) =
                    source.read(Endian::Little)?;
                DX10Header {
                    height,
                    width,
                    mip_count,
                    format,
                    flags,
                    tile_mode,
                }
                .into()
            }
            Format::GNMF => {
                let metadata = source.read(Endian::Little)?;
                GNMFHeader { metadata }.into()
            }
        };

        let mut chunks = Vec::with_capacity(chunk_count.into());
        for _ in 0..chunk_count {
            let chunk = Self::read_chunk(source, header)?;
            chunks.push(chunk);
        }

        Ok((
            Key {
                hash: hash.into(),
                name,
            },
            File {
                chunks,
                header: file_header,
            },
        ))
    }

    fn read_hash<In>(source: &mut In) -> Result<Hash>
    where
        In: ?Sized + Source<'bytes>,
    {
        let (file, extension, directory) = source.read(Endian::Little)?;
        Ok(Hash {
            file,
            extension,
            directory,
        })
    }

    pub(crate) fn entry_count_from_header(bytes: &'bytes [u8]) -> Result<usize> {
        let mut source = crate::io::BorrowedSource::from(bytes);
        Ok(Self::read_header(&mut source)?.file_count as usize)
    }

    fn read_header<In>(source: &mut In) -> Result<Header>
    where
        In: ?Sized + Source<'bytes>,
    {
        let (magic, version, contents_format, file_count, string_table_offset) =
            source.read(Endian::Little)?;

        if magic != constants::MAGIC {
            return Err(Error::InvalidMagic(magic));
        }

        let format = match contents_format {
            constants::GNRL => Format::GNRL,
            constants::DX10 => Format::DX10,
            constants::GNMF => Format::GNMF,
            _ => return Err(Error::InvalidFormat(contents_format)),
        };

        let version = match version {
            1 => Version::v1,
            2 => Version::v2,
            3 => Version::v3,
            7 => Version::v7,
            8 => Version::v8,
            _ => return Err(Error::InvalidVersion(version)),
        };

        if matches!(version, Version::v2 | Version::v3) {
            source.read::<u64>(Endian::Little)?;
        }

        let compression_format = if version == Version::v3 {
            let format: u32 = source.read(Endian::Little)?;
            if format == 3 {
                CompressionFormat::LZ4
            } else {
                CompressionFormat::Zip
            }
        } else {
            CompressionFormat::Zip
        };

        Ok(Header {
            version,
            format,
            file_count,
            string_table_offset,
            compression_format,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Borrowed, CompressionResult, cc,
        fo4::{
            Archive, ArchiveKey, ArchiveOptions, CompressionFormat, Error, File, FileHeader,
            FileReadOptions, Format, Version,
        },
        prelude::*,
    };
    use anyhow::Context as _;
    use bstr::ByteSlice as _;
    use core::mem;
    use directxtex::DXGI_FORMAT;
    use memmap2::Mmap;
    use std::{
        ffi::OsString,
        fs,
        io::{self, Read as _},
        path::{Path, PathBuf},
        str::FromStr as _,
    };
    use walkdir::WalkDir;

    #[test]
    fn chunking_strategy() -> anyhow::Result<()> {
        let file = {
            let options = FileReadOptions::builder()
                .format(Format::DX10)
                .compression_result(CompressionResult::Compressed)
                .build();
            File::read(Path::new("data/fo4_chunk_test/test.dds"), &options)
                .context("failed to read file")?
        };

        let FileHeader::DX10(header) = &file.header else {
            anyhow::bail!("file was not dx10");
        };
        assert_eq!(header.mip_count, 11);
        assert_eq!(
            header.format,
            DXGI_FORMAT::DXGI_FORMAT_BC1_UNORM.bits() as u8
        );
        assert_eq!(file.len(), 3);

        let mut index = 0;
        let mut next_chunk = || {
            let chunk = &file[index];
            index += 1;
            let Some(mips) = &chunk.mips else {
                anyhow::bail!("chunk was missing mips");
            };
            Ok((chunk, mips))
        };

        let (chunk, mips) = next_chunk()?;
        assert_eq!(chunk.decompressed_len(), Some(0x8_0000));
        assert_eq!(*mips, 0..=0);

        let (chunk, mips) = next_chunk()?;
        assert_eq!(chunk.decompressed_len(), Some(0x2_0000));
        assert_eq!(*mips, 1..=1);

        let (chunk, mips) = next_chunk()?;
        assert_eq!(chunk.decompressed_len(), Some(0xAAB8));
        assert_eq!(*mips, 2..=10);

        Ok(())
    }

    #[test]
    fn archives_with_compression() -> anyhow::Result<()> {
        let root_path = Path::new("data/fo4_compression_test");
        for archive_name in ["normal.ba2", "xbox.ba2"] {
            let (archive, options) = Archive::read(root_path.join(archive_name).as_path())
                .context("failed to read archive")?;
            assert_eq!(options.format(), Format::GNRL);
            assert_eq!(options.compression_format(), CompressionFormat::Zip);

            let root_path = root_path.join("data");
            for file_path in WalkDir::new(&root_path) {
                if let Ok(file_path) = file_path {
                    let metadata = file_path.metadata().with_context(|| {
                        format!(
                            "failed to get metadata for file path: {:?}",
                            file_path.path()
                        )
                    })?;
                    if metadata.is_file() {
                        let key = file_path
                            .path()
                            .strip_prefix(&root_path)
                            .with_context(|| {
                                format!(
                                "failed to strip prefix ({root_path:?}) from path ({file_path:?})"
                            )
                            })?
                            .as_os_str();
                        let file = archive
                            .get(&ArchiveKey::from(key.as_encoded_bytes()))
                            .with_context(|| format!("failed to get file with key: {key:?}"))?;
                        assert_eq!(file.len(), 1);

                        let chunk = &file[0];
                        assert!(chunk.is_compressed());
                        let chunk = chunk.decompress(&Default::default()).with_context(|| {
                            format!("failed to decompress chunk for file: {file_path:?}")
                        })?;
                        assert!(chunk.is_decompressed());
                        assert_eq!(chunk.len() as u64, metadata.len());

                        let mut original_data = Vec::new();
                        fs::File::open(file_path.path())
                            .with_context(|| format!("failed to open file: {file_path:?}"))?
                            .read_to_end(&mut original_data)
                            .with_context(|| format!("failed to read from file: {file_path:?}"))?;
                        assert_eq!(chunk.len(), original_data.len());
                        assert_eq!(chunk.as_bytes(), &original_data);
                    }
                }
            }
        }

        Ok(())
    }

    #[allow(non_camel_case_types, non_snake_case)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct DDS_PIXELFORMAT {
        dwSize: u32,
        dwFlags: u32,
        dwFourCC: u32,
        dwRGBBitCount: u32,
        dwRBitMask: u32,
        dwGBitMask: u32,
        dwBBitMask: u32,
        dwABitMask: u32,
    }

    #[allow(non_camel_case_types, non_snake_case)]
    #[derive(Clone, Copy, Debug)]
    struct DDS_HEADER {
        dwSize: u32,
        dwFlags: u32,
        dwHeight: u32,
        dwWidth: u32,
        dwPitchOrLinearSize: u32,
        dwDepth: u32,
        dwMipMapCount: u32,
        #[allow(unused)]
        dwReserved1: [u32; 11],
        ddspf: DDS_PIXELFORMAT,
        dwCaps: u32,
        dwCaps2: u32,
        dwCaps3: u32,
        dwCaps4: u32,
        #[allow(unused)]
        dwReserved2: u32,
    }

    impl Eq for DDS_HEADER {}

    impl PartialEq for DDS_HEADER {
        fn eq(&self, other: &Self) -> bool {
            macro_rules! compare {
                ($name:ident) => {
                    self.$name == other.$name
                };
            }

            compare!(dwSize)
                && compare!(dwFlags)
                && compare!(dwHeight)
                && compare!(dwWidth)
                && compare!(dwPitchOrLinearSize)
                && compare!(dwDepth)
                && compare!(dwMipMapCount)
                && compare!(ddspf)
                && compare!(dwCaps)
                && compare!(dwCaps2)
                && compare!(dwCaps3)
                && compare!(dwCaps4)
        }
    }

    #[allow(non_camel_case_types, non_snake_case)]
    #[derive(Clone, Copy, Debug)]
    struct DDS_HEADER_DXT10 {
        dxgiFormat: DXGI_FORMAT,
        resourceDimension: u32,
        miscFlag: u32,
        arraySize: u32,
        #[allow(unused)]
        miscFlags2: u32,
    }

    impl Eq for DDS_HEADER_DXT10 {}

    impl PartialEq for DDS_HEADER_DXT10 {
        fn eq(&self, other: &Self) -> bool {
            macro_rules! compare {
                ($name:ident) => {
                    self.$name == other.$name
                };
            }

            compare!(dxgiFormat)
                && compare!(resourceDimension)
                && compare!(miscFlag)
                && compare!(arraySize)
        }
    }

    #[allow(non_snake_case)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct DDS9Header {
        dwMagic: u32,
        header: DDS_HEADER,
    }

    #[allow(non_snake_case)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct DDS10Header {
        header9: DDS9Header,
        header10: DDS_HEADER_DXT10,
    }

    #[test]
    fn pack_unpack_texture_archives() -> anyhow::Result<()> {
        let root = Path::new("data/fo4_dds_test");
        let original = {
            let fd = fs::File::open(root.join("in.ba2")).context("failed to open archive")?;
            unsafe { Mmap::map(&fd) }.context("failed to map archive")?
        };

        let (archive, options) =
            Archive::read(Borrowed(&original[..])).context("failed to read archive")?;
        assert_eq!(options.format(), Format::DX10);
        assert_eq!(options.compression_format(), CompressionFormat::Zip);

        {
            let file_name = "Fence006_1K_Roughness.dds";
            let original = {
                let fd = fs::File::open(root.join(file_name)).context("failed to open file")?;
                unsafe { Mmap::map(&fd) }.context("failed to map file")?
            };
            let file = {
                let from_archive = archive
                    .get(&ArchiveKey::from(file_name))
                    .context("failed to get file from archive")?;
                assert!(!from_archive.is_empty());
                for chunk in from_archive {
                    assert!(chunk.is_decompressed());
                }

                let options = FileReadOptions::builder().format(Format::DX10).build();
                let from_disk =
                    File::read(Borrowed(&original), &options).context("failed to read file")?;
                assert_eq!(from_disk.header, from_archive.header);
                assert_eq!(from_disk.len(), from_archive.len());
                for (disk, archived) in from_disk.iter().zip(from_archive) {
                    assert_eq!(disk.mips, archived.mips);
                    assert_eq!(disk.as_bytes(), archived.as_bytes());
                }

                from_archive
            };
            let copy = {
                let mut v = Vec::new();
                file.write(&mut v, &Default::default())
                    .context("failed to write file")?;
                v
            };
            assert_eq!(original.len(), copy.len());

            let header_size = mem::size_of::<DDS10Header>();
            let get_header = |bytes: &[u8]| unsafe {
                bytes[..header_size]
                    .as_ptr()
                    .cast::<DDS10Header>()
                    .read_unaligned()
            };
            let original_header = get_header(&original[..]);
            let copy_header = get_header(&copy);
            assert_eq!(original_header, copy_header);
            assert_eq!(&original[header_size..], &copy[header_size..]);
        }

        let copy = {
            let mut v = Vec::new();
            archive
                .write(&mut v, &options)
                .context("failed to write archive")?;
            v
        };

        assert_eq!(original.len(), copy.len());
        assert_eq!(&original[..], &copy);

        Ok(())
    }

    // A 512x512 DXT5 cube map with ten mips behind a DX9 header; the block bytes come from `seed`.
    fn dxt5_cube_map(seed: u32) -> Vec<u8> {
        const SIDE: u32 = 512;
        const MIPS: u32 = 10;
        let mut dds = b"DDS ".to_vec();
        let header: [u32; 31] = [
            124, 0x000A_1007, SIDE, SIDE, SIDE * SIDE, 1, MIPS, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            32, 0x4, u32::from_le_bytes(*b"DXT5"), 0, 0, 0, 0, 0,
            0x0040_1008, 0xFE00, 0, 0, 0,
        ];
        for field in header {
            dds.extend_from_slice(&field.to_le_bytes());
        }
        let mut state = seed;
        for _face in 0..6 {
            for mip in 0..MIPS {
                let blocks = ((SIDE >> mip) / 4).max(1);
                for _ in 0..blocks * blocks * 16 {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    dds.push(state as u8);
                }
            }
        }
        dds
    }

    #[test]
    fn dx9() -> anyhow::Result<()> {
        let dx9 = {
            let fd = fs::File::open("data/fo4_dx9_test/dx9.dds").context("failed to open file: dx9.dds")?;
            unsafe { Mmap::map(&fd) }.context("failed to map file: dx9.dds")?
        };
        let textures = [
            ("dx9.dds", dx9.to_vec()),
            ("cube map a", dxt5_cube_map(0x1234_5678)),
            ("cube map b", dxt5_cube_map(0x9E37_79B9)),
        ];
        for (file_name, original) in textures {
            let copy = {
                let options = FileReadOptions::builder().format(Format::DX10).build();
                let file = File::read(Borrowed(&original[..]), &options)
                    .with_context(|| format!("failed to read file: {file_name}"))?;
                let mut v = Vec::new();
                file.write(&mut v, &Default::default())
                    .with_context(|| format!("failed to write file: {file_name}"))?;
                v
            };

            assert_eq!(original.len(), copy.len());
            let first = original.iter().zip(&copy).position(|(a, b)| a != b);
            assert!(first.is_none(), "{file_name}: first difference at byte {first:?}");
        }

        Ok(())
    }

    #[test]
    fn malformed_archives_are_rejected() {
        let cases: [(&str, fn(&Error) -> bool); 6] = [
            ("invalid_exhausted.ba2", |err| {
                matches!(err, Error::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof)
            }),
            ("invalid_format.ba2", |err| {
                matches!(err, Error::InvalidFormat(x) if *x == cc::make_four(b"BLAH"))
            }),
            ("invalid_magic.ba2", |err| {
                matches!(err, Error::InvalidMagic(x) if *x == cc::make_four(b"BLAH"))
            }),
            ("invalid_sentinel.ba2", |err| {
                matches!(err, Error::InvalidChunkSentinel(0xDEADBEEF))
            }),
            ("invalid_size.ba2", |err| {
                matches!(err, Error::InvalidChunkSize(0xCCCC))
            }),
            ("invalid_version.ba2", |err| {
                matches!(err, Error::InvalidVersion(0x101))
            }),
        ];
        for (name, expected) in cases {
            let path = Path::new("data/fo4_invalid_test").join(name);
            match Archive::read(path.as_path()) {
                Err(err) => assert!(expected(&err), "{name}: unexpected error {err}"),
                Ok(_) => panic!("{name}: read should have failed"),
            }
        }
    }

    #[test]
    fn string_tables_are_optional() -> anyhow::Result<()> {
        let root = Path::new("data/fo4_missing_string_table_test");
        let original = {
            let fd = fs::File::open(root.join("in.ba2")).context("failed to open archive")?;
            unsafe { Mmap::map(&fd) }.context("failed to map archive")?
        };

        let (archive, options) = {
            let (archive, options) =
                Archive::read(Borrowed(&original[..])).context("failed to read archive")?;
            assert_eq!(options.format(), Format::GNRL);

            let file_name = "misc/example.txt";
            let (key, file) = archive
                .get_key_value(&ArchiveKey::from("misc/example.txt"))
                .context("failed to get file")?;
            assert!(key.name().is_empty());
            assert_eq!(file.len(), 1);

            let chunk = &file[0];
            let mapped = {
                let fd = fs::File::open(root.join("data").join(file_name))
                    .context("failed to open original file")?;
                unsafe { Mmap::map(&fd) }.context("failed to map file")?
            };

            assert!(chunk.is_decompressed());
            assert_eq!(chunk.len(), mapped.len());
            assert_eq!(chunk.as_bytes(), &mapped[..]);

            (archive, options)
        };

        let copy = {
            let mut v = Vec::new();
            archive
                .write(&mut v, &options)
                .context("failed to write archive")?;
            v
        };

        assert_eq!(copy.len(), original.len());
        assert_eq!(copy, &original[..]);

        Ok(())
    }

    #[test]
    fn next_gen_update() -> anyhow::Result<()> {
        let root = Path::new("data/fo4_next_gen_test");
        let options = [
            (Format::DX10, Version::v7),
            (Format::DX10, Version::v8),
            (Format::GNRL, Version::v7),
            (Format::GNRL, Version::v8),
        ];

        for (format, version) in options {
            let format_str = match format {
                Format::GNRL => "gnrl",
                Format::DX10 => "dx10",
                Format::GNMF => "gnmf",
            };
            let archive_path = root.join(format!("{format_str}_v{}.ba2", version as u32));
            let (archive, meta) = Archive::read(archive_path.as_path())
                .with_context(|| format!("failed to read archive: {archive_path:?}"))?;
            assert_eq!(meta.version(), version);
            assert_eq!(meta.format(), format);

            let files: &[_] = match format {
                Format::GNRL => &["License.txt", "SampleA.png"],
                Format::DX10 => &["Fence006_1K_Roughness.dds"],
                Format::GNMF => &[],
            };
            assert_eq!(archive.len(), files.len());
            for file_name in files {
                let key: ArchiveKey = file_name.as_bytes().into();
                let file = archive.get(&key).with_context(|| {
                    format!("failed to get file '{file_name}' from archive '{archive_path:?}'")
                })?;

                if format == Format::DX10 {
                    continue;
                }

                let from_archive = {
                    let mut v = Vec::new();
                    file.write(&mut v, &meta.into()).with_context(|| {
                        format!(
                            "failed to write file '{file_name}' from archive '{archive_path:?}'"
                        )
                    })?;
                    v
                };
                let from_archive = &from_archive[..];

                let on_disk = {
                    let file_path = root.join(format!("{format_str}/{file_name}"));
                    let file = fs::File::open(&file_path)
                        .with_context(|| format!("failed to open file: {file_path:?}"))?;
                    unsafe { Mmap::map(&file) }
                        .with_context(|| format!("failed to map file: {file_path:?}"))?
                };
                let on_disk = &on_disk[..];

                assert_eq!(on_disk.len(), from_archive.len());
                assert_eq!(on_disk, from_archive);
            }
        }

        Ok(())
    }

    #[test]
    fn write_general_archives() -> anyhow::Result<()> {
        let root = Path::new("data/fo4_write_test/data");

        struct Info {
            key: ArchiveKey<'static>,
            path: OsString,
        }

        impl Info {
            #[must_use]
            fn new(file: u32, extension: &[u8], directory: u32, path: &str) -> Self {
                let key: ArchiveKey = path.into();
                assert_eq!(key.hash().file, file);
                assert_eq!(key.hash().extension, cc::make_four(extension));
                assert_eq!(key.hash().directory, directory);
                Self {
                    key,
                    path: OsString::from_str(path).unwrap(),
                }
            }
        }

        let infos = [
            Info::new(
                0x35B94567,
                b"png",
                0x5FE2DC26,
                "Background/background_tilemap.png",
            ),
            Info::new(
                0x53D5F897,
                b"png",
                0xD9A32978,
                "Characters/character_0003.png",
            ),
            Info::new(0x36F72750, b"txt", 0x60648919, "Construct 3/Readme.txt"),
            Info::new(0xCA042B67, b"txt", 0x29246A47, "Share/License.txt"),
            Info::new(0xDA3773A6, b"png", 0x0B0A447E, "Tilemap/tiles.png"),
            Info::new(0x785183FF, b"png", 0xDA3773A6, "Tiles/tile_0003.png"),
        ];

        let mappings: Vec<_> = infos
            .iter()
            .map(|info| {
                let path: PathBuf = [root.as_os_str(), info.path.as_ref()].into_iter().collect();
                let fd = fs::File::open(&path)
                    .with_context(|| format!("failed to open file: {path:?}"))?;
                let map = unsafe { Mmap::map(&fd) }
                    .with_context(|| format!("failed to memory map file: {path:?}"))?;
                Ok(map)
            })
            .collect::<anyhow::Result<_>>()?;
        let main: Archive = infos
            .iter()
            .zip(&mappings)
            .map(|(info, mapping)| {
                let file = File::read(Borrowed(&mapping[..]), &Default::default())?;
                Ok((info.key.clone(), file))
            })
            .collect::<anyhow::Result<_>>()?;

        let test = |strings: bool| -> anyhow::Result<()> {
            let buffer = {
                let mut v = Vec::new();
                let options = ArchiveOptions::builder().strings(strings).build();
                main.write(&mut v, &options)
                    .context("failed to write archive to buffer")?;
                v
            };

            let (child, options) =
                Archive::read(Borrowed(&buffer)).context("failed to read archive from buffer")?;
            assert_eq!(options.strings(), strings);
            assert_eq!(main.len(), child.len());

            for (info, mapping) in infos.iter().zip(&mappings) {
                let file = child.get_key_value(&info.key).with_context(|| {
                    format!("failed to get file: {}", info.key.name().to_str_lossy())
                })?;
                assert_eq!(file.0.hash(), info.key.hash());
                assert_eq!(file.1.len(), 1);
                if strings {
                    assert_eq!(file.0.name(), info.key.name());
                }

                let chunk = &file.1[0];
                let decompressed_chunk = if chunk.is_compressed() {
                    let result = chunk.decompress(&Default::default()).with_context(|| {
                        format!(
                            "failed to decompress chunk: {}",
                            info.key.name().to_str_lossy()
                        )
                    })?;
                    Some(result)
                } else {
                    None
                };
                let decompressed_bytes = decompressed_chunk.as_ref().unwrap_or(chunk).as_bytes();
                assert_eq!(decompressed_bytes, &mapping[..]);
            }

            Ok(())
        };

        test(true)?;
        test(false)?;

        Ok(())
    }

    #[test]
    fn write_with_shared_data_reuses_duplicate_chunks() -> anyhow::Result<()> {
        let payload = b"duplicate payload for fo4";
        let file_a = File::read(Borrowed(payload.as_slice()), &Default::default())?;
        let file_b = File::read(Borrowed(payload.as_slice()), &Default::default())?;
        let archive: Archive = [
            (ArchiveKey::from("misc/first.txt"), file_a),
            (ArchiveKey::from("misc/second.txt"), file_b),
        ]
        .into_iter()
        .collect();

        let plain = {
            let mut bytes = Vec::new();
            archive.write(&mut bytes, &ArchiveOptions::builder().strings(true).build())?;
            bytes
        };

        let shared = {
            let mut bytes = Vec::new();
            archive.write(
                &mut bytes,
                &ArchiveOptions::builder()
                    .share_data(true)
                    .strings(true)
                    .build(),
            )?;
            bytes
        };

        assert!(shared.len() < plain.len());

        let (shared_archive, options) = Archive::read(Borrowed(&shared))?;
        assert!(!options.share_data());
        let write_options: crate::fo4::FileWriteOptions = options.into();
        for name in ["misc/first.txt", "misc/second.txt"] {
            let file = shared_archive
                .get(&ArchiveKey::from(name))
                .with_context(|| format!("failed to get shared-data file: {name}"))?;
            let mut bytes = Vec::new();
            file.write(&mut bytes, &write_options)?;
            assert_eq!(bytes, payload);
        }

        Ok(())
    }

}
