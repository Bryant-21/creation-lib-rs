//! `StageId`: every stage of the regen graph. `label()` is the name events, logs, timing rows and taps use.

macro_rules! stage_ids {
    ($($variant:ident => $label:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum StageId {
            $($variant,)*
            AssetPhase(&'static str),
        }

        impl StageId {
            /// Every fixed stage (not the per-phase [`StageId::AssetPhase`]s).
            pub const ALL: &'static [StageId] = &[$(StageId::$variant,)*];

            pub fn label(self) -> &'static str {
                match self {
                    $(StageId::$variant => $label,)*
                    StageId::AssetPhase(phase) => phase,
                }
            }
        }
    };
}

stage_ids! {
    RecordTrack => "Record Track",
    AssetTrack => "Asset Track",
    JoinTracks => "Join Tracks",
    FinalizePluginRecords => "Finalize Plugin Records",
    BuildPrecombines => "Build Precombines",
    GeneratePrevis => "Generate Previs",
    WriteEsm => "Write ESM",
    ConvertLegacyPipBoy => "Convert Legacy Pip-Boy",
    ConvertLegacyWeaponMods => "Convert Legacy Weapon Mods",
    NameLegacyAddonSkins => "Name Legacy Armor Skins",
    GenerateFirstPersonArms => "Generate First-Person Arms",
    FinalizePipBoyMap => "Finalize Pip-Boy Map",
    RestoreMissingUiSources => "Restore Missing UI Sources",
    CopyVaultBoySwfs => "Copy VaultBoy SWFs",
    ConvertPerkVaultBoys => "Convert Perk Vault Boys",
    ConvertLegendaryPerkUi => "Convert Legendary Perk UI",
    ConvertRegularPerkUi => "Convert Regular Perk UI",
    ConvertDailyOpsUi => "Convert Daily Ops UI",
    ConvertMissionMapUi => "Convert Mission Map UI",
    ConvertCampBuildUi => "Convert CAMP Build UI",
    PrepareCampWallpapers => "Prepare CAMP Wallpapers",
    PrepareCampSnapping => "Prepare CAMP Snapping",
    PrepareCampScrapping => "Prepare CAMP Scrapping",
    ConvertPhotoModeUi => "Convert Photo Mode UI",
    ConvertMenuPresentation => "Convert FO76 Menu Presentation",
    ConvertMenuMedia => "Convert Title Screen Media",
    ConvertFishingUi => "Convert Fishing UI",
    ConvertBarterUi => "Convert Barter UI",
    GenerateItemIcons => "Generate Item Icons",
    UpgradeFo4Materials => "Upgrade FO4 Materials",
    RepairFaceHeads => "Repair Face Heads",
    ConvertChallenges => "Convert Challenges",
    ConvertExpeditionResults => "Convert Expedition Results",
    ConvertRaidRewards => "Convert Raid Rewards",
    ConvertReputationPresentation => "Convert Reputation Presentation",
    BuildPetRuntimeCatalog => "Build Pet Runtime Catalog",
    BuildPlayerGhoulRules => "Build Player Ghoul Rules",
    ConvertRespawnMap => "Convert Respawn Map",
    ConvertInfestations => "Convert Infestations",
    BuildPipBoyQuestCategories => "Build Pip-Boy Quest Categories",
    ConvertCasinoUi => "Convert Casino UI",
    CopyHolotapeGames => "Copy Holotape Games",
    ConvertCombatPerks => "Convert Combat Perks",
    ConvertEmotes => "Convert Emotes",
    EmitRealtimeVatsCatalog => "Emit Real-time VATS Catalog",
    RemoveLegacyTalesCatalogs => "Remove Legacy Tales Catalogs",
    GenerateAnimText => "Generate AnimTextData",
    GeneratePipBoy2000AnimText => "Generate Pip-Boy 2000 AnimTextData",
    EmitAnimationBridgeCatalog => "Emit Animation Bridge Catalog",
    EmitBattleMusicCatalog => "Emit Battle Music Catalog",
    EmitCloudsCatalog => "Emit Clouds Catalog",
    EmitPrecipitationMaterials => "Emit Precipitation Materials",
    EmitWaterRecx => "Emit F4FS Water Optics",
    GenerateLod => "Generate LOD",
    CollisionValidation => "Collision Validation",
    PackBa2 => "Pack BA2",
    BakeLighting => "Bake Lighting",
    BakeWorld => "Bake World",
    WriteLodl => "Write LODL",
}

impl std::fmt::Display for StageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}
