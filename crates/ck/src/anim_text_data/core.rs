//! AnimTextData `SubgraphIdentifier` generation (CK-free).
//!
//! FO4's `Data\Meshes\AnimTextData\` cache is normally produced by
//! `CreationKit.exe -GenerateAnimInfo`; FO76 source has none. This module reproduces the
//! filename ids the engine computes at runtime so generated bucket files are found.
//!
//! # Recipe
//!
//! Each bucket file is `"<id>.txt"`, where `id` is a u64 `SubgraphIdentifier` the engine
//! formats with `%llu` and opens directly (no directory enumeration). It is built by
//! `BSSubBehaviorUtils::CreateID`:
//!
//! ```text
//! id_u64 = crc32(name) | (crc32(JoinAnimationPaths(sapt_chain, '|')) << 32)
//! ```
//!
//! - `name` = the core behavior `.hkx` path, lowercased → low 32 bits. Name-only
//!   buckets (`AnimEventInfo`, `ClipGeneratorData`) use just this with high word 0.
//! - `sapt_chain` = the subgraph's `SAPT` chain from the RACE record, `[self, parent, ...]`.
//!   A lone path is hashed verbatim; an inherited chain is lowercased, self-first, and
//!   joined with `'|'` → high 32 bits.
//!
//! `BSCRC32` is standard reflected CRC32 (poly `0xEDB88320`, init 0, no final XOR), the
//! same as `bsarchive`'s `crc32`; kept local to avoid a cross-crate private-fn dependency.

const CRC32_LUT: [u32; 256] = build_lut();

const fn build_lut() -> [u32; 256] {
    let mut lut = [0u32; 256];
    let mut n = 0usize;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        lut[n] = c;
        n += 1;
    }
    lut
}

/// `BSCRC32::GenerateCRC` with `seed = 0` over raw bytes (caller controls case).
fn bs_crc32(s: &str) -> u32 {
    let mut crc: u32 = 0;
    for &b in s.as_bytes() {
        crc = (crc >> 8) ^ CRC32_LUT[((crc ^ b as u32) & 0xFF) as usize];
    }
    crc
}

/// Name-only id (32-bit, high word 0): `AnimEventInfo` / `ClipGeneratorData`.
pub fn name_id(behavior_path: &str) -> u32 {
    bs_crc32(&behavior_path.to_ascii_lowercase())
}

fn sapt_chain_crc(sapt_chain: &[&str]) -> u32 {
    match sapt_chain {
        [] => 0,
        [only] => bs_crc32(only),
        chain => {
            let joined = chain
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join("|");
            bs_crc32(&joined)
        }
    }
}

/// Full 64-bit `SubgraphIdentifier` for the asset buckets (`AnimationFileData` /
/// `AnimationOffsets` / `AnimationSpeedInfo` / `AnimationStanceData` / `DynamicIdleData`).
/// `sapt_chain` is self first, then inherited parents.
pub fn subgraph_id(core_behavior_path: &str, sapt_chain: &[&str]) -> u64 {
    let low = bs_crc32(&core_behavior_path.to_ascii_lowercase()) as u64;
    let high = sapt_chain_crc(sapt_chain) as u64;
    low | (high << 32)
}

pub fn name_filename(behavior_path: &str) -> String {
    format!("{}.txt", name_id(behavior_path))
}

pub fn subgraph_filename(core_behavior_path: &str, sapt_chain: &[&str]) -> String {
    format!("{}.txt", subgraph_id(core_behavior_path, sapt_chain))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ground truth: CK-generated AnimTextData for the Snallygaster fan mod. These filenames are what
    // the engine opens.
    const CORE: &str = r"Actors\Snallygaster\Behaviors\SnallygasterCoreBehavior.hkx";
    const ROOT: &str = r"Actors\Snallygaster\Behaviors\SnallygasterRootBehavior.hkx";
    const BASE: &str = r"Actors\Snallygaster\Animations";

    #[test]
    fn ids_and_filenames_match_ck() {
        assert_eq!(name_id(ROOT), 133025100);
        assert_eq!(name_id(CORE), 4152054059);
        assert_eq!(name_id(CORE), name_id(&CORE.to_uppercase()));
        assert_eq!(name_filename(ROOT), "133025100.txt");
        assert_eq!(subgraph_id(CORE, &[BASE]), 16837539554263781675);
        assert_eq!(subgraph_filename(CORE, &[BASE]), "16837539554263781675.txt");
        assert_eq!(
            subgraph_id(CORE, &[&format!(r"{BASE}\Injured\RightLeg"), BASE]),
            3419542945344999723
        );
        assert_eq!(
            subgraph_id(CORE, &[&format!(r"{BASE}\Injured\LeftLeg"), BASE]),
            9947826212300345643
        );
        // This subgraph's SAPT is authored lowercase in the ESP.
        assert_eq!(
            subgraph_id(CORE, &[&format!(r"{BASE}\injured\boothlegs"), BASE]),
            3632382008203366699
        );
    }
}
