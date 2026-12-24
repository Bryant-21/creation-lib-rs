use crate::error::EspResult;
use crate::schema_meta::get_schema;

const RECORD_TYPE_SIGNATURE_ALIASES: &[(&str, &str)] = &[
    ("AcousticSpaces", "ASPC"),
    ("Actions", "AACT"),
    ("Activators", "ACTI"),
    ("ActorValueInformation", "AVIF"),
    ("AddonNodes", "ADDN"),
    ("AimModels", "AMDL"),
    ("AnimatedObjects", "ANIO"),
    ("AnimationSoundTagSets", "STAG"),
    ("Ammo", "AMMO"),
    ("Ammunitions", "AMMO"),
    ("ArmorAddons", "ARMA"),
    ("Armors", "ARMO"),
    ("ArtObjects", "ARTO"),
    ("AssociationTypes", "ASTP"),
    ("AttractionRules", "AORU"),
    ("AudioCategorySnapshots", "SCSN"),
    ("AudioEffectChains", "AECH"),
    ("BendableSplines", "BNDS"),
    ("Bodies", "BPTD"),
    ("BodyParts", "BPTD"),
    ("Books", "BOOK"),
    ("CameraPaths", "CPTH"),
    ("CameraShots", "CAMS"),
    ("Classes", "CLAS"),
    ("Climates", "CLMT"),
    ("CollisionLayers", "COLL"),
    ("Colors", "CLFM"),
    ("CombatStyles", "CSTY"),
    ("Components", "CMPO"),
    ("ConstructibleObjects", "COBJ"),
    ("Containers", "CONT"),
    ("Creatures", "NPC_"),
    ("DamageTypes", "DMGT"),
    ("Debris", "DEBR"),
    ("DefaultObjectManagers", "DFOB"),
    ("DefaultObjects", "DOBJ"),
    ("DialogViews", "DLVW"),
    ("Doors", "DOOR"),
    ("EffectShaders", "EFSH"),
    ("EncounterZones", "ECZN"),
    ("EquipTypes", "EQUP"),
    ("Explosions", "EXPL"),
    ("Eyes", "EYES"),
    ("Factions", "FACT"),
    ("Florae", "FLOR"),
    ("FootstepSets", "FSTS"),
    ("Footsteps", "FSTP"),
    ("FormLists", "FLST"),
    ("Furniture", "FURN"),
    ("GameSettings", "GMST"),
    ("Globals", "GLOB"),
    ("GodRays", "GDRY"),
    ("Grasses", "GRAS"),
    ("Hairs", "HAIR"),
    ("Hazards", "HAZD"),
    ("HeadParts", "HDPT"),
    ("Holotapes", "NOTE"),
    ("IdleAnimations", "IDLE"),
    ("IdleMarkers", "IDLM"),
    ("ImageSpaceAdapters", "IMAD"),
    ("ImageSpaces", "IMGS"),
    ("ImpactDataSets", "IPDS"),
    ("Impacts", "IPCT"),
    ("Ingestibles", "ALCH"),
    ("Ingredients", "INGR"),
    ("InstanceNamingRules", "INNR"),
    ("Keys", "KEYM"),
    ("Keywords", "KYWD"),
    ("LandscapeTextures", "LTEX"),
    ("Layers", "LAYR"),
    ("LensFlares", "LENS"),
    ("LeveledCreatures", "LVLN"),
    ("LeveledItems", "LVLI"),
    ("LeveledNpcs", "LVLN"),
    ("Lights", "LIGH"),
    ("LightingTemplates", "LGTM"),
    ("LoadScreens", "LSCR"),
    ("LocationReferenceTypes", "LCRT"),
    ("Locations", "LCTN"),
    ("MagicEffects", "MGEF"),
    ("MaterialObjects", "MATO"),
    ("MaterialSwaps", "MSWP"),
    ("MaterialTypes", "MATT"),
    ("Messages", "MESG"),
    ("MiscItems", "MISC"),
    ("MovableStatics", "MSTT"),
    ("MoveableStatics", "MSTT"),
    ("MovementTypes", "MOVT"),
    ("MusicTracks", "MUST"),
    ("MusicTypes", "MUSC"),
    ("NavigationMeshInfoMaps", "NAVI"),
    ("NavigationMeshObstacleManagers", "NOCM"),
    ("Notes", "NOTE"),
    ("Npcs", "NPC_"),
    ("ObjectEffects", "ENCH"),
    ("ObjectModifications", "OMOD"),
    ("ObjectVisibilityManagers", "OVIS"),
    ("Outfits", "OTFT"),
    ("Packages", "PACK"),
    ("PackIns", "PKIN"),
    ("Perks", "PERK"),
    ("Projectiles", "PROJ"),
    ("Quests", "QUST"),
    ("Races", "RACE"),
    ("ReferenceGroups", "RFGP"),
    ("Regions", "REGN"),
    ("Relationships", "RELA"),
    ("ReverbParameters", "REVB"),
    ("SceneCollections", "SCCO"),
    ("ShaderParticleGeometries", "SPGD"),
    ("SoundCategories", "SNCT"),
    ("SoundDescriptors", "SNDR"),
    ("SoundKeywordMappings", "KSSM"),
    ("SoundMarkers", "SNDR"),
    ("SoundOutputModels", "SOPM"),
    ("Sounds", "SOUN"),
    ("Spells", "SPEL"),
    ("StaticCollections", "SCOL"),
    ("Statics", "STAT"),
    ("StoryManagerBranchNodes", "SMBN"),
    ("StoryManagerEventNodes", "SMEN"),
    ("StoryManagerQuestNodes", "SMQN"),
    ("TalkingActivators", "TACT"),
    ("Terminals", "TERM"),
    ("TextureSets", "TXST"),
    ("Transforms", "TRNS"),
    ("Trees", "TREE"),
    ("VisualEffects", "RFCT"),
    ("VoiceTypes", "VTYP"),
    ("Waters", "WATR"),
    ("Weather", "WTHR"),
    ("Weapons", "WEAP"),
    ("Worldspaces", "WRLD"),
    ("Zooms", "ZOOM"),
];

