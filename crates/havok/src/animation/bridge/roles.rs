//! Bridge catalog roles for Skyrim creature clips, from the behaviour graph (the events and states that lead to
//! each clip generator) with the animation file name as the fallback and the refinement (direction, gait, power).

use std::collections::{BTreeMap, BTreeSet};

use super::graph::ClipContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Death,
    GetUp,
    Knockdown,
    Stagger,
    Recoil,
    PowerAttack,
    Attack,
    Ranged,
    Cast,
    Shout,
    Block,
    Equip,
    Unequip,
    Jump,
    Land,
    Takeoff,
    Hover,
    Turn,
    Locomotion,
    SpecialIdle,
    Idle,
    /// Recognised but without a contract role (bleedout loop, crouch, killmove, paired).
    Skip,
}

impl Class {
    /// Classes a graph trigger names exactly; locomotion and idles get their detail from the clip name.
    fn is_action(self) -> bool {
        !matches!(self, Self::Turn | Self::Locomotion | Self::SpecialIdle | Self::Idle)
    }
}

fn classify(text: &str) -> Option<Class> {
    let t = text.to_ascii_lowercase();
    let has = |needle: &str| t.contains(needle);
    let class = if has("killmove") || has("paired") || has("crouch") || has("sneak") {
        Class::Skip
    } else if has("death") || t.starts_with("die") {
        Class::Death
    } else if has("getup") {
        Class::GetUp
    } else if has("bleedout") {
        if has("start") { Class::Knockdown } else { Class::Skip }
    } else if has("knockdown") {
        Class::Knockdown
    } else if has("stagger") {
        Class::Stagger
    } else if has("recoil") {
        Class::Recoil
    } else if has("shout") {
        Class::Shout
    } else if has("spell") || has("cast") || has("magic") {
        Class::Cast
    } else if has("bow") || has("arrow") || has("spit") || has("ranged") {
        Class::Ranged
    } else if has("attack") || has("bash") {
        if has("power") { Class::PowerAttack } else { Class::Attack }
    } else if has("block") {
        Class::Block
    } else if has("unequip") || has("sheathe") {
        Class::Unequip
    } else if has("equip") || t.contains("draw") {
        Class::Equip
    } else if has("takeoff") {
        Class::Takeoff
    } else if has("jump") && has("fall") {
        // The airborne loop between jump start and landing; the bridge's jump is one clip.
        Class::Skip
    } else if has("jump") && !has("land") {
        Class::Jump
    } else if has("land") {
        Class::Land
    } else if has("specialidle") {
        Class::SpecialIdle
    } else if has("turn") {
        Class::Turn
    } else if has("hover") {
        Class::Hover
    } else if has("idle") {
        Class::Idle
    } else if has("walk") || has("run") || has("trot") || has("sprint") || has("gallop") || has("forward") || has("backward") || has("strafe") || has("move") || has("swim") || has("fly") {
        Class::Locomotion
    } else {
        return None;
    };
    Some(class)
}

// Return transitions (`attackStop`, `getupEnd`, ...) lead back to idle states, so they say nothing about them.
fn entering(event: &str) -> bool {
    let e = event.to_ascii_lowercase();
    !["stop", "end", "exit", "done", "finish", "interrupt"].iter().any(|word| e.contains(word))
}

/// The innermost state level of any chain that names a class. A clip several states share takes the
/// action its own name agrees with (the troll's stagger is also its death pose), then the class most
/// of its chains name, then the deepest chain. A remaining tie goes to the class order, never to the
/// chain order, which is not stable.
fn graph_class(context: &ClipContext, named: Option<Class>) -> Option<Class> {
    let classes: Vec<(Class, usize)> = context
        .chains
        .iter()
        .filter_map(|chain| {
            let class = chain.iter().find_map(|level| level.events.iter().filter(|e| entering(e)).find_map(|e| classify(e)).or_else(|| classify(&level.state)))?;
            Some((class, chain.len()))
        })
        .collect();
    let votes = |class: Class| classes.iter().filter(|(c, _)| *c == class).count();
    classes
        .iter()
        .min_by_key(|(class, depth)| (!class.is_action(), Some(*class) != named, std::cmp::Reverse(votes(*class)), std::cmp::Reverse(*depth), *class))
        .map(|(class, _)| *class)
}

