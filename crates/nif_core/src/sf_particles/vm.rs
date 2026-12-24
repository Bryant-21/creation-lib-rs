//! The Starfield particle program interpreter. An emitter's `MinimalInfo.MinimalStacks` is its compiled program (spawn / init /
//! simulation / kill), each operation an intrinsic over registers keyed by UID; the matching `Definition.Stacks` operation
//! (same UID; a group operation repeats its UID once per intrinsic) names the parameter fields, constants and registers it
//! reads and writes. Running it on sample particles gives the lifetimes, sizes, colours and motion the FO4 modifiers are
//! fitted to (`fit.rs`).
//! Registers hold up to a 3x4 matrix: a scalar in lane 0, a vector or colour in lanes 0..4.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

use super::expr::Expr;
use super::json::{num, text, uid as uid_of};

pub(super) type Reg = [f32; 12];

pub(super) const IDENTITY: Reg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];

pub(super) fn scalar(v: f32) -> Reg {
    let mut r = [0.0; 12];
    r[0] = v;
    r
}

pub(super) fn vector(v: [f32; 4]) -> Reg {
    let mut r = [0.0; 12];
    r[..4].copy_from_slice(&v);
    r
}

#[derive(Clone, Debug)]
pub(super) enum Param {
    Reg { uid: u32, default: Reg },
    Const(Reg),
    Text(String),
}

#[derive(Clone, Debug)]
pub(super) struct Curve {
    controls: Vec<(f32, f32)>,
    cubic: bool,
    repeat: bool,
}

impl Curve {
    pub(super) fn from_json(v: &Value) -> Option<Self> {
        let mut controls: Vec<(f32, f32)> = v.get("Controls")?.as_array()?.iter().map(|c| (num(&c["Input"]), num(&c["Value"]))).collect();
        if controls.is_empty() {
            return None;
        }
        controls.sort_by(|a, b| a.0.total_cmp(&b.0));
        Some(Curve { controls, cubic: text(&v["Type"]) == "CubicSpline", repeat: matches!(text(&v["Edge"]), "Repeat" | "Wrap" | "Loop") })
    }