fn signature_for(record_type: &str) -> &str {
    RECORD_TYPE_SIGNATURE_ALIASES
        .iter()
        .find(|(name, _)| *name == record_type)
        .map_or(record_type, |(_, signature)| signature)
}

/// Infallible in practice; `Result` is kept to match the signature other consumers compile against.
pub fn record_type_signature(record_type: &str) -> EspResult<String> {
    Ok(signature_for(record_type).to_string())
}

pub fn record_type_display_label(record_type: &str, game: Option<&str>) -> String {
    let signature = signature_for(record_type);
    let label = game
        .filter(|game| !game.is_empty())
        .and_then(|game| get_schema(game).ok())
        .and_then(|schema| schema.record(&signature.to_uppercase()).and_then(|spec| spec.display_label.clone()))
        .filter(|label| !label.is_empty());
    label.unwrap_or_else(|| if signature == record_type { record_type.to_string() } else { signature.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_aliases_match_baseline_golden() {
        let Ok(parity) = std::env::var("MK_PARITY_DIR") else {
            eprintln!("MK_PARITY_DIR not set; skipping");
            return;
        };
        let path = std::path::Path::new(&parity).join("c13/schema/consumers.json");
        let golden: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(path).unwrap()).unwrap();
        for (input, expected) in golden["record_type_signature"].as_object().unwrap() {
            assert_eq!(record_type_signature(input).unwrap(), expected.as_str().unwrap(), "input {input:?}");
        }
    }

    #[test]
    fn display_label_matches_baseline_golden() {
        let Ok(parity) = std::env::var("MK_PARITY_DIR") else {
            eprintln!("MK_PARITY_DIR not set; skipping");
            return;
        };
        let path = std::path::Path::new(&parity).join("c13/schema/consumers.json");
        let golden: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(path).unwrap()).unwrap();
        for (input, by_game) in golden["record_type_display_label"].as_object().unwrap() {
            for (game, expected) in by_game.as_object().unwrap() {
                let game = if game == "None" { None } else { Some(game.as_str()) };
                assert_eq!(
                    record_type_display_label(input, game),
                    expected.as_str().unwrap(),
                    "input {input:?} game {game:?}"
                );
            }
        }
    }
}
