use fnv_script_native::context::{FnvScriptContext, PropertyKind, SymbolMetadata, TargetMetadata};
use fnv_script_native::emit::emit_psc;
use fnv_script_native::error::FnvScriptError;
use fnv_script_native::function_map::FunctionMap;
use fnv_script_native::lower::lower;
use fnv_script_native::parser::parse_script;
use std::collections::HashMap;

fn context(map_yaml: &str, extends: &str) -> FnvScriptContext {
    FnvScriptContext {
        function_map: FunctionMap::from_yaml(map_yaml).unwrap(),
        actor_value_map: HashMap::new(),
        mod_prefix: "B21_T".into(),
        strict: true,
        script_class_name: "B21_T_S_000A01".into(),
        papyrus_extends: extends.into(),
        target: TargetMetadata::for_extends(extends),
    }
}

#[test]
fn quest_script_lowers_prefix_calls_members_and_recurring_quest_timer() {
    let source = r#"scn SynthRescueQuestScript

Short NumCaptives
Short CaptivesFreed
Short CaptivesDead
Short CaptiveStorVar
Short GreetingDone
Short DoOnce

BEGIN GameMode
    If DoOnce ==1
        Return
    Elseif (SynthCommanderREF.GetDead == 1)
        setStage SynthRescue 110
    Elseif (CaptivesDead == 1)
        set DoOnce to 1
    Elseif (NumCaptives == 2) && (CaptivesFreed !=1)
        set CaptivesFreed to 1
    ElseIf (CaptivesFreed == 1) && (getStage SynthRescue == 10)
        setStage SynthRescue 20
        set DoOnce to 1
    EndIf
End"#;
    let map = r#"
GetDead:
  papyrus: "{self}.IsDead()"
  arg_kinds: []
  return_kind: bool
GetStage:
  papyrus: "{arg0}.GetStage()"
  arg_kinds: [quest]
  return_kind: int
SetStage:
  papyrus: "{arg0}.SetStage({arg1})"
  arg_kinds: [quest, int]
  return_kind: void
"#;
    let mut ctx = context(map, "Quest");
    ctx.target.insert_symbol(
        "SynthRescue",
        SymbolMetadata::new("Self", "B21_T_S_000A01")
            .with_static_record_kind("quest")
            .with_member("CaptivesDead", "CaptivesDead")
            .with_member("NumCaptives", "NumCaptives")
            .intrinsic(),
    );
    ctx.target.insert_symbol(
        "SynthCommanderREF",
        SymbolMetadata::new("SynthCommanderREF", "Actor"),
    );
    ctx.target.insert_symbol(
        "CompanionQuest",
        SymbolMetadata::new("CompanionQuest", "Quest"),
    );

    let module = lower(&parse_script(source).unwrap(), &ctx).unwrap();
    assert_eq!(
        module
            .properties
            .iter()
            .find(|property| property.name == "CaptivesDead")
            .unwrap()
            .kind,
        PropertyKind::MutableState
    );
    assert_eq!(
        module
            .properties
            .iter()
            .find(|property| property.name == "SynthCommanderREF")
            .unwrap()
            .kind,
        PropertyKind::ExternalBinding
    );
    assert_eq!(
        module
            .properties
            .iter()
            .find(|property| property.name == "CompanionQuest")
            .unwrap()
            .kind,
        PropertyKind::ExternalBinding
    );
    let psc = emit_psc(&module);

    assert!(psc.contains("ScriptName B21_T_S_000A01 extends Quest"));
    assert!(psc.contains("Int Property CaptivesDead Auto"));
    assert!(psc.contains("Int Property NumCaptives Auto Conditional"));
    assert!(psc.lines().next().unwrap().ends_with(" Conditional"));
    assert!(!psc.contains("Int Property CaptivesDead Auto Const"));
    assert!(!psc.contains("Int Property NumCaptives Auto Const"));
    assert!(psc.contains("Actor Property SynthCommanderREF Auto Const"));
    assert!(psc.contains("Quest Property CompanionQuest Auto Const"));
    assert!(!psc.contains("Mandatory"));
    assert!(psc.contains("Event OnQuestInit()\n    StartTimer(1.0, 0)"));
    assert!(psc.contains("Event OnTimer(Int aiTimerID)"));
    assert!(psc.contains("((SynthCommanderREF.IsDead() as Int) == 1)"));
    assert!(psc.contains("Self.SetStage(110)"));
    assert!(psc.contains("(Self.GetStage() == 10)"));
    assert!(psc.contains("StartTimer(1.0, 0)\n            Return"));
    assert_eq!(psc.matches("Event OnTimer(").count(), 1);
    assert!(!psc.contains("Event OnInit()"));
    assert!(!psc.contains("Event OnLoad()"));
}

