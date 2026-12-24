//! Benchmark: read every FO76 source asset from shared open BA2 readers vs the extracted tree.
//! `cargo run --release -p bsarchive_native --example source_read_bench -- <Data dir> <extracted dir> [threads] [archive|loose|both]`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use bsarchive_native::archive_api::ArchiveReader;
use rayon::prelude::*;

#[derive(Default, Clone, Copy)]
struct Tally {
    files: u64,
    bytes: u64,
    missing: u64,
}

fn bucket(member: &str) -> String {
    Path::new(member).extension().map_or("(none)".into(), |e| e.to_string_lossy().to_ascii_lowercase())
}

fn report(label: &str, seconds: f64, tallies: &BTreeMap<String, Tally>) {
    let total = tallies.values().fold(Tally::default(), |a, t| Tally { files: a.files + t.files, bytes: a.bytes + t.bytes, missing: a.missing + t.missing });
    let gib = total.bytes as f64 / (1u64 << 30) as f64;
    println!("{label}: {} files, {gib:.1} GiB, {} missing, {seconds:.1} s, {:.2} GiB/s", total.files, total.missing, gib / seconds);
    for (ext, t) in tallies.iter().filter(|(_, t)| t.bytes > 1 << 28) {
        println!("  {ext:>6}: {:>8} files {:>7.1} GiB", t.files, t.bytes as f64 / (1u64 << 30) as f64);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let data = PathBuf::from(&args[1]);
    let extracted = PathBuf::from(&args[2]);
    let threads = args.get(3).and_then(|t| t.parse().ok()).unwrap_or(8);
    let mode = args.get(4).map_or("both", String::as_str);
    let only_ext = args.get(5).cloned();
    rayon::ThreadPoolBuilder::new().num_threads(threads).build_global().unwrap();

    let started = Instant::now();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&data)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ba2")))
        .collect();
    paths.sort();
    // BENCH_SHARD=0|1 keeps every other archive, so two runs can each read data the other has not cached.
    if let Some(shard) = std::env::var("BENCH_SHARD").ok().and_then(|s| s.parse::<usize>().ok()) {
        paths = paths.into_iter().enumerate().filter(|(i, _)| i % 2 == shard).map(|(_, p)| p).collect();
    }
    let archives: Vec<ArchiveReader> = paths.iter().map(|p| ArchiveReader::open(p).unwrap()).collect();
    let jobs: Vec<(usize, String)> =
        archives.iter().enumerate().flat_map(|(i, a)| a.list_files().into_iter().map(move |m| (i, m)))
            .filter(|(_, m)| only_ext.as_ref().is_none_or(|e| bucket(m) == *e)).collect();
    println!("opened {} BA2s, indexed {} members in {:.1} s ({threads} threads)", archives.len(), jobs.len(), started.elapsed().as_secs_f64());

    let run = |label: &str, read: &(dyn Fn(usize, &str) -> Option<usize> + Sync)| {
        let tallies = Mutex::new(BTreeMap::<String, Tally>::new());
        let started = Instant::now();
        jobs.par_chunks(256).for_each(|chunk| {
            let mut local = BTreeMap::<String, Tally>::new();
            for (archive, member) in chunk {
                let t = local.entry(bucket(member)).or_default();
                match read(*archive, member) {
                    Some(len) => {
                        t.files += 1;
                        t.bytes += len as u64;
                    }
                    None => t.missing += 1,
                }
            }
            let mut all = tallies.lock().unwrap();
            for (k, v) in local {
                let t = all.entry(k).or_default();
                t.files += v.files;
                t.bytes += v.bytes;
                t.missing += v.missing;
            }
        });
        report(label, started.elapsed().as_secs_f64(), &tallies.into_inner().unwrap());
    };

    if mode != "loose" {
        run("archive", &|i, member| archives[i].read_file(member).ok().map(|b| b.len()));
    }
    if mode != "archive" {
        run("loose", &|_, member| std::fs::read(extracted.join(member.replace('/', "\\"))).ok().map(|b| b.len()));
    }
}
