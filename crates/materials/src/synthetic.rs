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

/// A `materialsbeta.cdb` of one-layer materials: `(path, [(texture slot, texture)])`.
pub fn synthetic_cdb(materials: &[(&str, &[(u32, &str)])]) -> Vec<u8> {
    use crate::bsrefl::chunk_type::{BETH, CLAS, LIST, OBJT, STRT, TYPE};
    const STRING: u32 = 0xFFFF_FF02;
    const UINT32: u32 = 0xFFFF_FF0D;
    /// Stands for the `BSComponentDB2::ID` class, which the type table names by its string.
    const ID: u32 = 0;
    const CLASSES: [(&str, &str, u32); 6] = [
        ("BSComponentDB2::ID", "Value", UINT32),
        ("BSComponentDB::CTName", "Name", STRING),
        ("BSMaterial::LayerID", "ID", ID),
        ("BSMaterial::MaterialID", "ID", ID),
        ("BSMaterial::TextureSetID", "ID", ID),
        ("BSMaterial::MRTextureFile", "FileName", STRING),
    ];
    let words = |words: &[u32]| words.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<u8>>();
    let text = |text: &str| [&(text.len() as u16).to_le_bytes()[..], text.as_bytes()].concat();
    let mut strings = Vec::new();
    let mut string = |value: &str| {
        let at = strings.len() as u32;
        strings.extend(value.as_bytes());
        strings.push(0);
        at
    };

    let mut chunks = vec![(TYPE, words(&[CLASSES.len() as u32]))];
    let mut class_at = std::collections::HashMap::new();
    for (class, field, kind) in CLASSES {
        let at = string(class);
        class_at.insert(class, at);
        let kind = if kind == ID { class_at["BSComponentDB2::ID"] } else { kind };
        // Version 0; no flags, one field; the field at offset 0.
        chunks.push((CLAS, words(&[at, 0, 1 << 16, string(field), kind, 0])));
    }
    let (mut objects, mut components) = (Vec::new(), Vec::new());
    for (index, (path, textures)) in materials.iter().enumerate() {
        let [root, layer, material, set] = [1, 2, 3, 4].map(|n| index as u32 * 4 + n);
        let file = crate::cdb::resource_id_from_path(path);
        for (id, [file, ext, dir]) in [(root, [file.file, file.ext, file.dir]), (layer, [0; 3]), (material, [0; 3]), (set, [0; 3])] {
            objects.extend(words(&[file, ext, dir, id, 0]));
            objects.push(1);
        }
        let name = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".mat");
        components.push((root, 0, "BSComponentDB::CTName", text(name)));
        components.push((root, 0, "BSMaterial::LayerID", words(&[layer])));
        components.push((layer, 0, "BSMaterial::MaterialID", words(&[material])));
        components.push((material, 0, "BSMaterial::TextureSetID", words(&[set])));
        components.extend(textures.iter().map(|&(slot, texture)| (set, slot, "BSMaterial::MRTextureFile", text(texture))));
    }
    let object_info = [string("BSComponentDB2::DBFileIndex::ObjectInfo"), materials.len() as u32 * 4];
    chunks.push((LIST, [words(&object_info), objects].concat()));
    let component_info = [string("BSComponentDB2::DBFileIndex::ComponentInfo"), components.len() as u32];
    chunks.push((LIST, [words(&component_info), components.iter().flat_map(|(id, slot, ..)| words(&[*id, *slot])).collect()].concat()));
    chunks.extend(components.into_iter().map(|(_, _, class, body)| (OBJT, [words(&[class_at[class]]), body].concat())));

    let mut out = words(&[BETH, 8, 4, chunks.len() as u32 + 2, STRT, strings.len() as u32]);
    out.extend(strings);
    for (kind, body) in chunks {
        out.extend(words(&[kind, body.len() as u32]));
        out.extend(body);
    }
    out
}
