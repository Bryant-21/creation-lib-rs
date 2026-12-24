use super::*;

const HEADERS: [(&str, &str); 4] = [
    ("ObjectReference.psc", "Scriptname ObjectReference\nActor[] Function GetFurnitureUsers(Bool abIgnoreReserved) Native\n"),
    (
        "Actor.psc",
        "Scriptname Actor extends ObjectReference\nBool Function SetWantSprinting(Bool abWantSprint) Native\nFunction TriggerCriticalEffect() Native\n",
    ),
    ("Debug.psc", "Scriptname Debug Hidden\nFunction ExecuteLocalConsole(String asCommand) Native Global\n"),
    ("Probe.psc", ""),
];

const PROBE: &str = "Scriptname Probe extends ObjectReference
Function Run(Actor akActor)
    Actor[] users = GetFurnitureUsers(True)
    akActor.SetWantSprinting(True)
    akActor.TriggerCriticalEffect()
    Debug.ExecuteLocalConsole(\"tgm\")
EndFunction
";

fn decompiled(fusion: Option<FusionNatives>) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (file, text) in HEADERS.iter().filter(|(_, text)| !text.is_empty()) {
        std::fs::write(dir.path().join(file), text).unwrap();
    }
    let imports = [dir.path().to_string_lossy().into_owned()];
    let compiled = crate::compiler::compile_source(PROBE, &imports, crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let options = DecompileOptions {
        fo4_api_compat: true,
        type_aliases: HashMap::from([("player".into(), "Actor".into())]),
        fusion_fo76: fusion.map(Arc::new),
        ..Default::default()
    };
    crate::emitter::emit_script(&decompile(&pex, &options).unwrap())
}

fn natives() -> FusionNatives {
    let row = |script: &str, function: &str, arity| ((script.to_owned(), function.to_owned()), arity);
    FusionNatives {
        // SetWantSprinting is owned by Player here: Player aliases onto Actor.
        functions: HashMap::from([
            row("objectreference", "getfurnitureusers", 1),
            row("player", "setwantsprinting", 1),
            row("debug", "executelocalconsole", 1),
        ]),
        ..Default::default()
    }
}

#[test]
fn fo76_calls_route_to_fusion_fo76() {
    let source = decompiled(Some(natives()));
    assert!(source.contains("Fusion:FO76.GetFurnitureUsers(Self, True)"), "{source}");
    assert!(source.contains("Fusion:FO76.SetWantSprinting(akActor, True)"), "{source}");
    assert!(source.contains("Fusion:FO76.ExecuteLocalConsole(\"tgm\")"), "{source}");
    // Not in the map (pending): left as written.
    assert!(source.contains("akActor.TriggerCriticalEffect()"), "{source}");
}

const STARFIELD_PROBE: &str = "Scriptname Probe extends ObjectReference
Helper Property H Auto
Function Run(Actor akActor)
    Actor[] users = GetFurnitureUsers(True)
    akActor.TriggerCriticalEffect()
    Debug.ExecuteLocalConsole(\"tgm\")
    Helper.Go()
EndFunction
Event Helper.OnDone(Helper akSender, Var[] akArgs)
EndEvent
";

#[test]
fn starfield_calls_route_and_scripts_move_into_the_namespace() {
    let dir = tempfile::tempdir().unwrap();
    for (file, text) in HEADERS.iter().filter(|(_, text)| !text.is_empty()) {
        std::fs::write(dir.path().join(file), text).unwrap();
    }
    std::fs::write(dir.path().join("Helper.psc"), "Scriptname Helper extends ScriptObject\nCustomEvent OnDone\nFunction Go() Global\nEndFunction\n").unwrap();
    std::fs::write(dir.path().join("ScriptObject.psc"), "Scriptname ScriptObject Native Hidden\n").unwrap();
    let imports = [dir.path().to_string_lossy().into_owned()];
    let compiled = crate::compiler::compile_source(STARFIELD_PROBE, &imports, crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let row = |script: &str, function: &str| (script.to_owned(), function.to_owned());
    let fusion = FusionNatives {
        functions: HashMap::from([
            (row("objectreference", "getfurnitureusers"), 1),
            (row("actor", "triggercriticaleffect"), 0),
            (row("debug", "executelocalconsole"), 1),
        ]),
        script: "Fusion:Starfield".into(),
        routes: HashMap::from([
            (row("objectreference", "getfurnitureusers"), FusionRoute { script: None, function: "GetFurnitureUsers".into(), arity: 0, pad: Vec::new(), noop: None, ..Default::default() }),
            (row("debug", "executelocalconsole"), FusionRoute { script: Some("Fusion:FO76".into()), function: "ExecuteConsole".into(), arity: 1, pad: vec![LiteralValue::Bool(false)], noop: None, ..Default::default() }),
        ]),
        ..Default::default()
    };
    let options = DecompileOptions {
        fusion_fo76: Some(Arc::new(fusion)),
        script_namespace: Some(Arc::new(ScriptNamespace { prefix: "Starfield".into(), scripts: ["probe".into(), "helper".into()].into() })),
        ..Default::default()
    };
    // The FO4 compiler lowercases type names in this PEX; compare case-insensitively.
    let source = crate::emitter::emit_script(&decompile(&pex, &options).unwrap()).to_lowercase();
    for expected in [
        "Scriptname Starfield:Probe Extends ObjectReference",
        "Starfield:Helper Property H Auto",
        "users = Self.GetFurnitureUsers()",
        "Fusion:Starfield.TriggerCriticalEffect(akActor)",
        "Fusion:FO76.ExecuteConsole(\"tgm\", False)",
        "Starfield:Helper.Go()",
        "Event Starfield:Helper.OnDone(Starfield:Helper akSender",
    ] {
        assert!(source.contains(&expected.to_lowercase()), "{expected}:\n{source}");
    }
}

#[test]
fn unimplemented_calls_drop_to_neutral_values_and_still_compile() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ObjectReference.psc"), "Scriptname ObjectReference\nFunction Disable() Native\n").unwrap();
    std::fs::write(
        dir.path().join("Actor.psc"),
        "Scriptname Actor extends ObjectReference\nActor Function GetShip() Native\nFunction Pay() Native\nBool Function Ready() Native\n",
    )
    .unwrap();
    let probe = "Scriptname Probe extends ObjectReference
Function Run(Actor akActor)
    akActor.GetShip().Disable()
    akActor.Pay()
    If akActor.Ready()
        Disable()
    EndIf
EndFunction
";
    let imports = [dir.path().to_string_lossy().into_owned()];
    let compiled = crate::compiler::compile_source(probe, &imports, crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let row = |function: &str| ("actor".to_owned(), function.to_owned());
    let noop = |value| FusionRoute { script: None, function: String::new(), arity: 0, pad: Vec::new(), noop: Some(value), ..Default::default() };
    let mut fusion = FusionNatives {
        functions: HashMap::from([(row("getship"), 0), (row("pay"), 0), (row("ready"), 0)]),
        routes: HashMap::from([
            (row("getship"), noop(LiteralValue::Null)),
            (row("pay"), noop(LiteralValue::Null)),
            (row("ready"), noop(LiteralValue::Bool(false))),
        ]),
        // A ported script defining Pay owns it: the call stays.
        declared: [row("pay")].into(),
        ..Default::default()
    };
    // An aliased source type's dropped Disable must not shadow ObjectReference.Disable on an Actor receiver.
    let ship = ("spaceshipreference".to_owned(), "disable".to_owned());
    fusion.functions.insert(ship.clone(), 0);
    fusion.routes.insert(ship, noop(LiteralValue::Null));
    fusion.functions.insert(("objectreference".into(), "disable".into()), 0);
    fusion.routes.insert(("objectreference".into(), "disable".into()), FusionRoute { script: None, function: "Disable".into(), arity: 0, pad: Vec::new(), noop: None, ..Default::default() });
    let options = DecompileOptions {
        fusion_fo76: Some(Arc::new(fusion)),
        type_aliases: HashMap::from([("spaceshipreference".into(), "Actor".into())]),
        ..Default::default()
    };
    let source = crate::emitter::emit_script(&decompile(&pex, &options).unwrap());
    let lower = source.to_lowercase();
    assert!(!lower.contains("getship(") && !lower.contains("ready("), "{source}");
    assert!(!lower.contains("none."), "{source}");
    assert!(lower.contains("akactor.pay()"), "{source}");
    assert_eq!(lower.matches("disable()").count(), 2, "{source}");
    let recompiled = crate::compiler::compile_source(&source, &imports, crate::profile::Game::Fo4, None);
    assert!(recompiled.ok, "{:?}\n{source}", recompiled.diagnostics);
}

#[test]
fn starfield_events_take_fo4_signatures() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ObjectReference.psc"), "Scriptname ObjectReference\n").unwrap();
    std::fs::write(dir.path().join("Actor.psc"), "Scriptname Actor extends ObjectReference\n").unwrap();
    std::fs::write(dir.path().join("MagicEffect.psc"), "Scriptname MagicEffect\n").unwrap();
    std::fs::write(dir.path().join("ActiveMagicEffect.psc"), "Scriptname ActiveMagicEffect\n").unwrap();
    let probe = "Scriptname Probe extends ActiveMagicEffect
Event OnEffectStart(ObjectReference akTarget, Actor akCaster, MagicEffect akBaseEffect, Float afMagnitude, Float afDuration)
    MagicEffect m = akBaseEffect
    Float f = afMagnitude
EndEvent
";
    let compiled = crate::compiler::compile_source(probe, &[dir.path().to_string_lossy().into_owned()], crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let options = DecompileOptions { starfield_events: true, ..Default::default() };
    let source = crate::emitter::emit_script(&decompile(&pex, &options).unwrap()).to_lowercase();
    assert!(source.contains("event oneffectstart(actor aktarget, actor akcaster)"), "{source}");
    assert!(source.contains("akbaseeffect = self.getbaseobject()"), "{source}");
    assert!(source.contains("afmagnitude = 0.0"), "{source}");
}

#[test]
fn starfield_story_events_become_story_script_events() {
    let starfield = tempfile::tempdir().unwrap();
    let fo4 = tempfile::tempdir().unwrap();
    for dir in [&starfield, &fo4] {
        std::fs::write(dir.path().join("Form.psc"), "Scriptname Form\n").unwrap();
        std::fs::write(dir.path().join("Location.psc"), "Scriptname Location extends Form\n").unwrap();
        std::fs::write(dir.path().join("Keyword.psc"), "Scriptname Keyword extends Form\n").unwrap();
        std::fs::write(dir.path().join("ObjectReference.psc"), "Scriptname ObjectReference extends Form\nFunction Disable()\nEndFunction\n").unwrap();
    }
    std::fs::write(
        starfield.path().join("Quest.psc"),
        "Scriptname Quest extends Form\nEvent OnStoryExploredLocation(Location akOldLocation)\nEndEvent\nEvent OnStoryShipDock(ObjectReference akDockingShip, ObjectReference akDockTargetShip, Bool abDocking)\nEndEvent\nFunction Stop()\nEndFunction\n",
    )
    .unwrap();
    std::fs::write(
        fo4.path().join("Quest.psc"),
        "Scriptname Quest extends Form\nEvent OnStoryScript(Keyword akKeyword, Location akLocation, ObjectReference akRef1, ObjectReference akRef2, Int aiValue1, Int aiValue2)\nEndEvent\nFunction Stop()\nEndFunction\n",
    )
    .unwrap();
    let probe = "Scriptname Probe extends Quest
Location Property Seen Auto
Event OnStoryExploredLocation(Location akOldLocation)
    Seen = akOldLocation
    Stop()
EndEvent
Event OnStoryShipDock(ObjectReference akDockingShip, ObjectReference akDockTargetShip, Bool abDocking)
    If abDocking
        akDockTargetShip.Disable()
    EndIf
EndEvent
";
    let compiled = crate::compiler::compile_source(probe, &[starfield.path().to_string_lossy().into_owned()], crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let options = DecompileOptions { starfield_events: true, ..Default::default() };
    let source = crate::emitter::emit_script(&decompile(&pex, &options).unwrap());
    let lower = source.to_lowercase();
    assert!(lower.contains("event onstoryscript(keyword b21keyword, location b21location, objectreference b21ref1, objectreference b21ref2, int b21value1, int b21value2)"), "{source}");
    assert!(lower.contains("location akoldlocation = b21location"), "{source}");
    assert!(lower.contains("event onstoryshipdock("), "the second story event keeps its name: {source}");
    let only_first = source.split("Event OnStoryShipDock").next().unwrap().to_string() + "\n";
    let recompiled = crate::compiler::compile_source(&only_first, &[fo4.path().to_string_lossy().into_owned()], crate::profile::Game::Fo4, None);
    assert!(recompiled.ok, "{:?}\n{only_first}", recompiled.diagnostics);
}

#[test]
fn ship_dock_reads_its_refs_and_docking_flag() {
    let mut params = ["akDockingShip", "akDockTargetShip", "abDocking"]
        .iter()
        .zip(["ObjectReference", "ObjectReference", "Bool"])
        .map(|(n, ty)| crate::ast::Parameter { name: (*n).into(), ty: ty.into(), default: None, pos: Default::default() })
        .collect::<Vec<_>>();
    let use_all = |n: &str| crate::ast::Stmt::ExprStmt { expr: crate::ast::Expr::NameExpr { name: n.into(), pos: Default::default() }, pos: Default::default() };
    let mut body = vec![use_all("akDockingShip"), use_all("akDockTargetShip"), use_all("abDocking")];
    assert!(super::super::story_event_to_script("OnStoryShipDock", &mut params, &mut body));
    let script = crate::ast::ScriptNode { name: "P".into(), events: vec![crate::ast::EventDef { name: "OnStoryScript".into(), params, is_native: false, docstring: String::new(), body, pos: Default::default() }], ..Default::default() };
    let text = crate::emitter::emit_script(&script).to_lowercase();
    for expected in ["objectreference akdockingship = b21ref1", "objectreference akdocktargetship = b21ref2", "bool abdocking = b21value1 != 0"] {
        assert!(text.contains(expected), "{expected}:\n{text}");
    }
}

#[test]
fn lengths_go_to_the_target_units_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let walker = "Scriptname Walker\nFloat Function Range(Walker other) Native\nFunction Offset(Walker other, Float x) Native\n";
    std::fs::write(dir.path().join("Walker.psc"), walker).unwrap();
    let probe = "Scriptname Probe extends Walker
Bool Function Near(Walker other, Float extra)
    Offset(other, 2.0)
    other.Offset(Self, extra + 1.0)
    Return other.Range(Self) < 3.0
EndFunction
";
    let compiled = crate::compiler::compile_source(probe, &[dir.path().to_string_lossy().into_owned()], crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let key = |function: &str| ("walker".to_owned(), function.to_owned());
    let lengths = |args, result| Lengths { args, result, scale: 70.0 };
    let fusion = FusionNatives {
        functions: HashMap::from([(key("range"), 1), (key("offset"), 2)]),
        lengths: HashMap::from([(key("range"), lengths(&[], true)), (key("offset"), lengths(&[1], false))]),
        ..Default::default()
    };
    let options = DecompileOptions { fusion_fo76: Some(Arc::new(fusion)), ..Default::default() };
    let text = crate::emitter::emit_script(&decompile(&parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap(), &options).unwrap());
    for wanted in ["other, 140.0)", "(extra + 1.0) * 70.0)", "/ 70.0"] {
        assert!(text.contains(wanted), "{wanted} missing in\n{text}");
    }
}

#[test]
fn starfield_only_events_of_a_state_are_declared_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Tank.psc"), "Scriptname Tank\nEvent OnDestroyed(Int aiStage)\nEndEvent\n").unwrap();
    let probe = "Scriptname Probe extends Tank
State Flying
Event OnDestroyed(Int aiStage)
    GotoState(\"\")
EndEvent
EndState
";
    let compiled = crate::compiler::compile_source(probe, &[dir.path().to_string_lossy().into_owned()], crate::profile::Game::Fo4, None);
    assert!(compiled.ok, "{:?}", compiled.diagnostics);
    let pex = parse_pex_bytes(&compiled.pex_bytes.unwrap()).unwrap();
    let options = DecompileOptions { starfield_events: true, ..Default::default() };
    let script = decompile(&pex, &options).unwrap();
    assert!(script.events.iter().any(|e| e.name == "OnDestroyed" && e.params.len() == 1 && e.body.is_empty()));
    assert_eq!(script.states[0].events.len(), 1);
}
