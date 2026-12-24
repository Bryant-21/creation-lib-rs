//! BSXFlags bit definitions shared by the Max bridge and the NIF editor.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BsxFlagDef {
    pub bit: u32,
    pub label: &'static str,
    pub description: &'static str,
}

impl BsxFlagDef {
    pub const fn mask(&self) -> u32 {
        1 << self.bit
    }
}

pub const BSX_FLAG_DEFS: [BsxFlagDef; 14] = [
    BsxFlagDef { bit: 0, label: "Animated", description: "Enable havok / bAnimated" },
    BsxFlagDef { bit: 1, label: "Havok", description: "Enable collision / bHavok" },
    BsxFlagDef { bit: 2, label: "Ragdoll", description: "Skeleton nif / bRagdoll" },
    BsxFlagDef { bit: 3, label: "Complex", description: "Enable animation / bComplex" },
    BsxFlagDef { bit: 4, label: "Addon", description: "FlameNodes present / bAddon" },
    BsxFlagDef { bit: 5, label: "Editor Marker", description: "EditorMarkers present / bEditorMarker" },
    BsxFlagDef { bit: 6, label: "Dynamic", description: "bDynamic" },
    BsxFlagDef { bit: 7, label: "Articulated", description: "bArticulated" },
    BsxFlagDef { bit: 8, label: "Needs Transform Updates", description: "bIKTarget / needsTransformUpdates" },
    BsxFlagDef { bit: 9, label: "External Emit", description: "bExternalEmit" },
    BsxFlagDef { bit: 10, label: "Magic Shader Particles", description: "bMagicShaderParticles" },
    BsxFlagDef { bit: 11, label: "Lights", description: "bLights" },
    BsxFlagDef { bit: 12, label: "Breakable", description: "bBreakable" },
    BsxFlagDef {
        bit: 13,
        label: "Searched Breakable",
        description: "bSearchedBreakable (runtime-only in some games)",
    },
];

pub const fn bsx_flag_mask(bit: u32) -> u32 {
    1 << bit
}

pub fn bsx_flags_to_bits(flags: u32) -> Vec<u32> {
    BSX_FLAG_DEFS
        .iter()
        .filter(|flag| flags & flag.mask() != 0)
        .map(|flag| flag.bit)
        .collect()
}
