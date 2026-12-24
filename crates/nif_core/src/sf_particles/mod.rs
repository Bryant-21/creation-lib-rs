//! Starfield particle systems (`.psfx`) to FO4 `NiParticleSystem` NIFs.
//! A `.psfx` is a reflection stream (`materials_native::bsrefl_tree`; format in `docs/RE/starfield_particles.md`) holding one
//! `Particles::SystemDefinition` with an `EmitterA` list. Each emitter is a small program of intrinsics ([`vm`]), so the
//! converter runs it on sample particles, fits FO4's modifiers to the result ([`fit`]) and writes one particle system per
//! emitter ([`write`]). Not carried over (reported per emitter in [`ParticleReport::features`]): mesh, ribbon and cloud
//! particle types (ribbons become sprites), child systems, skeleton/mesh emitters, collisions, noise, terrain conform,
//! curl/force fields (only constant acceleration survives, as gravity).

mod expr;
mod fit;
mod json;
mod vm;
mod write;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use json::{flag, items, num, text, uid as uid_of, vec3};
use vm::{IDENTITY, Op, Reg, Regs, Rng, scalar, vector};

pub use write::build_nif;

/// Starfield metres -> FO4 units (`conv_rules_starfield` uses the same factor).
pub const METERS_TO_UNITS: f32 = 69.991_25;
const DT: f32 = 1.0 / 30.0;
const SAMPLE_PARTICLES: u64 = 24;
const MAX_PARTICLE_SECONDS: f32 = 20.0;
/// A walking-pace vehicle (m/s, +Y forward) for parent-speed driven emitters.
const PARENT_SAMPLE_VELOCITY: [f32; 3] = [0.0, 6.0, 0.0];

pub struct ParticlePart<'a> {
    pub psfx: &'a [u8],
    pub path: String,
    /// Metres, in the NIF root's space.
    pub offset: [f32; 3],
    /// Published variables set by the referencing record (`Input_ColorTint`), by name.
    pub variables: HashMap<String, [f32; 4]>,
}

pub struct ParticleOptions<'a> {
    /// Starfield `.mat` path (as the emitter names it) -> the `BSEffectShaderProperty`'s
    /// (material name, source texture); `""` leaves either unset.
    pub material: &'a dyn Fn(&str) -> (String, String),
    /// Starfield `.mat` path -> flipbook (columns, rows), when the material is one.
    pub flipbook: &'a dyn Fn(&str) -> Option<(u32, u32)>,
}

#[derive(Debug, Default, Clone)]
pub struct ParticleReport {
    pub emitters: usize,
    pub converted: usize,
    pub skipped: Vec<String>,
    /// Feature -> emitters that use it but convert without it (approximated or dropped).
    pub features: BTreeMap<String, usize>,
}

impl ParticleReport {
    pub fn merge(&mut self, other: &ParticleReport) {
        self.emitters += other.emitters;
        self.converted += other.converted;
        self.skipped.extend(other.skipped.iter().cloned());
        for (k, v) in &other.features {
            *self.features.entry(k.clone()).or_default() += v;
        }
    }
}

pub fn parse_psfx(bytes: &[u8]) -> Result<Value, String> {
    if bytes.starts_with(b"BETH") {
        let objects = materials_native::bsrefl_tree::decode(bytes).map_err(|e| e.to_string())?;
        return objects.into_iter().find(|(class, _)| class == "Particles::SystemDefinition").map(|(_, v)| v).ok_or_else(|| "no Particles::SystemDefinition".into());
    }
    let json: Value = serde_json::from_slice(bytes).map_err(|e| format!("not a reflection stream or JSON: {e}"))?;
    Ok(materials_native::bsrefl_tree::from_json_form(&json))
}

