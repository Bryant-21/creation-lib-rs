use std::path::Path;

use crate::write_dds_rgba_image_gpu;

pub fn normalize_dds_format(format: &str) -> String {
    let value = if format.is_empty() { "BC7_UNORM" } else { format }.trim();
    let alias = match value.to_ascii_uppercase().as_str() {
        "BC1" => "BC1_UNORM",
        "BC3" => "BC3_UNORM",
        "BC4" => "BC4_UNORM",
        "BC5" => "BC5_UNORM",
        "BC6H" => "BC6H_UF16",
        "BC7" => "BC7_UNORM",
        _ => value,
    };
    alias.to_string()
}

/// Palette images store R8G8B8A8 regardless of the requested format.
#[allow(clippy::too_many_arguments)]
pub fn save_dds_rgba(
    path: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
    format: &str,
    is_palette: bool,
    generate_mips: bool,
    use_gpu: bool,
) -> Result<(), String> {
    let format = if is_palette { "R8G8B8A8_UNORM".to_string() } else { normalize_dds_format(format) };
    write_dds_rgba_image_gpu(path, width, height, rgba, &format, generate_mips, use_gpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fnv1a64(bytes: &[u8]) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{h:016x}")
    }

    // Fixtures: dds_io.tsv and fixtures/ in c6/ under MK_PARITY_DIR.
    #[test]
    fn round_trips_match_python_baseline_goldens() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR").map(std::path::PathBuf::from) else { return };
        let text = source_vfs::read_to_string(dir.join("c6").join("dds_io.tsv")).unwrap();
        let out_dir = std::env::temp_dir().join(format!("mk_c6_dds_io_{}", std::process::id()));
        std::fs::create_dir_all(&out_dir).unwrap();
        let mut failures = Vec::new();
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f[0] == "fixture" {
                let img = crate::read_dds_rgba_image(&dir.join("c6").join("fixtures").join(f[1])).unwrap();
                let got = (img.width.to_string(), img.height.to_string(), img.dxgi_format.to_string(), fnv1a64(&img.rgba));
                if got != (f[2].into(), f[3].into(), f[4].into(), f[5].into()) {
                    failures.push(format!("fixture {}: {got:?}", f[1]));
                }
                continue;
            }
            // case: fixture format mips palette file_fnv size rgba_fnv dxgi
            let src = crate::read_dds_rgba_image(&dir.join("c6").join("fixtures").join(f[1])).unwrap();
            let out = out_dir.join("case.dds");
            let mips = f[3] == "1";
            let palette = f[4] == "1";
            save_dds_rgba(&out, src.width, src.height, &src.rgba, f[2], palette, mips, false).unwrap();
            let bytes = source_vfs::read(&out).unwrap();
            let back = crate::read_dds_rgba_image(&out).unwrap();
            let got = (fnv1a64(&bytes), bytes.len().to_string(), fnv1a64(&back.rgba), back.dxgi_format.to_string());
            if got != (f[5].into(), f[6].into(), f[7].into(), f[8].into()) {
                failures.push(format!("{line} -> {got:?}"));
            }
        }
        std::fs::remove_dir_all(&out_dir).ok();
        assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
    }
}
