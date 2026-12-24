use havok_native::animation::clip::extract_clip;
use havok_native::animation::parsers::parse_skeleton_xml;
use havok_native::animation::quantized::build_synthetic_static_blob;

/// Minimal lossless animation: 2 bones, 1 frame; bone0 identity rotation and static translation (1,0,0), bone1 rotated 90° about Z (0,0,0.707,0.707).
const LOSSLESS_ANIMATION_XML: &str = r##"<?xml version="1.0" encoding="ASCII" standalone="no"?>
<hkpackfile classversion="11" contentsversion="hk_2014.1.0-r1">
  <hksection name="__data__">
    <hkobject name="#anim" class="hkaLosslessCompressedAnimation" signature="0x00000001">
      <hkparam name="duration">0.033333</hkparam>
      <hkparam name="numberOfTransformTracks">2</hkparam>
      <hkparam name="numberOfFloatTracks">0</hkparam>
      <hkparam name="numberOfFrames">1</hkparam>
      <hkparam name="staticRotations" numelements="1">
        (0.0 0.0 0.7071068 0.7071068)
      </hkparam>
      <hkparam name="rotationTypeAndOffsets" numelements="2">0 1</hkparam>
      <hkparam name="dynamicRotations" numelements="0"></hkparam>
      <hkparam name="staticTranslations" numelements="3">1.0 0.0 0.0</hkparam>
      <hkparam name="translationTypeAndOffsets" numelements="2">4 0</hkparam>
      <hkparam name="dynamicTranslations" numelements="0"></hkparam>
      <hkparam name="staticScales" numelements="0"></hkparam>
      <hkparam name="scaleTypeAndOffsets" numelements="2">0 0</hkparam>
      <hkparam name="dynamicScales" numelements="0"></hkparam>
      <hkparam name="annotationTracks" numelements="0"></hkparam>
    </hkobject>
    <hkobject name="#binding" class="hkaAnimationBinding" signature="0x00000002">
      <hkparam name="originalSkeletonName">TestSkel</hkparam>
      <hkparam name="animation">#anim</hkparam>
      <hkparam name="transformTrackToBoneIndices" numelements="0"></hkparam>
      <hkparam name="blendHint">NORMAL</hkparam>
    </hkobject>
  </hksection>
</hkpackfile>"##;

const SKELETON_XML: &str = r##"<?xml version="1.0" encoding="ASCII" standalone="no"?>
<hkpackfile classversion="11" contentsversion="hk_2014.1.0-r1">
  <hksection name="__data__">
    <hkobject name="#skeleton" class="hkaSkeleton" signature="0x366e8220">
      <hkparam name="name">TestSkel</hkparam>
      <hkparam name="parentIndices" numelements="2">-1 0</hkparam>
      <hkparam name="bones" numelements="2">
        <hkobject><hkparam name="name">Root</hkparam><hkparam name="lockTranslation">0</hkparam></hkobject>
        <hkobject><hkparam name="name">Spine</hkparam><hkparam name="lockTranslation">0</hkparam></hkobject>
      </hkparam>
      <hkparam name="referencePose" numelements="2">
        (0 0 0 0 0 0 0 1 1 1 1 0)
        (0 0 0 0 0 0 0 1 1 1 1 0)
      </hkparam>
    </hkobject>
  </hksection>
</hkpackfile>"##;

