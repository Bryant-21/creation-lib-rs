//! Fitted systems -> an FO4 NIF, laid out like vanilla effect NIFs (`meshes/effects/ambient/*.nif`):
//! root -> `<psfx>` node -> `<emitter>-Emitter` node -> `NiParticleSystem` with `NiPSysData`,
//! `BSEffectShaderProperty` + `NiAlphaProperty`, modifiers in vanilla order and an
//! `NiPSysEmitterCtlr` -> `NiPSysUpdateCtlr` chain (birth rate + visibility keys).

use serde_json::{Value, json};

use super::fit::{Fitted, Flipbook};
use super::{METERS_TO_UNITS, ParticleOptions, ParticlePart, ParticleReport, Shape, fitted_systems};
use crate::model::{NifBlock, NifFile, NifValue};

/// Vanilla effect NIFs: animated, with editor markers, dynamic.
const BSX_EFFECT: u64 = 545;
const PARTICLE_VERTEX_DESC: u64 = 594_510_335_218_548_785;
/// Vertex_Alpha | Soft_Effect | ZBuffer_Test.
const EFFECT_FLAGS_1: u64 = 0xC000_0008;
/// Vertex_Colors.
const EFFECT_FLAGS_2: u64 = 0x20;
/// Blend on, SrcAlpha / InvSrcAlpha, alpha test on (vanilla particles).
const ALPHA_BLEND: u64 = 4845;
/// `NiTimeController` flags: active + cycle loop, and active + clamp (vanilla 72 / 76).
const LOOP: u64 = 72;
const CLAMP: u64 = 76;
/// A burst emits for one key frame at a rate that fills `BS Max Vertices` (vanilla explosions).
const BURST_RATE: f32 = 4.0e6;
const BURST_WINDOW: f32 = 1.0e-5;

fn json_to_nif(template: Option<&NifValue>, value: &Value) -> NifValue {
    match (template, value) {
        (Some(NifValue::Struct(t)), Value::Object(o)) => {
            let mut merged = t.clone();
            for (k, v) in o {
                merged.insert(k.clone(), json_to_nif(t.get(k), v));
            }
            NifValue::Struct(merged)
        }
        (Some(NifValue::Array(t)), Value::Array(a)) => NifValue::Array(a.iter().map(|v| json_to_nif(t.first(), v)).collect()),
        (Some(t), Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(0.0);
            match t {
                NifValue::Int(_) => NifValue::Int(f as i64),
                NifValue::UInt(_) => NifValue::UInt(f.max(0.0) as u64),
                NifValue::Ref(_) => NifValue::Ref(f as i32),
                NifValue::Bool(_) => NifValue::Bool(f != 0.0),
                _ => NifValue::Float(f),
            }
        }
        (_, Value::Bool(b)) => NifValue::Bool(*b),
        (_, Value::String(s)) => NifValue::String(s.clone()),
        (_, Value::Number(n)) => n.as_i64().map_or_else(|| NifValue::Float(n.as_f64().unwrap_or(0.0)), NifValue::Int),
        (_, Value::Array(a)) => NifValue::Array(a.iter().map(|v| json_to_nif(None, v)).collect()),
        (_, Value::Object(o)) => NifValue::Struct(o.iter().map(|(k, v)| (k.clone(), json_to_nif(None, v))).collect()),
        (_, Value::Null) => NifValue::Null,
    }
}

fn set(block: &mut NifBlock, name: &str, value: Value) {
    let typed = json_to_nif(block.get_field(name), &value);
    block.set_field(name, typed);
}

fn add(nif: &mut NifFile, type_name: &str, fields: Value) -> usize {
    let id = nif.add_block(type_name, None);
    if let Value::Object(fields) = fields {
        for (k, v) in fields {
            set(&mut nif.blocks[id], &k, v);
        }
    }
    id
}

fn add_child(nif: &mut NifFile, parent: usize, child: usize) {
    let block = &mut nif.blocks[parent];
    let mut children = match block.get_field("Children") {
        Some(NifValue::Array(c)) => c.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(child as i32));
    let n = children.len();
    block.set_field("Children", NifValue::Array(children));
    block.set_field("Num Children", NifValue::UInt(n as u64));
}

