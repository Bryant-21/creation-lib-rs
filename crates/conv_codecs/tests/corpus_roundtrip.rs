//! Corpus gate: every VMAD/CTDA/OBTS/OMOD DATA/NVNM/MODS/PRPS instance in the
//! configured real plugins must round-trip byte-exact with a fully typed view.
//! Ignored by default; run with
//! `CONV_CODECS_ENV=.env CONV_CODECS_OUTPUT_ESM=<converted esm>
//!  cargo test -p conv_codecs --release --test corpus_roundtrip -- --ignored --nocapture`.

use conv_codecs::corpus::{check_plugin, configured_plugins, format_report};

#[test]
#[ignore = "reads real game plugins; set CONV_CODECS_ENV or the *_DIR game variables"]
fn every_instance_round_trips() {
    let plugins = configured_plugins();
    assert!(!plugins.is_empty(), "no plugins configured");
    let mut failed = Vec::new();
    for (game, path) in plugins {
        let report = check_plugin(&path, game).unwrap();
        print!(
            "{}",
            format_report(&format!("{game:?} {}", path.display()), game, &report)
        );
        let failures: u64 = report.values().map(|s| s.failures()).sum();
        if failures != 0 {
            failed.push(format!("{}: {failures}", path.display()));
        }
    }
    assert!(failed.is_empty(), "round-trip failures: {failed:?}");
}
