//! Cloth units: Z-up, gravity in m/s² (Havok's default is (0,0,-9.8f)).
pub const GRAVITY_Z: f32 = -9.81;

/// Game-units-per-metre for FO4 (1 metre ≈ 70 game units in BSXFlags scale).
/// Use only at the scale boundary where bake/runtime needs cm/s² instead of m/s².
pub const GAME_UNITS_PER_METER: f32 = 70.0;