fn node(nif: &mut NifFile, parent: usize, name: &str, at: [f32; 3]) -> usize {
    let id = add(nif, "NiNode", json!({"Name": name, "Flags": 14, "Controller": -1, "Collision Object": -1, "Scale": 1.0}));
    nif.blocks[id].set_field("Translation", NifValue::Vec3(at));
    add_child(nif, parent, id);
    id
}

fn modifier(name: &str, order: &str, target: usize) -> serde_json::Map<String, Value> {
    let Value::Object(m) = json!({"Name": name, "Order": order, "Target": target, "Active": true}) else { unreachable!() };
    m
}

fn with(mut m: serde_json::Map<String, Value>, extra: Value) -> Value {
    if let Value::Object(e) = extra {
        m.extend(e);
    }
    Value::Object(m)
}

fn rgba(c: [f32; 4]) -> Value {
    json!({"r": c[0], "g": c[1], "b": c[2], "a": c[3]})
}

fn subtexture_offsets(grid: Option<(u32, u32)>) -> Vec<NifValue> {
    let (cols, rows) = grid.unwrap_or((1, 1));
    let (w, h) = (1.0 / cols.max(1) as f32, 1.0 / rows.max(1) as f32);
    (0..rows.max(1)).flat_map(|r| (0..cols.max(1)).map(move |c| NifValue::Vec4([c as f32 * w, w, r as f32 * h, h]))).collect()
}

