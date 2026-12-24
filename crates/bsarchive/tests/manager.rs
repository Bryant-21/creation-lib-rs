use bsarchive_native::archive_api::pack_archive_entries_impl;
use bsarchive_native::manager::BA2Manager;
use std::{fs, path::Path};

fn pack_member(archive: &Path, archive_type: &str, member: &str, payload: &[u8]) {
    pack_members(archive, archive_type, &[(member, payload)], false);
}

fn pack_members(archive: &Path, archive_type: &str, members: &[(&str, &[u8])], compress: bool) {
    let source_dir = archive.parent().unwrap().join("src");
    let entries = members.iter().map(|&(name, payload)| {
        let source = source_dir.join(name);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, payload).unwrap();
        (source.to_string_lossy().into_owned(), name.to_owned())
    }).collect();
    pack_archive_entries_impl(
        entries,
        archive,
        archive_type,
        compress,
        if compress { 6 } else { 0 },
        false,
        None,
        Some(1),
    )
    .unwrap();
}

#[test]
fn find_uses_routing_and_normalizes_paths() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("textures.ba2");
    pack_member(&archive, "fo4", "textures/test.dds", b"DDS");

    let mut mgr = BA2Manager::new();
    mgr.scan_directories(&[temp.path().to_path_buf()]);

    assert_eq!(mgr.find(r"Data\Textures\Test.DDS").unwrap(), Some(b"DDS".to_vec()));
    assert_eq!(mgr.find("./textures/test.dds").unwrap(), Some(b"DDS".to_vec()));
}

#[test]
fn archives_scanned_after_a_load_are_indexed_behind_earlier_ones() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("a");
    let second = temp.path().join("b");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    pack_member(&first.join("First.ba2"), "fo4", "meshes/shared.nif", b"FIRST");
    pack_member(&second.join("Second.ba2"), "fo4", "meshes/shared.nif", b"SECOND");
    let third = temp.path().join("c");
    fs::create_dir_all(&third).unwrap();
    pack_member(&third.join("Third.ba2"), "fo4", "meshes/extra.nif", b"EXTRA");

    let mut mgr = BA2Manager::new();
    mgr.scan_directories(&[first]);
    assert_eq!(mgr.find("meshes/shared.nif").unwrap(), Some(b"FIRST".to_vec()));

    mgr.scan_directories(&[second, third]);
    assert_eq!(mgr.find("meshes/shared.nif").unwrap(), Some(b"FIRST".to_vec()));
    assert_eq!(mgr.find("meshes/extra.nif").unwrap(), Some(b"EXTRA".to_vec()));
    assert!(mgr.has_file(r"MESHES\EXTRA.NIF"));
    assert_eq!(mgr.list_files("meshes/", ".nif"), vec!["meshes/extra.nif", "meshes/shared.nif"]);
}

#[test]
fn scan_reads_the_data_subfolder_of_a_game_root() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("Data");
    fs::create_dir_all(&data).unwrap();
    pack_member(&data.join("Main.ba2"), "fo4", "scripts/x.pex", b"PEX");

    let mut mgr = BA2Manager::new();
    mgr.scan_directories(&[temp.path().to_path_buf()]);

    assert_eq!(mgr.archive_count(), 1);
    assert_eq!(mgr.find("scripts/x.pex").unwrap(), Some(b"PEX".to_vec()));
}

