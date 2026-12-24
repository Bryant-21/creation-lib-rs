//! Writes `crates/conv_rules_starfield/src/fo4_starfield/script_functions.tsv`: what a Starfield Fusion runtime must give
//! converted Fallout 4 scripts. Rows, in order:
//! - every function and event of Fallout 4's engine scripts (vanilla PSC flagged or declaring `Native`, Base + DLC),
//!   the natives and events F4SE adds (FusionPapyrus `docs/f4se_decls.tsv`), and one `<type>` row per FO4 engine type
//!   Starfield lacks; each looked up on Starfield's engine scripts through Starfield's inheritance;
//! - every function of FusionPapyrus's `Fusion:*` scripts, with the C++ binding that implements each native.
//!
//! `RENAMES` and `RULES` below give the impl of everything the diff cannot decide; edit them, then re-run:
//!
//! cargo run -p papyrus_core --release --example fo4_on_starfield_functions -- \
//!     <repo>/extracted/fo4/scripts "<STARFIELD_DIR>/Data/Scripts/Source" <repo>/mods/fusion-papyrus-fo4 \
//!     crates/conv_rules_starfield/src/fo4_starfield/script_functions.tsv
//!
//! The FO4 dir holds PSC under `Source/{Base,DLC0x}` and the vanilla PEX (counted for `fo4_calls`) anywhere below it.
use papyrus_core::ast::{Expr, LiteralValue, Parameter, ScriptNode};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// `Script.Function | Starfield Script.Function | note`: the Starfield function a converted call uses (kind renamed).
const RENAMES: &str = "
EncounterZone.CountActors | Location.CountActors | EncounterZone maps to Location
EncounterZone.GetActors | Location.GetActors | EncounterZone maps to Location
EncounterZone.Reset | Location.Reset | EncounterZone maps to Location
EncounterZone.GetMaxLevel | Location.GetMaxLevel | EncounterZone maps to Location
EncounterZone.GetMinLevel | Location.GetMinLevel | EncounterZone maps to Location
EncounterZone.SetMaxLevel | Location.SetMaxLevel | EncounterZone maps to Location
EncounterZone.SetMinLevel | Location.SetMinLevel | EncounterZone maps to Location
ObjectReference.GetLinkedRefChildren | ObjectReference.GetRefsLinkedToMe | same result with the filter keyword left None
Utility.IsInMenuMode | Utility.IsGameMenuPaused | same doc comment (menu mode)
Utility.WaitMenuMode | Utility.WaitMenuPause | same doc comment (the timer runs during menu mode)
Sound.Play | WwiseEvent.Play | Sound maps to WwiseEvent
Sound.PlayAndWait | WwiseEvent.PlayAndWait | Sound maps to WwiseEvent
Sound.StopInstance | WwiseEvent.StopInstance | Sound maps to WwiseEvent
Terminal.OnMenuItemRun | TerminalMenu.OnTerminalMenuItemRun | the handler moves to the converted TMLM's script and gains akTerminalBase
Actor.IsProtected | ActorBase.IsProtected | on the actor's base: (GetBaseObject() as ActorBase).IsProtected()
";

