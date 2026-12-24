use fnv_script_native::context::{FnvScriptContext, SymbolMetadata, TargetMetadata};
use fnv_script_native::emit::emit_psc;
use fnv_script_native::function_map::FunctionMap;
use fnv_script_native::lower::{IrStmt, lower};
use fnv_script_native::parser::parse_script;
use std::collections::HashMap;

fn context() -> FnvScriptContext {
    let mut target = TargetMetadata::for_extends("Actor");
    target.insert_symbol(
        "SynthScatterIdle",
        SymbolMetadata::new("SynthScatterIdle", "Idle"),
    );
    FnvScriptContext {
        function_map: FunctionMap::from_yaml(
            r#"
PlayIdle:
  papyrus: "(Self as Actor).PlayIdle({arg0} as Idle)"
  arg_kinds: [formkey]
  return_kind: bool
GetDistance:
  papyrus: "{self}.GetDistance({arg0})"
  arg_kinds: [object_reference]
  return_kind: float
GetSecondsPassed:
  papyrus: "B21GameModeDelta"
  arg_kinds: []
  return_kind: float
Player:
  papyrus: "Game.GetPlayer()"
  arg_kinds: []
  return_kind: actor
Disable:
  papyrus: "{self}.Disable()"
  arg_kinds: []
MarkForDelete:
  papyrus: "{self}.Delete()"
  arg_kinds: []
Kill:
  papyrus: "({self} as Actor).Kill({arg0} as Actor)"
  arg_kinds: [object_reference]
"#,
        )
        .unwrap(),
        actor_value_map: HashMap::new(),
        mod_prefix: "B21".into(),
        strict: true,
        script_class_name: "B21_Raven".into(),
        papyrus_extends: "Actor".into(),
        target,
    }
}

#[test]
fn synthetic_flyer_keeps_hit_trigger_and_same_tick_elapsed_time() {
    let script = parse_script(include_str!("fixtures/SynthFlyerScript.geck")).unwrap();
    let module = lower(&script, &context()).unwrap();
    let psc = emit_psc(&module);
    assert_eq!(
        psc.matches("fScatterTime = (fScatterTime - B21GameModeDelta)")
            .count(),
        2
    );
    assert_eq!(
        psc.matches("B21GameModeCurrentClock = Fusion:GameMode.GetGameModeClock()")
            .count(),
        1
    );
    assert_eq!(
        psc.matches("B21GameModeLastClock = Fusion:GameMode.GetGameModeClock()")
            .count(),
        2
    );
    assert!(psc.contains("B21GameModeDelta = (B21GameModeCurrentClock - B21GameModeLastClock)"));
    assert!(psc.contains("Self.GetDistance(Game.GetPlayer()) >= 400"));
    assert!(psc.contains("Self.Disable()\n"));
    assert!(psc.contains("Self.Delete()\n"));
    let hit = module
        .events
        .iter()
        .find(|event| event.name == "OnHit")
        .unwrap();
    assert_eq!(hit.params.len(), 9);
    assert!(matches!(&hit.body[0], IrStmt::Expr(value) if value == "RegisterForHitEvent(Self)"));
    assert!(
        matches!(&hit.body[1], IrStmt::Expr(value) if value.contains("PlayIdle(SynthScatterIdle as Idle)"))
    );
    for name in ["OnInit", "OnLoad"] {
        let lifecycle = module
            .events
            .iter()
            .find(|event| event.name == name)
            .unwrap();
        assert!(
            matches!(&lifecycle.body[0], IrStmt::Expr(value) if value == "RegisterForHitEvent(Self)")
        );
    }
}

#[test]
fn source_combat_blocks_share_event_with_distinct_state_guards() {
    let script = parse_script("Short fighting\nBegin OnStartCombat Player\nSet fighting to 1\nEnd\nBegin OnCombatEnd\nSet fighting to 0\nEnd").unwrap();
    let module = lower(&script, &context()).unwrap();
    let event = module
        .events
        .iter()
        .find(|event| event.name == "OnCombatStateChanged")
        .unwrap();
    assert_eq!(module.events.len(), 1);
    assert_eq!(
        event.params,
        vec![
            ("akTarget".into(), "Actor".into()),
            ("aeCombatState".into(), "Int".into())
        ]
    );
    assert!(
        matches!(&event.body[0], IrStmt::If { cond, then_branch, .. } if cond == "(aeCombatState == 1)" && matches!(&then_branch[0], IrStmt::If { cond, .. } if cond == "(akTarget == Game.GetPlayer())"))
    );
    assert!(matches!(&event.body[1], IrStmt::If { cond, .. } if cond == "(aeCombatState == 0)"));
}

#[test]
fn elapsed_time_samples_in_any_block_with_unambiguous_private_state() {
    let script =
        parse_script("Float elapsed\nBegin OnHit\nSet elapsed to GetSecondsPassed\nEnd").unwrap();
    let psc = emit_psc(&lower(&script, &context()).unwrap());
    assert!(psc.contains("elapsed = B21GameModeDelta"), "{psc}");
    let script = parse_script(
        "Float B21GameModeDelta\nBegin GameMode\nSet B21GameModeDelta to GetSecondsPassed\nEnd",
    )
    .unwrap();
    assert!(
        lower(&script, &context())
            .unwrap_err()
            .to_string()
            .contains("collides")
    );
    let script = parse_script("Begin GameMode\nReturn\nEnd").unwrap();
    let psc = emit_psc(&lower(&script, &context()).unwrap());
    assert!(!psc.contains("GetGameModeClock") && psc.contains("CanRunGameMode()"), "{psc}");
}

