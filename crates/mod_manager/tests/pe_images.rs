//! Generated inert PE images; inspected DLLs are never loaded.

use mod_manager::pe_metadata::{pe_exported_data, pe_file_version, pe_machine};
use std::path::{Path, PathBuf};

fn put16(raw: &mut [u8], at: usize, value: u16) {
    raw[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put32(raw: &mut [u8], at: usize, value: u32) {
    raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn image(symbol: &str, data: &[u8]) -> Vec<u8> {
    let mut raw = vec![0u8; 0x1400];
    raw[..2].copy_from_slice(b"MZ");
    put32(&mut raw, 60, 0x100);
    raw[0x100..0x104].copy_from_slice(b"PE\0\0");
    put16(&mut raw, 0x104, 0x8664);
    put16(&mut raw, 0x106, 1);
    put16(&mut raw, 0x114, 0xf0);
    put16(&mut raw, 0x118, 0x20b);
    put32(&mut raw, 0x118 + 108, 16);
    let section = 0x118 + 0xf0;
    for (index, value) in [0x1000, 0x1000, 0x1000, 0x400].into_iter().enumerate() {
        put32(&mut raw, section + 8 + index * 4, value);
    }
    if !symbol.is_empty() {
        put32(&mut raw, 0x118 + 112, 0x1000);
        put32(&mut raw, 0x118 + 116, 0x90);
        for (index, value) in [1, 1, 0x1040, 0x1050, 0x1060].into_iter().enumerate() {
            put32(&mut raw, 0x400 + 20 + index * 4, value);
        }
        put32(&mut raw, 0x440, 0x1100);
        put32(&mut raw, 0x450, 0x1080);
        put16(&mut raw, 0x460, 0);
        raw[0x480..0x480 + symbol.len()].copy_from_slice(symbol.as_bytes());
        raw[0x500..0x500 + data.len()].copy_from_slice(data);
    }
    raw
}

fn write(dir: &Path, name: &str, raw: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, raw).unwrap();
    path
}

#[test]
fn bounded_data_export_absent_and_machine() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "inert.dll", &image("Version", b"hello"));
    assert_eq!(pe_exported_data(&path, "Version", 5).unwrap().as_deref(), Some(&b"hello"[..]));
    assert_eq!(pe_exported_data(&path, "Missing", 5).unwrap(), None);
    let empty = write(dir.path(), "empty.dll", &image("", b""));
    assert_eq!(pe_exported_data(&empty, "Missing", 8).unwrap(), None);
    assert_eq!(pe_machine(&path).unwrap(), 0x8664);
    assert_eq!(pe_file_version(&path).unwrap(), None);
}

#[test]
fn real_system_image_has_a_fixed_version() {
    let kernel = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32/kernel32.dll");
    assert!(pe_file_version(&kernel).unwrap().is_some());
}

#[test]
fn rejects_malformed_exports() {
    let dir = tempfile::tempdir().unwrap();
    for fault in ["section", "counts", "ordinal", "forwarder", "rva", "overlap"] {
        let mut raw = image("Version", b"12345678");
        match fault {
            "section" => put32(&mut raw, 0x118 + 0xf0 + 20, 0x1400),
            "counts" => put32(&mut raw, 0x414, 100001),
            "ordinal" => put16(&mut raw, 0x460, 1),
            "forwarder" => put32(&mut raw, 0x440, 0x1080),
            "rva" => put32(&mut raw, 0x440, 0x3000),
            _ => {
                put16(&mut raw, 0x106, 2);
                let header: Vec<u8> = raw[0x208..0x208 + 40].to_vec();
                raw[0x208 + 40..0x208 + 80].copy_from_slice(&header);
            }
        }
        let path = write(dir.path(), "bad.dll", &raw);
        assert!(pe_exported_data(&path, "Version", 8).is_err(), "{fault}");
    }
}

#[test]
fn zero_exports_and_request_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = image("Version", b"123");
    put32(&mut raw, 0x414, 0);
    put32(&mut raw, 0x418, 0);
    let path = write(dir.path(), "zero.dll", &raw);
    assert_eq!(pe_exported_data(&path, "Version", 3).unwrap(), None);
    for (symbol, size) in [("a", 0), ("a", 4097), ("é", 1)] {
        assert!(pe_exported_data(&path, symbol, size).is_err());
    }
}