/// Tiles `<case>.in.dds` and compares with xtexconv's `<case>.xbox.dds` (header exact, element bytes exact) or with
/// the Creation Kit's headerless `<case>.ck_xbox.bin` payload. Both leave padding uninitialised on small textures, so
/// element positions come from tiling an all-0xFF copy of the payload.
fn check_xbox_vector(dir: &Path, case: &str) -> Result<(), String> {
    use bsarchive_native::xbox_tile::tile_dds_for_xbox;
    let input = fs::read(dir.join(format!("{case}.in.dds"))).map_err(|e| e.to_string())?;
    let actual = tile_dds_for_xbox(&input)?;
    let ck_payload = dir.join(format!("{case}.ck_xbox.bin"));
    let expected = if ck_payload.is_file() {
        [&actual[..164], &fs::read(ck_payload).map_err(|e| e.to_string())?].concat()
    } else {
        fs::read(dir.join(format!("{case}.xbox.dds"))).map_err(|e| e.to_string())?
    };
    let payload = if &input[84..88] == b"DX10" { 148 } else { 128 };
    let mut ones = input.clone();
    ones[payload..].fill(0xFF);
    let mask = tile_dds_for_xbox(&ones)?;
    if actual.len() != expected.len() {
        return Err(format!("length {} != {}", actual.len(), expected.len()));
    }
    if let Some(i) = (0..164).find(|&i| actual[i] != expected[i]) {
        return Err(format!("header byte {i}: {:#04x} != {:#04x}", actual[i], expected[i]));
    }
    match (164..actual.len()).find(|&i| mask[i] == 0xFF && actual[i] != expected[i]) {
        Some(i) => Err(format!("element byte {i}: {:#04x} != {:#04x}", actual[i], expected[i])),
        None => Ok(()),
    }
}

#[test]
fn xbox_tile_matches_xtexconv_fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xbox_tile");
    let temp = tempfile::tempdir().unwrap();
    for case in [
        "alpha_bc1_punch", "bc3_20x12", "bc4_128", "bc7_4x4", "bc1_cube64", "bc1_arr3_64", "rgba8_100x60",
        "legacy_l8_16", "legacy_bgr24_16", "b5g6r5_64", "bgrx8_64", "rgba16f_64", "rgba8_1x1", "r8g8_128",
    ] {
        check_xbox_vector(&dir, case).unwrap_or_else(|err| panic!("{case}: {err}"));
        let tiled = bsarchive_native::xbox_tile::tile_dds_for_xbox(&fs::read(dir.join(format!("{case}.in.dds"))).unwrap()).unwrap();
        pack_member(&temp.path().join(format!("{case}.ba2")), "fo4xboxdds", &format!("textures/{case}.dds"), &tiled);
    }
}

#[test]
fn xbox_tile_rejects_unsupported_inputs() {
    use bsarchive_native::xbox_tile::tile_dds_for_xbox;
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/xbox_tile");
    let tiled = fs::read(dir.join("bc4_128.xbox.dds")).unwrap();
    assert!(tile_dds_for_xbox(&tiled).unwrap_err().contains("already"));
    let mut rgb32f = fs::read(dir.join("rgba16f_64.in.dds")).unwrap();
    rgb32f[128..132].copy_from_slice(&6u32.to_le_bytes()); // DXGI_FORMAT_R32G32B32_FLOAT
    assert!(tile_dds_for_xbox(&rgb32f).is_err());
}

fn blank_dx10_dds(format: u32, block_bytes: usize, size: usize, mips: u32) -> Vec<u8> {
    let mut header = [0u32; 36];
    header[0] = 124;
    header[1] = 0x000A_1007;
    header[2] = size as u32;
    header[3] = size as u32;
    header[6] = mips;
    header[18] = 32;
    header[19] = 4;
    header[20] = u32::from_le_bytes(*b"DX10");
    header[26] = 0x40_1008;
    header[31] = format;
    header[32] = 3;
    header[34] = 1;
    let mut bytes = b"DDS ".to_vec();
    bytes.extend(header.iter().flat_map(|word| word.to_le_bytes()));
    let payload: usize = (0..mips).map(|m| (size >> m).max(1).div_ceil(4).pow(2) * block_bytes).sum();
    bytes.resize(bytes.len() + payload, 0);
    bytes
}

