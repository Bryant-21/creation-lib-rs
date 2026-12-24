use audio_native::extract::decode_to_wav;

#[test]
fn decode_to_wav_rejects_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let mp3 = dir.path().join("voice.mp3");
    std::fs::write(&mp3, b"x").unwrap();
    assert!(decode_to_wav(&mp3, &dir.path().join("out"), false, None).is_err());

    let wem = dir.path().join("voice.wem");
    std::fs::write(&wem, b"placeholder").unwrap();
    let err = decode_to_wav(&wem, &dir.path().join("out"), false, None).unwrap_err();
    assert!(err.contains("wwise_codebooks"), "{err}");
}

mod native_codecs {
    use std::path::{Path, PathBuf};

    use audio_native::extract::{decode_to_wav, decode_xwm};
    use audio_native::release::{create_fuz, create_xwm};
    use audio_native::wav::{load_wav_mono_f32, write_pcm16_mono};

    fn tone_wav(path: &Path) {
        let pcm: Vec<i16> = (0..44100)
            .map(|i| (0.3 * 32767.0 * (2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / 44100.0).sin()) as i16)
            .collect();
        write_pcm16_mono(path, &pcm, 44100).unwrap();
    }

    fn tone_fuz(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let wav = dir.join("tone.wav");
        tone_wav(&wav);
        let xwm = dir.join("tone.xwm");
        assert!(create_xwm(wav.to_str().unwrap(), xwm.to_str().unwrap()));
        let lip = dir.join("tone.lip");
        std::fs::write(&lip, [1u8, 2, 3, 4].repeat(16)).unwrap();
        let fuz = dir.join("tone.fuz");
        assert!(create_fuz(fuz.to_str().unwrap(), xwm.to_str().unwrap(), Some(lip.to_str().unwrap())));
        (fuz, xwm, lip)
    }

    #[test]
    fn decode_xwm_round_trips_a_tone() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        tone_wav(&wav);
        let xwm = dir.path().join("tone.xwm");
        assert!(create_xwm(wav.to_str().unwrap(), xwm.to_str().unwrap()));

        let target = dir.path().join("out").join("tone.wav");
        assert_eq!(decode_xwm(&xwm, &target).unwrap(), target);
        let (samples, rate) = load_wav_mono_f32(&target).unwrap();
        assert_eq!(rate, 44_100);
        assert_eq!(samples.len(), 44_100);

        let missing = dir.path().join("missing.xwm");
        assert!(decode_xwm(&missing, &dir.path().join("missing.wav")).is_err());
    }

    #[test]
    fn decode_to_wav_handles_fuz_and_passthrough_wav() {
        let dir = tempfile::tempdir().unwrap();
        let (fuz, _, _) = tone_fuz(dir.path());
        let out = dir.path().join("out");
        let produced = decode_to_wav(&fuz, &out, false, None).unwrap();
        assert_eq!(produced, out.join("tone.wav"));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);

        let wav = dir.path().join("already.wav");
        tone_wav(&wav);
        assert_eq!(decode_to_wav(&wav, &dir.path().join("unused"), false, None).unwrap(), wav);

        let ogg = dir.path().join("tone.ogg");
        assert!(audio_native::release::create_ogg(wav.to_str().unwrap(), ogg.to_str().unwrap()));
        let produced = decode_to_wav(&ogg, &dir.path().join("ogg_out"), false, None).unwrap();
        assert_eq!(load_wav_mono_f32(&produced).unwrap().0.len(), 44100);
    }
}