    pub(super) fn eval(&self, x: f32) -> f32 {
        let c = &self.controls;
        let (lo, hi) = (c[0].0, c[c.len() - 1].0);
        let x = if self.repeat && hi > lo { lo + (x - lo).rem_euclid(hi - lo) } else { x.clamp(lo, hi) };
        let i = c.partition_point(|p| p.0 <= x);
        if i == 0 {
            return c[0].1;
        }
        if i >= c.len() {
            return c[c.len() - 1].1;
        }
        let (a, b) = (c[i - 1], c[i]);
        let span = b.0 - a.0;
        if span <= f32::EPSILON {
            return b.1;
        }
        let t = (x - a.0) / span;
        if !self.cubic {
            return a.1 + (b.1 - a.1) * t;
        }
        // Catmull-Rom through the control values, end tangents mirrored.
        let p0 = if i >= 2 { c[i - 2].1 } else { a.1 };
        let p3 = c.get(i + 1).map_or(b.1, |p| p.1);
        let (t2, t3) = (t * t, t * t * t);
        0.5 * (2.0 * a.1 + (b.1 - p0) * t + (2.0 * p0 - 5.0 * a.1 + 4.0 * b.1 - p3) * t2 + (3.0 * a.1 - p0 - 3.0 * b.1 + p3) * t3)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Op {
    pub(super) kind: String,
    ins: Vec<Param>,
    outs: Vec<Option<u32>>,
    curves: Vec<Curve>,
    values: Vec<f32>,
    expr: Option<Expr>,
}

fn signature(kind: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    const R: &[&str] = &["Result"];
    const A: &[&str] = &["A"];
    const AB: &[&str] = &["A", "B"];
    const ABC: &[&str] = &["A", "B", "C"];
    const MINMAX: &[&str] = &["Minimum", "Maximum"];
    Some(match kind {
        "FloatSet" | "FloatAbs" | "FloatFloor" | "Sin" | "Cos" | "ACos" | "Clamp01" | "FloatRandomNegOneOrOne" | "UintSet" | "BoolSet"
        | "NoOpDeclareBool" | "VectorSet" | "VectorNormalize" | "VectorSetX" | "VectorSetY" | "VectorSetZ" | "EulerAnglesToRotationMatrix"
        | "VectorToScaleMatrix" | "ColorAsUintSetAlphaf" => (A, R),
        "FloatRandomMinMax" | "UintRandomMinMax" | "VectorRandomMinMax" => (MINMAX, R),
        "FloatFloatAdd" | "FloatFloatSub" | "FloatFloatMul" | "FloatFloatDiv" | "FloatMod" | "FloatExponent" | "Min" | "Max" | "FloatSmallerOrEqual"
        | "FloatSmaller" | "FloatGreaterOrEqual" | "UintUintAdd" | "UintUintSub" | "UintUintMul" | "UintUintMod" | "UintEqual" | "UintSmallerOrEqual"
        | "VectorDistance" | "VectorVectorAdd" | "VectorVectorSub" | "CrossProduct" | "Double3Double3SubAsFloat" | "AngleAxisToRotationMatrix" => (AB, R),
        "FloatLerp" | "FloatMinMax" | "SmoothStep" | "VectorScaleAdd" | "VectorSetFrom3Floats" | "Vector3Lerp" => (ABC, R),
        "Remap" | "FloatCubicLerp" | "Vector3CubicLerp" => (&["A", "B", "C", "D", "E"], R),
        "FloatQuadraticLerp" => (&["A", "B", "C", "D"], R),
        "FiniteRandomVariable" | "PointOnSkeleton" => (&[], R),
        "FloatToUint" | "ColorCurve" => (&["Input"], R),
        "Curve" => (&["Input", "AssignmentType"], R),
        "ColorAlphaCurves" => (&["ColorInput", "AlphaInput"], R),
        "LODCurvedPropertyFloat" => (&["BaseValue"], R),
        "ConditionalJump" => (&["Condition", "OnTrue", "OnFalse"], R),
        "Jump" => (&["TargetOperationIndex"], R),
        "KillParticle" => (&[], &["KillFlag"]),
        "ConditionalKillParticle" => (&["KillCondition"], &["KillFlag"]),
        "VectorFloatScale" => (&["Vector", "Float"], R),
        "FloatVectorScale" => (&["Float", "Vector"], R),
        "VectorLength" | "VectorGetX" | "VectorGetY" | "VectorGetZ" => (&["Vector"], R),
        "ScaledVectorGivenTwoPoints" => (&["From", "To", "Scale", "NormalizeBeforeScaling"], R),
        "MatrixVectorMul" => (&["Transform", "VectorToTransform"], R),
        "DirectionToRotation3D" => (&["Direction"], R),
        "ColorPicker" | "ColorAsUintSet" => (&["Color"], R),
        "ColorAsUintRandomMinMax" => (&["ColorMin", "ColorMax"], R),
        "ColorColorAdd" | "ColorColorMul" => (&["ColorA", "ColorB"], R),
        "ColorColorBlend" => (&["ColorA", "ColorB", "BlendFactor"], R),
        "ColorScale" => (&["Color", "ScaleFactor"], R),
        "ColorSetFrom4Floats" => (&["Red", "Green", "Blue", "Alpha"], R),
        "PointInOrOnShape" => (
            &["ShapeType", "EmissionType", "Origin", "Offset", "Rotation", "Scale", "ShellWidth", "LateralDegreeBounds", "LongitudeDegreeBounds"],
            &["PointResult", "NormalResult", "TangentResult"],
        ),
        "PointInCylinder" => (&["BottomCenter", "MinAngle", "MaxAngle", "MinRadius", "MaxRadius", "MinHeight", "MaxHeight"], R),
        "PointInMesh" => (&["Offset", "Scale"], &["Result", "SurfaceNormalResult"]),
        "RandomNoiseSet" | "RandomNoise3Set" => (&["AddNegativeRange"], R),
        "ApplyForcesToVelocity" => (&["ParticleVelocity", "AppliedForces", "FrameTime", "EmitterGravity"], &[]),
        "ApplyVelocityToPosition" | "ApplyWorldVelocityToPosition" => {
            (&["ParticleRenderedVelocity", "ParticleVelocity", "FrameTime", "ParticleRenderedPosition", "ParticlePosition"], &[])
        }
        "TransformVelocityToWorld" => (&["ParticleVelocity", "ParticleRenderedVelocity"], &[]),
        "TransformStretchVectorToWorld" => (&["ParticleStretchVector", "ParticleRenderedStretchVector"], &[]),
        "TransformPositionToEmitterSpaceFloat3Float3" => (&["ParticlePosition"], &["OutputPosition"]),
        "TransformRelativePositionFloat3Float3" => (&["ParticlePosition", "ParticleRenderedPosition"], &[]),
        "TransformPositionToParentSpaceFloat3Float3" | "TransformPositionToPositionInWorldEmitterSpaceFloat3Float3" => (&["InputPosition"], &["OutputPosition"]),
        "UpdateForces" => (&["ParticleForce"], &[]),
        "ApplyAngularVelocity" => (&["AngularVelocity", "FrameTime", "Rotation"], &[]),
        "Expression" => (&["Expression"], R),
        "NoOpSimulateParticlesMarker" | "CustomHandling" | "UpdateChildParticleBindings" | "CopyGeometryRotToPhysicsQuat" | "CopyPhysicsQuatToGeometryRot"
        | "BroadcastCollisionEvent" | "TransformRelativePositionToInWorldPositionFloat3Float3" | "TransformPositionToParentSpaceDouble3Double3" => (&[], &[]),
        _ => return None,
    })
}

/// Intrinsics the interpreter runs as no-ops or approximations, by the FO4 feature they would need.
pub(super) fn approximation(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "SpawnParticles" | "UpdateChildParticleBindings" => "child particle systems",
        "PointOnSkeleton" => "skeleton emitter",
        "PointInMesh" => "mesh emitter",
        "CyclingVolume" => "camera-cycling volume",
        "ConformToHeightmap" | "ConformToHeightmapSim" => "terrain conform",
        "OrbitAroundPoint" => "orbit motion",
        "RandomNoiseSet" | "RandomNoise3Set" => "noise",
        "BroadcastCollisionEvent" | "ConditionalKillParticle" => "collision",
        "DirectionToRotation3D" | "ApplyAngularVelocity" | "CopyGeometryRotToPhysicsQuat" | "CopyPhysicsQuatToGeometryRot" => "3D rotation",
        _ => return None,
    })
}

