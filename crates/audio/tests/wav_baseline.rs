//! Byte comparison against recorded goldens.
//! Skipped unless MK_PARITY_DIR points at the parity root (the folder holding `c10/`, whose `baseline/` subfolder has the recorded files).

use std::path::{Path, PathBuf};

use audio_native::wav::{build_cue_chunk, build_label_chunk, build_smpl_chunk, has_loop_or_cue_markers};
use audio_native::weapon::{GunFireParams, LaserBeamParams, generate_gun_fire, generate_laser_beam};

fn parity() -> Option<PathBuf> {
    let root = std::env::var_os("MK_PARITY_DIR")?;
    Some(Path::new(&root).join("c10"))
}

fn assert_same_file(actual: &Path, golden: &Path) {
    let (a, g) = (std::fs::read(actual).unwrap(), std::fs::read(golden).unwrap());
    if a != g {
        let first = a.iter().zip(&g).position(|(x, y)| x != y);
        panic!("{} differs from {}: len {} vs {}, first diff {first:?}", actual.display(), golden.display(), a.len(), g.len());
    }
}

#[test]
fn marker_chunks_match_baseline() {
    let Some(dir) = parity() else { return };
    let markers = [
        (100u32, "SHOT_1".to_string()),
        (4000, "SHOT_2 + LOOP_START".to_string()),
        (9000, "LOOP_END".to_string()),
    ];
    let gold = dir.join("baseline");
    assert_eq!(build_cue_chunk(&markers), std::fs::read(gold.join("cue.bin")).unwrap());
    assert_eq!(build_smpl_chunk(4000, 9000, 22050), std::fs::read(gold.join("smpl.bin")).unwrap());
    assert_eq!(build_label_chunk(&markers), std::fs::read(gold.join("labl.bin")).unwrap());
    assert!(!has_loop_or_cue_markers(&dir.join("laser_single.wav")));
    assert!(has_loop_or_cue_markers(&gold.join("laser_beam.wav")));
}

#[test]
fn gun_fire_and_laser_wavs_match_baseline() {
    let Some(dir) = parity() else { return };
    let out = tempfile::tempdir().unwrap();
    let params = GunFireParams {
        rpms: vec![600, 900],
        shot_count: 5,
        tail_threshold: -60.0,
        pitch_variation: 0.0,
        gain_variation: 0.0,
        jitter_ms: 0,
        highpass_enabled: false,
        ..Default::default()
    };
    let gun =
        generate_gun_fire(&dir.join("gun_single.wav"), out.path(), &params, None, None, &mut rand::thread_rng()).unwrap();
    assert!(gun.errors.is_empty(), "{:?}", gun.errors);
    for name in ["gun_auto_600.wav", "gun_auto_900.wav"] {
        assert_same_file(&out.path().join(name), &dir.join("baseline").join(name));
    }

    let laser_params = LaserBeamParams { loop_duration: 1.0, pitch_variation: 0.0, gain_variation: 0.0, ..Default::default() };
    let laser = generate_laser_beam(
        &dir.join("laser_single.wav"),
        out.path(),
        &laser_params,
        None,
        None,
        &mut rand::thread_rng(),
    );
    assert!(laser.errors.is_empty(), "{:?}", laser.errors);
    assert_same_file(&out.path().join("laser_beam.wav"), &dir.join("baseline").join("laser_beam.wav"));
}

/// The recorded files came from Microsoft's xWMAEncode and the original FUZ tools; the native
/// encoder is not bit-identical, so encoding is checked by decoding, and decoding against the
/// recorded WAV.
#[test]
fn xwm_fuz_and_decodes_match_baseline() {
    use audio_native::extract::{decode_fuz, decode_xwm};
    use audio_native::release::{create_fuz, create_xwm};
    use audio_native::wav::load_wav_mono_f32;

    let Some(dir) = parity() else { return };
    let gold = dir.join("baseline");
    let out = tempfile::tempdir().unwrap();

    let decoded = decode_xwm(&gold.join("tone.xwm"), &out.path().join("tone_decoded.wav")).unwrap();
    let (ours, _) = load_wav_mono_f32(&decoded).unwrap();
    let (theirs, _) = load_wav_mono_f32(&gold.join("tone_decoded.wav")).unwrap();
    assert_eq!(ours.len(), theirs.len());
    let worst = ours.iter().zip(&theirs).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    assert!(worst <= 2.0 / 32768.0, "decoded tone differs by {worst}");

    let fuz = out.path().join("tone.fuz");
    assert!(create_fuz(fuz.to_str().unwrap(), gold.join("tone.xwm").to_str().unwrap(), Some(dir.join("tone.lip").to_str().unwrap())));
    assert_same_file(&fuz, &gold.join("tone.fuz"));
    decode_fuz(&gold.join("tone.fuz"), &out.path().join("fuz_out"), true).unwrap();
    for name in ["tone.xwm", "tone.lip"] {
        assert_same_file(&out.path().join("fuz_out").join(name), &gold.join("fuz_out").join(name));
    }

    let xwm = out.path().join("tone.xwm");
    assert!(create_xwm(dir.join("tone.wav").to_str().unwrap(), xwm.to_str().unwrap()));
    let (input, _) = load_wav_mono_f32(&dir.join("tone.wav")).unwrap();
    let (round, _) = load_wav_mono_f32(&decode_xwm(&xwm, &out.path().join("round.wav")).unwrap()).unwrap();
    assert_eq!(round.len(), input.len());
    let err: f32 = round.iter().zip(&input).map(|(a, b)| (a - b).powi(2)).sum();
    let sig: f32 = input.iter().map(|b| b.powi(2)).sum();
    assert!(10.0 * (sig / err).log10() > 20.0, "round-trip snr too low");
}
