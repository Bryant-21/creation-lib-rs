//! Round-trip gate over real plugins: runs each codec over every instance of its subrecord in an ESM/ESP (read-only)
//! and counts exact round trips, strict-parse failures and re-encode mismatches.

use crate::ctda::{CIS1, CIS2, Ctda, condition_spans};
use crate::mods::Mods;
use crate::nvnm::Nvnm;
use crate::obts::{Obts, OmodData};
use crate::prps::Prps;
use crate::vmad::{Tail, Vmad};
use crate::{Codec, Game, RoundTrip, round_trip};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

const HEADER_LEN: usize = 24;
const COMPRESSED: u32 = 0x0004_0000;

/// Calls `visit(record_sig, form_id, form_version, subrecords)` for every record, with compressed payloads inflated.
/// The 24-byte record/GRUP header and zlib compression are shared by all six games.
pub fn for_each_record(
    data: &[u8],
    mut visit: impl FnMut([u8; 4], u32, u16, &[([u8; 4], &[u8])]),
) -> Result<(), String> {
    let mut offset = 0;
    let mut inflated = Vec::new();
    while offset < data.len() {
        let header = data
            .get(offset..offset + HEADER_LEN)
            .ok_or_else(|| format!("truncated header at {offset:#x}"))?;
        let sig: [u8; 4] = header[0..4].try_into().unwrap();
        let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        if &sig == b"GRUP" {
            offset += HEADER_LEN;
            continue;
        }
        let flags = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let form_id = u32::from_le_bytes(header[12..16].try_into().unwrap());
        let form_version = u16::from_le_bytes(header[20..22].try_into().unwrap());
        let start = offset + HEADER_LEN;
        let payload = data
            .get(start..start + size)
            .ok_or_else(|| format!("truncated record {form_id:08X} at {offset:#x}"))?;
        offset = start + size;
        let body = if flags & COMPRESSED != 0 && payload.len() >= 6 {
            inflated.clear();
            // Raw deflate past the 2-byte zlib header: FalloutNV.esm LAND
            // 00150FC0 has a bad Adler-32 the game ignores. The declared size
            // still guards against a truncated stream.
            flate2::read::DeflateDecoder::new(&payload[6..])
                .read_to_end(&mut inflated)
                .map_err(|e| format!("record {form_id:08X}: {e}"))?;
            let declared = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            if inflated.len() != declared {
                return Err(format!(
                    "record {form_id:08X}: inflated {} bytes, header says {declared}",
                    inflated.len()
                ));
            }
            &inflated[..]
        } else {
            payload
        };
        let mut subrecords = Vec::new();
        split_subrecords(body, &mut subrecords)
            .map_err(|e| format!("record {}:{form_id:08X}: {e}", sig_str(sig)))?;
        visit(sig, form_id, form_version, &subrecords);
    }
    Ok(())
}

fn split_subrecords<'a>(body: &'a [u8], out: &mut Vec<([u8; 4], &'a [u8])>) -> Result<(), String> {
    let mut offset = 0;
    let mut big_size = None;
    while offset < body.len() {
        let head = body
            .get(offset..offset + 6)
            .ok_or("truncated subrecord header")?;
        let sig: [u8; 4] = head[0..4].try_into().unwrap();
        let small = u16::from_le_bytes([head[4], head[5]]) as usize;
        let size = big_size.take().unwrap_or(small);
        let data = body
            .get(offset + 6..offset + 6 + size)
            .ok_or("truncated subrecord")?;
        offset += 6 + size;
        if &sig == b"XXXX" {
            big_size = Some(u32::from_le_bytes(data.try_into().map_err(|_| "bad XXXX")?) as usize);
            continue;
        }
        out.push((sig, data));
    }
    Ok(())
}

pub fn sig_str(sig: [u8; 4]) -> String {
    String::from_utf8_lossy(&sig).into_owned()
}