#[test]
fn else_condition_is_a_plain_else() {
    let source = r#"scn SynthCaptive
Short Freed
Short DoOnce

BEGIN OnLoad
    if ( Freed == 1 )
        set DoOnce to 1
    else (  Freed == 0 )
        set DoOnce to 0
    endif
END"#;

    let psc = emit_psc(
        &lower(
            &parse_script(source).unwrap(),
            &context("", "ObjectReference"),
        )
        .unwrap(),
    );
    // The GECK ignores what follows `else`: the compiled script has a plain else (opcode 0x17, length 2) here.
    assert!(psc.contains("\n    Else\n") && !psc.contains("ElseIf"), "{psc}");

    let unconditional = "short Freed\nshort DoOnce\nBegin OnLoad\n    if Freed == 1\n        set DoOnce to 1\n    else\n        set DoOnce to 0\n    endif\nEnd";
    let psc = emit_psc(
        &lower(
            &parse_script(unconditional).unwrap(),
            &context("", "ObjectReference"),
        )
        .unwrap(),
    );
    assert!(psc.contains("\n    Else\n"));
    assert!(!psc.contains("ElseIf (Freed == 0)"));

    let words = "short Freed\nshort DoOnce\nBegin OnLoad\nif Freed == 1\nset DoOnce to 1\nelse Freed == 0\nset DoOnce to 0\nendif\nEnd";
    let psc = emit_psc(&lower(&parse_script(words).unwrap(), &context("", "ObjectReference")).unwrap());
    assert!(psc.contains("\n    Else\n") && !psc.contains("ElseIf"), "{psc}");

    for else_line in [
        "else ()",
        "else (Freed == 0",
        "else (Freed == 0) set DoOnce to 0",
        "else (Freed == 0))",
    ] {
        let source = format!(
            "short Freed\nshort DoOnce\nBegin OnLoad\nif Freed == 1\nset DoOnce to 1\n{else_line}\nset DoOnce to 0\nendif\nEnd"
        );
        let psc = emit_psc(&lower(&parse_script(&source).unwrap(), &context("", "ObjectReference")).unwrap());
        assert!(psc.contains("\n    Else\n") && !psc.contains("ElseIf"), "{else_line}: {psc}");
    }
}

#[test]
fn legal_event_signatures_merge_duplicate_death_blocks_and_apply_filters() {
    let source = r#"scn SynthCaptive
short Freed

BEGIN OnLoad
END

BEGIN OnActivate
END

BEGIN OnDeath
    set Freed to 1
END

Begin OnDeath player
    set Freed to 2
END

Begin OnTriggerEnter Player
    set Freed to 3
End"#;
    let map = r#"
Player:
  papyrus: "Game.GetPlayer()"
  arg_kinds: []
  return_kind: actor
"#;
    let psc = emit_psc(&lower(&parse_script(source).unwrap(), &context(map, "Actor")).unwrap());

    assert!(psc.contains("Event OnLoad()"));
    assert!(psc.contains("Event OnActivate(ObjectReference akActionRef)"));
    assert!(psc.contains("Event OnDeath(Actor akKiller)"));
    assert!(psc.contains("Event OnTriggerEnter(ObjectReference akActionRef)"));
    assert_eq!(psc.matches("Event OnDeath(").count(), 1);
    assert!(psc.contains("If (akKiller == Game.GetPlayer())"));
    assert!(psc.contains("If (akActionRef == Game.GetPlayer())"));
}

#[test]
fn unsupported_command_and_member_fail_closed() {
    let command_source = r#"Begin OnTriggerEnter Player
    SynthCommanderREF.AddScriptPackage SynthCommanderDialoguePackage
End"#;
    let player_map = r#"
Player:
  papyrus: "Game.GetPlayer()"
  arg_kinds: []
  return_kind: actor
"#;
    let mut command_ctx = context(player_map, "ObjectReference");
    command_ctx.target.insert_symbol(
        "SynthCommanderREF",
        SymbolMetadata::new("SynthCommanderREF", "Actor"),
    );
    command_ctx.target.insert_symbol(
        "SynthCommanderDialoguePackage",
        SymbolMetadata::new("SynthCommanderDialoguePackage", "Package"),
    );
    let err = lower(&parse_script(command_source).unwrap(), &command_ctx).unwrap_err();
    assert!(matches!(
        err,
        FnvScriptError::Translate { kind: "function", ref name }
            if name == "AddScriptPackage"
    ));

    let member_source = r#"Begin OnDeath
    set SynthRescue.CaptivesDead to 1
End"#;
    let err = lower(&parse_script(member_source).unwrap(), &context("", "Actor")).unwrap_err();
    assert!(matches!(
        err,
        FnvScriptError::Translate { kind: "member receiver", ref name }
            if name == "SynthRescue"
    ));

    let err = lower(
        &parse_script("Begin OnDeath\nEnd").unwrap(),
        &context("", "Quest"),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        FnvScriptError::Unsupported { kind: "event target", ref name, .. }
            if name == "OnDeath"
    ));
}