/// Creation Kit chunk splits for Xbox BC7 textures: boundaries fall on tiled mip sizes.
#[test]
fn xbox_ba2_chunks_follow_tiled_mip_sizes() {
    use bsarchive_native::fo4::{CompressionLevel, File, FileReadOptions, Format};
    use bsarchive_native::{Borrowed, prelude::*};
    let options = FileReadOptions::builder().format(Format::DX10).compression_level(CompressionLevel::FO4Xbox).build();
    for (size, mips, expected) in [
        (32, 6, vec![(0..=5, 6144)]),
        (1024, 11, vec![(0..=0, 1_048_576), (1..=1, 262_144), (2..=10, 92160)]),
        (2048, 12, vec![(0..=0, 4_194_304), (1..=1, 1_048_576), (2..=2, 262_144), (3..=11, 92160)]),
    ] {
        let tiled = bsarchive_native::xbox_tile::tile_dds_for_xbox(&blank_dx10_dds(98, 16, size, mips)).unwrap();
        let file = File::read(Borrowed(&tiled), &options).unwrap();
        let chunks: Vec<_> = file.iter().map(|chunk| (chunk.mips.clone().unwrap(), chunk.len())).collect();
        assert_eq!(chunks, expected, "{size}x{size}");
    }
}

#[test]
fn direct_pack_preserves_colliding_records_and_canonical_name_order() {
    let temp = tempfile::tempdir().unwrap();
    let names = [r"Meshes\Same.abcda", r"Meshes\Same.abcdz"];
    let mut specs = Vec::new();
    for name in names {
        let source = temp.path().join(name.rsplit('\\').next().unwrap());
        fs::write(&source, name.as_bytes()).unwrap();
        specs.push((source.to_string_lossy().into_owned(), name.to_ascii_lowercase()));
    }
    let manifest = temp.path().join("manifest.json");
    fs::write(&manifest, serde_json::to_vec(&[names[1], names[0]]).unwrap()).unwrap();
    let output = temp.path().join("main.ba2");
    pack_archive_entries_impl(specs, &output, "fo4og", false, 0, false, Some(&manifest), Some(2)).unwrap();

    // BA2 hashes keep only four extension bytes. Read records by index so hash lookup cannot hide a lost member.
    let archive = fs::read(output).unwrap();
    assert_eq!(u32::from_le_bytes(archive[12..16].try_into().unwrap()), 2);
    let table_offset = u64::from_le_bytes(archive[16..24].try_into().unwrap()) as usize;
    let records = &archive[24..24 + 2 * 36];
    assert_eq!(&records[..12], &records[36..48]);
    let mut expected_names = Vec::new();
    for (record, name) in records.chunks_exact(36).zip(names) {
        let offset = u64::from_le_bytes(record[16..24].try_into().unwrap()) as usize;
        let length = u32::from_le_bytes(record[28..32].try_into().unwrap()) as usize;
        assert_eq!(&archive[offset..offset + length], name.as_bytes());
        expected_names.extend_from_slice(&(name.len() as u16).to_le_bytes());
        expected_names.extend_from_slice(name.as_bytes());
    }
    assert_eq!(&archive[table_offset..], expected_names);
}

#[test]
fn direct_pack_preserves_dx10_chunk_mips_and_payload() {
    use bsarchive_native::{Reader as _, fo4};

    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("textures.ba2");
    let mut dds = blank_dx10_dds(98, 16, 1024, 11);
    for (index, byte) in dds[148..].iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    pack_member(&output, "fo4dds", "textures/mips.dds", &dds);
    let (archive, options) = fo4::Archive::read(output.as_path()).unwrap();
    let file = archive.get(&fo4::ArchiveKey::from(r"textures\mips.dds")).unwrap();
    let fo4::FileHeader::DX10(header) = file.header else { panic!("expected DX10 header") };
    assert_eq!((header.width, header.height, header.format, header.mip_count), (1024, 1024, 98, 11));
    let mips: Vec<_> = file.iter().map(|chunk| chunk.mips.clone().unwrap()).collect();
    assert_eq!(mips, [0..=0, 1..=1, 2..=10]);
    let mut decoded = Vec::new();
    file.write(&mut decoded, &options.into()).unwrap();
    assert_eq!(&decoded[148..], &dds[148..]);
}