#[derive(Debug, Default)]
pub struct CodecStats {
    pub instances: u64,
    pub exact: u64,
    pub parse_failed: u64,
    pub mismatch: u64,
    /// Typed round trips that kept part of the payload opaque (VMAD fragment tails).
    pub partial_opaque: u64,
    pub failures_by_host: BTreeMap<String, u64>,
    pub samples: Vec<String>,
}

impl CodecStats {
    pub fn failures(&self) -> u64 {
        self.parse_failed + self.mismatch + self.partial_opaque
    }

    fn record(&mut self, outcome: RoundTrip, host: [u8; 4], form_id: u32, len: usize) {
        self.instances += 1;
        match outcome {
            RoundTrip::Exact => self.exact += 1,
            RoundTrip::ParseFailed => self.parse_failed += 1,
            RoundTrip::Mismatch => self.mismatch += 1,
        }
        if outcome != RoundTrip::Exact {
            self.fail(host, form_id, len, &format!("{outcome:?}"));
        }
    }

    fn fail(&mut self, host: [u8; 4], form_id: u32, len: usize, what: &str) {
        *self.failures_by_host.entry(sig_str(host)).or_default() += 1;
        if self.samples.len() < 10 {
            self.samples
                .push(format!("{what} {}:{form_id:08X} len={len}", sig_str(host)));
        }
    }
}

pub type Report = BTreeMap<&'static str, CodecStats>;

pub fn check_plugin(path: &Path, game: Game) -> Result<Report, String> {
    let data = source_vfs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut report = Report::new();
    for_each_record(&data, |rec, form_id, form_version, subs| {
        check_record(&mut report, game, rec, form_id, form_version, subs)
    })?;
    Ok(report)
}

fn check<T: Codec>(
    report: &mut Report,
    name: &'static str,
    ctx: T::Ctx,
    rec: [u8; 4],
    form_id: u32,
    data: &[u8],
) {
    report
        .entry(name)
        .or_default()
        .record(round_trip::<T>(data, ctx), rec, form_id, data.len());
}

/// Codecs that do not apply to a game: the subrecord does not exist there, or the signature means something else
/// (Skyrim/FO3/FNV `MODS` = alternate textures).
pub fn skipped_codecs(game: Game) -> &'static [&'static str] {
    match game {
        Game::Fo4 | Game::Fo76 | Game::Starfield => &[],
        Game::SkyrimSe => &["OBTS", "OMOD.DATA", "MODS", "PRPS"],
        Game::Fo3 | Game::Fnv => &["VMAD", "OBTS", "OMOD.DATA", "NVNM", "MODS", "PRPS"],
    }
}