pub(super) fn write_system(nif: &mut NifFile, parent: usize, f: &Fitted, duration: f32, looping: bool, opts: &ParticleOptions<'_>) {
    let emitter_node = node(nif, parent, &format!("{}-Emitter", f.name), f.position);
    let grid = if f.material.is_empty() { None } else { (opts.flipbook)(&f.material) };
    let offsets = subtexture_offsets(grid.filter(|_| f.flipbook.is_some()));
    let max_vertices = match f.burst {
        Some(n) => n,
        None => ((f.birth_rate * (f.life + f.life_var)).ceil() as u32 + 1).min(f.max_particles.max(1)).max(1),
    };
    let data = add(
        nif,
        "NiPSysData",
        json!({
            "BS Max Vertices": max_vertices, "Has Vertices": true, "Has Vertex Colors": true, "Has Radii": true, "Has Sizes": true,
            "Has Rotation Angles": true, "Has Texture Indices": true, "Num Subtexture Offsets": offsets.len(), "Has Rotation Speeds": true,
            "Aspect Ratio": 1.0,
        }),
    );
    nif.blocks[data].set_field("Subtexture Offsets", NifValue::Array(offsets));
    let (material, texture) = if f.material.is_empty() { Default::default() } else { (opts.material)(&f.material) };
    let shader = add(
        nif,
        "BSEffectShaderProperty",
        json!({
            "Name": material, "Source Texture": texture, "Controller": -1, "Texture Clamp Mode": "WRAP_S_WRAP_T", "Lighting Influence": 255, "Base Color": rgba([1.0; 4]),
            "Base Color Scale": f.brightness, "Soft Falloff Depth": 15.0, "Falloff Start Angle": 1.0, "Falloff Stop Angle": 1.0,
            "Falloff Start Opacity": 1.0, "Falloff Stop Opacity": 1.0, "Environment Map Scale": 1.0,
        }),
    );
    nif.blocks[shader].set_field("Shader Flags 1:FO4", NifValue::UInt(EFFECT_FLAGS_1));
    nif.blocks[shader].set_field("Shader Flags 2:FO4", NifValue::UInt(EFFECT_FLAGS_2));
    let alpha = add(nif, "NiAlphaProperty", json!({"Flags": ALPHA_BLEND, "Threshold": 0}));
    let system = add(
        nif,
        "NiParticleSystem",
        json!({
            "Name": f.name, "Flags": 14, "Controller": -1, "Collision Object": -1, "Skin": -1, "Scale": 1.0, "Shader Property": shader,
            "Alpha Property": alpha, "Data": data, "World Space": f.world_space,
        }),
    );
    nif.blocks[system].set_field("Vertex Desc", NifValue::UInt(PARTICLE_VERTEX_DESC));
    add_child(nif, emitter_node, system);

    let mut modifiers = vec![add(nif, "NiPSysAgeDeathModifier", with(modifier("NiPSysAgeDeath", "ORDER_KILLOLDPARTICLES", system), json!({"Spawn on Death": false, "Spawn Modifier": -1})))];
    let emitter_name = "Emitter";
    let mut emitter = modifier(emitter_name, "ORDER_EMITTER", system);
    for (k, v) in [
        ("Speed", json!(f.speed)),
        ("Speed Variation", json!(f.speed_var)),
        ("Declination", json!(f.declination)),
        ("Declination Variation", json!(f.declination_var)),
        ("Planar Angle", json!(f.planar)),
        ("Planar Angle Variation", json!(f.planar_var)),
        ("Initial Color", rgba(f.color.colors[0])),
        ("Initial Radius", json!(f.radius)),
        ("Radius Variation", json!(f.radius_var)),
        ("Life Span", json!(f.life)),
        ("Life Span Variation", json!(f.life_var)),
        ("Emitter Object", json!(emitter_node)),
    ] {
        emitter.insert(k.into(), v);
    }
    let (emitter_type, dims): (&str, &[(&str, f32)]) = match f.shape {
        Shape::Box => ("NiPSysBoxEmitter", &[("Width", f.dims[0]), ("Height", f.dims[1]), ("Depth", f.dims[2])]),
        Shape::Sphere => ("NiPSysSphereEmitter", &[("Radius", f.dims[0])]),
        Shape::Cylinder => ("NiPSysCylinderEmitter", &[("Radius", f.dims[0]), ("Height", f.dims[1])]),
    };
    for (k, v) in dims {
        emitter.insert((*k).into(), json!(v));
    }
    modifiers.push(add(nif, emitter_type, Value::Object(emitter)));
    let c = &f.color;
    modifiers.push(add(
        nif,
        "BSPSysSimpleColorModifier",
        with(
            modifier("Color", "ORDER_GENERAL", system),
            json!({
                "Fade In Percent": c.fade_in, "Fade Out Percent": c.fade_out,
                "Color 1 End Percent": 0.0, "Color 1 Start Percent": c.color2_at, "Color 2 End Percent": c.color2_at, "Color 2 Start Percent": 1.0,
                "Colors": c.colors.iter().map(|x| rgba(*x)).collect::<Vec<_>>(),
            }),
        ),
    ));
    if let Some(r) = &f.rotation {
        modifiers.push(add(
            nif,
            "NiPSysRotationModifier",
            with(
                modifier("Rotation", "ORDER_GENERAL", system),
                json!({
                    "Rotation Speed": r.speed, "Rotation Speed Variation": r.speed_var, "Rotation Angle": r.angle, "Rotation Angle Variation": r.angle_var,
                    "Random Rot Speed Sign": r.random_sign, "Random Axis": false, "Axis": {"x": 0.0, "y": 0.0, "z": 1.0},
                }),
            ),
        ));
    }
    modifiers.push(add(nif, "BSPSysScaleModifier", with(modifier("Scale", "ORDER_GENERAL", system), json!({"Num Scales": f.scales.len(), "Scales": f.scales}))));
    if let Some(Flipbook { start, start_fudge, end, frame_count }) = &f.flipbook {
        if let Some((cols, rows)) = grid {
            // FO4 looks frames up in the subtexture offsets unchecked: one past them gets a zero rect, so the particle samples a single
            // texel and draws as a flat square.
            let last = (cols * rows).saturating_sub(1) as f32;
            let start = start.min(last);
            let start_fudge = start_fudge.min(last - start);
            let end = end.min(last);
            modifiers.push(add(
                nif,
                "BSPSysSubTexModifier",
                with(
                    modifier("SubTex", "ORDER_GENERAL", system),
                    json!({
                        "Start Frame": start, "Start Frame Fudge": start_fudge, "End Frame": end, "Loop Start Frame": 0.0,
                        "Loop Start Frame Fudge": 0.0, "Frame Count": frame_count, "Frame Count Fudge": 0.0,
                    }),
                ),
            ));
        }
    }
    if let Some((axis, strength)) = f.gravity {
        let gravity_node = node(nif, parent, &format!("{}-Gravity", f.name), f.position);
        modifiers.push(add(
            nif,
            "NiPSysGravityModifier",
            with(
                modifier("Gravity", "ORDER_FORCE", system),
                json!({
                    "Gravity Object": gravity_node, "Gravity Axis": {"x": axis[0], "y": axis[1], "z": axis[2]}, "Decay": 0.0, "Strength": strength,
                    "Force Type": "FORCE_PLANAR", "Turbulence": 0.0, "Turbulence Scale": 1.0, "World Aligned": false,
                }),
            ),
        ));
    }
    modifiers.push(add(nif, "NiPSysPositionModifier", Value::Object(modifier("Position", "ORDER_POS_UPDATE", system))));
    modifiers.push(add(nif, "NiPSysBoundUpdateModifier", with(modifier("Bounds", "ORDER_BOUND_UPDATE", system), json!({"Update Skip": 0}))));
    set(&mut nif.blocks[system], "Modifiers", json!(modifiers));
    set(&mut nif.blocks[system], "Num Modifiers", json!(modifiers.len()));

    let stop = duration.max(f.start + super::DT);
    let (rate, keys) = match f.burst {
        Some(_) => (BURST_RATE, vec![(f.start, 1), (f.start + BURST_WINDOW, 0), (stop, 0)]),
        None => {
            let end = f.end.min(stop);
            let mut keys = vec![(0.0, u32::from(f.start <= 0.0))];
            if f.start > 0.0 {
                keys.push((f.start, 1));
            }
            if end < stop {
                keys.push((end, 0));
            }
            keys.push((stop, u32::from(end >= stop)));
            (f.birth_rate, keys)
        }
    };
    let bool_data = add(
        nif,
        "NiBoolData",
        json!({"Data": {"Num Keys": keys.len(), "Interpolation": 5, "Keys": keys.iter().map(|(t, v)| json!({"Time": t, "Value": v})).collect::<Vec<_>>()}}),
    );
    let visibility = add(nif, "NiBoolInterpolator", json!({"Value": 2, "Data": bool_data}));
    let birth = add(nif, "NiFloatInterpolator", json!({"Value": rate, "Data": -1}));
    let update = add(nif, "NiPSysUpdateCtlr", json!({"Next Controller": -1, "Flags": CLAMP, "Frequency": 1.0, "Phase": 0.0, "Start Time": 0.0, "Stop Time": 0.0, "Target": system}));
    let controller = add(
        nif,
        "NiPSysEmitterCtlr",
        json!({
            "Next Controller": update, "Flags": if looping { LOOP } else { CLAMP }, "Frequency": 1.0, "Phase": 0.0, "Start Time": 0.0, "Stop Time": stop,
            "Target": system, "Interpolator": birth, "Modifier Name": emitter_name, "Visibility Interpolator": visibility,
        }),
    );
    set(&mut nif.blocks[system], "Controller", json!(controller));
}