/// `Script.Function | impl | scope | note`; `*` globs. An exact pattern wins over a glob; identical rows only take exact ones.
/// impl: starfield (the call works as written) | rewrite (the converter changes the call) | papyrus_shim (FO4:Shim Papyrus,
/// no native code) | fusion_native (SFSE native in the Starfield Fusion runtime) | cut (no Starfield system: dropped).
/// `<type>` rows are FO4 engine types Starfield lacks: the converter's type map.
const RULES: &str = "
Sound.<type> | rewrite | audio | Sound maps to WwiseEvent (converted SNDR become Wwise events in generated banks)
SoundCategory.<type> | cut | audio_categories | Wwise buses replace FO4 sound categories; typed values become None
SoundCategorySnapshot.<type> | cut | audio_categories | Wwise states replace FO4 category snapshots; typed values become None
EncounterZone.<type> | rewrite | | EncounterZone maps to Location (Starfield keeps encounter levels and actor counts on Location)
Holotape.<type> | rewrite | holotape | Holotape maps to Form (Starfield has no holotape form type)
OutputModel.<type> | cut | audio_categories | FO4 sound output models; Wwise replaces them, typed values become None
Actor.Follower* | papyrus_shim | companion | FO4 body calls FollowersScript (Fallout4.esm 0x289E4) through GetFormFromFile: port it with the converted quest's id
Actor.*Companion | papyrus_shim | companion | FO4 body calls FollowersScript (Fallout4.esm 0x289E4) through GetFormFromFile: port it with the converted quest's id
Actor.Dismember | cut | dismemberment | Starfield has no dismemberment; the call is dropped
Actor.IsDismembered | cut | dismemberment | Starfield has no dismemberment; False
Actor.GetActorBase | rewrite | | inline FO4's body (GetBaseObject() as ActorBase); not GetLeveledActorBase as plan §1.2 says, which returns the leveled temporary base
Actor.IsInPowerArmor | papyrus_shim | power_armor | FO4 body is HasPerk(Fallout4.esm 0x1F8A9, the power armor perk): port it with the converted perk's id
Actor.SetAnimArchetype* | papyrus_shim | anim_archetype | FO4 body: ChangeAnimArchetype(<FO4:CommonPropertiesScript keyword>); shows only where the behaviour graph knows the FO4 archetype keyword
Actor.SetDogAnimArchetype* | papyrus_shim | anim_archetype | FO4 body: ChangeAnimArchetype(<FO4:CommonPropertiesScript dog keyword>)
Actor.SetEyeTexture | cut | | Starfield eyes are face-gen materials, not a TextureSet
Actor.StartCannibal | cut | perks | Cannibal perk feeding animation; Starfield has no such action (the perk's heal runs in its own script)
ActorBase.IsInvulnerable | fusion_native | | TESNPC ACBS Invulnerable flag
ActorBase.SetInvulnerable | fusion_native | | TESNPC ACBS Invulnerable flag
Debug.SetFootIK | cut | | debug toggle
Game.EnablePipboyHDRMask | cut | pipboy | Pip-Boy screen mask
Game.ForceDisableSSRGodraysDirLight | cut | rendering | FO4 renderer toggles
Game.GetCommonProperties | rewrite | | FO4 body GetFormFromFile(0xA7D73, Fallout4.esm) with the converted quest's id and plugin, cast to FO4:CommonPropertiesScript
Game.InitializeMarkerDistances | cut | |
Game.SetInsideMemoryHUDMode | cut | hud | Memory Den HUD mode
Game.ShowPerkVaultBoyOnHUD | cut | hud | Vault Boy perk animation on the FO4 HUD
Game.ShowPipboyBootSequence | cut | pipboy |
Game.ShowPipboyPlugin | cut | pipboy |
Game.ShowSPECIALMenu | cut | special | FO4 SPECIAL allocation menu
Game.ShowTrainingMenu | cut | |
Location.HasEverBeenCleared | fusion_native | location_cleared | Starfield dropped the cleared state: Fusion keeps cleared and ever-cleared per location in its co-save
Location.IsCleared | fusion_native | location_cleared | as HasEverBeenCleared
Location.SetCleared | fusion_native | location_cleared | as HasEverBeenCleared; also raises OnLocationCleared
Location.OnLocationCleared | fusion_native | location_cleared | raised by Fusion when SetCleared(True) runs or the location's Boss-type refs are all dead
Quest.OnStoryClearLocation | cut | location_cleared | Starfield's story manager has no Clear Location event
MiscObject.GetObjectComponentCount | fusion_native | crafting | count of a component in the converted MISC's component list
ObjectReference.DeleteWhenAble | papyrus_shim | | FO4 body (wait until the parent cell detaches, then Delete) runs unchanged
ObjectReference.GetEncounterZone | rewrite | | EncounterZone maps to Location: GetCurrentLocation()
ObjectReference.IsActivateChild | fusion_native | | walk the ref's activate-parent list
ObjectReference.MakeRadioReceiver | fusion_native | radio | add receiver data to the ref; Starfield still declares the rest of the radio API (SetRadioOn, Game.TurnPlayerRadioOn) but its engine backing is unverified
*.OnHolotape* | cut | holotape | Pip-Boy holotape events; converted holotapes need a Starfield slate or terminal path
*.OnWorkshopObjectDestroyed | cut | workshop | FO4 settlement damage; Starfield outposts have no destroyed or repaired objects
*.OnWorkshopObjectRepaired | cut | workshop | FO4 settlement damage; Starfield outposts have no destroyed or repaired objects
ObjectReference.OpenWorkshopSettlementMenu* | cut | workshop | FO4 settlement picker (supply lines, raids)
ObjectReference.RaidTargetsAvailable | cut | workshop | FO4 settlement raids
ObjectReference.RecalculateResources | cut | workshop | FO4 settlement resources (food, water, defense)
ObjectReference.WaitForWorkshopResourceRecalc | cut | workshop | FO4 settlement resources
ObjectReference.StoreInWorkshop | cut | workshop | FO4 workshop inventory
ObjectReference.RemoveComponents | cut | crafting | FO4 scrap components; Starfield crafting uses Resources
ObjectReference.SellItem | papyrus_shim | | FO4 body (RemoveItem, then the payment's AddItem, default Caps001) ports with the converted caps form
ObjectReference.TetherToHorse | cut | | Skyrim leftover
ObjectReference.getLinkedRefArray | papyrus_shim | | FO4 body (linked-ref children plus the GetLinkedRef chain) with GetLinkedRefChildren as GetRefsLinkedToMe
Quest.ResetSpeechChallenges | cut | dialogue | FO4 speech-challenge state; Starfield persuasion is a separate minigame
ScriptObject.*LooksMenuEvent | cut | chargen | FO4 Looks menu (mirror, surgeons); Starfield character creation replaces it
Sound.SetInstanceVolume | fusion_native | audio | no per-instance volume in Starfield Papyrus: Wwise SetRTPCValueByPlayingID on a volume RTPC the converted banks expose
SoundCategory.* | cut | audio_categories | Wwise buses replace FO4 sound categories
SoundCategorySnapshot.* | cut | audio_categories | Wwise states replace FO4 category snapshots
Terminal.ShowOnPipboy | cut | pipboy |
Actor.IsBleedingOut | rewrite | | Starfield returns int: (IsBleedingOut() as bool) where a bool is expected
Actor.PathToReference | rewrite | | Starfield takes normalized speed plus rotation speed and returns int: PathToReference(akTarget, afWalkRunPercent, 1.0) as bool
Keyword.SendStoryEventAndWait | rewrite | | Starfield returns the started Quest[]: True when it is neither None nor empty
MagicEffect.GetAssociatedSkill | rewrite | | Starfield returns the ActorValue, FO4 its name
ObjectReference.PlaceActorAtMe | rewrite | | third argument EncounterZone becomes the zone's Location (type map)
Weather.FindWeather | rewrite | | FO4 classification int becomes Starfield's classification keyword (global in Starfield)
Weather.GetClassification | rewrite | | Starfield returns classification keywords: map back to 0 pleasant, 1 cloudy, 2 rainy, 3 snow
Quest.OnStoryDialogue | rewrite | | Starfield passes only the location: akActor1 and akActor2 become None in the handler
F4SE.* | fusion_native | | report Fusion's version
Math.* | fusion_native | | F4SE bit and log math
Utility.VarToVarArray | fusion_native | | VM-only
Utility.VarArrayToVar | fusion_native | | VM-only
UI.* | fusion_native | ui | Scaleform bridge; FO4 menu names and instance paths do not exist in Starfield's UI
Component.* | cut | crafting | FO4 scrap components; Starfield crafting uses Resources
MiscObject.*MiscComponents | cut | crafting | FO4 scrap components
ObjectReference.AttachWire | cut | workshop | FO4 workshop power wiring
ObjectReference.GetConnectPoints | cut | workshop | FO4 workshop power wiring
ObjectReference.TransmitConnectedPower | cut | workshop | FO4 workshop power wiring
ObjectReference.GetConnectedObjects | cut | workshop | FO4 workshop power wiring
ObjectReference.Scrap | cut | workshop | FO4 workshop scrapping
FavoritesManager.*TaggedForm* | cut | crafting | FO4 tag-for-search of components
FavoritesManager.*Favorites | fusion_native | | Starfield quick slots
Perk.GetSWFPath | cut | pipboy | Vault Boy perk-chart SWF
EncounterZone.GetLocation | rewrite | | EncounterZone maps to Location: the value itself
EncounterZone.*Workshop | cut | workshop |
EncounterZone.SetLocation | cut | | the zone is its Location
EncounterZone.* | fusion_native | | rank and never-resets on the converted Location's encounter data
Location.GetEncounterZone | rewrite | | EncounterZone maps to Location: the Location itself
Location.SetEncounterZone | cut | | the zone is its Location
";

/// Identical rows of FO4 systems Starfield declares but may not back: tagged, impl stays starfield.
const SYSTEM_TAGS: &[(&str, &str)] = &[
    ("powerarmor", "power_armor"),
    ("radio", "radio"),
    ("workshop", "workshop"),
    ("vertibird", "vertibird"),
    ("vats", "vats"),
    ("companion", "companion"),
    ("pipboy", "pipboy"),
];

/// Game types a binding may name and still port by swapping CommonLibF4 for CommonLibSF: forms used as keys or handles.
const FORM_HANDLES: &[&str] = &["TESForm", "TESFormID"];

/// RE:: names that are the Papyrus VM and string/container plumbing CommonLibSF has too, not game systems.
const VM_GLUE: &[&str] = &[
    "BSScript", "BSFixedString", "BSTSmartPointer", "BSTArray", "BSScrapArray", "BSTThreadScrapFunction", "BSSpinLock",
    "BSAutoLock", "BSReadLockGuard", "BSWriteLockGuard", "GameVM", "BSTHashMap", "BSTSet", "BSStringT", "BSString",
];

#[derive(Clone)]
struct Decl {
    script: String,
    name: String,
    ret: String,
    params: Vec<(String, String, Option<String>)>,
    /// native | papyrus | event | type
    kind: &'static str,
    global: bool,
    self_only: bool,
    /// fo4 | dlc | f4se | fusion
    source: &'static str,
}

#[derive(Default)]
struct Api {
    decls: BTreeMap<(String, String), Decl>,
    parents: HashMap<String, String>,
    /// Lowercase script name -> declared name, for every parsed script.
    scripts: BTreeMap<String, String>,
    /// Engine types (`Scriptname X Native`), lowercase -> declared name.
    native_types: BTreeMap<String, String>,
}

impl Api {
    fn chain(&self, script: &str) -> Vec<String> {
        let mut out = vec![script.to_lowercase()];
        while let Some(p) = self.parents.get(out.last().unwrap()) {
            if out.contains(p) {
                break;
            }
            out.push(p.clone());
        }
        out
    }

    fn find(&self, script: &str, name: &str) -> Option<&Decl> {
        self.chain(script).iter().find_map(|s| self.decls.get(&(s.clone(), name.to_lowercase())))
    }
}

fn files_with(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            files_with(&p, ext, out);
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext)) {
            out.push(p);
        }
    }
}

