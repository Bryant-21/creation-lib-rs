use std::path::{Path, PathBuf};

const OFFICIAL_PLUGIN_ALLOWLISTS: &[(&str, &[&str])] = &[
    (
        "oblivion",
        &[
            "Oblivion.esm",
            "DLCShiveringIsles.esp",
            "Knights.esp",
            "DLCBattlehornCastle.esp",
            "DLCFrostcrag.esp",
            "DLCHorseArmor.esp",
            "DLCMehrunesRazor.esp",
            "DLCOrrery.esp",
            "DLCSpellTomes.esp",
            "DLCThievesDen.esp",
            "DLCVileLair.esp",
        ],
    ),
    (
        "fo4",
        &[
            "Fallout4.esm",
            "DLCCoast.esm",
            "DLCNukaWorld.esm",
            "DLCRobot.esm",
            "DLCworkshop01.esm",
            "DLCworkshop02.esm",
            "DLCworkshop03.esm",
        ],
    ),
    (
        "fo3",
        &["Fallout3.esm", "Anchorage.esm", "ThePitt.esm", "BrokenSteel.esm", "PointLookout.esm", "Zeta.esm"],
    ),
    (
        "fnv",
        &[
            "FalloutNV.esm",
            "CaravanPack.esm",
            "ClassicPack.esm",
            "DeadMoney.esm",
            "GunRunnersArsenal.esm",
            "HonestHearts.esm",
            "LonesomeRoad.esm",
            "MercenaryPack.esm",
            "OldWorldBlues.esm",
            "TribalPack.esm",
        ],
    ),
    (
        "skyrimse",
        &["Skyrim.esm", "Update.esm", "Dawnguard.esm", "HearthFires.esm", "Dragonborn.esm", "_ResourcePack.esl"],
    ),
    ("fo76", &["SeventySix.esm", "NW.esm"]),
    (
        "starfield",
        &[
            "Starfield.esm",
            "OldMars.esm",
            "BlueprintShips-Starfield.esm",
            "SFBGS003.esm",
            "SFBGS004.esm",
            "SFBGS006.esm",
            "SFBGS007.esm",
            "SFBGS008.esm",
            "SFBGS00D.esm",
            "SFBGS047.esm",
        ],
    ),
];

pub fn official_allowlist(game: &str) -> Vec<String> {
    let key = game.trim().to_lowercase();
    let canonical = if key == "tes4" { "oblivion" } else { key.as_str() };
    OFFICIAL_PLUGIN_ALLOWLISTS
        .iter()
        .find(|(name, _)| *name == canonical)
        .map_or_else(Vec::new, |(_, names)| names.iter().map(|name| name.to_string()).collect())
}

pub fn iter_official_plugin_paths(game: &str, data_dir: &Path) -> Vec<PathBuf> {
    official_allowlist(game)
        .into_iter()
        .map(|name| data_dir.join(name))
        .filter(|path| source_vfs::exists(&path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlists_match_baseline_golden() {
        let Ok(parity) = std::env::var("MK_PARITY_DIR") else {
            eprintln!("MK_PARITY_DIR not set; skipping");
            return;
        };
        let path = Path::new(&parity).join("c13/schema/consumers.json");
        let golden: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(path).unwrap()).unwrap();
        for (game, names) in golden["get_official_allowlist"].as_object().unwrap() {
            let expected: Vec<String> =
                names.as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect();
            assert_eq!(official_allowlist(game), expected, "game {game:?}");
        }
    }
}