pub fn check_record(
    report: &mut Report,
    game: Game,
    rec: [u8; 4],
    form_id: u32,
    form_version: u16,
    subs: &[([u8; 4], &[u8])],
) {
    let skipped = skipped_codecs(game);
    for &(sig, data) in subs {
        let codec = match &sig {
            b"VMAD" => "VMAD",
            b"CTDA" => "CTDA",
            b"OBTS" => "OBTS",
            b"DATA" if &rec == b"OMOD" => "OMOD.DATA",
            b"NVNM" => "NVNM",
            b"MODS" => "MODS",
            b"PRPS" => "PRPS",
            _ => continue,
        };
        if skipped.contains(&codec) {
            continue;
        }
        match codec {
            "VMAD" => {
                check::<Vmad>(report, "VMAD", (game, rec), rec, form_id, data);
                match Vmad::parse(data, (game, rec)).map(|v| v.tail) {
                    Some(Tail::Opaque(_)) => {
                        let stats = report.get_mut("VMAD").unwrap();
                        stats.partial_opaque += 1;
                        stats.fail(rec, form_id, data.len(), "opaque-tail");
                    }
                    Some(Tail::Fragments(_)) => {
                        let stats = report.entry("VMAD w/ fragments").or_default();
                        stats.instances += 1;
                        stats.exact += 1;
                    }
                    _ => {}
                }
            }
            "CTDA" => check::<Ctda>(report, "CTDA", game, rec, form_id, data),
            "OBTS" => check::<Obts>(report, "OBTS", (), rec, form_id, data),
            "OMOD.DATA" => check::<OmodData>(report, "OMOD.DATA", game, rec, form_id, data),
            "NVNM" => check::<Nvnm>(report, "NVNM", (game, form_version), rec, form_id, data),
            "MODS" => check::<Mods>(report, "MODS", (), rec, form_id, data),
            _ => check::<Prps>(report, "PRPS", (game, form_version), rec, form_id, data),
        }
    }

    // Condition spans: re-emitting each span must reproduce its subrecords,
    // and no CIS1/CIS2 may sit outside a span.
    let spans = condition_spans(subs, game);
    let mut covered = vec![false; subs.len()];
    for span in &spans {
        let stats = report.entry("CTDA span").or_default();
        let original: Vec<_> = subs[span.start..span.end]
            .iter()
            .map(|(s, d)| (*s, d.to_vec()))
            .collect();
        let outcome = if span.condition.to_subrecords() == original {
            RoundTrip::Exact
        } else {
            RoundTrip::Mismatch
        };
        stats.record(outcome, rec, form_id, span.end - span.start);
        covered[span.start..span.end]
            .iter_mut()
            .for_each(|c| *c = true);
        if !span.condition.companions.is_empty() {
            let with_cis = report.entry("CTDA span w/ CIS").or_default();
            with_cis.instances += 1;
            with_cis.exact += 1;
        }
    }
    for (i, (sig, _)) in subs.iter().enumerate() {
        if (*sig == CIS1 || *sig == CIS2) && !covered[i] {
            let stats = report.entry("CIS orphan").or_default();
            stats.instances += 1;
            stats.parse_failed += 1;
            stats.fail(rec, form_id, 0, "orphan-companion");
        }
    }
}

pub fn format_report(label: &str, game: Game, report: &Report) -> String {
    let mut out = format!("== {label}\n");
    if !skipped_codecs(game).is_empty() {
        out += &format!("  skipped (n/a for {game:?}): {:?}\n", skipped_codecs(game));
    }
    for (name, s) in report {
        out += &format!(
            "  {name:<18} instances={:<9} exact={:<9} parse_failed={:<6} mismatch={:<4} partial_opaque={}\n",
            s.instances, s.exact, s.parse_failed, s.mismatch, s.partial_opaque
        );
        if !s.failures_by_host.is_empty() {
            out += &format!("    failures by host: {:?}\n", s.failures_by_host);
            for sample in &s.samples {
                out += &format!("    {sample}\n");
            }
        }
    }
    out
}