fn reg_from_constant(field: &Value) -> Param {
    let c = &field["Constant"];
    match c {
        Value::Object(o) if o.contains_key("Row0") => {
            let mut r = [0.0; 12];
            for (i, row) in ["Row0", "Row1", "Row2"].iter().enumerate() {
                for (j, k) in ["x", "y", "z", "w"].iter().enumerate() {
                    r[i * 4 + j] = num(&c[*row][*k]);
                }
            }
            Param::Const(r)
        }
        Value::Object(_) => Param::Const(vector(["x", "y", "z", "w"].map(|k| c.get(k).map_or(0.0, num)))),
        Value::String(s) => match s.parse::<f32>() {
            Ok(v) => Param::Const(scalar(v)),
            Err(_) if s == "true" || s == "false" => Param::Const(scalar(f32::from(s == "true"))),
            Err(_) => Param::Text(s.clone()),
        },
        Value::Bool(b) => Param::Const(scalar(f32::from(*b))),
        other => Param::Const(scalar(num(other))),
    }
}

fn param(field: &Value) -> Param {
    let named = !text(&field["ValueName"]).is_empty();
    let uid = field.get("UID").and_then(uid_of);
    match (named, uid, reg_from_constant(field)) {
        (true, Some(uid), Param::Const(default)) => Param::Reg { uid, default },
        (true, Some(uid), _) => Param::Reg { uid, default: [0.0; 12] },
        (_, _, constant) => constant,
    }
}