fn expr_text(e: &Expr) -> String {
    match e {
        Expr::LiteralExpr { value, .. } => match value {
            LiteralValue::Null => "None".into(),
            LiteralValue::Bool(b) => if *b { "True" } else { "False" }.into(),
            LiteralValue::Int(i) => i.to_string(),
            LiteralValue::Float(f) => format!("{f:?}"),
            LiteralValue::Str(s) => format!("\"{s}\""),
        },
        Expr::UnaryExpr { op, operand, .. } => format!("{op}{}", expr_text(operand)),
        Expr::NameExpr { name, .. } => name.clone(),
        _ => "?".into(),
    }
}

fn parse(path: &Path) -> Option<ScriptNode> {
    let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
    papyrus_core::parser::parse_script(&text).ast
}

fn decl_params(ps: &[Parameter]) -> Vec<(String, String, Option<String>)> {
    ps.iter().map(|p| (p.ty.clone(), p.name.clone(), p.default.as_ref().map(expr_text))).collect()
}

/// Adds every script's inheritance; engine scripts (flagged or declaring `Native`) also add their functions and events.
/// Returns the number of files the parser rejected.
fn load(api: &mut Api, files: &[PathBuf], source: &'static str, all_decls: bool) -> usize {
    let mut failed = 0;
    for path in files {
        let Some(ast) = parse(path) else {
            failed += 1;
            continue;
        };
        let script = ast.name.to_lowercase();
        if api.scripts.contains_key(&script) {
            continue;
        }
        api.scripts.insert(script.clone(), ast.name.clone());
        if let Some(parent) = &ast.parent {
            api.parents.insert(script.clone(), parent.to_lowercase());
        }
        let native_type = ast.flags.iter().any(|f| f.eq_ignore_ascii_case("native"));
        if native_type {
            api.native_types.insert(script.clone(), ast.name.clone());
        }
        if !all_decls && !native_type && !ast.functions.iter().any(|f| f.is_native) {
            continue;
        }
        for f in &ast.functions {
            let decl = Decl {
                script: ast.name.clone(),
                name: f.name.clone(),
                ret: if f.return_type.is_empty() { "None".into() } else { f.return_type.clone() },
                params: decl_params(&f.params),
                kind: if f.is_native { "native" } else { "papyrus" },
                global: f.is_global,
                self_only: f.is_self_only,
                source,
            };
            api.decls.entry((script.clone(), f.name.to_lowercase())).or_insert(decl);
        }
        for e in &ast.events {
            let decl = Decl {
                script: ast.name.clone(),
                name: e.name.clone(),
                ret: "None".into(),
                params: decl_params(&e.params),
                kind: "event",
                global: false,
                self_only: false,
                source,
            };
            api.decls.entry((script.clone(), e.name.to_lowercase())).or_insert(decl);
        }
    }
    failed
}

/// F4SE's natives and events from FusionPapyrus `docs/f4se_decls.tsv` (`pexdump decls` of F4SE's base PEX). Vanilla
/// wins: a name the FO4 chain already declares is skipped, so only F4SE's additions remain.
fn load_f4se(api: &mut Api, path: &Path) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let lines: Vec<Vec<&str>> =
        text.lines().map(|l| l.split('\t').chain(std::iter::repeat("")).take(7).collect()).collect();
    for c in &lines {
        let script = c[0].to_lowercase();
        if !c[1].is_empty() {
            api.parents.entry(script.clone()).or_insert_with(|| c[1].to_lowercase());
        }
        api.scripts.entry(script).or_insert_with(|| c[0].to_owned());
    }
    for c in &lines {
        let native = c[3] == "native";
        if api.find(c[0], c[2]).is_some() || !(native || c[2].starts_with("On")) {
            continue;
        }
        let params = c[6]
            .split(", ")
            .filter(|p| !p.is_empty())
            .map(|p| {
                let mut it = p.split(' ');
                (it.next().unwrap_or_default().to_owned(), it.next().unwrap_or_default().to_owned(), None)
            })
            .collect();
        let decl = Decl {
            script: c[0].into(),
            name: c[2].into(),
            ret: if c[5].is_empty() { "None".into() } else { c[5].into() },
            params,
            kind: if native { "native" } else { "event" },
            global: c[4] == "global",
            self_only: false,
            source: "f4se",
        };
        api.decls.insert((c[0].to_lowercase(), c[2].to_lowercase()), decl);
    }
}