/// 2-bone × 5-frame interleaved animation in the compact format: 12-float tuples (tx ty tz 0  qx qy qz qw  sx sy sz 0).
const INTERLEAVED_ANIMATION_XML: &str = r##"<?xml version="1.0" encoding="ASCII" standalone="no"?>
<hkpackfile classversion="11" contentsversion="hk_2014.1.0-r1">
  <hksection name="__data__">
    <hkobject name="#anim" class="hkaInterleavedUncompressedAnimation" signature="0x930af031">
      <hkparam name="duration">0.133333</hkparam>
      <hkparam name="numberOfTransformTracks">2</hkparam>
      <hkparam name="numberOfFloatTracks">0</hkparam>
      <hkparam name="transforms" numelements="10">
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (1.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (2.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (3.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (4.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
        (0.0 0.0 0.0 0.0 0.0 0.0 0.0 1.0 1.0 1.0 1.0 0.0)
      </hkparam>
      <hkparam name="annotationTracks" numelements="1">
        <hkobject>
          <hkparam name="trackName">Root</hkparam>
          <hkparam name="annotations" numelements="1">
            <hkobject>
              <hkparam name="time">0.066667</hkparam>
              <hkparam name="text">FootLeft</hkparam>
            </hkobject>
          </hkparam>
        </hkobject>
      </hkparam>
    </hkobject>
  </hksection>
</hkpackfile>"##;

#[test]
fn lossless_clip_extraction() {
    {
        let skeleton = parse_skeleton_xml(SKELETON_XML).expect("parse skeleton");
        let clip =
            extract_clip(LOSSLESS_ANIMATION_XML, Some(&skeleton)).expect("extract lossless clip");

        assert_eq!(clip.source_format, "hkx");
        assert_eq!(clip.channels.len(), 2);

        assert_eq!(clip.channels[0].bone_name, "Root");
        assert_eq!(clip.channels[1].bone_name, "Spine");

        assert!(
            !clip.channels[0].rotations.is_empty(),
            "Root should have a rotation keyframe"
        );
        let r0 = &clip.channels[0].rotations[0];
        assert_eq!(r0.time, 0.0);
        assert!(
            (r0.value[3] - 1.0).abs() < 1e-5,
            "Root rotation w should be 1.0"
        );

        // rotationTypeAndOffsets "0 1" means bone0 raw=0 (type=0,off=0), bone1 raw=1 (type=1,off=0).
        assert!(
            !clip.channels[1].rotations.is_empty(),
            "Spine should have a rotation keyframe"
        );
        let r1 = &clip.channels[1].rotations[0];
        assert_eq!(r1.time, 0.0);
        assert!(
            (r1.value[2] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4,
            "Spine rotation z ≈ 0.707"
        );
        assert!(
            (r1.value[3] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4,
            "Spine rotation w ≈ 0.707"
        );

        // translationTypeAndOffsets holds a uint64 per bone; each component's low 16 bits are type(&3)+offset(>>2).
        // bone0 raw=4 is type 0 (identity), so its translation is (0,0,0) regardless of staticTranslations.
        assert!(
            !clip.channels[0].translations.is_empty(),
            "Root should have a translation keyframe"
        );

        assert!((clip.duration - 0.033333).abs() < 1e-4);
    }
    {
        let clip = extract_clip(LOSSLESS_ANIMATION_XML, None)
            .expect("extract lossless clip without skeleton");

        assert_eq!(clip.channels[0].bone_name, "track_0");
        assert_eq!(clip.channels[1].bone_name, "track_1");
    }
}

#[test]
fn interleaved_clip_extraction() {
    {
        let clip = extract_clip(INTERLEAVED_ANIMATION_XML, None).expect("extract interleaved clip");

        assert_eq!(clip.source_format, "hkx");
        assert_eq!(clip.channels.len(), 2);

        let ch0 = &clip.channels[0];
        assert_eq!(
            ch0.translations.len(),
            5,
            "track_0 should have 5 translation keyframes"
        );
        assert_eq!(
            ch0.rotations.len(),
            5,
            "track_0 should have 5 rotation keyframes"
        );

        assert!(
            (ch0.translations[0].value[0]).abs() < 1e-5,
            "frame0 x should be 0"
        );
        assert!(
            (ch0.translations[1].value[0] - 1.0).abs() < 1e-5,
            "frame1 x should be 1.0"
        );
        assert!(
            (ch0.translations[4].value[0] - 4.0).abs() < 1e-5,
            "frame4 x should be 4.0"
        );

        let dt = ch0.translations[1].time - ch0.translations[0].time;
        assert!(dt > 1e-5, "frame dt should be positive, got {dt}");
        let dt2 = ch0.translations[2].time - ch0.translations[1].time;
        assert!((dt - dt2).abs() < 1e-5, "frame spacing should be uniform");

        assert_eq!(clip.events.len(), 1);
        assert_eq!(clip.events[0].text, "FootLeft");
        assert!((clip.events[0].time - 0.066667).abs() < 1e-4);
    }
    {
        let skeleton = parse_skeleton_xml(SKELETON_XML).expect("parse skeleton");
        let clip = extract_clip(INTERLEAVED_ANIMATION_XML, Some(&skeleton))
            .expect("extract interleaved clip with skeleton");

        assert_eq!(clip.channels[0].bone_name, "Root");
        assert_eq!(clip.channels[1].bone_name, "Spine");
    }
}

// Hand-built 1-track, 1-frame spline buffer (static UNCOMPRESSED rotation, static translation/scale).

fn build_static_spline_buf() -> Vec<u8> {
    // 1 track, 1 frame, 1 block, static UNCOMPRESSED rotation (identity).
    // packed_q = 0x14 (trans BITS8, rot UNCOMPRESSED, scale BITS8); trans_mask 0x07, rot_mask 0x0F, scale_mask 0x07 (all static).
    //
    // Block layout (mask_and_quant_size=4):
    //   [0..4)   mask: [0x14, 0x07, 0x0F, 0x07]
    //   [4..16)  translation: (0.0, 0.0, 0.0) → 3 × f32le
    //   [16..32) rotation: (0.0, 0.0, 0.0, 1.0) → 4 × f32le (identity)
    //   [32..44) scale: (1.0, 1.0, 1.0) → 3 × f32le

    let mut buf: Vec<u8> = vec![0x14, 0x07, 0x0F, 0x07];
    for v in [0.0f32, 0.0, 0.0] {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for v in [0.0f32, 0.0, 0.0, 1.0] {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for v in [1.0f32, 1.0, 1.0] {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf
}

fn make_spline_xml(data_bytes: &[u8]) -> String {
    let data_str: Vec<String> = data_bytes.iter().map(|b| b.to_string()).collect();
    let data_joined = data_str.join(" ");
    let data_len = data_bytes.len();

    format!(
        r##"<?xml version="1.0" encoding="ASCII" standalone="no"?>
<hkpackfile classversion="11" contentsversion="hk_2014.1.0-r1">
  <hksection name="__data__">
    <hkobject name="#anim" class="hkaSplineCompressedAnimation" signature="0x792ee0bb">
      <hkparam name="duration">0.033333</hkparam>
      <hkparam name="numberOfTransformTracks">1</hkparam>
      <hkparam name="numberOfFloatTracks">0</hkparam>
      <hkparam name="numFrames">1</hkparam>
      <hkparam name="numBlocks">1</hkparam>
      <hkparam name="maxFramesPerBlock">1</hkparam>
      <hkparam name="maskAndQuantizationSize">4</hkparam>
      <hkparam name="blockDuration">0.033333</hkparam>
      <hkparam name="blockInverseDuration">30.0</hkparam>
      <hkparam name="frameDuration">0.033333</hkparam>
      <hkparam name="blockOffsets" numelements="1">0</hkparam>
      <hkparam name="floatBlockOffsets" numelements="0"></hkparam>
      <hkparam name="data" numelements="{data_len}">{data_joined}</hkparam>
      <hkparam name="annotationTracks" numelements="0"></hkparam>
    </hkobject>
  </hksection>
</hkpackfile>"##
    )
}

#[test]
fn compressed_clip_extraction() {
    {
        let buf = build_static_spline_buf();
        let xml = make_spline_xml(&buf);

        let clip = extract_clip(&xml, None).expect("extract spline clip");

        assert_eq!(clip.source_format, "hkx");
        assert_eq!(clip.channels.len(), 1);

        let ch = &clip.channels[0];
        assert_eq!(ch.bone_name, "track_0");

        assert!(
            !ch.rotations.is_empty(),
            "spline clip should have rotation keyframe"
        );
        let r = &ch.rotations[0];
        assert_eq!(r.time, 0.0);
        assert!((r.value[0]).abs() < 1e-5, "x should be 0");
        assert!((r.value[1]).abs() < 1e-5, "y should be 0");
        assert!((r.value[2]).abs() < 1e-5, "z should be 0");
        assert!(
            (r.value[3] - 1.0).abs() < 1e-5,
            "w should be 1.0 (identity)"
        );

        assert!(
            !ch.translations.is_empty(),
            "spline clip should have translation keyframe"
        );
        let t = &ch.translations[0];
        assert!((t.value[0]).abs() < 1e-5);
        assert!((t.value[1]).abs() < 1e-5);
        assert!((t.value[2]).abs() < 1e-5);
    }
    {
        let data = build_synthetic_static_blob(2, 3, 1.0);
        let data_joined = data.iter().map(u8::to_string).collect::<Vec<_>>().join(" ");
        let data_len = data.len();
        let xml = format!(
            r##"<?xml version="1.0" encoding="ASCII" standalone="no"?>
<hkpackfile classversion="11" contentsversion="hk_2014.1.0-r1">
  <hksection name="__data__">
    <hkobject name="#anim" class="hkaQuantizedAnimation" signature="0x00000001">
      <hkparam name="duration">1.0</hkparam>
      <hkparam name="numberOfTransformTracks">2</hkparam>
      <hkparam name="numberOfFloatTracks">0</hkparam>
      <hkparam name="numberOfFrames">3</hkparam>
      <hkparam name="data" numelements="{data_len}">{data_joined}</hkparam>
      <hkparam name="annotationTracks" numelements="0"></hkparam>
    </hkobject>
  </hksection>
</hkpackfile>"##
        );

        let clip = extract_clip(&xml, None).expect("extract quantized clip");

        assert_eq!(clip.channels.len(), 2);
        assert!(
            clip.warnings.is_empty(),
            "quantized extraction warnings: {:?}",
            clip.warnings
        );
        assert_eq!(clip.channels[0].bone_name, "track_0");
        assert_eq!(clip.channels[0].translations.len(), 3);
        assert_eq!(clip.channels[0].rotations.len(), 3);
        assert!((clip.channels[0].translations[0].value[0] - 1.0).abs() < 1e-5);
        assert!((clip.native_fps - 2.0).abs() < 1e-5);
    }
}

/// Real packfiles name the frame count `numFrames`; every frame of a dynamic track is read, not only the first.
#[test]
fn lossless_dynamic_tracks_keep_every_frame() {
    let xml = LOSSLESS_ANIMATION_XML
        .replace(r#"<hkparam name="numberOfFrames">1</hkparam>"#, r#"<hkparam name="numFrames">2</hkparam>"#)
        .replace(r#"numelements="2">0 1</hkparam>"#, r#"numelements="2">0 2</hkparam>"#)
        .replace(
            r#"<hkparam name="dynamicRotations" numelements="0"></hkparam>"#,
            r#"<hkparam name="dynamicRotations" numelements="2">(0 0 0 1) (0 0 0.7071068 0.7071068)</hkparam>"#,
        );
    let clip = extract_clip(&xml, None).expect("extract lossless clip");
    assert_eq!(clip.channels[1].rotations.len(), 2);
    assert!((clip.channels[1].rotations[1].value[2] - 0.7071068).abs() < 1e-5);
}
