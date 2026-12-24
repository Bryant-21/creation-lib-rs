//! A small hand-built v22 BGSM for tests that need a valid material but no game data.

use crate::base::BaseHeader;
use crate::bgsm::{BGSM_SIGNATURE, BgsmData, write};

pub fn synthetic_bgsm() -> BgsmData {
    BgsmData {
        header: BaseHeader {
            signature: BGSM_SIGNATURE,
            version: 22,
            tile_u: true,
            tile_v: true,
            u_scale: 1.0,
            v_scale: 1.0,
            alpha: 1.0,
            alpha_blend_mode1: 6,
            alpha_blend_mode2: 7,
            alpha_test_ref: 128,
            zbuffer_write: true,
            zbuffer_test: true,
            depth_bias: Some(false),
            mask_writes: Some(63),
            ..Default::default()
        },
        DiffuseTexture: "textures\\synthetic\\solid_d.dds".to_owned(),
        NormalTexture: "textures\\synthetic\\solid_n.dds".to_owned(),
        SmoothSpecTexture: "textures\\synthetic\\solid_s.dds".to_owned(),
        SpecularEnabled: true,
        SpecularColor: [1.0, 1.0, 1.0],
        SpecularMult: 1.0,
        Smoothness: 0.5,
        FresnelPower: 5.0,
        WetnessControlSpecScale: 1.0,
        WetnessControlSpecPowerScale: 1.0,
        WetnessControlFresnelPower: 1.0,
        WetnessControlMetalness: 0.5,
        EmittanceMult: 1.0,
        ReceiveShadows: true,
        CastShadows: true,
        HairTintColor: [0.5, 0.5, 0.5],
        GrayscaleToPaletteScale: 1.0,
        ..Default::default()
    }
}

pub fn synthetic_bgsm_bytes() -> Vec<u8> {
    write(&synthetic_bgsm())
}