pub fn psfx_paths(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) if s.to_ascii_lowercase().ends_with(".psfx") => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| psfx_paths(x, out)),
        Value::Object(o) => o.values().for_each(|x| psfx_paths(x, out)),
        _ => {}
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Emitter {
    pub name: String,
    pub material: String,
    pub world_space: bool,
    pub position: [f32; 3],
    pub start: f32,
    pub end: f32,
    pub spawn_rate: f32,
    pub burst: Option<u32>,
    pub max_particles: u32,
    pub shape: Shape,
    pub samples: Vec<Track>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Shape {
    Box,
    Sphere,
    Cylinder,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Sample {
    pub t: f32,
    pub scale: f32,
    pub color: [f32; 4],
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub angle: f32,
    pub tile: f32,
}

/// One sample particle: its samples every [`DT`] and whether it died (vs. the time cap).
#[derive(Debug, Clone, Default)]
pub(crate) struct Track {
    pub samples: Vec<Sample>,
    pub died: bool,
}

fn variable_names(emitter: &Value) -> HashMap<String, u32> {
    fn walk(v: &Value, out: &mut HashMap<String, u32>) {
        match v {
            Value::Object(o) => {
                if let (Some(name), Some(uid)) = (o.get("ValueName").and_then(Value::as_str), o.get("UID").and_then(uid_of)) {
                    if !name.is_empty() {
                        out.entry(name.to_string()).or_insert(uid);
                    }
                }
                o.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut names = HashMap::new();
    walk(&emitter["Definition"]["Stacks"], &mut names);
    for p in items(&emitter["PublishedVariableA"]) {
        if let Some(uid) = p.get("UID").and_then(uid_of) {
            names.entry(text(&p["Name"]).to_string()).or_insert(uid);
        }
    }
    for pair in items(&emitter["CompiledBindings"]) {
        if let (Some(name), Some(uid)) = (pair[0].as_str(), uid_of(&pair[1]["VariableUID"])) {
            names.entry(name.to_string()).or_insert(uid);
        }
    }
    names
}

fn published(v: &Value) -> Option<Reg> {
    let inner = v.get("Value").unwrap_or(v);
    match inner {
        Value::Object(o) if o.contains_key("x") => Some(vector(["x", "y", "z", "w"].map(|k| inner.get(k).map_or(0.0, num)))),
        Value::Object(o) if o.contains_key("Value") => published(inner),
        Value::Number(_) | Value::Bool(_) | Value::String(_) => Some(scalar(num(inner))),
        _ => None,
    }
}

pub fn variable_value(v: &Value) -> Option<[f32; 4]> {
    published(v).map(|r| [r[0], r[1], r[2], r[3]])
}

/// The emitter's compiled stacks, each operation paired with its definition intrinsic by UID.
fn compile_stacks(emitter: &Value, names: &HashMap<String, u32>, features: &mut BTreeSet<String>) -> [Vec<Op>; 4] {
    let mut defs: HashMap<u32, (String, Vec<&Value>)> = HashMap::new();
    for stack in emitter["Definition"]["Stacks"].as_object().into_iter().flat_map(|o| o.values()) {
        for op in items(stack) {
            let Some(uid) = uid_of(&op["UID"]["Value"]) else { continue };
            let intrinsics: Vec<&Value> = match op.get("Intrinsic") {
                Some(i) => vec![i],
                None => items(&op["Intrinsics"]).collect(),
            };
            defs.insert(uid, (text(&op["DisplayName"]).to_string(), intrinsics));
        }
    }
    let stacks = &emitter["MinimalInfo"]["MinimalStacks"];
    ["SpawnOperationsA", "InitOperationsA", "SimulationOperationsA", "KillOperationsA"].map(|key| {
        let mut seen: HashMap<u32, usize> = HashMap::new();
        let mut ops = Vec::new();
        let mut previous_name = String::new();
        for op in items(&stacks[key]) {
            let kind = text(&op["Type"]);
            let uid = uid_of(&op["UID"]["Value"]).unwrap_or(u32::MAX);
            let nth = seen.entry(uid).or_default();
            let def = defs.get(&uid);
            let name = def.map_or(String::new(), |d| d.0.clone());
            let intrinsic = def.and_then(|d| d.1.get(*nth).copied().filter(|i| text(&i["Type"]) == kind).or_else(|| d.1.iter().copied().find(|i| text(&i["Type"]) == kind)));
            *nth += 1;
            // The editor compiles an expression into `<name>_GenertdVal_<n>` operations ahead of it.
            let compiled_expression = kind == "Expression" && previous_name.starts_with(&format!("{name}_GenertdVal"));
            previous_name = name;
            if compiled_expression {
                continue;
            }
            if let Some(feature) = vm::approximation(kind) {
                features.insert(feature.to_string());
            }
            match intrinsic.and_then(|i| Op::compile(i, names)) {
                Some(op) => ops.push(op),
                None => {
                    features.insert(format!("op {kind}"));
                }
            }
        }
        ops
    })
}

fn emitter_shape(emitter: &Value) -> Shape {
    let mut shape = Shape::Box;
    let mut visit = |v: &Value| {
        if let Some(t) = v.get("Type").and_then(Value::as_str) {
            match t {
                "PointInCylinder" => shape = Shape::Cylinder,
                "PointInOrOnShape" => {
                    shape = match text(&v["upParameterSet"]["ShapeType"]["Constant"]) {
                        "Box" | "Cube" => Shape::Box,
                        "Cylinder" | "Disc" | "Circle" | "Ring" => Shape::Cylinder,
                        _ => Shape::Sphere,
                    }
                }
                _ => {}
            }
        }
    };
    fn walk(v: &Value, f: &mut dyn FnMut(&Value)) {
        match v {
            Value::Object(o) => {
                f(v);
                o.values().for_each(|x| walk(x, f));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, f)),
            _ => {}
        }
    }
    walk(&emitter["Definition"]["Stacks"]["InitDefinitionA"], &mut visit);
    shape
}

struct Pass {
    spawn_rate: f32,
    samples: Vec<Track>,
    stretched: bool,
    feats: BTreeSet<&'static str>,
}

impl Pass {
    fn visible(&self) -> bool {
        self.spawn_rate > 0.0 && self.samples.iter().flat_map(|t| &t.samples).any(|s| s.color[3] > 0.0 && s.scale != 0.0)
    }
}

fn run_pass(emitter: &Value, stacks: &[Vec<Op>; 4], names: &HashMap<String, u32>, variables: &HashMap<String, [f32; 4]>, parent_velocity: [f32; 3]) -> Pass {
    let [spawn, init, sim, kill] = stacks;
    let info = &emitter["MinimalInfo"];
    let uid = |n: &str| names.get(n).copied();
    let mut base = Regs::new(1024);
    let gravity = vec3(&info["Gravity"]);
    for (n, v) in [
        ("FrameTime", scalar(DT)),
        ("EmitterScale", scalar(1.0)),
        ("EmitterSize", scalar(1.0)),
        ("EmitterParentSize", scalar(1.0)),
        ("EmitterRotation", IDENTITY),
        ("EmitterParentRotation", IDENTITY),
        ("EmitterGravity", vector([gravity[0], gravity[1], gravity[2], 0.0])),
        ("EmitterParentVelocity", vector([parent_velocity[0], parent_velocity[1], parent_velocity[2], 0.0])),
        ("SpawnRate", scalar(num(&info["SpawnRate"]))),
        ("Color", vector([1.0; 4])),
        ("Scale", scalar(1.0)),
        ("ScaleXYZ", vector([1.0, 1.0, 1.0, 0.0])),
    ] {
        if let Some(u) = uid(n) {
            base.put(u, v);
        }
    }
    for p in items(&emitter["PublishedVariableA"]) {
        if let (Some(u), Some(v)) = (p.get("UID").and_then(uid_of), published(&p["Value"])) {
            base.put(u, v);
        }
    }
    for (n, v) in variables {
        if let Some(u) = uid(n) {
            base.put(u, vector(*v));
        }
    }
    let mut feats: BTreeSet<&'static str> = BTreeSet::new();
    let mut rng = Rng::new(0x5EED);
    vm::run(spawn, &mut base, &mut rng, &mut feats);
    let spawn_rate = uid("SpawnRate").and_then(|u| base.get(u)).map_or(num(&info["SpawnRate"]), |r| r[0]).max(0.0);

    let reg = |regs: &Regs, n: &str| uid(n).and_then(|u| regs.get(u)).copied();
    let kill_uid = uid("KillFlag");
    let mut samples = Vec::new();
    let mut stretched = false;
    for i in 0..SAMPLE_PARTICLES {
        let mut regs = base.clone();
        let mut rng = Rng::new(i + 1);
        for n in ["ParticleIndex", "ParticleUID", "Index", "MyCount"] {
            if let Some(u) = uid(n) {
                regs.put(u, scalar(i as f32));
            }
        }
        if let Some(u) = uid("Rand") {
            regs.put(u, scalar(rng.next_u32() as f32));
        }
        vm::run(init, &mut regs, &mut rng, &mut feats);
        stretched |= reg(&regs, "VelocityOrientStretch").is_some_and(|r| r[0] != 0.0);
        let mut track = Track::default();
        let steps = (MAX_PARTICLE_SECONDS / DT) as usize;
        for step in 0..steps {
            vm::run(sim, &mut regs, &mut rng, &mut feats);
            let pos = reg(&regs, "RenderedPosition").or_else(|| reg(&regs, "Position")).unwrap_or([0.0; 12]);
            let vel = reg(&regs, "Velocity").unwrap_or([0.0; 12]);
            let scale = reg(&regs, "Scale").map(|r| r[0]).or_else(|| reg(&regs, "ScaleXYZ").map(|r| (r[0] + r[1]) * 0.5)).unwrap_or(1.0);
            let color = reg(&regs, "Color").map_or([1.0; 4], |r| [r[0], r[1], r[2], r[3]]);
            track.samples.push(Sample {
                t: step as f32 * DT,
                scale,
                color,
                pos: [pos[0], pos[1], pos[2]],
                vel: [vel[0], vel[1], vel[2]],
                angle: reg(&regs, "UpAngle").map_or(0.0, |r| r[0]),
                tile: reg(&regs, "TileIndex").map_or(0.0, |r| r[0]),
            });
            vm::run(kill, &mut regs, &mut rng, &mut feats);
            if kill_uid.and_then(|u| regs.get(u)).is_some_and(|r| r[0] != 0.0) {
                track.died = true;
                break;
            }
        }
        samples.push(track);
    }
    Pass { spawn_rate, samples, stretched, feats }
}

pub(crate) fn simulate(emitter: &Value, variables: &HashMap<String, [f32; 4]>, features: &mut BTreeSet<String>) -> Result<Emitter, String> {
    let name = text(&emitter["DisplayName"]).to_string();
    let info = &emitter["MinimalInfo"];
    if info.is_null() {
        return Err("no compiled program (MinimalInfo)".into());
    }
    if emitter.get("Active").is_some_and(|a| !flag(a)) {
        return Err("inactive".into());
    }
    let particle_type = text(&info["ParticleType"]);
    match particle_type {
        "Sprite" | "" => {}
        "Ribbon" => {
            features.insert("ribbon particles (as sprites)".into());
        }
        other => return Err(format!("{other} particles")),
    }
    let names = variable_names(emitter);
    let stacks = compile_stacks(emitter, &names, features);
    let mut pass = run_pass(emitter, &stacks, &names, variables, [0.0; 3]);
    // Vehicle dust and boost trails scale spawn rate and alpha by the parent's speed; FO4 has no such
    // input, so a parent-driven emitter that shows nothing at rest is sampled moving.
    let parent_driven = names.contains_key("EmitterParentVelocity");
    if parent_driven && !pass.visible() {
        pass = run_pass(emitter, &stacks, &names, variables, PARENT_SAMPLE_VELOCITY);
        features.insert("parent-speed driven (sampled moving)".into());
    }
    let Pass { mut spawn_rate, samples, stretched, feats } = pass;
    features.extend(feats.into_iter().map(String::from));
    if stretched {
        features.insert("velocity-stretched sprites".into());
    }
    if samples.iter().any(|t| !t.died) && !flag(&info["InfiniteLifetimeParticles"]) {
        features.insert("particles never die".into());
    }
    if spawn_rate <= 0.0 {
        spawn_rate = num(&info["SpawnRate"]).max(0.0);
        if spawn_rate > 0.0 {
            features.insert("spawn rate from game input (authored rate used)".into());
        }
    }

    let used_max = num(&info["UsedMaxParticles"]).max(num(&info["MaxParticles"])).max(1.0) as u32;
    let immediate = text(&info["SpawnDelayType"]) == "Immediate";
    let burst = immediate.then(|| used_max.min(spawn_rate.max(1.0).round() as u32).max(1));
    let alignment = text(&info["ParticleAlignment"]);
    if !matches!(alignment, "View" | "") {
        features.insert(format!("{alignment}-aligned sprites"));
    }
    let position = vec3(&info["Position"]);
    Ok(Emitter {
        name,
        material: text(&info["Material"]["Name"]).to_string(),
        // A local system that subtracts its parent's motion (`EmitterParentVelocity`) leaves its
        // particles behind in the world, which is FO4's world space.
        world_space: text(&info["Simulation"]) != "Local" || parent_driven,
        position,
        start: num(&emitter["StartTime"]),
        end: num(&emitter["EndTime"]),
        spawn_rate,
        burst,
        max_particles: used_max,
        shape: emitter_shape(emitter),
        samples,
    })
}

pub(crate) fn fitted_systems(part: &ParticlePart<'_>, report: &mut ParticleReport) -> Result<(f32, bool, Vec<fit::Fitted>), String> {
    let system = parse_psfx(part.psfx)?;
    let duration = num(&system["Duration"]);
    let looping = flag(&system["Looping"]);
    let mut out = Vec::new();
    for emitter in items(&system["EmitterA"]) {
        report.emitters += 1;
        let mut features = BTreeSet::new();
        match simulate(emitter, &part.variables, &mut features) {
            Ok(e) => match fit::fit(&e) {
                Ok(f) => {
                    report.converted += 1;
                    out.push(f);
                }
                Err(reason) => report.skipped.push(format!("{} / {}: {reason}", part.path, e.name)),
            },
            Err(reason) => report.skipped.push(format!("{} / {}: {reason}", part.path, text(&emitter["DisplayName"]))),
        }
        for f in features {
            *report.features.entry(f).or_default() += 1;
        }
    }
    let duration = if duration > 0.0 && duration < 1.0e6 { duration } else { out.iter().map(|f| f.end).fold(0.0, f32::max).max(1.0) };
    Ok((duration, looping, out))
}

#[cfg(test)]
mod tests;
