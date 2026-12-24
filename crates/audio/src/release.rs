//! Release audio processing: FUZ packing and WAV->XWM/OGG conversion. Voice WAVs plus their LIP (from the `lipgen`
//! crate, which depends on this one) become XWM -> FUZ; SFX WAVs become XWM unless they carry loop/cue markers.
//! XWM and FUZ are written natively (`crate::xwma`, `crate::lip`), OGG with libvorbis (`vorbis_rs`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::wav::has_loop_or_cue_markers;

fn base_name(path: &str) -> &str {
    Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path)
}

pub fn create_xwm(wav_path: &str, xwm_path: &str) -> bool {
    create_xwm_with_bitrate(wav_path, xwm_path, Some(32_000))
}

/// WAV -> XWM; `None` is xWMAEncode's default 48 kbps.
pub fn create_xwm_with_bitrate(wav_path: &str, xwm_path: &str, bitrate: Option<u32>) -> bool {
    create_xwm_shared(wav_path, xwm_path, bitrate, None)
}

pub fn create_xwm_shared(wav_path: &str, xwm_path: &str, bitrate: Option<u32>, memo: Option<&crate::dsp::ResampleMemo>) -> bool {
    crate::xwma::encode_file_with(Path::new(wav_path), Path::new(xwm_path), bitrate, memo)
        .map_err(|e| log::error!("XWM encode failed for {}: {e}", base_name(wav_path)))
        .is_ok()
}

pub fn create_fuz(fuz_path: &str, xwm_path: &str, lip_path: Option<&str>) -> bool {
    let read = |p: &str| source_vfs::read(p).map_err(|e| log::error!("FUZ input {p}: {e}"));
    let Ok(xwm) = read(xwm_path) else { return false };
    let lip = match lip_path.map(read) {
        Some(Ok(lip)) => lip,
        Some(Err(())) => return false,
        None => Vec::new(),
    };
    std::fs::write(fuz_path, crate::lip::build_fuz(&lip, &xwm)).map_err(|e| log::error!("writing {fuz_path}: {e}")).is_ok()
}

/// WAV -> mono Ogg Vorbis (the FNV/FO3 container) at quality 0.5 (ffmpeg's `-q:a 5`); the source rate is kept.
pub fn create_ogg(wav_path: &str, ogg_path: &str) -> bool {
    encode_ogg(Path::new(wav_path), Path::new(ogg_path)).map_err(|e| log::error!("OGG encode failed for {}: {e}", base_name(wav_path))).is_ok()
}

fn encode_ogg(wav: &Path, ogg: &Path) -> Result<(), String> {
    let audio = crate::decode::decode_audio_file(wav)?;
    let rate = std::num::NonZeroU32::new(audio.sample_rate).ok_or("zero sample rate")?;
    let mut sink = Vec::new();
    let mut encoder = vorbis_rs::VorbisEncoderBuilder::new_with_serial(rate, std::num::NonZeroU8::MIN, &mut sink, 1).build().map_err(|e| e.to_string())?;
    for block in audio.mono().chunks(4096) {
        encoder.encode_audio_block([block]).map_err(|e| e.to_string())?;
    }
    encoder.finish().map_err(|e| e.to_string())?;
    std::fs::write(ogg, sink).map_err(|e| e.to_string())
}

fn strip_extension(path: &str) -> &str {
    path.rsplit_once('.').map_or(path, |(stem, _)| stem)
}

/// WAV + its LIP bytes -> XWM -> FUZ next to the WAV. Returns the FUZ path; intermediates are
/// removed if `cleanup`.
pub fn process_voice_wav(wav_path: &str, lip_bytes: &[u8], cleanup: bool) -> Option<String> {
    let base = strip_extension(wav_path);
    let (lip, xwm, fuz) = (format!("{base}.lip"), format!("{base}.xwm"), format!("{base}.fuz"));
    let built = std::fs::write(&lip, lip_bytes).map_err(|e| log::error!("writing {lip}: {e}")).is_ok()
        && create_xwm(wav_path, &xwm)
        && create_fuz(&fuz, &xwm, Some(&lip));
    if cleanup {
        for f in [&lip, &xwm] {
            let _ = std::fs::remove_file(f);
        }
    }
    built.then_some(fuz)
}

/// Non-voice WAV -> XWM. None if skipped (loop/cue markers) or failed.
pub fn process_sfx_wav(wav_path: &str) -> Option<String> {
    if has_loop_or_cue_markers(Path::new(wav_path)) {
        return None;
    }
    let xwm = format!("{}.xwm", strip_extension(wav_path));
    create_xwm(wav_path, &xwm).then_some(xwm)
}

fn yaml_response_text(text_field: &serde_json::Value) -> String {
    match text_field {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => ["String", "TargetLanguage"]
            .iter()
            .find_map(|k| map.get(*k))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

fn sub_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else { return Vec::new() };
    read.filter_map(Result::ok).map(|e| e.path()).filter(|p| source_vfs::is_dir(&p)).collect()
}

/// `{<FormKeyHex>_<ResponseNumber> lowercased: transcript}` from `Quests/*/DialogTopics/*/Responses/*.yaml`.
pub fn build_transcript_map(yaml_dir: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for quest in sub_dirs(&yaml_dir.join("Quests")) {
        for topic in sub_dirs(&quest.join("DialogTopics")) {
            let Ok(read) = std::fs::read_dir(topic.join("Responses")) else { continue };
            for entry in read.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "yaml") {
                    read_transcript_file(&path, &mut map);
                }
            }
        }
    }
    map
}

fn read_transcript_file(path: &Path, map: &mut HashMap<String, String>) {
    let Ok(text) = source_vfs::read_to_string(path) else { return };
    let Ok(data) = serde_saphyr::from_str::<serde_json::Value>(&text) else { return };
    let Some(form_key) = data.get("FormKey").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else { return };
    let hex = form_key.split(':').next().unwrap_or(form_key);
    let Some(responses) = data.get("Responses").and_then(|v| v.as_array()) else { return };
    for resp in responses.iter().filter(|r| r.is_object()) {
        let number = resp.get("ResponseNumber").map_or_else(|| "1".to_string(), |v| match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        let text = yaml_response_text(resp.get("Text").unwrap_or(&serde_json::Value::Null));
        if !text.is_empty() {
            map.insert(format!("{hex}_{number}").to_lowercase(), text);
        }
    }
}

fn wavs_under(dir: &Path) -> Vec<PathBuf> {
    let mut wavs: Vec<PathBuf> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .map(walkdir::DirEntry::into_path)
        .filter(|p| source_vfs::is_file(&p) && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")))
        .collect();
    wavs.sort();
    wavs
}

pub fn find_voice_wavs(mod_dir: &Path, plugin_name: &str) -> Vec<PathBuf> {
    wavs_under(&mod_dir.join("data").join("Sound").join("Voice").join(plugin_name))
}

pub fn find_sfx_wavs(mod_dir: &Path) -> Vec<PathBuf> {
    let sound = mod_dir.join("data").join("Sound");
    let voice = sound.join("Voice");
    wavs_under(&sound).into_iter().filter(|w| !w.starts_with(&voice)).collect()
}
