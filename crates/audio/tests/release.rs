use std::path::PathBuf;

use audio_native::release::{build_transcript_map, create_ogg, find_sfx_wavs, find_voice_wavs, process_sfx_wav};
use audio_native::wav::{has_loop_or_cue_markers, write_pcm16_mono, write_wav_with_markers};

fn sine() -> Vec<i16> {
    (0..11025)
        .map(|i| (12000.0 * (2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / 44100.0).sin()) as i16)
        .collect()
}

#[test]
fn create_ogg_writes_mono_vorbis_and_fails_on_missing_source() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("line.wav");
    let ogg = dir.path().join("line.ogg");
    write_pcm16_mono(&wav, &sine(), 44100).unwrap();
    assert!(create_ogg(wav.to_str().unwrap(), ogg.to_str().unwrap()));
    let decoded = audio_native::decode::decode_audio_file(&ogg).unwrap();
    assert_eq!((decoded.channels, decoded.sample_rate, decoded.samples.len()), (1, 44100, sine().len()));
    let peak = decoded.samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!((peak - 12000.0 / 32768.0).abs() < 0.05, "{peak}");

    let nope = dir.path().join("nope.ogg");
    let missing_wav = dir.path().join("nope.wav");
    assert!(!create_ogg(missing_wav.to_str().unwrap(), nope.to_str().unwrap()));
    assert!(!nope.exists());
}

#[test]
fn sfx_with_loop_markers_is_not_encoded_and_plain_sfx_becomes_xwm() {
    let dir = tempfile::tempdir().unwrap();
    let looped = dir.path().join("looped.wav");
    let markers = [(10u32, "A".to_string()), (200, "B".to_string())];
    write_wav_with_markers(&looped, &sine(), 44100, &markers, Some((10, 200))).unwrap();
    assert!(has_loop_or_cue_markers(&looped));
    assert_eq!(process_sfx_wav(looped.to_str().unwrap()), None);

    let plain = dir.path().join("plain.wav");
    write_pcm16_mono(&plain, &sine(), 44100).unwrap();
    assert!(!has_loop_or_cue_markers(&plain));
    let xwm = process_sfx_wav(plain.to_str().unwrap()).expect("encoded");
    assert!(PathBuf::from(xwm).is_file());
}

#[test]
fn transcript_map_and_wav_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let responses = dir.path().join("Quests/Q1/DialogTopics/T1/Responses");
    std::fs::create_dir_all(&responses).unwrap();
    std::fs::write(
        responses.join("a.yaml"),
        "FormKey: 10B686:Fallout4.esm\nResponses:\n- ResponseNumber: 2\n  Text: Hello there\n- ResponseNumber: 3\n  Text:\n    String: Nested\n- Text: ''\n",
    )
    .unwrap();
    let map = build_transcript_map(dir.path());
    assert_eq!(map.get("10b686_2").map(String::as_str), Some("Hello there"));
    assert_eq!(map.get("10b686_3").map(String::as_str), Some("Nested"));
    assert_eq!(map.len(), 2);

    let sound = dir.path().join("data/Sound");
    std::fs::create_dir_all(sound.join("Voice/Plug/npc")).unwrap();
    std::fs::create_dir_all(sound.join("fx")).unwrap();
    for f in ["Voice/Plug/npc/v.wav", "fx/boom.WAV", "fx/readme.txt"] {
        std::fs::write(sound.join(f), b"x").unwrap();
    }
    assert_eq!(find_voice_wavs(dir.path(), "Plug").len(), 1);
    assert_eq!(find_sfx_wavs(dir.path()).len(), 1);
}