fn check_concurrent_mount_reads(root: &Path, members: &[(&str, &[u8])]) {
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for round in 0..members.len() * 2 {
                    let (name, expected) = members[(round + worker) % members.len()];
                    assert!(source_vfs::read(root.join(name)).unwrap() == expected, "{name}");
                }
            });
        }
    });
}

#[test]
fn mounted_source_general_reads_compressed_and_raw_members_with_overrides() {
    use bsarchive_native::{Reader as _, fo4, source_vfs::ArchiveSource};
    let temp = tempfile::tempdir().unwrap();
    let packed: Vec<u8> = (0..65536).map(|n| (n % 19) as u8).collect();
    let raw: Vec<u8> = (0..65536).map(|n| (n % 251) as u8).collect();
    let patch = temp.path().join("patch.ba2");
    pack_member(&patch, "fo4", "Docs/Update.txt", b"new");
    for kind in ["fo4", "starfieldlz4"] {
        let archive = temp.path().join(format!("{kind}.ba2"));
        pack_members(&archive, kind, &[("docs/main.txt", &packed), ("sound/tone.wav", &raw), ("docs/update.txt", b"old")], true);
        let (index, _) = fo4::Archive::read(archive.as_path()).unwrap();
        assert!(index.get(&fo4::ArchiveKey::from("docs/main.txt")).unwrap()[0].is_compressed());
        assert!(!index.get(&fo4::ArchiveKey::from("sound/tone.wav")).unwrap()[0].is_compressed());

        let root = temp.path().join(format!("mount-{kind}"));
        let (_mount, files, skipped) = ArchiveSource::mount(&root, &[archive, patch.clone()]).unwrap();
        assert_eq!(files, 3);
        assert!(skipped.is_empty());
        let members: &[(&str, &[u8])] = &[(r"DOCS\mAIN.Txt", &packed), ("sound/tone.wav", &raw), ("docs/update.txt", b"new")];
        check_concurrent_mount_reads(&root, members);
        for &(name, bytes) in members {
            assert_eq!(source_vfs::len(root.join(name)).unwrap(), bytes.len() as u64);
            assert_eq!(source_vfs::read_head(root.join(name), 17).unwrap(), &bytes[..17.min(bytes.len())]);
        }
        fs::create_dir_all(root.join("docs")).unwrap();
        let loose = root.join("docs/update.txt");
        fs::write(&loose, b"loose bytes").unwrap();
        assert_eq!(source_vfs::read(&loose).unwrap(), b"loose bytes");
        assert_eq!(source_vfs::read_head(&loose, 5).unwrap(), b"loose");
        assert_eq!(source_vfs::len(&loose).unwrap(), 11);
    }
}

#[test]
fn bsa_read_head_matches_extracted_prefix_for_every_tes4_codec() {
    use bsarchive_native::archive_api::ArchiveReader;
    let temp = tempfile::tempdir().unwrap();
    let packed: Vec<u8> = (0..200_000).map(|n| (n % 23) as u8).collect();
    let small: Vec<u8> = (0..97).map(|n| (n * 7) as u8).collect();
    for kind in ["oblivion", "fo3", "sse"] {
        for compress in [true, false] {
            let archive = temp.path().join(format!("{kind}-{compress}.bsa"));
            pack_members(
                &archive,
                kind,
                &[("textures/big.dds", &packed), ("meshes/small.nif", &small)],
                compress,
            );
            let reader = ArchiveReader::open(&archive).unwrap();
            for (name, bytes) in [(r"TEXTURES\Big.dds", &packed), ("meshes/small.nif", &small)] {
                assert_eq!(&reader.read_file(name).unwrap(), bytes, "{kind} {name}");
                for len in [0, 4, 148, bytes.len() - 1, bytes.len(), bytes.len() + 10] {
                    assert_eq!(
                        reader.read_head(name, len).unwrap(),
                        &bytes[..len.min(bytes.len())],
                        "{kind} compress={compress} {name} len={len}"
                    );
                }
            }
            assert!(reader.read_head("textures/missing.dds", 4).is_err());
        }
    }
}