/// Plugins the corpus gate runs on, from the environment: `FO76_DIR`,
/// `FO4_DIR`, `SKYRIMSE_DIR`, `FONV_DIR`, `FO3_DIR`, `STARFIELD_DIR` (process
/// env, else the `.env` named by `CONV_CODECS_ENV`) and the converted output
/// in `CONV_CODECS_OUTPUT_ESM`. Masters missing on disk are skipped.
pub fn configured_plugins() -> Vec<(Game, PathBuf)> {
    let dotenv = std::env::var("CONV_CODECS_ENV")
        .ok()
        .and_then(|p| source_vfs::read_to_string(p).ok())
        .unwrap_or_default();
    let var = |key: &str| {
        std::env::var(key).ok().or_else(|| {
            dotenv.lines().find_map(|line| {
                let (k, v) = line.split_once('=')?;
                (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
            })
        })
    };
    let mut plugins = Vec::new();
    if let Some(dir) = var("FO76_DIR") {
        plugins.push((Game::Fo76, Path::new(&dir).join("Data/SeventySix.esm")));
    }
    let games: [(Game, &str, &[&str]); 5] = [
        (
            Game::Fo4,
            "FO4_DIR",
            &[
                "Fallout4.esm",
                "DLCRobot.esm",
                "DLCworkshop01.esm",
                "DLCCoast.esm",
                "DLCworkshop02.esm",
                "DLCworkshop03.esm",
                "DLCNukaWorld.esm",
            ],
        ),
        (
            Game::SkyrimSe,
            "SKYRIMSE_DIR",
            &[
                "Skyrim.esm",
                "Update.esm",
                "Dawnguard.esm",
                "HearthFires.esm",
                "Dragonborn.esm",
            ],
        ),
        (
            Game::Fnv,
            "FONV_DIR",
            &[
                "FalloutNV.esm",
                "DeadMoney.esm",
                "HonestHearts.esm",
                "OldWorldBlues.esm",
                "LonesomeRoad.esm",
                "GunRunnersArsenal.esm",
                "CaravanPack.esm",
                "ClassicPack.esm",
                "MercenaryPack.esm",
                "TribalPack.esm",
            ],
        ),
        (
            Game::Fo3,
            "FO3_DIR",
            &[
                "Fallout3.esm",
                "Anchorage.esm",
                "ThePitt.esm",
                "BrokenSteel.esm",
                "PointLookout.esm",
                "Zeta.esm",
            ],
        ),
        (
            Game::Starfield,
            "STARFIELD_DIR",
            &[
                "Starfield.esm",
                "Constellation.esm",
                "OldMars.esm",
                "BlueprintShips-Starfield.esm",
                "ShatteredSpace.esm",
                "SFBGS003.esm",
                "SFBGS004.esm",
                "SFBGS006.esm",
                "SFBGS007.esm",
                "SFBGS008.esm",
                "SFBGS00D.esm",
                "SFBGS047.esm",
            ],
        ),
    ];
    for (game, key, masters) in games {
        if let Some(dir) = var(key) {
            for esm in masters {
                let path = Path::new(&dir).join("Data").join(esm);
                if source_vfs::is_file(&path) {
                    plugins.push((game, path));
                }
            }
        }
    }
    if let Some(path) = var("CONV_CODECS_OUTPUT_ESM") {
        plugins.push((Game::Fo4, PathBuf::from(path)));
    }
    plugins
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_groups_xxxx_and_compressed_records() {
        fn record(sig: &[u8; 4], flags: u32, form_id: u32, body: &[u8]) -> Vec<u8> {
            let mut out = sig.to_vec();
            out.extend((body.len() as u32).to_le_bytes());
            out.extend(flags.to_le_bytes());
            out.extend(form_id.to_le_bytes());
            out.extend([0u8; 8]);
            out.extend(body);
            out
        }
        let mods = [b'M', b'O', b'D', b'S', 4, 0, 1, 2, 3, 4];
        let mut big = b"XXXX\x04\x00".to_vec();
        big.extend(8u32.to_le_bytes());
        big.extend(b"PRPS\x00\x00");
        big.extend([1, 0, 0, 0, 0, 0, 0x80, 0x3F]);
        let plain = [b"PRPS\x08\x00".as_slice(), &[2, 0, 0, 0, 0, 0, 0x80, 0x3F]].concat();
        let mut compressed = (plain.len() as u32).to_le_bytes().to_vec();
        {
            use std::io::Write;
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&plain).unwrap();
            compressed.extend(enc.finish().unwrap());
        }
        let inner = [
            record(b"WEAP", 0, 1, &mods),
            record(b"ARMO", 0, 2, &big),
            record(b"NPC_", COMPRESSED, 3, &compressed),
        ]
        .concat();
        let mut grup = b"GRUP".to_vec();
        grup.extend(((inner.len() + 24) as u32).to_le_bytes());
        grup.extend([0u8; 16]);
        let plugin = [record(b"TES4", 0, 0, &[]), grup, inner].concat();

        let mut report = Report::new();
        for_each_record(&plugin, |rec, id, version, subs| {
            check_record(&mut report, Game::Fo4, rec, id, version, subs)
        })
        .unwrap();
        assert_eq!(report["MODS"].exact, 1);
        assert_eq!(report["PRPS"].exact, 2);
    }
}
