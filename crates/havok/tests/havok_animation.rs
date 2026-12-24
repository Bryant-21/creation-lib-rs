use havok_native::animation::clip::{
    AnimationClip, AnimationEvent, AnimationKeyframe, BoneChannel,
};
use havok_native::animation::spline::{decompress_spline, find_span};
use havok_native::animation::spline::{
    pack_straight16_quat, unpack_polar32, unpack_straight16_quat, unpack_threecomp24,
    unpack_threecomp40, unpack_threecomp48, unpack_uncompressed_quat,
};
use havok_native::animation::writer::write_interleaved_animation_xml;
use havok_native::animation::{AnimationCompression, parse_animation_metadata_from_tagxml};

#[test]
fn quaternion_unpackers_decode_reference_values() {
    {
        let mut data = Vec::new();
        for value in [0.1f32, 0.2, 0.3, 0.9] {
            data.extend_from_slice(&value.to_le_bytes());
        }

        let quat = unpack_uncompressed_quat(&data, 0).expect("unpack quaternion");

        assert!((quat[0] - 0.1).abs() < 1e-6);
        assert!((quat[3] - 0.9).abs() < 1e-6);
    }
    {
        let quat = unpack_straight16_quat(&[0, 0], 0).expect("unpack straight16");
        let length = quat.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!((length - 1.0).abs() < 0.001);

        let packed = pack_straight16_quat([-1.0, 0.0, 1.0, 0.0]).expect("pack straight16");
        let unpacked = unpack_straight16_quat(&packed, 0).expect("unpack packed straight16");
        assert!(unpacked[0] < -0.65);
        assert!(unpacked[2] > 0.65);
    }
    {
        let q = unpack_polar32(&[0u8; 4], 0).expect("unpack polar32");
        assert!((q[3] - 1.0).abs() < 1e-6, "w should be 1.0, got {}", q[3]);
        assert!(q[0].abs() < 1e-6);
        assert!(q[1].abs() < 1e-6);
        assert!(q[2].abs() < 1e-6);
    }
    {
        let val: u32 = 511 << 18;
        let bytes = val.to_le_bytes();
        let q = unpack_polar32(&bytes, 0).expect("unpack polar32 non-trivial");
        assert!((q[3] - 0.750_488_5).abs() < 1e-4, "w got {}", q[3]);
        assert!((q[2] - 0.660_883_5).abs() < 1e-4, "z got {}", q[2]);
        assert!(q[0].abs() < 1e-6);
        assert!(q[1].abs() < 1e-6);
        let norm: f32 = q.iter().map(|c| c * c).sum();
        assert!((norm - 1.0).abs() < 1e-4);
    }
    {
        let bytes = [254u8, 235, 191, 254, 59];
        let q = unpack_threecomp40(&bytes, 0).expect("unpack threecomp40");
        assert!((q[0] - 0.353_38).abs() < 1e-3, "x got {}", q[0]);
        assert!((q[1] - 0.353_38).abs() < 1e-3, "y got {}", q[1]);
        assert!((q[2] - 0.353_38).abs() < 1e-3, "z got {}", q[2]);
        assert!((q[3] - 0.790_80).abs() < 1e-3, "w got {}", q[3]);
        let norm: f32 = q.iter().map(|c| c * c).sum();
        assert!((norm - 1.0).abs() < 1e-3);
    }
    {
        let bytes = [254u8, 223, 254, 95, 254, 95];
        let q = unpack_threecomp48(&bytes, 0).expect("unpack threecomp48");
        assert!((q[0] - 0.353_53).abs() < 1e-3, "x got {}", q[0]);
        assert!((q[1] - 0.790_60).abs() < 1e-3, "y got {}", q[1]);
        assert!((q[2] - 0.353_53).abs() < 1e-3, "z got {}", q[2]);
        assert!((q[3] - 0.353_53).abs() < 1e-3, "w got {}", q[3]);
        let norm: f32 = q.iter().map(|c| c * c).sum();
        assert!((norm - 1.0).abs() < 1e-3);
    }
    {
        let bytes = [222u8, 94, 94];
        let q = unpack_threecomp24(&bytes, 0).expect("unpack threecomp24");
        assert!((q[0] - 0.347_94).abs() < 1e-3, "x got {}", q[0]);
        assert!((q[1] - 0.798_00).abs() < 1e-3, "y got {}", q[1]);
        assert!((q[2] - 0.347_94).abs() < 1e-3, "z got {}", q[2]);
        assert!((q[3] - 0.347_94).abs() < 1e-3, "w got {}", q[3]);
        let norm: f32 = q.iter().map(|c| c * c).sum();
        assert!((norm - 1.0).abs() < 1e-3);
    }
}