/// How surely the graph idles on this clip: a chain whose innermost levels are start states, one of them an idle
/// state with no action inside it (`Default_Idle < NonCombatIdleState < StandingState`), ranked by staying out of
/// combat, then by how many levels deep the start states reach. Dormant ambush poses are not idles.
pub fn default_idle_rank(context: &ClipContext) -> Option<(bool, bool, usize)> {
    let context = playable_context(context)?;
    context
        .chains
        .iter()
        .filter_map(|chain| {
            let lower: Vec<String> = chain.iter().map(|level| level.state.to_ascii_lowercase()).collect();
            if lower.iter().any(|state| state.contains("ambush")) {
                return None;
            }
            let run = chain.iter().take_while(|level| level.start).count();
            let idle = lower[..run].iter().position(|state| classify(state) == Some(Class::Idle))?;
            if lower[..idle].iter().filter_map(|state| classify(state)).any(Class::is_action) {
                return None;
            }
            let combat = lower.iter().any(|state| state.contains("combat") && !state.contains("noncombat"));
            Some((run == chain.len(), !combat, run))
        })
        .max()
}

/// The clip a family without an idle role idles on: the best [`default_idle_rank`]; among equals the clip whose name
/// is a base idle (`mt_idle` beside the dragon priest's staff and spell idles), then the first stem.
pub fn default_idle<'a>(candidates: impl IntoIterator<Item = (&'a str, &'a ClipContext)>) -> Option<&'a str> {
    let base = |stem: &str| refine(Class::Idle, None, &stem.to_ascii_lowercase(), None) == Some("idle");
    candidates
        .into_iter()
        .filter_map(|(stem, context)| Some((default_idle_rank(context)?, base(stem), std::cmp::Reverse(stem))))
        .max()
        .map(|(_, _, std::cmp::Reverse(stem))| stem)
}

/// Perches, furniture, summons and talon grabs are scripted scenes; a clip that only plays there has no contract role.
fn playable_context(context: &ClipContext) -> Option<ClipContext> {
    if context.chains.is_empty() {
        return Some(context.clone());
    }
    let scene = |state: &str| {
        let state = state.to_ascii_lowercase();
        ["furniture", "perch", "summon", "kill_grab"].iter().any(|word| state.contains(word))
    };
    let chains: Vec<_> = context.chains.iter().filter(|chain| !chain.iter().any(|level| scene(&level.state))).cloned().collect();
    (!chains.is_empty()).then(|| ClipContext { generators: context.generators.clone(), chains })
}

/// The IDLE `AnimationEvent`s each special idle answers, by stem: idle events (never a stop, move or equip, which other roles'
/// requests carry) entering a state whose start states lead down to the clip. An event names the clip it reaches at its
/// shallowest level (the cow's `idleCowCallStart` moos; its tail layer a level down wags) and none when several share that
/// level (the dog's `Idle_Out` stands up from sitting and from lying).
pub fn special_idle_events<'a>(clips: impl IntoIterator<Item = (&'a str, &'a ClipContext)>) -> BTreeMap<&'a str, BTreeSet<String>> {
    // lowercased event -> (shallowest level, stems there, spelling)
    let mut best = BTreeMap::<String, (usize, Vec<&str>, String)>::new();
    for (stem, context) in clips {
        let mut depths = BTreeMap::<String, (usize, String)>::new();
        for chain in &context.chains {
            for (depth, level) in chain.iter().enumerate() {
                for event in level.events.iter().filter(|event| entering(event) && matches!(classify(event), Some(Class::Idle | Class::SpecialIdle))) {
                    let slot = depths.entry(event.to_ascii_lowercase()).or_insert((depth, event.clone()));
                    slot.0 = slot.0.min(depth);
                }
                if !level.start {
                    break;
                }
            }
        }
        for (key, (depth, spelling)) in depths {
            let slot = best.entry(key).or_insert((depth, Vec::new(), spelling));
            if depth < slot.0 {
                *slot = (depth, Vec::new(), slot.2.clone());
            }
            if depth == slot.0 {
                slot.1.push(stem);
            }
        }
    }
    let mut events = BTreeMap::<&str, BTreeSet<String>>::new();
    for (_, (_, stems, spelling)) in best {
        if let [stem] = stems[..] {
            events.entry(stem).or_default().insert(spelling);
        }
    }
    events
}

