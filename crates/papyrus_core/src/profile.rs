//! Per-game feature gates for the Papyrus compiler. Every game-specific semantic decision routes through
//! `GameProfile`, with no scattered `game == Fo4` checks outside this module.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Game {
    SkyrimSe,
    Fo4,
    Starfield,
}

/// Feature-gate table for one target game.
#[derive(Debug, Clone, Copy)]
pub struct GameProfile {
    pub game_id: u16,
    pub major_version: u8,
    pub minor_version: u8,
    pub allow_structs: bool,
    pub allow_groups: bool,
    pub allow_guards: bool,
    /// Whether a script with no `Extends` implicitly extends `ScriptObject`.
    pub script_object_root: bool,
    /// Whether a bare inherited `Auto` property reads/writes the ancestor's `::Name_var` directly, as PapyrusCompiler
    /// does. FO4 keeps PROPGET/PROPSET on self, which converted parents need at runtime.
    pub inherited_auto_property_vars: bool,
    /// Reject `SelfOnly` calls on other objects and new events in non-native scripts, as
    /// PapyrusCompiler does. Off for FO4: FO76 conversion patches keep FO76-only events.
    pub stock_event_and_self_only_checks: bool,
}

impl GameProfile {
    pub fn for_game(game: Game) -> Self {
        match game {
            Game::SkyrimSe => Self {
                game_id: 1,
                major_version: 3,
                minor_version: 9,
                allow_structs: false,
                allow_groups: false,
                allow_guards: false,
                script_object_root: false,
                inherited_auto_property_vars: false,
                stock_event_and_self_only_checks: false,
            },
            Game::Fo4 => Self {
                game_id: 2,
                // PapyrusCompiler 2.8.0.4 stamps FO4 .pex headers as version 3.9.
                major_version: 3,
                minor_version: 9,
                allow_structs: true,
                allow_groups: true,
                allow_guards: false,
                script_object_root: true,
                inherited_auto_property_vars: false,
                stock_event_and_self_only_checks: false,
            },
            Game::Starfield => Self {
                game_id: 4,
                major_version: 3,
                minor_version: 12,
                allow_structs: true,
                allow_groups: true,
                allow_guards: true,
                script_object_root: true,
                inherited_auto_property_vars: true,
                stock_event_and_self_only_checks: true,
            },
        }
    }
}