#[test]
fn mounted_source_textures_match_extraction_and_its_header_only_probes() {
    use bsarchive_native::{archive_api::ArchiveReader, source_vfs::ArchiveSource};
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("textures.ba2");
    let bc1 = blank_dx10_dds(71, 8, 64, 7);
    let mut bc7 = blank_dx10_dds(98, 16, 1024, 11);
    for (i, byte) in bc7[148..].iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    let names = ["textures/bc1.dds", "textures/bc7.dds"];
    pack_members(&archive, "fo4dds", &[(names[0], &bc1), (names[1], &bc7)], true);
    let reference = ArchiveReader::open(&archive).unwrap();
    let expected = names.map(|name| reference.read_file(name).unwrap());
    let root = temp.path().join("mount");
    let (_mount, files, skipped) = ArchiveSource::mount(&root, &[archive]).unwrap();
    assert_eq!(files, 2);
    assert!(skipped.is_empty());
    for ((name, bytes), header_len) in names.into_iter().zip(&expected).zip([128, 148]) {
        let path = root.join(name);
        assert_eq!(source_vfs::len(&path).unwrap(), bytes.len() as u64);
        for request in [0, 4, 148, 256] {
            assert_eq!(source_vfs::read_head(&path, request).unwrap(), &bytes[..header_len.min(request)]);
        }
    }
    check_concurrent_mount_reads(&root, &[(names[0], &expected[0]), (names[1], &expected[1])]);
}

#[test]
fn mounted_source_preserves_name_fallback_when_record_hashes_disagree() {
    use bsarchive_native::{archive_api::ArchiveReader, source_vfs::ArchiveSource};
    let temp = tempfile::tempdir().unwrap();
    let texture = temp.path().join("texture.ba2");
    let name = "textures/mismatch.dds";
    pack_member(&texture, "fo4ogdds", name, &blank_dx10_dds(98, 16, 64, 7));
    let mut archive = fs::read(&texture).unwrap();
    archive[24] ^= 1; // First file hash follows the 24-byte v1 header.
    fs::write(&texture, archive).unwrap();
    let texture_reader = ArchiveReader::open(&texture).unwrap();
    let full = texture_reader.read_file(name).unwrap();
    let head = texture_reader.read_head(name, 256).unwrap();
    assert_eq!(head, full[..256]); // The name fallback includes pixel data past the DDS header.

    let general = temp.path().join("general.ba2");
    pack_member(&general, "fo4og", "xdocs/mismatch.txt", b"listed");
    let mut archive = fs::read(&general).unwrap();
    let names = u64::from_le_bytes(archive[16..24].try_into().unwrap()) as usize;
    archive[names + 2] = b'/'; // Replace 'x' in the first length-prefixed path; keep its original hash.
    fs::write(&general, archive).unwrap();
    let general_name = "docs/mismatch.txt";
    let general_reader = ArchiveReader::open(&general).unwrap();
    assert!(general_reader.read_file(general_name).is_err());

    let root = temp.path().join("mount");
    let (_mount, count, skipped) = ArchiveSource::mount(&root, &[texture, general]).unwrap();
    assert_eq!(count, 2);
    assert!(skipped.is_empty());
    assert_eq!(source_vfs::read(root.join(name)).unwrap(), full);
    assert_eq!(source_vfs::read_head(root.join(name), 256).unwrap(), head);
    assert_eq!(source_vfs::len(root.join(general_name)).unwrap(), 6);
    assert!(source_vfs::read(root.join(general_name)).is_err());
    assert!(source_vfs::read_head(root.join(general_name), 2).is_err());
}