fn params_text(ps: &[(String, String, Option<String>)]) -> String {
    let one = |(t, n, d): &(String, String, Option<String>)| match d {
        Some(d) => format!("{t} {n} = {d}"),
        None => format!("{t} {n}"),
    };
    ps.iter().map(one).collect::<Vec<_>>().join(", ")
}

fn signature(d: &Decl) -> String {
    let head = if d.kind == "event" { "Event".to_owned() } else { format!("{} Function", d.ret) };
    let flags = format!("{}{}", if d.global { " Global" } else { "" }, if d.self_only { " SelfOnly" } else { "" });
    format!("{head} {}({}){flags}", d.name, params_text(&d.params))
}

fn types(d: &Decl) -> Vec<String> {
    d.params.iter().map(|(t, _, _)| t.to_lowercase()).collect()
}

/// Every FO4 call still compiles against `s`: same global flag, each FO4 argument fits Starfield's parameter (same type
/// or a Starfield parent of it), Starfield's extra parameters have defaults, and a value-returning FO4 function keeps
/// its return type. Returns what changed, or None when a call breaks.
fn call_compatible(sf: &Api, d: &Decl, s: &Decl) -> Option<String> {
    if d.global != s.global || s.params.len() < d.params.len() {
        return None;
    }
    if !d.ret.eq_ignore_ascii_case("none") && !d.ret.eq_ignore_ascii_case(&s.ret) {
        return None;
    }
    let mut changes = Vec::new();
    for ((ft, fname, _), (st, _, _)) in d.params.iter().zip(&s.params) {
        if ft.eq_ignore_ascii_case(st) {
            continue;
        }
        if ft.ends_with("[]") || !sf.chain(ft).contains(&st.to_lowercase()) {
            return None;
        }
        changes.push(format!("{fname} widened {ft} to {st}"));
    }
    let extra = &s.params[d.params.len()..];
    if extra.iter().any(|(_, _, def)| def.is_none()) {
        return None;
    }
    if !extra.is_empty() {
        changes.push(format!("Starfield adds defaulted {}", extra.iter().map(|(_, n, _)| n.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if !d.ret.eq_ignore_ascii_case(&s.ret) {
        changes.push(format!("returns {} (FO4 None)", s.ret));
    }
    Some(changes.join("; "))
}

fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.to_lowercase(), text.to_lowercase());
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == t;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !t.starts_with(first) || !t[first.len()..].ends_with(last) || t.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &t[first.len()..t.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

struct Rule {
    script: String,
    function: String,
    fields: [String; 3],
    used: std::cell::Cell<bool>,
}

fn parse_table(text: &str) -> Vec<Rule> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let c: Vec<_> = l.split('|').map(str::trim).chain(std::iter::repeat("")).take(4).collect();
            let (script, function) = c[0].split_once('.').unwrap_or_else(|| panic!("rule without Script.Function: {l}"));
            Rule { script: script.into(), function: function.into(), fields: [c[1].into(), c[2].into(), c[3].into()], used: Default::default() }
        })
        .collect()
}

fn rule<'a>(rules: &'a [Rule], script: &str, function: &str, exact_only: bool) -> Option<&'a Rule> {
    let exact = rules.iter().find(|r| r.script.eq_ignore_ascii_case(script) && r.function.eq_ignore_ascii_case(function));
    let found = exact.or_else(|| {
        if exact_only {
            return None;
        }
        rules.iter().find(|r| (r.script.contains('*') || r.function.contains('*')) && glob(&r.script, script) && glob(&r.function, function))
    });
    if let Some(r) = found {
        r.used.set(true);
    }
    found
}

/// Call sites (functions) and handler definitions (events) in FO4's PEX, resolved through FO4 inheritance; plus every
/// variable, parameter and local by type (for the `<type>` rows).
#[derive(Default)]
struct Usage {
    calls: HashMap<(String, String), (usize, BTreeSet<String>)>,
    typed: HashMap<String, (usize, BTreeSet<String>)>,
}

