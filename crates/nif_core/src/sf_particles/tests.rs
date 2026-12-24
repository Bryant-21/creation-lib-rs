use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;
use crate::model::{NifFile, NifValue};

fn field(uid: u32, name: &str, constant: Value) -> Value {
    json!({"UID": uid, "ValueName": name, "Constant": constant})
}

fn op(uid: u32, kind: &str, params: Value) -> (Value, Value) {
    (json!({"UID": {"Value": uid}, "Type": kind}), json!({"UID": {"Value": uid}, "DisplayName": kind, "Intrinsic": {"Type": kind, "upParameterSet": params}}))
}

/// Lifetime 1..2 s, 0.5 m sprites, red fading out over age, launched up at 2 m/s under 1 m/s² gravity.
fn smoke_emitter() -> Value {
    let (life, frame, age, vel, pos, rpos, kill, scale, color, alpha) = (10, 11, 12, 13, 14, 15, 16, 17, 18, 19);
    let init = [
        op(1, "FloatRandomMinMax", json!({"Minimum": field(100, "", json!(1.0)), "Maximum": field(101, "", json!(2.0)), "Result": field(life, "LifeTime", Value::Null)})),
        op(2, "FloatSet", json!({"A": field(102, "", json!(0.5)), "Result": field(scale, "Scale", Value::Null)})),
        op(3, "VectorSet", json!({"A": field(103, "", json!({"x": 0.0, "y": 0.0, "z": 2.0})), "Result": field(vel, "Velocity", Value::Null)})),
        op(4, "ColorPicker", json!({"Color": field(104, "", json!({"x": 1.0, "y": 0.0, "z": 0.0, "w": 1.0})), "Result": field(color, "Color", Value::Null)})),
        op(5, "FloatSet", json!({"A": field(105, "", json!(0.0)), "Result": field(age, "Age", Value::Null)})),
    ];
    let sim = [
        op(6, "FloatFloatAdd", json!({"A": field(age, "Age", json!(0.0)), "B": field(frame, "FrameTime", json!(0.0)), "Result": field(age, "Age", Value::Null)})),
        op(7, "FloatFloatDiv", json!({"A": field(age, "Age", json!(0.0)), "B": field(life, "LifeTime", json!(1.0)), "Result": field(alpha, "AgeNorm", Value::Null)})),
        op(8, "FloatFloatSub", json!({"A": field(102, "", json!(1.0)), "B": field(alpha, "AgeNorm", json!(0.0)), "Result": field(alpha, "AgeNorm", Value::Null)})),
        op(9, "ColorAsUintSetAlphaf", json!({"A": field(alpha, "AgeNorm", json!(0.0)), "Result": field(color, "Color", Value::Null)})),
        op(20, "ApplyForcesToVelocity", json!({
            "ParticleVelocity": field(vel, "Velocity", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
            "AppliedForces": field(21, "AppliedForces", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
            "FrameTime": field(frame, "FrameTime", json!(0.0)),
            "EmitterGravity": field(22, "EmitterGravity", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
        })),
        op(23, "ApplyVelocityToPosition", json!({
            "ParticleRenderedVelocity": field(24, "RenderedVelocity", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
            "ParticleVelocity": field(vel, "Velocity", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
            "FrameTime": field(frame, "FrameTime", json!(0.0)),
            "ParticleRenderedPosition": field(rpos, "RenderedPosition", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
            "ParticlePosition": field(pos, "Position", json!({"x": 0.0, "y": 0.0, "z": 0.0})),
        })),
        op(25, "FloatSmallerOrEqual", json!({"A": field(life, "LifeTime", json!(0.0)), "B": field(age, "Age", json!(0.0)), "Result": field(kill, "KillFlag", Value::Null)})),
        op(26, "ColorPicker", json!({"Color": field(26, "", json!({"x": 1.0, "y": 0.0, "z": 0.0, "w": 1.0})), "Result": field(27, "Unused", Value::Null)})),
    ];
    let minimal = |ops: &[(Value, Value)]| ops.iter().map(|o| o.0.clone()).collect::<Vec<_>>();
    let defs = |ops: &[(Value, Value)]| ops.iter().map(|o| o.1.clone()).collect::<Vec<_>>();
    json!({
        "DisplayName": "Smoke", "Active": true, "StartTime": 0.0, "EndTime": 4.0,
        "MinimalInfo": {
            "SpawnRate": 10.0, "UsedMaxParticles": 40, "MaxParticles": 40, "SpawnDelayType": "SpawnRate", "ParticleType": "Sprite",
            "ParticleAlignment": "View", "Simulation": "Relative", "Gravity": {"x": 0.0, "y": 0.0, "z": -1.0},
            "Material": {"Name": "Data/Materials/Effects/Smoke.mat"}, "Position": {"x": 0.0, "y": 0.0, "z": 1.0},
            "MinimalStacks": {"SpawnOperationsA": [], "InitOperationsA": minimal(&init), "SimulationOperationsA": minimal(&sim), "KillOperationsA": []},
        },
        "Definition": {"Stacks": {"InitDefinitionA": defs(&init), "SimulationDefinitionA": defs(&sim)}},
        "PublishedVariableA": [],
        "CompiledBindings": [],
    })
}

#[test]
fn simulated_smoke_fits_life_size_colour_and_gravity() {
    let mut features = Default::default();
    let e = simulate(&smoke_emitter(), &HashMap::new(), &mut features).unwrap();
    assert!(features.is_empty(), "{features:?}");
    let f = fit::fit(&e).unwrap();
    assert!((f.life - 1.5).abs() < 0.3 && f.life_var > 0.2 && f.life_var < 0.6, "life {} ± {}", f.life, f.life_var);
    assert!((f.radius - 0.25 * METERS_TO_UNITS).abs() < 0.01, "radius {}", f.radius);
    assert!(f.scales.iter().all(|s| (*s - 1.0).abs() < 1e-4));
    assert_eq!(f.color.colors[0][..3], [1.0, 0.0, 0.0]);
    assert_eq!(f.color.fade_in, 0.0);
    assert!(f.color.fade_out < 0.2, "alpha fades from birth: {}", f.color.fade_out);
    let (axis, strength) = f.gravity.unwrap();
    assert!(axis[2] < -0.99 && (strength - METERS_TO_UNITS).abs() < 2.0, "{axis:?} {strength}");
    assert!((f.speed - 2.0 * METERS_TO_UNITS).abs() < 3.0, "speed {}", f.speed);
    assert!(f.declination < 0.01, "launched along +Z");
    assert!((f.position[2] - METERS_TO_UNITS).abs() < 6.0);
}

#[test]
fn flipbook_frames_stay_inside_the_written_grid() {
    let system = json!({"EmitterA": [smoke_emitter()]});
    let material = |m: &str| (m.to_string(), String::new());
    let flipbook = |_: &str| Some((2, 2));
    let opts = ParticleOptions { material: &material, flipbook: &flipbook };
    let e = simulate(&system["EmitterA"][0], &HashMap::new(), &mut Default::default()).unwrap();
    let mut fitted = fit::fit(&e).unwrap();
    // SandDust_WheelsThrownDirt: the .psfx picks frames 1-15, its material's atlas is 2x2.
    fitted.flipbook = Some(fit::Flipbook { start: 1.0, start_fudge: 14.0, end: 15.0, frame_count: 1.0 });
    let mut nif = NifFile::new("fo4");
    write::write_system(&mut nif, 0, &fitted, 4.0, true, &opts);
    let back = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
    let offsets = back.blocks.iter().find(|b| b.type_name == "NiPSysData").unwrap().get_field("Num Subtexture Offsets").cloned();
    assert_eq!(offsets, Some(NifValue::UInt(4)));
    let subtex = back.blocks.iter().find(|b| b.type_name == "BSPSysSubTexModifier").unwrap();
    let frame = |name: &str| match subtex.get_field(name) {
        Some(NifValue::Float(v)) => *v,
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!((frame("Start Frame"), frame("Start Frame Fudge"), frame("End Frame")), (1.0, 2.0, 3.0));
}