#[test]
fn find_span_returns_when_no_span_from_degree_up_holds_u() {
    // n=3, p=1, u=5 lies before knots[p] (unclamped knots), so the bisection narrows to low=high=1 and must return
    // instead of looping.
    let knots = [0u8, 9, 9, 9, 10, 10];
    let span = find_span(3, 1, 5, &knots, 0);
    assert!((1..=3).contains(&span), "span {span} outside degree..=n");
    assert_eq!(find_span(2, 1, 5, &[0u8, 0, 4, 8, 8], 0), 2);
}

#[test]
fn decompress_spline_static_tracks() {
    {
        // Synthetic 1-track, 2-frame buffer with all-static components (packed_q 0x14: trans BITS8, rot UNCOMPRESSED, scale BITS8).
        // Buffer layout (block_base=0, mask_and_quant_size=4):
        //   [0..4)   mask block: [0x14, 0x07, 0x0F, 0x07]
        //   [4..16)  translation: (1.0, 2.0, 3.0) as 3×f32le
        //   [16..32) rotation: (0.0, 0.0, 0.0, 1.0) as 4×f32le (identity, UNCOMPRESSED)
        //   [32..44) scale: (1.0, 1.0, 1.0) as 3×f32le
        let mut buf = vec![0x14u8, 0x07, 0x0F, 0x07];
        for v in [1.0f32, 2.0, 3.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        for v in [0.0f32, 0.0, 0.0, 1.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        for v in [1.0f32, 1.0, 1.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }

        let frames = decompress_spline(
            &buf,
            1,    // num_tracks
            0,    // num_floats
            2,    // num_frames
            2,    // max_frames_per_block
            1,    // num_blocks
            &[0], // block_offsets
            &[],  // float_block_offsets
            4,    // mask_and_quant_size
            1.0,  // block_duration
            1.0,  // block_inverse_duration
            1.0,  // frame_duration
        )
        .expect("decompress spline");

        assert_eq!(frames.len(), 2);
        for frame in &frames {
            assert_eq!(frame.transforms.len(), 1);
            let t = &frame.transforms[0];
            assert!((t.translation[0] - 1.0).abs() < 1e-6);
            assert!((t.translation[1] - 2.0).abs() < 1e-6);
            assert!((t.translation[2] - 3.0).abs() < 1e-6);
            assert!((t.rotation[3] - 1.0).abs() < 1e-6);
            assert!((t.scale[0] - 1.0).abs() < 1e-6);
        }
    }
    {
        // 1 track, 1 frame, static THREECOMP40 rotation: bytes [254,235,191,254,59] → [0.35338, 0.35338, 0.35338, 0.79080].
        // packed_q = 0x04 (rot_q=1); ROTATION_ALIGN[1]=1, ROTATION_SIZE[1]=5.
        // Buffer layout:
        //   [0..4)   mask block
        //   [4..16)  translation (1.0, 0.0, 0.0) 3×f32le
        //   [16..21) rotation: 5 bytes THREECOMP40
        //   [21..24) padding to align(4) → [0,0,0]
        //   [24..36) scale (1.0, 1.0, 1.0)
        let mut buf = vec![0x04u8, 0x07, 0x0F, 0x07];
        for v in [1.0f32, 0.0, 0.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf.extend_from_slice(&[254u8, 235, 191, 254, 59]);
        buf.extend_from_slice(&[0u8, 0, 0]);
        for v in [1.0f32, 1.0, 1.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }

        let frames = decompress_spline(&buf, 1, 0, 1, 1, 1, &[0], &[], 4, 1.0, 1.0, 1.0)
            .expect("decompress spline threecomp40");

        let t = &frames[0].transforms[0];
        assert!((t.rotation[0] - 0.353_38).abs() < 1e-3);
        assert!((t.rotation[3] - 0.790_80).abs() < 1e-3);
    }
}

fn make_two_bone_five_frame_clip() -> AnimationClip {
    let fps = 30.0f32;
    let duration = 4.0f32 / fps;

    let root_translations: Vec<AnimationKeyframe<[f32; 3]>> = (0..5)
        .map(|i| AnimationKeyframe {
            time: i as f32 / fps,
            value: [i as f32 * 0.1, 0.0, 0.0],
        })
        .collect();
    let root_rotations: Vec<AnimationKeyframe<[f32; 4]>> = vec![AnimationKeyframe {
        time: 0.0,
        value: [0.0, 0.0, 0.0, 1.0],
    }];
    let root_scales: Vec<AnimationKeyframe<[f32; 3]>> = vec![AnimationKeyframe {
        time: 0.0,
        value: [1.0, 1.0, 1.0],
    }];

    let spine_translations: Vec<AnimationKeyframe<[f32; 3]>> = vec![AnimationKeyframe {
        time: 0.0,
        value: [0.0, 0.0, 0.0],
    }];
    let spine_rotations: Vec<AnimationKeyframe<[f32; 4]>> = vec![AnimationKeyframe {
        time: 0.0,
        value: [0.0, 0.0, 0.0, 1.0],
    }];
    let spine_scales: Vec<AnimationKeyframe<[f32; 3]>> = vec![AnimationKeyframe {
        time: 0.0,
        value: [1.0, 1.0, 1.0],
    }];

    AnimationClip {
        source_format: "test".to_string(),
        duration,
        native_fps: fps,
        original_skeleton_name: Some("TestSkeleton".to_string()),
        channels: vec![
            BoneChannel {
                bone_name: "Root".to_string(),
                translations: root_translations,
                rotations: root_rotations,
                scales: root_scales,
            },
            BoneChannel {
                bone_name: "Spine".to_string(),
                translations: spine_translations,
                rotations: spine_rotations,
                scales: spine_scales,
            },
        ],
        events: vec![AnimationEvent {
            time: 0.0,
            text: "TestEvent".to_string(),
        }],
        warnings: vec![],
        is_additive: false,
        track_to_bone_indices: vec![],
        extracted_motion_ref: String::new(),
    }
}

#[test]
fn interleaved_writer_round_trip() {
    {
        let clip = make_two_bone_five_frame_clip();
        let skeleton_bones = vec!["Root".to_string(), "Spine".to_string()];

        let xml =
            write_interleaved_animation_xml(&clip, &skeleton_bones).expect("write animation xml");

        assert!(xml.contains("hkaInterleavedUncompressedAnimation"));
        assert!(xml.contains("hkaAnimationBinding"));
        assert!(xml.contains("hkaAnimationContainer"));

        let metadata =
            parse_animation_metadata_from_tagxml(&xml).expect("parse written animation xml");

        assert_eq!(metadata.compression, AnimationCompression::Interleaved);
        assert_eq!(metadata.transform_track_count, 2);

        assert!(
            (metadata.duration - clip.duration).abs() < 1e-5,
            "duration mismatch: got {}, expected {}",
            metadata.duration,
            clip.duration
        );

        assert_eq!(metadata.frame_count, 5);
    }
    {
        let clip = make_two_bone_five_frame_clip();
        let skeleton_bones = vec!["Root".to_string(), "Spine".to_string()];

        let xml =
            write_interleaved_animation_xml(&clip, &skeleton_bones).expect("write animation xml");

        let metadata =
            parse_animation_metadata_from_tagxml(&xml).expect("parse written animation xml");

        assert_eq!(metadata.annotation_tracks.len(), 2);
        assert_eq!(metadata.annotation_tracks[0].name, "Root");

        assert_eq!(metadata.annotation_tracks[0].annotations.len(), 1);
        assert_eq!(
            metadata.annotation_tracks[0].annotations[0].text,
            "TestEvent"
        );
    }
    {
        let clip = make_two_bone_five_frame_clip();
        let skeleton_bones = vec!["Root".to_string(), "Spine".to_string()];

        let xml =
            write_interleaved_animation_xml(&clip, &skeleton_bones).expect("write animation xml");

        assert!(
            xml.contains("0.133333"),
            "duration float format not 6dp: check xml output"
        );
    }
    {
        let clip = make_two_bone_five_frame_clip();
        let skeleton_bones = vec!["Root".to_string(), "Spine".to_string()];

        let xml =
            write_interleaved_animation_xml(&clip, &skeleton_bones).expect("write animation xml");

        // Each transform must be in (t1 t2 t3 0.0 q1 q2 q3 q4 s1 s2 s3 0.0) format.
        assert!(
        xml.contains("(0.000000 0.000000 0.000000 0.000000 0.000000 0.000000 0.000000 1.000000 1.000000 1.000000 1.000000 0.000000)"),
        "identity transform tuple not found in XML"
    );
    }
    {
        let clip = AnimationClip {
            source_format: "test".to_string(),
            duration: 1.0,
            native_fps: 0.0, // trigger default
            original_skeleton_name: None,
            channels: vec![BoneChannel {
                bone_name: "Root".to_string(),
                translations: vec![AnimationKeyframe {
                    time: 0.0,
                    value: [0.0, 0.0, 0.0],
                }],
                rotations: vec![AnimationKeyframe {
                    time: 0.0,
                    value: [0.0, 0.0, 0.0, 1.0],
                }],
                scales: vec![AnimationKeyframe {
                    time: 0.0,
                    value: [1.0, 1.0, 1.0],
                }],
            }],
            events: vec![],
            warnings: vec![],
            is_additive: false,
            track_to_bone_indices: vec![],
            extracted_motion_ref: String::new(),
        };
        let skeleton_bones = vec!["Root".to_string()];

        let xml =
            write_interleaved_animation_xml(&clip, &skeleton_bones).expect("write animation xml");

        let metadata =
            parse_animation_metadata_from_tagxml(&xml).expect("parse written animation xml");

        // 1.0 sec at 30fps = 31 frames (frame_count = duration*sample_rate + 1 = 30 + 1)
        assert_eq!(metadata.frame_count, 31);
        assert_eq!(metadata.transform_track_count, 1);
    }
}