fn stem(path: &str) -> &str {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    file.rsplit_once('.').map_or(file, |(s, _)| s)
}

/// One FO4 NIF holding every part's systems (each under a node at its offset). `Err` when no emitter
/// of any part converts; the report lists every emitter either way.
pub fn build_nif(name: &str, parts: &[ParticlePart<'_>], opts: &ParticleOptions<'_>) -> Result<(Vec<u8>, ParticleReport), (String, ParticleReport)> {
    let mut report = ParticleReport::default();
    let mut nif = NifFile::new("fo4");
    set(&mut nif.blocks[0], "Name", json!(name));
    let bsx = add(&mut nif, "BSXFlags", json!({"Name": "BSX", "Integer Data": BSX_EFFECT}));
    nif.blocks[0].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32)]));
    nif.blocks[0].set_field("Num Extra Data List", NifValue::UInt(1));
    let mut systems = 0;
    let mut errors = Vec::new();
    for part in parts {
        match fitted_systems(part, &mut report) {
            Ok((duration, looping, fitted)) => {
                if fitted.is_empty() {
                    continue;
                }
                let group = node(&mut nif, 0, stem(&part.path), part.offset.map(|c| c * METERS_TO_UNITS));
                for f in &fitted {
                    write_system(&mut nif, group, f, duration, looping, opts);
                    systems += 1;
                }
            }
            Err(e) => errors.push(format!("{}: {e}", part.path)),
        }
    }
    if systems == 0 {
        let reason = if errors.is_empty() { "no emitter converts".to_string() } else { errors.join("; ") };
        return Err((reason, report));
    }
    report.skipped.extend(errors);
    match nif.to_bytes() {
        Ok(bytes) => Ok((bytes, report)),
        Err(e) => Err((format!("NIF write failed: {e}"), report)),
    }
}