fn count_usage(fo4: &Api, dir: &Path) -> Usage {
    let text = |v: &papyrus_core::pex::PexValuePayload| match &v.data {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut files = Vec::new();
    files_with(dir, "pex", &mut files);
    let mut usage = Usage::default();
    let add = |usage: &mut Usage, ty: &str, name: &str, caller: &str| {
        for s in fo4.chain(ty) {
            let key = (s, name.to_lowercase());
            if fo4.decls.contains_key(&key) {
                let e = usage.calls.entry(key).or_default();
                e.0 += 1;
                e.1.insert(caller.to_lowercase());
                return;
            }
        }
    };
    let typed = |usage: &mut Usage, ty: &str, caller: &str| {
        let e = usage.typed.entry(ty.trim_end_matches("[]").to_lowercase()).or_default();
        e.0 += 1;
        e.1.insert(caller.to_lowercase());
    };
    for path in files {
        let Ok(pex) = papyrus_core::pex::parse_pex_file(&path.to_string_lossy()) else { continue };
        for o in &pex.objects {
            let vars: HashMap<String, String> = o.variables.iter().map(|v| (v.name.to_lowercase(), v.ty.clone())).collect();
            for v in &o.variables {
                typed(&mut usage, &v.ty, &o.name);
            }
            for st in &o.states {
                for f in &st.functions {
                    if !o.parent.is_empty() {
                        if let Some(d) = fo4.find(&o.parent, &f.name).filter(|d| d.kind == "event") {
                            let script = d.script.clone();
                            add(&mut usage, &script, &f.name, &o.name);
                        }
                    }
                    let mut types = vars.clone();
                    for l in f.locals.iter().map(|l| (&l.name, &l.ty)).chain(f.params.iter().map(|p| (&p.name, &p.ty))) {
                        typed(&mut usage, l.1, &o.name);
                        types.insert(l.0.to_lowercase(), l.1.clone());
                    }
                    for i in &f.instructions {
                        match i.opcode {
                            0x17 if i.args.len() >= 2 => {
                                let target = text(&i.args[1]);
                                let ty = if target.eq_ignore_ascii_case("self") {
                                    o.name.clone()
                                } else {
                                    types.get(&target.to_lowercase()).cloned().unwrap_or_default()
                                };
                                add(&mut usage, &ty, &text(&i.args[0]), &o.name);
                            }
                            0x18 if !i.args.is_empty() => add(&mut usage, &o.parent, &text(&i.args[0]), &o.name),
                            0x19 if i.args.len() >= 2 => add(&mut usage, &text(&i.args[0]), &text(&i.args[1]), &o.name),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    usage
}

/// The source with comments blanked (`code`), and the same with string and char literal contents blanked too
/// (`masked`); both keep every byte offset, so structure is read from `masked` and literals from `code`.
fn mask_cpp(text: &str) -> (Vec<u8>, Vec<u8>) {
    let b = text.as_bytes();
    let (mut code, mut masked) = (b.to_vec(), b.to_vec());
    let blank = |v: &mut Vec<u8>, i: usize| {
        if v[i] != b'\n' {
            v[i] = b' ';
        }
    };
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                blank(&mut code, i);
                blank(&mut masked, i);
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            let end = text[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
            for j in i..end {
                blank(&mut code, j);
                blank(&mut masked, j);
            }
            i = end;
        } else if b[i] == b'"' && i > 0 && b[i - 1] == b'R' {
            let open = text[i..].find('(').map_or(b.len(), |o| i + o);
            let close = format!("){}\"", &text[i + 1..open.min(b.len())]);
            let end = text[open..].find(&close).map_or(b.len(), |e| open + e + close.len());
            for j in i + 1..end.saturating_sub(1) {
                blank(&mut masked, j);
            }
            i = end;
        } else if b[i] == b'"' || (b[i] == b'\'' && !(i > 0 && b[i - 1].is_ascii_alphanumeric())) {
            let quote = b[i];
            i += 1;
            while i < b.len() && b[i] != quote {
                if b[i] == b'\\' {
                    blank(&mut masked, i);
                    i += 1;
                }
                if i < b.len() {
                    blank(&mut masked, i);
                }
                i += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    (code, masked)
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn idents(text: &[u8]) -> impl Iterator<Item = (usize, &str)> {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < text.len() && !(is_ident(text[i]) && (i == 0 || !is_ident(text[i - 1]))) {
            i += 1;
        }
        if i >= text.len() {
            return None;
        }
        let start = i;
        while i < text.len() && is_ident(text[i]) {
            i += 1;
        }
        Some((start, std::str::from_utf8(&text[start..i]).unwrap_or_default()))
    })
}

fn skip_ws(text: &[u8], mut i: usize) -> usize {
    while i < text.len() && text[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn matching(text: &[u8], open: usize) -> usize {
    let (o, c) = (text[open], match text[open] {
        b'(' => b')',
        b'{' => b'}',
        _ => b']',
    });
    let mut depth = 0;
    for (j, &ch) in text.iter().enumerate().skip(open) {
        if ch == o {
            depth += 1;
        } else if ch == c {
            depth -= 1;
            if depth == 0 {
                return j;
            }
        }
    }
    text.len() - 1
}

struct CppFile {
    name: String,
    code: Vec<u8>,
    masked: Vec<u8>,
    lines: usize,
}

struct Binding {
    file: usize,
    script: String,
    /// The registered name, or for `name("Sort")`-style helpers the prefix every registered name starts with.
    name: String,
    prefix: bool,
    /// game-agnostic | form-keyed | CommonLibF4
    backend: &'static str,
}

struct FusionScan {
    files: Vec<CppFile>,
    bindings: Vec<Binding>,
    game_files: BTreeSet<usize>,
}

fn string_const(files: &[CppFile], file: usize, ident: &str, depth: usize) -> Option<String> {
    let f = &files[file];
    for (at, id) in idents(&f.masked) {
        if id != ident {
            continue;
        }
        let i = skip_ws(&f.masked, at + id.len());
        if f.masked.get(i) != Some(&b'=') {
            continue;
        }
        let i = skip_ws(&f.masked, i + 1);
        if f.code.get(i) == Some(&b'"') {
            let end = f.code[i + 1..].iter().position(|&c| c == b'"')? + i + 1;
            return Some(String::from_utf8_lossy(&f.code[i + 1..end]).into_owned());
        }
    }
    if depth == 0 {
        return None;
    }
    // Several included headers may define the constant in their own namespaces: the header sharing the longest name
    // prefix with this file is the one its code sits in (Weapon.cpp -> Weapon.h before Item.h).
    let code = String::from_utf8_lossy(&f.code);
    let shared = |g: usize| f.name.bytes().zip(files[g].name.bytes()).take_while(|(a, b)| a == b).count();
    let mut includes: Vec<usize> = code
        .lines()
        .filter_map(|l| l.trim().strip_prefix("#include \"")?.strip_suffix('"').map(str::to_owned))
        .filter_map(|inc| files.iter().position(|g| g.name == inc))
        .collect();
    includes.sort_by_key(|&g| std::cmp::Reverse(shared(g)));
    includes.into_iter().find_map(|g| string_const(files, g, ident, depth - 1))
}

fn scan_fusion_cpp(src: &Path) -> FusionScan {
    let mut paths = Vec::new();
    for ext in ["cpp", "h"] {
        let Ok(entries) = std::fs::read_dir(src) else { break };
        let mut found: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == ext)).collect();
        found.sort();
        paths.extend(found);
    }
    let files: Vec<CppFile> = paths
        .iter()
        .map(|p| {
            let text = String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned();
            let (code, masked) = mask_cpp(&text);
            CppFile { name: p.file_name().unwrap().to_string_lossy().into_owned(), code, masked, lines: text.lines().count() }
        })
        .collect();

    // Game types: every name the sources qualify as RE::<Name>, minus the VM plumbing CommonLibSF shares.
    let mut game_types = HashSet::new();
    for f in &files {
        for (at, id) in idents(&f.masked) {
            if id == "RE" && f.masked[at + 2..].starts_with(b"::") {
                if let Some((_, name)) = idents(&f.masked[at + 4..]).next() {
                    if !VM_GLUE.contains(&name) {
                        game_types.insert(name.to_owned());
                    }
                }
            }
        }
    }
    let game_names = |text: &[u8]| -> BTreeSet<String> {
        idents(text)
            .filter(|&(at, id)| game_types.contains(id) || (matches!(id, "REL" | "F4SE") && text[at + id.len()..].starts_with(b"::")))
            .map(|(_, id)| id.to_owned())
            .collect()
    };

    // Function definitions across all files: name -> bodies, for following a binding into its helpers.
    const NOT_FUNCTIONS: &[&str] = &["if", "for", "while", "switch", "catch", "return", "sizeof", "decltype", "static_assert", "defined"];
    let mut defs: HashMap<String, Vec<(usize, usize, usize)>> = HashMap::new();
    for (fi, f) in files.iter().enumerate() {
        let m = &f.masked;
        for (at, id) in idents(m) {
            let open = skip_ws(m, at + id.len());
            if m.get(open) != Some(&b'(') || NOT_FUNCTIONS.contains(&id) || id.as_bytes()[0].is_ascii_digit() {
                continue;
            }
            let mut i = skip_ws(m, matching(m, open) + 1);
            loop {
                let word = idents(&m[i..]).next().filter(|(off, _)| *off == 0).map(|(_, w)| w);
                match word {
                    Some(w @ ("const" | "noexcept" | "override" | "final" | "mutable")) => i = skip_ws(m, i + w.len()),
                    _ => break,
                }
            }
            if m[i..].starts_with(b"->") {
                while i < m.len() && !matches!(m[i], b'{' | b';' | b'=' | b')') {
                    i += 1;
                }
            }
            if m.get(i) == Some(&b'{') {
                defs.entry(id.to_owned()).or_default().push((fi, i, matching(m, i)));
            }
        }
    }
    // The game types a binding names, itself or in a helper it reaches within three calls: none is game-agnostic, only
    // form handles is form-keyed (ports by swapping CommonLibF4 for CommonLibSF), anything else is CommonLibF4 work.
    // A helper resolves to its definitions in the caller's file, else to the one file defining that name (a name several
    // files define, such as Get, is not followed).
    let backend = |file: usize, text: &[u8]| {
        let mut names = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut frontier = vec![(file, text.to_vec())];
        for _ in 0..4 {
            let mut next = Vec::new();
            for (fi, t) in &frontier {
                names.extend(game_names(t));
                for (_, id) in idents(t) {
                    let Some(bodies) = defs.get(id) else { continue };
                    let local: Vec<_> = bodies.iter().filter(|b| b.0 == *fi).collect();
                    let chosen = if !local.is_empty() {
                        local
                    } else if bodies.iter().all(|b| b.0 == bodies[0].0) {
                        bodies.iter().collect()
                    } else {
                        continue;
                    };
                    if seen.insert((chosen[0].0, id.to_owned())) {
                        next.extend(chosen.into_iter().map(|&(g, s, e)| (g, files[g].masked[s..=e].to_vec())));
                    }
                }
            }
            frontier = next;
        }
        match names.iter().all(|n| FORM_HANDLES.contains(&n.as_str())) {
            true if names.is_empty() => "game-agnostic",
            true => "form-keyed",
            false => "CommonLibF4",
        }
    };

    // The top-level arguments of the call whose `(` is at `open`, as text of `code`.
    let args = |f: &CppFile, open: usize| -> Vec<String> {
        let (m, close) = (&f.masked, matching(&f.masked, open));
        let mut bounds = vec![open];
        let mut depth = 0;
        for j in open..close {
            match m[j] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b',' if depth == 1 => bounds.push(j),
                _ => {}
            }
        }
        bounds.push(close);
        bounds.windows(2).map(|w| String::from_utf8_lossy(&f.code[w[0] + 1..w[1]]).trim().to_owned()).collect()
    };
    // `"Name"` registers Name; `name("Sort")` or `"Set" + n` registers names starting with the literal.
    let named = |arg: &str| -> Option<(String, bool)> {
        let literal = arg.split('"').nth(1)?;
        Some((literal.to_owned(), !(arg.starts_with('"') && arg.ends_with('"') && arg.matches('"').count() == 2)))
    };
    let mut bindings = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        let m = &f.masked;
        for (at, id) in idents(m) {
            let open = skip_ws(m, at + id.len());
            if id != "BindNativeMethod" || m.get(open) != Some(&b'(') {
                continue;
            }
            let a = args(f, open);
            if a.len() < 3 {
                continue;
            }
            let script = match a[0].strip_prefix('"') {
                Some(lit) => lit.trim_end_matches('"').to_owned(),
                None => string_const(&files, fi, &a[0], 2).unwrap_or_default(),
            };
            let this = backend(fi, &m[open..=matching(m, open)]);
            if let Some((name, prefix)) = named(&a[1]) {
                bindings.push(Binding { file: fi, script, name, prefix, backend: this });
                continue;
            }
            // `for (const auto* name : { "A", "B" }) vm.BindNativeMethod(kScript, name, ...)`: each literal.
            let window_start = at.saturating_sub(400);
            let header = idents(&m[window_start..at])
                .filter(|&(_, w)| w == "for")
                .last()
                .map(|(off, _)| skip_ws(m, window_start + off + 3))
                .filter(|&o| m.get(o) == Some(&b'(') && matching(m, o) < at);
            if let Some(o) = header {
                let text = String::from_utf8_lossy(&f.code[o..matching(m, o)]).into_owned();
                if text.contains(&*a[1]) && text.contains(": {") {
                    for name in text.split('"').skip(1).step_by(2) {
                        bindings.push(Binding { file: fi, script: script.clone(), name: name.to_owned(), prefix: false, backend: this });
                    }
                    continue;
                }
            }
            // Inside a wrapper, a lambda `auto bind = [&](name, fn) { vm.BindNativeMethod(kScript, name, fn ...); }` or a
            // function `void BindItemNative(vm, name, fn)`: every call of the wrapper with a literal name is a binding.
            let window = &m[window_start..at];
            let lambda = window.windows(3).rposition(|w| w == b"= [").and_then(|eq| {
                let body = m[window_start + eq..at].iter().position(|&c| c == b'{')? + window_start + eq;
                (matching(m, body) > at).then_some(())?;
                let before = &window[..eq];
                let end = before.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(0, |e| e + 1);
                let start = before[..end].iter().rposition(|&c| !is_ident(c)).map_or(0, |s| s + 1);
                Some(String::from_utf8_lossy(&before[start..end]).into_owned())
            });
            let enclosing = || {
                defs.iter()
                    .filter_map(|(name, bodies)| bodies.iter().find(|&&(g, s, e)| g == fi && s < at && at < e).map(|&(_, s, _)| (s, name.clone())))
                    .max()
                    .map(|(_, name)| name)
            };
            // A lambda wrapper is local to its file; a function wrapper may be called from any file.
            let local = lambda.is_some();
            let Some(wrapper) = lambda.or_else(enclosing) else { continue };
            for (gi, g) in files.iter().enumerate().filter(|&(gi, _)| !local || gi == fi) {
                for (call, cid) in idents(&g.masked).filter(|&(call, cid)| cid == wrapper && !(gi == fi && call <= at)) {
                    let open = skip_ws(&g.masked, call + cid.len());
                    if g.masked.get(open) != Some(&b'(') {
                        continue;
                    }
                    if let Some((name, prefix)) = args(g, open).iter().find_map(|arg| named(arg)) {
                        let backend = backend(gi, &g.masked[open..=matching(&g.masked, open)]);
                        bindings.push(Binding { file: gi, script: script.clone(), name, prefix, backend });
                    }
                }
            }
        }
    }
    let game_files = files.iter().enumerate().filter(|(_, f)| !game_names(&f.masked).is_empty()).map(|(i, _)| i).collect();
    FusionScan { files, bindings, game_files }
}

#[derive(Default)]
struct ScriptSize {
    natives: usize,
    agnostic: usize,
    form_keyed: usize,
    game: usize,
    unbound: usize,
    papyrus: usize,
    files: BTreeSet<String>,
}

fn main() {
    let args: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    let [fo4_dir, sf_dir, fusion_dir, out_path] = &args[..] else {
        eprintln!("usage: fo4_on_starfield_functions <fo4 scripts dir> <starfield Scripts/Source> <fusion-papyrus checkout> <out.tsv>");
        std::process::exit(2);
    };
    let renames = parse_table(RENAMES);
    let rules = parse_table(RULES);

    let mut fo4 = Api::default();
    for (sub, source) in [("Base", "fo4"), ("DLC01", "dlc"), ("DLC02", "dlc"), ("DLC03", "dlc"), ("DLC04", "dlc"), ("DLC05", "dlc"), ("DLC06", "dlc")] {
        let mut files = Vec::new();
        files_with(&fo4_dir.join("Source").join(sub), "psc", &mut files);
        let failed = load(&mut fo4, &files, source, false);
        eprintln!("FO4 {sub}: {} PSC, {failed} unparsed", files.len());
    }
    load_f4se(&mut fo4, &fusion_dir.join("docs/f4se_decls.tsv"));
    let mut sf = Api::default();
    let mut files = Vec::new();
    files_with(sf_dir, "psc", &mut files);
    let failed = load(&mut sf, &files, "starfield", false);
    eprintln!("Starfield: {} PSC, {failed} unparsed", files.len());
    let usage = count_usage(&fo4, fo4_dir);

    // FO4 engine types Starfield lacks become `<type>` rows.
    for (key, name) in &fo4.native_types {
        if !sf.scripts.contains_key(key) {
            let decl = Decl { script: name.clone(), name: "<type>".into(), ret: String::new(), params: Vec::new(), kind: "type", global: false, self_only: false, source: "fo4" };
            fo4.decls.insert((key.clone(), "<type>".into()), decl);
        }
    }

    let mut by_name: HashMap<String, BTreeSet<String>> = HashMap::new();
    for ((_, n), d) in &sf.decls {
        by_name.entry(n.clone()).or_default().insert(d.script.clone());
    }

    let mut tsv = String::from(
        "script\tfunction\tkind\tnative\tglobal\tsource\tfo4_return\tfo4_params\tsf_signature\tsf_elsewhere\tfo4_calls\tfo4_scripts\tscope\timpl\tnotes\n",
    );
    let mut errors = Vec::new();
    let mut summary: BTreeMap<(&str, String), (usize, usize)> = BTreeMap::new();
    let mut scopes: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (key, d) in &fo4.decls {
        let chain = sf.chain(&key.0);
        let found = sf.scripts.contains_key(&key.0).then(|| sf.find(&key.0, &key.1)).flatten().filter(|_| d.kind != "type");
        let qualified = |s: &Decl| {
            let owner = if s.script.eq_ignore_ascii_case(&d.script) { String::new() } else { format!("{}.", s.script) };
            format!("{owner}{}", signature(s))
        };
        let mut kind = "missing";
        let mut sf_sig = String::new();
        let (mut implementation, mut scope, mut note) = (String::new(), String::new(), String::new());
        match found {
            Some(s) if types(s) == types(d) && s.ret.eq_ignore_ascii_case(&d.ret) && s.global == d.global && s.self_only == d.self_only => {
                kind = "identical";
                implementation = "starfield".into();
                if let Some(&(_, tag)) = SYSTEM_TAGS.iter().find(|(word, _)| d.name.to_lowercase().contains(word)) {
                    scope = tag.into();
                    note = "declared by Starfield; its engine backing is unverified".into();
                }
            }
            Some(s) => {
                kind = "signature_changed";
                sf_sig = qualified(s);
                if s.self_only && !d.self_only && types(s) == types(d) {
                    implementation = "rewrite".into();
                    note = "Starfield makes it SelfOnly: calls on Self compile unchanged; a call on another object goes through a public FO4:Shim wrapper on the target's script".into();
                } else if d.kind == "event" {
                    implementation = "rewrite".into();
                    note = "widen the handler to Starfield's signature and convert the changed parameters inside the body".into();
                } else if let Some(changes) = call_compatible(&sf, d, s) {
                    implementation = "starfield".into();
                    note = format!("call-compatible: {changes}");
                }
            }
            None => {
                if let Some(r) = renames.iter().find(|r| r.script.eq_ignore_ascii_case(&d.script) && r.function.eq_ignore_ascii_case(&d.name)) {
                    r.used.set(true);
                    let (target_script, target_fn) = r.fields[0].split_once('.').unwrap();
                    match sf.find(target_script, target_fn) {
                        Some(s) => {
                            kind = "renamed";
                            sf_sig = format!("{}.{}", s.script, signature(s));
                            implementation = "rewrite".into();
                            note = format!("call {}.{}{}", s.script, s.name, if r.fields[1].is_empty() { String::new() } else { format!("; {}", r.fields[1]) });
                        }
                        None => errors.push(format!("rename target {} is not a Starfield function", r.fields[0])),
                    }
                } else if d.source == "f4se" {
                    implementation = "fusion_native".into();
                    note = if d.kind == "event" {
                        "F4SE event: the Fusion runtime raises it for its own registrations".into()
                    } else {
                        "F4SE native: a Fusion global taking the object first".into()
                    };
                }
            }
        }
        if let Some(r) = rule(&rules, &d.script, &d.name, matches!(kind, "identical" | "renamed")) {
            [implementation, scope, note] = r.fields.clone();
        }
        if implementation.is_empty() {
            errors.push(format!("{}.{}: {kind} without an impl", d.script, d.name));
        }
        let elsewhere = if kind == "missing" {
            by_name.get(&key.1).map(|v| v.iter().filter(|s| !chain.contains(&s.to_lowercase())).cloned().collect::<Vec<_>>()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let (n, callers) = if d.kind == "type" { usage.typed.get(&key.0) } else { usage.calls.get(key) }.cloned().unwrap_or_default();
        let e = summary.entry((d.source, implementation.clone())).or_default();
        e.0 += 1;
        e.1 += n;
        if implementation == "cut" || (!scope.is_empty() && kind != "identical") {
            let e = scopes.entry(format!("{scope} ({implementation})")).or_default();
            e.0 += 1;
            e.1 += n;
        }
        writeln!(
            tsv,
            "{}\t{}\t{kind}\t{}\t{}\t{}\t{}\t{}\t{sf_sig}\t{}\t{n}\t{}\t{scope}\t{implementation}\t{note}",
            d.script,
            d.name,
            d.kind,
            if d.global { "global" } else { "" },
            d.source,
            d.ret,
            params_text(&d.params),
            elsewhere.join(","),
            callers.len()
        )
        .unwrap();
    }
    for r in renames.iter().chain(&rules) {
        if !r.used.get() {
            errors.push(format!("table entry {}.{} matches no row", r.script, r.function));
        }
    }

    // Fusion:* scripts: each native's backend from its C++ binding.
    let scan = scan_fusion_cpp(&fusion_dir.join("src"));
    let mut psc = Vec::new();
    files_with(&fusion_dir.join("Scripts/Source/User/Fusion"), "psc", &mut psc);
    let mut sizes: BTreeMap<String, ScriptSize> = BTreeMap::new();
    for path in &psc {
        let Some(ast) = parse(path) else {
            errors.push(format!("{}: does not parse", path.display()));
            continue;
        };
        let size = sizes.entry(ast.name.clone()).or_default();
        let bound: Vec<&Binding> = scan.bindings.iter().filter(|b| b.script.eq_ignore_ascii_case(&ast.name)).collect();
        for f in &ast.functions {
            let exact: Vec<&&Binding> = bound.iter().filter(|b| !b.prefix && b.name.eq_ignore_ascii_case(&f.name)).collect();
            let hits: Vec<&&Binding> = if exact.is_empty() {
                bound.iter().filter(|b| b.prefix && f.name.to_lowercase().starts_with(&b.name.to_lowercase())).collect()
            } else {
                exact
            };
            let starfield_owner = by_name.get(&f.name.to_lowercase());
            let (kind, implementation, note) = if ast.name.eq_ignore_ascii_case("Fusion:Starfield") && starfield_owner.is_some() {
                let owners = starfield_owner.unwrap().iter().cloned().collect::<Vec<_>>().join("/");
                ("renamed", "rewrite", format!("Starfield's own {owners}.{}: call it on the object", f.name))
            } else if !f.is_native {
                size.papyrus += 1;
                ("missing", "papyrus_shim", "Papyrus body in the Fusion script: recompiles for Starfield where its calls resolve".to_owned())
            } else if hits.is_empty() {
                size.natives += 1;
                size.unbound += 1;
                ("missing", "fusion_native", "backend: binding not traced by the scan (custom NativeFunction registration)".to_owned())
            } else {
                size.natives += 1;
                let names: BTreeSet<String> = hits.iter().map(|b| scan.files[b.file].name.clone()).collect();
                size.files.extend(names.iter().cloned());
                let backend = ["CommonLibF4", "form-keyed", "game-agnostic"].into_iter().find(|t| hits.iter().any(|b| b.backend == *t)).unwrap();
                *match backend {
                    "CommonLibF4" => &mut size.game,
                    "form-keyed" => &mut size.form_keyed,
                    _ => &mut size.agnostic,
                } += 1;
                ("missing", "fusion_native", format!("backend: {backend} ({})", names.into_iter().collect::<Vec<_>>().join(", ")))
            };
            let e = summary.entry(("fusion", implementation.to_owned())).or_default();
            e.0 += 1;
            let elsewhere = starfield_owner.map(|v| v.iter().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default();
            writeln!(
                tsv,
                "{}\t{}\t{kind}\t{}\t{}\tfusion\t{}\t{}\t\t{elsewhere}\t\t\t\t{implementation}\t{note}",
                ast.name,
                f.name,
                if f.is_native { "native" } else { "papyrus" },
                if f.is_global { "global" } else { "" },
                if f.return_type.is_empty() { "None" } else { &f.return_type },
                params_text(&decl_params(&f.params)),
            )
            .unwrap();
        }
    }
    std::fs::write(out_path, tsv).unwrap();

    eprintln!("\nimpl by source: rows (FO4 vanilla call sites)");
    for ((source, implementation), (rows, calls)) in &summary {
        eprintln!("  {source:7} {implementation:14} {rows:5} {calls:7}");
    }
    eprintln!("\nsystems (non-identical rows): rows (call sites)");
    for (scope, (rows, calls)) in &scopes {
        eprintln!("  {scope:40} {rows:4} {calls:6}");
    }
    eprintln!("\nFusion scripts: natives = game-agnostic + form-keyed + CommonLibF4 + unbound; Papyrus functions; files");
    let mut total = ScriptSize::default();
    for (script, s) in &sizes {
        let backend = match (s.agnostic + s.form_keyed, s.game) {
            (0, 0) => "none",
            (_, 0) => "portable",
            (0, _) => "CommonLibF4",
            _ => "mixed",
        };
        eprintln!(
            "  {script:22} {:4} = {:4} + {:4} + {:4} + {:2}  papyrus {:3}  {backend:11} {}",
            s.natives,
            s.agnostic,
            s.form_keyed,
            s.game,
            s.unbound,
            s.papyrus,
            s.files.iter().cloned().collect::<Vec<_>>().join(" ")
        );
        total.natives += s.natives;
        total.agnostic += s.agnostic;
        total.form_keyed += s.form_keyed;
        total.game += s.game;
        total.unbound += s.unbound;
        total.papyrus += s.papyrus;
    }
    eprintln!(
        "  {:22} {:4} = {:4} + {:4} + {:4} + {:2}  papyrus {:3}",
        "total", total.natives, total.agnostic, total.form_keyed, total.game, total.unbound, total.papyrus
    );
    let game_lines: usize = scan.game_files.iter().map(|&i| scan.files[i].lines).sum();
    let all_lines: usize = scan.files.iter().map(|f| f.lines).sum();
    eprintln!("C++ lines: {all_lines} total, {} in files naming no game type, {game_lines} in {} game-bound files", all_lines - game_lines, scan.game_files.len());
    for e in &errors {
        eprintln!("ERROR {e}");
    }
    if !errors.is_empty() {
        std::process::exit(1);
    }
}