/// The event that picks this clip among its role's candidates: the attack or shout event entering its innermost
/// state (`attackStartBite`, `shoutStart`), or the landing phase (`approach`, `land`, `crash`).
pub fn clip_event(stem: &str, context: Option<&ClipContext>, role: &str) -> Option<String> {
    let stem = stem.to_ascii_lowercase();
    match role {
        "land" if stem.contains("crash") => Some("crash".into()),
        "land" if stem.contains("approach") => Some("approach".into()),
        "land" => Some("land".into()),
        "attack" | "power_attack" | "shout" => {
            let context = playable_context(context?)?;
            let picks = |event: &&String| entering(event) && matches!(classify(event), Some(Class::Attack | Class::PowerAttack | Class::Shout));
            context
                .chains
                .iter()
                .filter_map(|chain| chain.iter().find_map(|level| level.events.iter().filter(picks).min_by_key(|e| (e.len(), *e))))
                .min_by_key(|e| (e.len(), *e))
                .cloned()
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipRole {
    pub role: &'static str,
    pub set: &'static str,
    pub variant: &'static str,
}

pub fn clip_role(stem: &str, context: Option<&ClipContext>, root_speed: Option<f32>) -> Option<ClipRole> {
    let stem = stem.to_ascii_lowercase();
    // `special_*` clips are scripted scenes (dragon perches, Alduin, water dives); none has a contract role.
    if stem.starts_with("special_") {
        return None;
    }
    let playable = context.map(playable_context);
    let context = match &playable {
        Some(None) => return None,
        Some(Some(context)) => Some(context),
        None => None,
    };
    let named = classify(&stem).or_else(|| context.and_then(|c| c.generators.iter().find_map(|g| classify(g))));
    // A stance toggle played by both the draw and the sheathe states (the vampire lord's levitate start/end) is the
    // one its name's phase says.
    let phase = if stem.ends_with("end") || stem.ends_with("exit") || stem.ends_with("stop") {
        Some(Class::Unequip)
    } else if stem.ends_with("start") || stem.ends_with("enter") {
        Some(Class::Equip)
    } else {
        None
    };
    let from_graph = context.and_then(|context| graph_class(context, named.or(phase)));
    // Equip, recoil, getup and cast states blend from the idle or gait clip they leave; a clip whose own name is an
    // idle, gait, turn or hover keeps that, whatever transitional state also plays it (ice wraith `runf`, riekling
    // `mt_combatidle`).
    let base = classify(&stem).filter(|class| matches!(class, Class::Idle | Class::Locomotion | Class::Turn | Class::Hover));
    let class = match (from_graph, named) {
        (_, Some(Class::Skip)) => return None,
        // A landing the clip name calls an attack is the flight pounce.
        (Some(Class::Land), Some(Class::Attack)) => Class::Attack,
        // A bare `idle` clip is the base idle even where a graph enters it from getup or death states (horse, hagraven).
        _ if stem == "idle" => Class::Idle,
        // A bleedout or killmove state still has no role.
        (Some(graph), _) if graph.is_action() && graph != Class::Skip && base.is_some_and(|base| base != graph) => base.unwrap(),
        (Some(graph), _) if graph.is_action() => graph,
        (_, Some(named)) => named,
        (Some(graph), None) => graph,
        (None, None) => return None,
    };
    // Wounded loops, banking/climbing/diving flight and feathered stops have no contract role. A crash landing is
    // the injured landing.
    let innermost = || std::iter::once(stem.clone()).chain(context.into_iter().flat_map(|c| c.chains.iter().filter_map(|chain| chain.first()).map(|l| l.state.to_ascii_lowercase())));
    if class != Class::Land && innermost().any(|t| t.contains("injur") || t.contains("hurt")) {
        return None;
    }
    if ["bank", "ascend", "descend", "dive", "climb", "feather"].iter().any(|word| stem.contains(word)) {
        return None;
    }
    let refined = refine(class, named, &stem, root_speed)?;
    let texts = || std::iter::once(stem.clone()).chain(context.into_iter().flat_map(|c| c.chains.iter().flatten().map(|l| l.state.to_ascii_lowercase())));
    let hover = texts().any(|t| t.contains("hover"));
    let landing_from_flight = class == Class::Land && context.is_some_and(|c| c.chains.iter().flatten().flat_map(|l| &l.events).any(|e| e.to_ascii_lowercase().contains("fly")));
    let variant = if texts().any(|t| t.contains("swim")) {
        "swim"
    } else if hover || landing_from_flight || texts().any(|t| t.contains("fly") || t.contains("flight")) {
        "fly"
    } else {
        "normal"
    };
    // Flight graphs route roars, hits and shouts through the cruise states too; the bridge plays airborne actions from
    // a hover, and an airborne gait only when the clip name says it is one.
    if variant == "fly" && !hover {
        let allowed = match class {
            Class::Land | Class::Attack => true,
            Class::Locomotion => named == Some(Class::Locomotion),
            _ => false,
        };
        if !allowed {
            return None;
        }
    }
    let set = if stem.starts_with("1hm") {
        "1hm"
    } else if stem.starts_with("2hm") || stem.starts_with("2hw") {
        "2hm"
    } else {
        "default"
    };
    Some(ClipRole { role: refined, set, variant })
}

fn refine(class: Class, named: Option<Class>, stem: &str, root_speed: Option<f32>) -> Option<&'static str> {
    let has = |needle: &str| stem.contains(needle);
    let role = match class {
        Class::Death => "death",
        Class::GetUp => "getup",
        Class::Knockdown => "knockdown",
        Class::Stagger => "stagger",
        Class::Recoil => "recoil",
        Class::PowerAttack => "power_attack",
        // Approach run-ins lead into a pounce the bridge plays on its own.
        Class::Attack if has("approach") => return None,
        Class::Attack if named == Some(Class::PowerAttack) || has("power") => "power_attack",
        Class::Attack => "attack",
        Class::Ranged => "attack_ranged",
        Class::Cast => "cast",
        Class::Shout => "shout",
        Class::Block => "block",
        Class::Equip => "equip",
        Class::Unequip => "unequip",
        Class::Jump => "jump",
        // The bridge flies straight up and down: angled (45) and turning approaches, the long crash slide and its
        // getup, and a crash's own approach have no contract slot.
        Class::Land => {
            let turning = ["left", "right", "90", "180"].iter().any(|word| has(word));
            if turning || has("45") || has("crashlong") || has("getup") || has("recover") || (has("crash") && has("approach")) {
                return None;
            }
            "land"
        }
        Class::Takeoff if has("45") => return None,
        Class::Takeoff => "takeoff",
        Class::Hover => "hover",
        Class::SpecialIdle => "special_idle",
        Class::Idle => {
            // `1hmidle`: a weapon set's own base idle.
            let set_idle = ["1hm", "2hm", "2hw"].iter().any(|set| stem.strip_prefix(set).is_some_and(|rest| rest.trim_start_matches('_') == "idle"));
            let named_base = ["mtidle", "mt_idle", "mainidle", "main_idle"].iter().any(|prefix| stem.starts_with(prefix));
            let base = (stem == "idle" || set_idle || named_base) && !has("look") && !has("spice");
            if base { "idle" } else { "special_idle" }
        }
        Class::Turn => {
            if has("180") || has("flee") {
                return None;
            }
            if has("left") || has("l90") || stem.ends_with('l') {
                "turn_left"
            } else if has("right") || has("r90") || stem.ends_with('r') {
                "turn_right"
            } else {
                return None;
            }
        }
        Class::Locomotion => {
            // Turning gaits are spelled forwardl/forwardr, sometimes with a creature suffix (trotforwardl_wolf); strafes
            // and back steps also take a bare direction letter (frost atronach runl / runb, dragon priest mt_run_l, storm
            // atronach rootl, sabre cat strafelrun90), whose root travels sideways or back.
            let tokens: Vec<&str> = stem.split('_').collect();
            let gait = |token: &str| ["walk", "run", "root", "trot", "swim", "forward"].iter().any(|word| token.ends_with(word));
            let lettered = |letter: char| {
                tokens.iter().enumerate().any(|(i, token)| {
                    token.strip_suffix(letter).is_some_and(gait)
                        || (token.len() == 1 && token.starts_with(letter) && i > 0 && gait(tokens[i - 1]))
                        || token.starts_with(&format!("strafe{letter}"))
                })
            };
            let left = has("left") || lettered('l');
            let right = has("right") || lettered('r');
            // A glide is the slow airborne gait whatever its root travel.
            let slow = has("walk") || has("trot") || has("glide");
            let run = has("run") || has("fast") || has("sprint") || has("gallop") || (!slow && root_speed.is_some_and(|speed| speed > 250.0));
            // A gait that turns about (the slaughterfish's swim_left180, the sabre cat's reversalrun) has no contract role.
            if has("180") || has("reversal") {
                return None;
            }
            if has("backward") || has("back") || lettered('b') {
                if left || right { return None; }
                "backward"
            } else if left || right {
                // Diagonals, turning gaits and run strafes have no contract role.
                if has("forward") || run { return None; }
                if left { "strafe_left" } else { "strafe_right" }
            } else if has("sprint") || has("gallop") {
                "sprint"
            } else if run {
                "run"
            } else {
                "walk"
            }
        }
        Class::Skip => return None,
    };
    Some(role)
}

/// The role of a clip's mirror image (hkbClipGenerator FLAG_MIRROR): a left turn or strafe becomes a right one.
pub fn mirrored(role: &'static str) -> &'static str {
    match role {
        "turn_left" => "turn_right",
        "turn_right" => "turn_left",
        "strafe_left" => "strafe_right",
        "strafe_right" => "strafe_left",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::bridge::graph::StateLevel;

    fn role(stem: &str) -> Option<&'static str> {
        clip_role(stem, None, None).map(|r| r.role)
    }

    #[test]
    fn canine_names_and_weapon_sets() {
        assert_eq!(role("turncannedl90"), Some("turn_left"));
        assert_eq!(role("turncannedr90flee"), None);
        assert_eq!(role("trotforwardl"), None);
        assert_eq!(role("trotforward"), Some("walk"));
        assert_eq!(role("trotforwardl_wolf"), None);
        assert_eq!(role("idlecombat_barkrun"), Some("special_idle"));
        assert_eq!(role("runforward"), Some("run"));
        assert_eq!(role("sprintforward"), Some("sprint"));
        assert_eq!(role("idle"), Some("idle"));
        assert_eq!(role("jumpstart"), Some("jump"));
        assert_eq!(role("jumpland_sprint"), Some("land"));
        assert_eq!(role("jumpfall"), None);
        assert_eq!(role("trotforward"), Some("walk"));
        assert_eq!(role("jumpstart_sprint"), Some("jump"));
        assert_eq!(role("mt_batsprintleft"), None);
        assert_eq!(role("attackpowerforward"), Some("power_attack"));
        assert_eq!(role("mt_idle"), Some("idle"));
        assert_eq!(role("mainidle"), Some("idle"));
        assert_eq!(role("swim_left180"), None);
        assert_eq!(role("swimforward"), Some("walk"));
        assert_eq!(clip_role("swimforward", None, None).unwrap().variant, "swim");
        assert_eq!(clip_role("1hmattacka", None, None).unwrap(), ClipRole { role: "attack", set: "1hm", variant: "normal" });
        assert_eq!(clip_role("2hwattackpower", None, None).unwrap().set, "2hm");
    }

    #[test]
    fn graph_triggers_override_the_name() {
        let context = ClipContext {
            generators: ["Bite".to_string()].into(),
            chains: vec![vec![
                StateLevel { state: "BiteState".into(), events: vec!["attackPowerStartForward".into()], start: false },
                StateLevel { state: "Combat".into(), events: vec!["moveStart".into()], start: false },
            ]],
        };
        assert_eq!(clip_role("bite", Some(&context), None).unwrap().role, "power_attack");
        assert_eq!(clip_role("weird_clip", None, None), None);
        let walk = ClipContext { generators: ["Gait".to_string()].into(), chains: vec![vec![StateLevel { state: "Locomotion".into(), events: vec!["moveStart".into()], start: false }]] };
        assert_eq!(clip_role("gait_a", Some(&walk), Some(400.0)).unwrap().role, "run");
        assert_eq!(clip_role("gait_a", Some(&walk), Some(90.0)).unwrap().role, "walk");
    }

    fn chain(levels: &[(&str, &[&str])]) -> Vec<StateLevel> {
        levels.iter().map(|(state, events)| StateLevel { state: state.to_string(), events: events.iter().map(|e| e.to_string()).collect(), start: false }).collect()
    }

    #[test]
    fn idle_events_name_the_clip_their_state_starts() {
        let level = |state: &str, events: &[&str], start: bool| StateLevel { state: state.into(), events: events.iter().map(|e| e.to_string()).collect(), start };
        let context = |chains: Vec<Vec<StateLevel>>| ClipContext { generators: Default::default(), chains };
        // Shapes of the dog and cow graphs: a machine entered by the IDLE event, a layer under the body, two exits sharing an event.
        let clips = [
            ("dog_spice_sit_start", context(vec![vec![level("Sit_Start", &[], true), level("FullBodyIdles_Sitting", &["idleSitStart"], false)]])),
            ("idle_mooo", context(vec![vec![level("Cow_Call", &["idleCowCallStart"], false)]])),
            ("idle_tailwag", context(vec![vec![level("Tail", &[], true), level("Cow_Call", &["idleCowCallStart"], false)]])),
            ("dog_spice_lay_stop", context(vec![vec![level("Lay_Stop", &["Idle_Out"], false)]])),
            ("dog_spice_sit_stop", context(vec![vec![level("Sit_Stop", &["Idle_Out"], false)]])),
            ("combatidle", context(vec![vec![level("Combat", &["moveStop", "WeapEquip", "idleStop"], false)]])),
            ("sit_head1", context(vec![vec![level("Head", &[], false), level("Sit_Idle", &["idleHeadStart"], false)]])),
        ];

        let events = special_idle_events(clips.iter().map(|(stem, context)| (*stem, context)));

        let expected: BTreeMap<&str, BTreeSet<String>> =
            [("dog_spice_sit_start", ["idleSitStart".to_string()].into()), ("idle_mooo", ["idleCowCallStart".to_string()].into())].into();
        assert_eq!(events, expected);
    }

    #[test]
    fn flyer_rules_hover_shouts_landings_and_scenes() {
        let context = |chains: Vec<Vec<StateLevel>>| ClipContext { generators: Default::default(), chains };
        let hover_shout = context(vec![chain(&[("ST_Hover_Shout_Inhale", &[]), ("ST_Hover_Shout_Neck", &["shoutStart", "shoutStartFireball"]), ("ST_Hover", &[])])]);
        assert_eq!(clip_role("shout_hoverinhale", Some(&hover_shout), None), Some(ClipRole { role: "shout", set: "default", variant: "fly" }));
        assert_eq!(clip_event("shout_hoverinhale", Some(&hover_shout), "shout").as_deref(), Some("shoutStart"));
        let cruise_shout = context(vec![chain(&[("ST_Flight_Shout_Inhale", &[]), ("Flight_Default_Cruise_Neck_Shout", &["shoutStart"]), ("ST_Flight", &[])])]);
        assert_eq!(clip_role("shout_flightinhale", Some(&cruise_shout), None), None);
        let land = context(vec![chain(&[("ST_Land_Default_TouchDown", &["BeginLand"]), ("ST_Land", &["FlyStopDefault"])])]);
        assert_eq!(clip_role("mtlandvertical", Some(&land), None).unwrap().variant, "fly");
        assert_eq!(clip_role("mtlandverticalapproachleft90", Some(&land), None), None);
        assert_eq!(clip_role("mtattack_flightpounce", Some(&land), None).unwrap().role, "attack");
        assert_eq!(clip_event("mtland_crashshort", None, "land").as_deref(), Some("crash"));
        let perch = context(vec![chain(&[("ST_Perch_Tower_Stagger", &[]), ("ST_Perch", &[])])]);
        assert_eq!(clip_role("stagger_furn_tower", Some(&perch), None), None);
        let turn = context(vec![chain(&[("ST_Hover_TurnLeft", &[]), ("ST_Hover_Idle", &[])])]);
        assert_eq!(clip_role("mtflighthoverturnleft90", Some(&turn), None).unwrap().role, "turn_left");
        assert_eq!(role("mtforward_glide"), Some("walk"));
        assert_eq!(role("mtbankleft"), None);
    }

    fn started(levels: &[(&str, bool)]) -> Vec<StateLevel> {
        levels.iter().map(|(state, start)| StateLevel { state: state.to_string(), events: Vec::new(), start: *start }).collect()
    }

    #[test]
    fn default_idle_follows_the_graph_start_states() {
        let context = |chains: Vec<Vec<StateLevel>>| ClipContext { generators: Default::default(), chains };
        // Boar: the start states lead from the root to Default_Idle; the same clip is also the getup blend target.
        let boar = context(vec![
            started(&[("GetUpFromRagdoll", false)]),
            started(&[("Default_Idle", true), ("NonCombatIdleState", true), ("StandingState", true), ("RootAnimState", true)]),
        ]);
        let walk = context(vec![started(&[("ForwardWalkState", true), ("LocomotionState", false), ("RootAnimState", true)])]);
        let ambush = context(vec![started(&[("Ambush_Idle", true), ("Ambush_State", false), ("RootState", true)])]);
        let bleedout = context(vec![started(&[("Bleedout_Idle", true), ("BleedOutState", false), ("RootAnimState", true)])]);
        let combat = context(vec![started(&[("Combat_Idle_State", true), ("Combat_Standing_State", true), ("Root", true)])]);
        assert_eq!(default_idle([("mt_idle", &boar), ("walkforward", &walk), ("ambushidle", &ambush), ("bleedout_idle", &bleedout)]), Some("mt_idle"));
        assert_eq!(default_idle([("walkforward", &walk), ("ambushidle", &ambush), ("bleedout_idle", &bleedout)]), None);
        // Calm beats combat when both reach the root; a base idle name breaks a tie (dragon priest's Main_Idle blend).
        assert_eq!(default_idle([("combat_idle", &combat), ("mt_idle", &boar)]), Some("mt_idle"));
        assert_eq!(default_idle([("combat_idle", &combat)]), Some("combat_idle"));
        assert_eq!(default_idle([("staff_idle", &boar), ("mt_idle", &boar), ("mag_lh_idle", &boar)]), Some("mt_idle"));
    }

    #[test]
    fn transitional_states_do_not_take_a_shared_idle_or_gait() {
        let context = |chains: Vec<Vec<StateLevel>>| ClipContext { generators: Default::default(), chains };
        // Ice wraith: `runf` is its gait and also what its equip/unequip states blend from.
        let runf = context(vec![
            chain(&[("CombatIdleState", &["moveStop"]), ("CombatIdle", &["attackStop", "recoilStop"])]),
            chain(&[("CombatLocomotionState", &["moveStart"]), ("CombatIdle", &["attackStop", "recoilStop"])]),
            chain(&[("WeapEquip", &["weapEquip"]), ("IWBaseState", &["returnToDefault"])]),
            chain(&[("WeapUnEquip", &["weapUnequip"]), ("IWBaseState", &["returnToDefault"])]),
        ]);
        assert_eq!(clip_role("runf", Some(&runf), Some(400.0)).unwrap().role, "run");
        // Riekling: the combat idle loops in its idle state and is reused by the standing equip and unequip states.
        let combat_idle = context(vec![
            chain(&[("MSG_CombatIdleState", &["turnStop"]), ("StandingCombatIdleState", &["moveStop"]), ("CombatState", &["weapEquipOut"])]),
            chain(&[("MSG_StandingEquip_State", &["forceEquip", "weapEquip"]), ("CombatNonCombatState", &["returnToDefault"])]),
            chain(&[("MSG_UnEquipStanding_State", &["weapUnEquip"]), ("CombatNonCombatState", &["returnToDefault"])]),
        ]);
        assert_eq!(clip_role("mt_combatidle", Some(&combat_idle), None).unwrap().role, "special_idle");
        // The equip clip itself still equips; a weapon set's own idle is that set's base idle.
        assert_eq!(clip_role("mt_equip", Some(&combat_idle), None).unwrap().role, "equip");
        assert_eq!(clip_role("1hmidle", Some(&combat_idle), None), Some(ClipRole { role: "idle", set: "1hm", variant: "normal" }));
        // A stance toggle both draw and sheathe states play takes its name's phase; most chains outvote one.
        let toggle = context(vec![chain(&[("LevitateEnd_Equip", &["weapEquip"])]), chain(&[("LevitateEnd_Unequip", &["weapUnequip"])])]);
        assert_eq!(clip_role("levitate_end", Some(&toggle), None).unwrap().role, "unequip");
        assert_eq!(clip_role("levitate_start", Some(&toggle), None).unwrap().role, "equip");
        let concentration = context(vec![
            chain(&[("MLh_AimedCon_State", &[]), ("MLh_AimedConcentration", &["MLh_SpellAimedConcentrationStart"]), ("Casting", &[])]),
            chain(&[("MLh_SelfConcentrationLoop", &[]), ("MLh_SelfConcentration_State", &["MLh_SpellSelfConcentrationStart"]), ("Casting", &[])]),
            chain(&[("MLh_WardLoop", &["recoilStart"]), ("MLh_WardLoop_Root", &[]), ("MLh_Ward", &["MLh_WardStart"]), ("Casting", &[])]),
        ]);
        assert_eq!(clip_role("magleftconloop", Some(&concentration), None).unwrap().role, "cast");
    }
}
