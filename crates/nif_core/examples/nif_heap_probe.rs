//! Peak heap of one FO76 -> FO4 NIF conversion, by step. Re-run it before changing the `JobKind::Nif` estimate in `regen_core`.
//! `cargo run --release -p nif_core_native --example nif_heap_probe -- [--summary] <extracted fo76 root> <out dir> <nif>...`
//! A `<nif>` of `@<file>` reads paths from that file, one per line (after an optional `<bytes>\t`). `--summary` prints only
//! the NIF rows and deletes each output once hashed, so two builds' rows compare with `diff`.
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nif_core_native::convert_file::{ConvertFileOptions, STEP_OBSERVER, convert_nif_file};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    PEAK.fetch_max(LIVE.fetch_add(by, Relaxed) + by, Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let block = unsafe { System.alloc(layout) };
        if !block.is_null() {
            grew(layout.size());
        }
        block
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        unsafe { System.dealloc(block, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(block, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                grew(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// (step, peak since the previous step ended, live at its end), in bytes.
static STEPS: Mutex<Vec<(String, usize, usize)>> = Mutex::new(Vec::new());

fn step_ended(step: &str) {
    let live = LIVE.load(Relaxed);
    let peak = PEAK.swap(live, Relaxed);
    STEPS.lock().unwrap().push((step.to_string(), peak, live));
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let summary = args.first().is_some_and(|arg| arg == "--summary");
    if summary {
        args.remove(0);
    }
    let [source_root, out_dir, nifs @ ..] = args.as_slice() else {
        eprintln!("usage: nif_heap_probe [--summary] <extracted fo76 root> <out dir> <nif | @list>...");
        std::process::exit(2);
    };
    let nifs: Vec<String> = nifs
        .iter()
        .flat_map(|nif| match nif.strip_prefix('@') {
            Some(list) => std::fs::read_to_string(list)
                .unwrap()
                .lines()
                .map(|line| line.rsplit('\t').next().unwrap().to_string())
                .filter(|line| !line.is_empty())
                .collect(),
            None => vec![nif.clone()],
        })
        .collect();
    STEP_OBSERVER.set(step_ended).ok();
    std::fs::create_dir_all(out_dir).unwrap();
    let options = ConvertFileOptions {
        asset_prefix: Some("fo76".to_string()),
        source_material_dir: Some(source_root.into()),
        ..Default::default()
    };
    const MIB: f64 = 1024.0 * 1024.0;
    println!("nif\tfile_bytes\tpeak_heap_bytes\tratio\tseconds\tblake3");
    for nif in &nifs {
        let src = Path::new(nif);
        let dst = Path::new(out_dir).join(src.file_name().unwrap());
        let file_bytes = std::fs::metadata(src).unwrap().len() as usize;
        STEPS.lock().unwrap().clear();
        let base = LIVE.load(Relaxed);
        PEAK.store(base, Relaxed);
        let started = std::time::Instant::now();
        let result = convert_nif_file(src, &dst, "fo76", "fo4", None, &options);
        let seconds = started.elapsed().as_secs_f64();
        let steps = std::mem::take(&mut *STEPS.lock().unwrap());
        let peak = steps.iter().map(|(_, peak, _)| *peak).max().unwrap_or(base).saturating_sub(base);
        let digest = match &result {
            Ok(report) if report.errors.is_empty() => std::fs::read(&dst)
                .map_or_else(|_| "no output".to_string(), |bytes| blake3::hash(&bytes).to_hex().to_string()),
            Ok(report) => format!("errors: {}", report.errors.join("; ")),
            Err(error) => format!("failed: {error}"),
        };
        println!("{nif}\t{file_bytes}\t{peak}\t{:.1}\t{seconds:.2}\t{digest}", peak as f64 / file_bytes as f64);
        if summary {
            let _ = std::fs::remove_file(&dst);
            continue;
        }
        for (step, step_peak, live) in &steps {
            let (step_peak, live) = (step_peak.saturating_sub(base), live.saturating_sub(base));
            if step_peak * 100 >= peak {
                println!("\t{step}\tpeak_mib={:.0}\tlive_after_mib={:.0}", step_peak as f64 / MIB, live as f64 / MIB);
            }
        }
    }
}