impl Op {
    /// `None` for an intrinsic the interpreter has no implementation for.
    pub(super) fn compile(intrinsic: &Value, names: &HashMap<String, u32>) -> Option<Op> {
        let kind = text(&intrinsic["Type"]).to_string();
        let set = &intrinsic["upParameterSet"];
        let (ins, outs) = signature(&kind)?;
        let mut op = Op {
            kind: kind.clone(),
            ins: ins.iter().map(|f| set.get(*f).map_or(Param::Const([0.0; 12]), param)).collect(),
            outs: outs.iter().map(|f| set.get(*f).and_then(|o| o.get("UID")).and_then(uid_of)).collect(),
            curves: Vec::new(),
            values: Vec::new(),
            expr: None,
        };
        match kind.as_str() {
            "Curve" => op.curves.extend(Curve::from_json(&set["Curve"])),
            "ColorCurve" | "ColorAlphaCurves" => {
                for ch in ["RedChannel", "GreenChannel", "BlueChannel", "AlphaChannel"] {
                    op.curves.push(Curve::from_json(&set["ColorCurve"][ch]).unwrap_or(Curve { controls: vec![(0.0, 1.0)], cubic: false, repeat: false }));
                }
                if kind == "ColorAlphaCurves" {
                    op.curves.extend(Curve::from_json(&set["AlphaCurve"]));
                }
            }
            "FiniteRandomVariable" => op.values = set["DistributionValues"].as_array().into_iter().flatten().map(|v| num(&v["x"])).collect(),
            "Expression" => op.expr = Some(Expr::parse(text(&set["Expression"]["Constant"]), names).ok()?),
            _ => {}
        }
        Some(op)
    }
}

pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub(super) fn next_u32(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }
    pub(super) fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }
}

#[derive(Clone)]
pub(super) struct Regs {
    vals: Vec<Reg>,
    set: Vec<bool>,
}

impl Regs {
    pub(super) fn new(size: usize) -> Self {
        Regs { vals: vec![[0.0; 12]; size], set: vec![false; size] }
    }
    pub(super) fn get(&self, uid: u32) -> Option<&Reg> {
        let i = uid as usize;
        (i < self.vals.len() && self.set[i]).then(|| &self.vals[i])
    }
    pub(super) fn put(&mut self, uid: u32, v: Reg) {
        let i = uid as usize;
        if i >= self.vals.len() {
            self.vals.resize(i + 1, [0.0; 12]);
            self.set.resize(i + 1, false);
        }
        self.vals[i] = v;
        self.set[i] = true;
    }
    fn read(&self, p: &Param) -> Reg {
        match p {
            Param::Reg { uid, default } => self.get(*uid).copied().unwrap_or(*default),
            Param::Const(v) => *v,
            Param::Text(_) => [0.0; 12],
        }
    }
}