#[test]
fn kill_preserves_explicit_source_dismember_part() {
    let script =
        parse_script("Ref victim\nBegin OnHit\nKill\nKill Player\nvictim.Kill Player 0\nEnd")
            .unwrap();
    let psc = emit_psc(&lower(&script, &context()).unwrap());
    assert!(psc.contains("(Self as Actor).Kill()"));
    assert!(psc.contains("(Self as Actor).Kill(Game.GetPlayer() as Actor)"));
    assert!(psc.contains(
        "B21_ConversionCreature.KillActorWithLimb(victim as Actor, Game.GetPlayer() as Actor, 0)"
    ));
    let unsupported = parse_script("Begin OnHit\nKill Player 0 1 2\nEnd").unwrap();
    let lowered = lower(&unsupported, &context());
    assert!(lowered.is_err(), "{lowered:?}");
}

#[test]
fn native_creature_frames_rearm_early_returns_and_cancel_on_unload() {
    let mut ctx = context();
    ctx.target.game_mode_native_frames = true;
    let script =
        parse_script("Begin GameMode\nIf GetDistance Player > 20\nReturn\nEndIf\nEnd").unwrap();
    let module = lower(&script, &ctx).unwrap();
    let psc = emit_psc(&module);
    assert!(!psc.contains("StartTimer("));
    assert_eq!(
        psc.matches("Fusion:GameMode.RequestNextGameMode(Self, 0)")
            .count(),
        5
    );
    let unload = module
        .events
        .iter()
        .find(|event| event.name == "OnUnload")
        .unwrap();
    assert_eq!(unload.body.len(), 2);
    assert!(
        matches!(&unload.body[1], IrStmt::Expr(value) if value == "Fusion:GameMode.CancelGameMode(Self)")
    );
}

#[test]
fn leading_decimal_thresholds_parse_without_losing_member_access() {
    let tokens = fnv_script_native::lexer::tokenize(
        "GetHealthPercentage <= .5\nSet quest.count to quest.count + -.1",
    )
    .unwrap();
    assert_eq!(
        tokens
            .iter()
            .filter(|token| matches!(token.kind, fnv_script_native::lexer::TokenKind::Punct('.')))
            .count(),
        2
    );
    assert!(tokens.iter().any(|token| matches!(token.kind, fnv_script_native::lexer::TokenKind::FloatLit(value) if value == 0.5)));
    assert!(tokens.iter().any(|token| matches!(token.kind, fnv_script_native::lexer::TokenKind::FloatLit(value) if value == -0.1)));
    parse_script(include_str!("fixtures/SynthBlastBugScript.geck")).unwrap();
}

#[test]
fn synthetic_cloaker_event_declarations_have_persistent_script_storage() {
    let script = parse_script(include_str!("fixtures/SynthCloakerScript.geck")).unwrap();
    for name in ["selfRef", "foeRef"] {
        assert!(script.variables.iter().any(|variable| variable.name == name && variable.ty == fnv_script_native::ast::VarType::Ref));
    }
    assert_eq!(script.variables.len(), 7);
    assert_eq!(script.blocks.len(), 5);
    let source = "Begin OnLoad\nIf 1\nRef storedTarget\nEndIf\nEnd\nBegin OnDeath\nSet storedTarget to Player\nEnd";
    let script = parse_script(source).unwrap();
    assert_eq!(script.variables[0].name, "storedTarget");
    let psc = emit_psc(&lower(&script, &context()).unwrap());
    assert!(psc.contains("ObjectReference Property storedTarget Auto"));
    assert!(psc.contains("storedTarget = Game.GetPlayer()"));
}

/// A `set` of a variable a package condition reads re-evaluates the package's actors, for the script's own
/// variable and a placed ref's script variable only.
#[test]
fn sets_of_package_condition_variables_re_evaluate_the_package_actors() {
    let mut ctx = context();
    ctx.target.insert_symbol("SynthTalkerRef", SymbolMetadata::new("SynthTalkerRef", "Actor").with_member_cast("FNV_FO3_S_000A04").with_member("talking", "talking"));
    let evaluate = "FNV_FO3_EvaluatePackage.Of(0x1A1B23, \"FalloutNV.esm\")";
    ctx.target.insert_package_watcher("", "greet", evaluate.into());
    ctx.target.insert_package_watcher("FNV_FO3_S_000A04", "talking", evaluate.into());
    let script = parse_script("short greet\nshort other\nBegin OnActivate\nset greet to 1\nset other to 1\nset SynthTalkerRef.talking to 1\nEnd").unwrap();
    let psc = emit_psc(&lower(&script, &ctx).unwrap());
    assert_eq!(psc.matches(evaluate).count(), 2, "{psc}");
    assert!(psc.contains(&format!("greet = 1\n    {evaluate}")), "{psc}");
    assert!(psc.contains(&format!(".talking = 1\n    {evaluate}")), "{psc}");
}
