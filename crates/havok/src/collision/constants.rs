/// Entry key used by `hknpShape::getMassPropertiesEntry()`. LE bytes `0x00 0xF1`.
pub const REFCOUNTED_PROPS_KEY_MASS_PROPS: u16 = 0xF100;

/// Bethesda-extension key `hknpShape` uses to find the per-shape BSMaterial table. A mismatched key makes the lookup
/// return null, and the broadphase derefs it during workshop sphere casts. LE bytes `0x01 0xF6`.
pub const REFCOUNTED_PROPS_KEY_BS_MATERIAL: u16 = 0xF601;
