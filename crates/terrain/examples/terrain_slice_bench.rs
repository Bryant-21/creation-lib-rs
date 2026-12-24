// Times the production terrain path (prepared scan + structured cell sink) on a cell slice and dumps every emitted
// payload, for byte-identity checks against a baseline. Writes payloads.txt, slice.btd4 and timings.json to <out_dir>.
//
//   cargo run --release -p terrain_native --example terrain_slice_bench -- \
//       <btd> <texture_manifest.json> <min_x> <min_y> <max_x> <max_y> <out_dir>
use std::io::Write;
use terrain_native::authoring_emit::{
    ConvertOptions, convert_prepared_btd_with_structured_cell_sink, prepare_terrain_texture_scan,
};

// Production runs on the esp crate's mimalloc; the Windows heap distorts parallel timings.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [btd, manifest, min_x, min_y, max_x, max_y, out_dir] = args.as_slice() else {
        panic!("usage: <btd> <texture_manifest.json> <min_x> <min_y> <max_x> <max_y> <out_dir>");
    };
    let out_dir = std::path::Path::new(out_dir);
    std::fs::create_dir_all(out_dir).unwrap();
    let options = |emit_textures: bool, manifest_path: &str| -> ConvertOptions {
        serde_json::from_value(serde_json::json!({
            "btd_path": btd,
            "output_authoring_dir": out_dir.join("authoring"),
            "plugin_name": "SeventySix.esm",
            "worldspace_editor_id": "Appalachia",
            "source_min_x": min_x.parse::<i32>().unwrap(),
            "source_min_y": min_y.parse::<i32>().unwrap(),
            "source_max_x": max_x.parse::<i32>().unwrap(),
            "source_max_y": max_y.parse::<i32>().unwrap(),
            "resample_mode": "lanczos",
            "debug_output_dir": out_dir.join("debug"),
            "texture_manifest_path": manifest_path,
            "emit_textures": emit_textures,
            "btd4_output_path": out_dir.join("slice.btd4"),
        }))
        .unwrap()
    };
    let started = std::time::Instant::now();
    let scan = prepare_terrain_texture_scan(options(false, "")).unwrap();
    let scan_seconds = started.elapsed().as_secs_f64();
    let mut dump = std::io::BufWriter::new(std::fs::File::create(out_dir.join("payloads.txt")).unwrap());
    let mut records = |p: terrain_native::authoring_emit::AuthoringRecordPayload| {
        writeln!(dump, "{} {}\n{}", p.signature, p.relative_path, p.yaml).unwrap();
        Ok(())
    };
    let mut values = Vec::new();
    let mut cells = |p: terrain_native::authoring_emit::AuthoringRecordValuePayload| {
        values.push(format!("{} {}\n{}", p.signature, p.relative_path, p.value));
        Ok(())
    };
    let started = std::time::Instant::now();
    let report = convert_prepared_btd_with_structured_cell_sink(
        scan.source,
        options(true, manifest),
        None,
        &mut records,
        &mut cells,
    )
    .unwrap();
    let convert_seconds = started.elapsed().as_secs_f64();
    for value in values {
        writeln!(dump, "{value}").unwrap();
    }
    dump.flush().unwrap();
    std::fs::write(
        out_dir.join("timings.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "scan_seconds": scan_seconds,
            "convert_seconds": convert_seconds,
            "timings": report.timings,
            "operation_counts": report.operation_counts,
        }))
        .unwrap(),
    )
    .unwrap();
    println!("cells={} scan={scan_seconds:.2}s convert={convert_seconds:.2}s", report.cells_written);
}