fn vec3(v: [f32; 3]) -> Reg {
    vector([v[0], v[1], v[2], 0.0])
}
fn v3(r: &Reg) -> [f32; 3] {
    [r[0], r[1], r[2]]
}
fn len3(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn shape_point(shape: &str, emission: &str, shell: f32, lateral: [f32; 2], longitude: [f32; 2], rng: &mut Rng) -> ([f32; 3], [f32; 3]) {
    let surface = emission.eq_ignore_ascii_case("Surface") || emission.eq_ignore_ascii_case("Shell");
    let radius = |rng: &mut Rng| {
        if surface {
            1.0
        } else if shell > 0.0 {
            lerp((1.0 - shell).max(0.0), 1.0, rng.unit())
        } else {
            rng.unit().cbrt()
        }
    };
    match shape {
        "Box" | "Cube" => {
            let p = [0, 1, 2].map(|_| rng.unit() * 2.0 - 1.0);
            (p, [0.0, 0.0, 1.0])
        }
        "Cylinder" | "Disc" | "Circle" | "Ring" => {
            let a = lerp(lateral[0], lateral[1], rng.unit()).to_radians();
            let r = if surface { 1.0 } else { rng.unit().sqrt() };
            let z = if shape == "Cylinder" { rng.unit() * 2.0 - 1.0 } else { 0.0 };
            ([a.cos() * r, a.sin() * r, z], [a.cos(), a.sin(), 0.0])
        }
        _ => {
            let a = lerp(lateral[0], lateral[1], rng.unit()).to_radians();
            let (c0, c1) = (longitude[0].to_radians().cos(), longitude[1].to_radians().cos());
            let cz = lerp(c0, c1, rng.unit());
            let sz = (1.0 - cz * cz).max(0.0).sqrt();
            let n = [a.cos() * sz, a.sin() * sz, cz];
            let r = radius(rng);
            (n.map(|c| c * r), n)
        }
    }
}

/// Runs `ops` on one register file; a skipped count from a jump moves past that many operations.
/// Unknown-at-runtime situations add to `features`.
pub(super) fn run(ops: &[Op], regs: &mut Regs, rng: &mut Rng, features: &mut BTreeSet<&'static str>) {
    let mut ip = 0;
    while ip < ops.len() {
        let skip = step(&ops[ip], regs, rng, features);
        ip += 1 + skip;
    }
}

fn step(op: &Op, regs: &mut Regs, rng: &mut Rng, features: &mut BTreeSet<&'static str>) -> usize {
    let i = |k: usize| regs.read(&op.ins[k]);
    let f = |k: usize| regs.read(&op.ins[k])[0];
    let txt = |k: usize| match &op.ins[k] {
        Param::Text(s) => s.as_str(),
        _ => "",
    };
    let out_uid = |k: usize| op.outs.get(k).copied().flatten();
    let in_uid = |k: usize| match op.ins[k] {
        Param::Reg { uid, .. } => Some(uid),
        _ => None,
    };
    let mut result: Option<Reg> = None;
    match op.kind.as_str() {
        "FloatSet" | "UintSet" | "BoolSet" | "NoOpDeclareBool" | "VectorSet" | "ColorPicker" | "ColorAsUintSet" | "LODCurvedPropertyFloat" => {
            result = Some(i(0))
        }
        "Double3Double3SubAsFloat" | "VectorVectorSub" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([a[0] - b[0], a[1] - b[1], a[2] - b[2], 0.0]));
        }
        "FloatRandomMinMax" => result = Some(scalar(lerp(f(0), f(1), rng.unit()))),
        "UintRandomMinMax" => {
            let (lo, hi) = (f(0).max(0.0) as u32, f(1).max(0.0) as u32);
            result = Some(scalar((lo + if hi > lo { rng.next_u32() % (hi - lo) } else { 0 }) as f32));
        }
        "VectorRandomMinMax" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([0, 1, 2, 3].map(|k| lerp(a[k], b[k], rng.unit()))));
        }
        "FloatFloatAdd" | "UintUintAdd" => result = Some(scalar(f(0) + f(1))),
        "FloatFloatSub" => result = Some(scalar(f(0) - f(1))),
        "UintUintSub" => result = Some(scalar((f(0) - f(1)).max(0.0))),
        "FloatFloatMul" | "UintUintMul" => result = Some(scalar(f(0) * f(1))),
        "FloatFloatDiv" => result = Some(scalar(if f(1) != 0.0 { f(0) / f(1) } else { 0.0 })),
        "FloatMod" | "UintUintMod" => result = Some(scalar(if f(1) != 0.0 { f(0).rem_euclid(f(1)) } else { 0.0 })),
        "FloatExponent" => result = Some(scalar(f(0).powf(f(1)))),
        "Min" => result = Some(scalar(f(0).min(f(1)))),
        "Max" => result = Some(scalar(f(0).max(f(1)))),
        "FloatSmallerOrEqual" | "UintSmallerOrEqual" => result = Some(scalar(f32::from(f(0) <= f(1)))),
        "FloatSmaller" => result = Some(scalar(f32::from(f(0) < f(1)))),
        "FloatGreaterOrEqual" => result = Some(scalar(f32::from(f(0) >= f(1)))),
        "UintEqual" => result = Some(scalar(f32::from(f(0) == f(1)))),
        "FloatAbs" => result = Some(scalar(f(0).abs())),
        "FloatFloor" => result = Some(scalar(f(0).floor())),
        "Sin" => result = Some(scalar(f(0).sin())),
        "Cos" => result = Some(scalar(f(0).cos())),
        "ACos" => result = Some(scalar(f(0).clamp(-1.0, 1.0).acos())),
        "Clamp01" => result = Some(scalar(f(0).clamp(0.0, 1.0))),
        "FloatRandomNegOneOrOne" => result = Some(scalar(if rng.next_u32() & 1 == 0 { -1.0 } else { 1.0 })),
        "FloatLerp" => result = Some(scalar(lerp(f(0), f(1), f(2)))),
        "FloatMinMax" => result = Some(scalar(f(0).max(f(1)).min(f(2)))),
        "SmoothStep" => {
            let t = if f(2) != f(1) { ((f(0) - f(1)) / (f(2) - f(1))).clamp(0.0, 1.0) } else { 0.0 };
            result = Some(scalar(t * t * (3.0 - 2.0 * t)));
        }
        "Remap" => {
            let t = if f(2) != f(1) { (f(0) - f(1)) / (f(2) - f(1)) } else { 0.0 };
            result = Some(scalar(lerp(f(3), f(4), t)));
        }
        "FloatQuadraticLerp" => {
            let t = f(3);
            result = Some(scalar(lerp(lerp(f(0), f(1), t), lerp(f(1), f(2), t), t)));
        }
        "FloatCubicLerp" => {
            let t = f(4);
            let (a, b, c, d) = (f(0), f(1), f(2), f(3));
            let u = 1.0 - t;
            result = Some(scalar(u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d));
        }
        "Vector3CubicLerp" => {
            let t = f(4);
            let (a, b, c, d) = (i(0), i(1), i(2), i(3));
            let u = 1.0 - t;
            result = Some(vector([0, 1, 2, 3].map(|k| u * u * u * a[k] + 3.0 * u * u * t * b[k] + 3.0 * u * t * t * c[k] + t * t * t * d[k])));
        }
        "FiniteRandomVariable" => {
            result = Some(scalar(if op.values.is_empty() { 0.0 } else { op.values[rng.next_u32() as usize % op.values.len()] }));
        }
        "FloatToUint" => result = Some(scalar(f(0).max(0.0).floor())),
        "Curve" => {
            let y = op.curves.first().map_or(0.0, |c| c.eval(f(0)));
            let current = out_uid(0).and_then(|u| regs.get(u)).map_or(1.0, |r| r[0]);
            result = Some(scalar(match txt(1) {
                "Multiply" | "Mul" => current * y,
                "Add" => current + y,
                _ => y,
            }));
        }
        "ColorCurve" => {
            let x = f(0);
            result = Some(vector([0, 1, 2, 3].map(|k| op.curves[k].eval(x))));
        }
        "ColorAlphaCurves" => {
            let (x, a) = (f(0), f(1));
            let alpha = op.curves.get(4).map_or_else(|| op.curves[3].eval(a), |c| c.eval(a));
            result = Some(vector([op.curves[0].eval(x), op.curves[1].eval(x), op.curves[2].eval(x), alpha]));
        }
        "ConditionalJump" => {
            let skip = (if f(0) != 0.0 { f(1) } else { f(2) }).max(0.0) as usize;
            if let Some(u) = out_uid(0) {
                regs.put(u, scalar(0.0));
            }
            return skip;
        }
        "Jump" => return f(0).max(0.0) as usize,
        "KillParticle" => result = Some(scalar(1.0)),
        "ConditionalKillParticle" => result = Some(scalar(f(0))),
        "VectorNormalize" => {
            let v = v3(&i(0));
            let l = len3(v);
            result = Some(vector(if l > 0.0 { [v[0] / l, v[1] / l, v[2] / l, 0.0] } else { [0.0; 4] }));
        }
        "VectorScaleAdd" => {
            let (a, b, c) = (i(0), f(1), i(2));
            result = Some(vector([a[0] * b + c[0], a[1] * b + c[1], a[2] * b + c[2], 0.0]));
        }
        "VectorFloatScale" | "FloatVectorScale" => {
            let (v, s) = if op.kind == "VectorFloatScale" { (i(0), f(1)) } else { (i(1), f(0)) };
            result = Some(vector([v[0] * s, v[1] * s, v[2] * s, v[3] * s]));
        }
        "VectorLength" => result = Some(scalar(len3(v3(&i(0))))),
        "VectorGetX" => result = Some(scalar(i(0)[0])),
        "VectorGetY" => result = Some(scalar(i(0)[1])),
        "VectorGetZ" => result = Some(scalar(i(0)[2])),
        "VectorDistance" => {
            let (a, b) = (i(0), i(1));
            result = Some(scalar(len3([a[0] - b[0], a[1] - b[1], a[2] - b[2]])));
        }
        "VectorVectorAdd" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([a[0] + b[0], a[1] + b[1], a[2] + b[2], 0.0]));
        }
        "CrossProduct" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0], 0.0]));
        }
        "VectorSetX" | "VectorSetY" | "VectorSetZ" => {
            let mut v = out_uid(0).and_then(|u| regs.get(u)).copied().unwrap_or([0.0; 12]);
            v[match op.kind.as_str() {
                "VectorSetX" => 0,
                "VectorSetY" => 1,
                _ => 2,
            }] = f(0);
            result = Some(v);
        }
        "VectorSetFrom3Floats" => result = Some(vector([f(0), f(1), f(2), 0.0])),
        "Vector3Lerp" => {
            let (a, b, t) = (i(0), i(1), f(2));
            result = Some(vector([0, 1, 2, 3].map(|k| lerp(a[k], b[k], t))));
        }
        "ScaledVectorGivenTwoPoints" => {
            let (a, b) = (i(0), i(1));
            let mut d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            if f(3) != 0.0 {
                let l = len3(d);
                if l > 0.0 {
                    d = d.map(|c| c / l);
                }
            }
            result = Some(vector([d[0] * f(2), d[1] * f(2), d[2] * f(2), 0.0]));
        }
        "MatrixVectorMul" => {
            let (m, v) = (i(0), i(1));
            result = Some(vec3([0, 1, 2].map(|r| m[r * 4] * v[0] + m[r * 4 + 1] * v[1] + m[r * 4 + 2] * v[2])));
        }
        "EulerAnglesToRotationMatrix" => {
            let a = i(0);
            let (x, y, z) = (a[0].to_radians(), a[1].to_radians(), a[2].to_radians());
            let (sx, cx, sy, cy, sz, cz) = (x.sin(), x.cos(), y.sin(), y.cos(), z.sin(), z.cos());
            result = Some([
                cy * cz, -cy * sz, sy, 0.0, //
                sx * sy * cz + cx * sz, -sx * sy * sz + cx * cz, -sx * cy, 0.0, //
                -cx * sy * cz + sx * sz, cx * sy * sz + sx * cz, cx * cy, 0.0,
            ]);
        }
        "AngleAxisToRotationMatrix" => {
            let (angle, axis) = (f(0).to_radians(), v3(&i(1)));
            let l = len3(axis);
            let [x, y, z] = if l > 0.0 { axis.map(|c| c / l) } else { [0.0, 0.0, 1.0] };
            let (s, c) = angle.sin_cos();
            let t = 1.0 - c;
            result = Some([
                t * x * x + c, t * x * y - s * z, t * x * z + s * y, 0.0, //
                t * x * y + s * z, t * y * y + c, t * y * z - s * x, 0.0, //
                t * x * z - s * y, t * y * z + s * x, t * z * z + c, 0.0,
            ]);
        }
        "VectorToScaleMatrix" => {
            let v = i(0);
            result = Some([v[0], 0.0, 0.0, 0.0, 0.0, v[1], 0.0, 0.0, 0.0, 0.0, v[2], 0.0]);
        }
        "DirectionToRotation3D" => {}
        "ColorAsUintRandomMinMax" => {
            let (a, b, t) = (i(0), i(1), rng.unit());
            result = Some(vector([0, 1, 2, 3].map(|k| lerp(a[k], b[k], t))));
        }
        "ColorAsUintSetAlphaf" => {
            let mut c = out_uid(0).and_then(|u| regs.get(u)).copied().unwrap_or(vector([1.0; 4]));
            c[3] = f(0);
            result = Some(c);
        }
        "ColorColorAdd" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([0, 1, 2, 3].map(|k| a[k] + b[k])));
        }
        "ColorColorMul" => {
            let (a, b) = (i(0), i(1));
            result = Some(vector([0, 1, 2, 3].map(|k| a[k] * b[k])));
        }
        "ColorColorBlend" => {
            let (a, b, t) = (i(0), i(1), f(2));
            result = Some(vector([0, 1, 2, 3].map(|k| lerp(a[k], b[k], t))));
        }
        "ColorScale" => {
            let (c, s) = (i(0), f(1));
            result = Some(vector([c[0] * s, c[1] * s, c[2] * s, c[3]]));
        }
        "ColorSetFrom4Floats" => result = Some(vector([f(0), f(1), f(2), f(3)])),
        "PointInOrOnShape" => {
            let (origin, offset, scale) = (i(2), i(3), i(5));
            let (lat, lon) = (i(7), i(8));
            let lat = if lat[0] == 0.0 && lat[1] == 0.0 { [0.0, 360.0] } else { [lat[0], lat[1]] };
            let lon = if lon[0] == 0.0 && lon[1] == 0.0 { [0.0, 180.0] } else { [lon[0], lon[1]] };
            let (p, n) = shape_point(txt(0), txt(1), f(6), lat, lon, rng);
            let p = [0, 1, 2].map(|k| origin[k] + offset[k] + p[k] * scale[k]);
            if let Some(u) = out_uid(1) {
                regs.put(u, vector([n[0], n[1], n[2], 0.0]));
            }
            result = Some(vector([p[0], p[1], p[2], 0.0]));
        }
        "PointInCylinder" => {
            let c = i(0);
            let a = lerp(f(1), f(2), rng.unit()).to_radians();
            let r = lerp(f(3), f(4), rng.unit().sqrt());
            let h = lerp(f(5), f(6), rng.unit());
            result = Some(vector([c[0] + a.cos() * r, c[1] + a.sin() * r, c[2] + h, 0.0]));
        }
        "PointOnSkeleton" | "PointInMesh" => {
            features.insert(approximation(&op.kind).unwrap());
            let offset = if op.kind == "PointInMesh" { i(0) } else { [0.0; 12] };
            result = Some(vector([offset[0], offset[1], offset[2], 0.0]));
        }
        "RandomNoiseSet" | "RandomNoise3Set" => {
            features.insert("noise");
            let signed = f(0) != 0.0;
            let mut n = || if signed { rng.unit() * 2.0 - 1.0 } else { rng.unit() };
            result = Some(vector([n(), n(), n(), 0.0]));
        }
        "ApplyForcesToVelocity" => {
            let (v, force, frame, gravity) = (i(0), i(1), f(2), i(3));
            if let Some(u) = in_uid(0) {
                regs.put(u, vec3([0, 1, 2].map(|k| v[k] + (force[k] + gravity[k]) * frame)));
            }
        }
        "ApplyVelocityToPosition" | "ApplyWorldVelocityToPosition" => {
            let (v, frame, p) = (i(1), f(2), i(4));
            let moved = vector([p[0] + v[0] * frame, p[1] + v[1] * frame, p[2] + v[2] * frame, 0.0]);
            for (k, value) in [(4, moved), (3, moved), (0, v)] {
                if let Some(u) = in_uid(k) {
                    regs.put(u, value);
                }
            }
        }
        "TransformVelocityToWorld" | "TransformStretchVectorToWorld" | "TransformRelativePositionFloat3Float3" => {
            if let Some(u) = in_uid(1) {
                regs.put(u, i(0));
            }
        }
        "TransformPositionToEmitterSpaceFloat3Float3" | "TransformPositionToParentSpaceFloat3Float3" | "TransformPositionToPositionInWorldEmitterSpaceFloat3Float3" => {
            result = Some(i(0))
        }
        "UpdateForces" => {
            if let Some(u) = in_uid(0) {
                regs.put(u, [0.0; 12]);
            }
        }
        "ApplyAngularVelocity" => {
            let (w, frame, r) = (i(0), f(1), i(2));
            if let Some(u) = in_uid(2) {
                regs.put(u, vector([r[0] + w[0] * frame, r[1] + w[1] * frame, r[2] + w[2] * frame, 0.0]));
            }
        }
        "Expression" => {
            if let Some(e) = &op.expr {
                result = Some(scalar(e.eval(regs)));
            }
        }
        _ => {}
    }
    if let (Some(r), Some(u)) = (result, out_uid(0)) {
        regs.put(u, r);
    }
    0
}
