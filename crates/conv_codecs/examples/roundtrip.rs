//! Round-trip every codec over real plugins and print per-codec counts.
//!
//! cargo run -p conv_codecs --release --example roundtrip -- fo76:<SeventySix.esm> fo4:<Fallout4.esm> sse:<Skyrim.esm> ...
//! With no arguments it uses `conv_codecs::corpus::configured_plugins()`.
//! Exits non-zero when any instance fails.

use conv_codecs::Game;
use conv_codecs::corpus::{check_plugin, configured_plugins, format_report};
use std::path::PathBuf;

fn main() {
    let mut plugins: Vec<(Game, PathBuf)> = std::env::args()
        .skip(1)
        .map(|arg| {
            arg.split_once(':')
                .and_then(|(game, path)| Some((Game::from_name(game)?, PathBuf::from(path))))
                .unwrap_or_else(|| {
                    panic!("argument must be <fo4|fo76|sse|fo3|fnv|sf>:<path>, got {arg}")
                })
        })
        .collect();
    if plugins.is_empty() {
        plugins = configured_plugins();
    }
    let mut failures = 0;
    for (game, path) in plugins {
        let started = std::time::Instant::now();
        match check_plugin(&path, game) {
            Ok(report) => {
                failures += report.values().map(|s| s.failures()).sum::<u64>();
                print!(
                    "{}",
                    format_report(&format!("{game:?} {}", path.display()), game, &report)
                );
                println!("  ({:.1}s)", started.elapsed().as_secs_f64());
            }
            Err(error) => {
                failures += 1;
                println!("== {}: {error}", path.display());
            }
        }
    }
    println!("total failures: {failures}");
    std::process::exit(i32::from(failures != 0));
}
