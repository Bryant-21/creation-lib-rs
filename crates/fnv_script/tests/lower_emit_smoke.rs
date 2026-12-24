use fnv_script_native::context::{FnvScriptContext, SymbolMetadata, TargetMetadata};
use fnv_script_native::emit::emit_psc;
use fnv_script_native::function_map::FunctionMap;
use fnv_script_native::lower::lower;
use fnv_script_native::parser::parse_script;
use std::collections::HashMap;

fn ctx(map_yaml: &str) -> FnvScriptContext {
    ctx_with_strict(map_yaml, true)
}

fn ctx_with_strict(map_yaml: &str, strict: bool) -> FnvScriptContext {
    let papyrus_extends = "ObjectReference".to_string();
    FnvScriptContext {
        function_map: FunctionMap::from_yaml(map_yaml).unwrap(),
        actor_value_map: HashMap::new(),
        mod_prefix: "B21_T".into(),
        strict,
        script_class_name: "B21_T_nv_Test".into(),
        target: TargetMetadata::for_extends(&papyrus_extends),
        papyrus_extends,
    }
}

#[test]
fn a_variable_declared_twice_becomes_one_property() {
    let src = "ScriptName Test\nref rGuy\nref rguy\nBegin OnLoad\nset rGuy to rguy\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx("")).unwrap());
    assert_eq!(psc.to_ascii_lowercase().matches("property rguy").count(), 1, "{psc}");
}

const ACTIVATE_MAP: &str = "Activate:\n  papyrus: \"Self.Activate(Self, true)\"\n  return_kind: void\n";

#[test]
fn an_onactivate_block_replaces_default_activation() {
    // FO4 ran the default activation and then the script's `activate`, so a press switched a radio-like device off
    // and straight back on.
    let src = "scn SynthSwitchScript\nshort init\nBegin OnLoad\nif init == 0\nactivate\nset init to 1\nendif\nEnd\nBegin OnActivate\nactivate\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(ACTIVATE_MAP)).unwrap());
    let event = |name: &str| psc.split(&format!("Event {name}(")).nth(1).unwrap_or_else(|| panic!("{name}: {psc}")).split("EndEvent").next().unwrap().to_string();
    assert!(event("OnInit").contains("BlockActivation()"), "{psc}");
    let on_load = event("OnLoad");
    assert!(on_load.find("BlockActivation()").unwrap() < on_load.find("Activate(").unwrap(), "blocks before the script's own activate: {psc}");
    assert_eq!(psc.matches("BlockActivation()").count(), 2, "{psc}");

    let without = emit_psc(&lower(&parse_script("Begin OnLoad\nactivate\nEnd\n").unwrap(), &ctx(ACTIVATE_MAP)).unwrap());
    assert!(!without.contains("BlockActivation"), "no OnActivate block, default activation stays: {without}");
}

#[test]
fn comment_out_statements_and_optional_argument_defaults() {
    let src = "Begin OnActivate\n    PlayGroup Forward 1\n    Lock\n    Lock 50\nEnd\n";
    let map = r#"
PlayGroup:
  rewrite: comment_out
  reason: "no FO4 animation groups"
Lock:
  papyrus: "Self.SetLockLevel({arg0})"
  arg_kinds: [int]
  defaults: [0]
"#;
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(map)).unwrap());
    assert!(psc.contains("; PlayGroup dropped: no FO4 animation groups"), "{psc}");
    assert!(psc.contains("Self.SetLockLevel(0)") && psc.contains("Self.SetLockLevel(50)"), "{psc}");
}

#[test]
fn enforces_exact_arity_before_rendering() {
    let map = r#"
SetStage:
  papyrus: "{arg0}.SetStage({arg1})"
  arg_kinds: [quest, int]
  return_kind: void
"#;
    let mut exact_ctx = ctx(map);
    exact_ctx
        .target
        .insert_symbol("MyQuest", SymbolMetadata::new("MyQuest", "Quest"));

    let exact = lower(
        &parse_script("Begin OnActivate\nSetStage MyQuest 20\nEnd").unwrap(),
        &exact_ctx,
    )
    .unwrap();
    let psc = emit_psc(&exact);
    assert!(psc.contains("MyQuest.SetStage(20)"));
    assert!(!psc.contains("{arg"));

    let missing = lower(
        &parse_script("Begin OnActivate\nSetStage MyQuest\nEnd").unwrap(),
        &exact_ctx,
    )
    .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("expected 2 argument(s), got 1")
    );

    let extra = lower(
        &parse_script("Begin OnActivate\nSetStage MyQuest 20 30\nEnd").unwrap(),
        &exact_ctx,
    )
    .unwrap_err();
    assert!(extra.to_string().contains("expected 2 argument(s), got 3"));
}

#[test]
fn non_strict_allows_only_statically_ambiguous_arguments() {
    let map = r#"
UseActor:
  papyrus: "{arg0}.EvaluatePackage(true)"
  arg_kinds: [actor]
  return_kind: void
"#;
    let source = parse_script("Begin OnActivate\nUseActor Carrier.SomeActor\nEnd").unwrap();
    let mut strict_ctx = ctx_with_strict(map, true);
    strict_ctx.target.insert_symbol(
        "Carrier",
        SymbolMetadata::new("Carrier", "Quest").with_member("SomeActor", "SomeActor"),
    );
    let err = lower(&source, &strict_ctx).unwrap_err();
    assert!(err.to_string().contains("cannot be proven"));

    let mut permissive_ctx = strict_ctx;
    permissive_ctx.strict = false;
    let psc = emit_psc(&lower(&source, &permissive_ctx).unwrap());
    assert!(psc.contains("Carrier.SomeActor.EvaluatePackage(true)"));

    let known_wrong = parse_script("Begin OnActivate\nUseActor 7\nEnd").unwrap();
    let err = lower(&known_wrong, &permissive_ctx).unwrap_err();
    assert!(err.to_string().contains("expected actor"));
}

#[test]
fn maps_audited_actor_values_and_fails_closed_for_unknown_values() {
    let map = r#"
GetActorValue:
  papyrus: "{self}.GetValue({arg0})"
  arg_kinds: [actor_value]
  return_kind: float
"#;
    let source = parse_script("Begin OnActivate\nGetActorValue Strength\nEnd").unwrap();
    let mut mapped_ctx = ctx(map);
    mapped_ctx
        .actor_value_map
        .insert("strength".into(), "Strength".into());
    let psc = emit_psc(&lower(&source, &mapped_ctx).unwrap());
    assert!(psc.contains("Self.GetValue(Strength)"));
    assert!(!psc.contains("{arg"));

    let unknown = parse_script("Begin OnActivate\nGetActorValue Karma\nEnd").unwrap();
    mapped_ctx.strict = false;
    let err = lower(&unknown, &mapped_ctx).unwrap_err();
    assert!(err.to_string().contains("unmapped actor value 'Karma'"));

    let wrong_kind = parse_script("Begin OnActivate\nGetActorValue 5\nEnd").unwrap();
    let err = lower(&wrong_kind, &mapped_ctx).unwrap_err();
    assert!(err.to_string().contains("expected actor_value"));
}

#[test]
fn a_global_passed_as_a_form_argument_stays_the_global_variable() {
    let map = r#"
UseGlobal:
  papyrus: "Debug.Trace({arg0})"
  arg_kinds: [formkey]
  return_kind: void
"#;
    let mut globals = ctx(map);
    globals.target.insert_symbol("Days", SymbolMetadata::new("Days", "GlobalVariable"));
    let psc = emit_psc(&lower(&parse_script("Begin OnActivate\nUseGlobal Days\nEnd\n").unwrap(), &globals).unwrap());
    assert!(psc.contains("Debug.Trace(Days)"), "{psc}");
}

#[test]
fn a_ref_holding_a_base_form_is_declared_form() {
    let mut context = ctx("");
    context.target.insert_symbol("FXStrike", SymbolMetadata::new("FXStrike", "Activator"));
    context.target.insert_symbol("Marker", SymbolMetadata::new("Marker", "ObjectReference"));
    let src = "ref flakType\nref spot\nshort dice\nBegin OnActivate\nif dice > 1\nset flakType to FXStrike\nendif\nset spot to Marker\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &context).unwrap());
    assert!(psc.contains("Form Property flakType Auto"), "{psc}");
    assert!(psc.contains("ObjectReference Property spot Auto"), "{psc}");
}

#[test]
fn misc_stats_increment_the_matching_fo4_stat() {
    let map = "ModPCMiscStat:\n  papyrus: \"Game.IncrementStat({arg0}, {arg1})\"\n  arg_kinds: [misc_stat, int]\n  return_kind: void\n";
    let lower_src = |src: &str| lower(&parse_script(src).unwrap(), &ctx(map)).map(|module| emit_psc(&module));
    let psc = lower_src("Begin OnActivate\nModPCMiscStat \"Bobbleheads Found\", 1\nModPCMiscStat \"Robots Disabled\" 1\nEnd\n").unwrap();
    assert!(psc.contains("Game.IncrementStat(\"Bobbleheads Collected\", 1)"), "{psc}");
    assert!(psc.contains("Game.IncrementStat(\"Robots Disabled\", 1)"), "{psc}");
    assert!(lower_src("Begin OnActivate\nModPCMiscStat \"Weapons Created\" 1\nEnd\n").is_err());
}

#[test]
fn lenient_mode_comments_out_unlowerable_statements_and_blocks() {
    let src = "short c\nBegin OnActivate\nset c to 1\nRewardKarma 10\nif UnknownFn\nset c to 2\nendif\nEnd\nBegin OnMadeUp\nset c to 3\nEnd\n";
    let ast = parse_script(src).unwrap();
    assert!(lower(&ast, &ctx("")).is_err());
    let mut lenient = ctx("");
    lenient.target.lenient_statements = true;
    let module = lower(&ast, &lenient).unwrap();
    let psc = emit_psc(&module);
    assert!(psc.contains("c = 1"), "{psc}");
    assert_eq!(psc.matches("; B21 unconverted:").count(), 2, "{psc}");
    assert!(!psc.contains("c = 2") && !psc.contains("c = 3"), "{psc}");
    assert_eq!(module.losses.len(), 1, "{:?}", module.losses);
}

#[test]
fn global_symbols_read_and_write_their_value() {
    let src = r#"
float stamp
Begin OnActivate
    set stamp to GameDaysPassed
    if MyGlobal == 0
        set MyGlobal to 1
    endif
End
"#;
    let mut context = ctx("");
    for name in ["GameDaysPassed", "MyGlobal"] {
        context.target.insert_symbol(name, SymbolMetadata::new(name, "GlobalVariable"));
    }
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &context).unwrap());
    assert!(psc.contains("stamp = GameDaysPassed.GetValue()"), "{psc}");
    assert!(psc.contains("(MyGlobal.GetValue() == 0)"), "{psc}");
    assert!(psc.contains("MyGlobal.SetValue(1)"), "{psc}");
}

#[test]
fn inventory_item_blocks_lower_to_container_and_equip_events() {
    let src = "short added\nshort dropped\nshort worn\nBegin OnAdd Player\n    Set added to 1\nEnd\nBegin OnDrop\n    Set dropped to 1\nEnd\nBegin OnEquip Player\n    Set worn to 1\nEnd\nBegin OnUnequip\n    Set worn to 0\nEnd\n";
    let map = "Player:\n  papyrus: \"Game.GetPlayer()\"\n  arg_kinds: []\n  return_kind: actor\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(map)).unwrap());
    assert_eq!(psc.matches("Event OnContainerChanged(ObjectReference akNewContainer, ObjectReference akOldContainer)").count(), 1, "{psc}");
    assert!(psc.contains("If (akNewContainer == Game.GetPlayer())"), "{psc}");
    assert!(psc.contains("If (akNewContainer == None)"), "{psc}");
    assert!(psc.contains("Event OnEquipped(Actor akActor)") && psc.contains("If (akActor == Game.GetPlayer())"), "{psc}");
    assert!(psc.contains("Event OnUnequipped(Actor akActor)"), "{psc}");
}

const REFERENCE_MAP: &str = r#"
GetActionRef:
  papyrus: "akActionRef"
  arg_kinds: []
  return_kind: object_reference
GetLinkedRef:
  papyrus: "{self}.GetLinkedRef()"
  arg_kinds: []
  return_kind: object_reference
PlayGroup:
  papyrus: "{self}.PlayGamebryoAnimation({arg0}, {arg1} != 0)"
  arg_kinds: [anim_group, int]
  return_kind: void
"#;

fn ctx_for(map_yaml: &str, extends: &str) -> FnvScriptContext {
    let mut context = ctx(map_yaml);
    context.papyrus_extends = extends.into();
    context.target = TargetMetadata::for_extends(extends);
    context
}

#[test]
fn reference_game_mode_stops_while_the_reference_is_unloaded() {
    let src = "short s\nBegin GameMode\nset s to 1\nEnd\n";
    let ast = parse_script(src).unwrap();

    let psc = emit_psc(&lower(&ast, &ctx("")).unwrap());
    let body = &psc[psc.find("Event OnTimer").unwrap()..];
    let guard = body.find("If (!Self.Is3DLoaded())").or_else(|| body.find("If !Self.Is3DLoaded()"));
    let guard = guard.unwrap_or_else(|| panic!("no load guard:\n{psc}"));
    assert!(guard < body.find("s = 1").unwrap(), "{psc}");
    let unloaded = &body[guard..body.find("s = 1").unwrap()];
    let carried = unloaded.find("If !Self.GetContainer()").or_else(|| unloaded.find("If (!Self.GetContainer())")).unwrap_or_else(|| panic!("{psc}"));
    assert!(!unloaded[..carried].contains("StartTimer") && unloaded[carried..].contains("StartTimer"), "lying unloaded it stops; carried by an unloaded holder it polls:\n{psc}");

    let quest = emit_psc(&lower(&ast, &ctx_for("", "Quest")).unwrap());
    assert!(!quest.contains("Is3DLoaded"), "{quest}");
}

#[test]
fn quest_menu_mode_and_game_mode_run_only_while_the_quest_runs() {
    let src = "short s\nBegin MenuMode\nset s to 1\nEnd\n";
    let quest = emit_psc(&lower(&parse_script(src).unwrap(), &ctx_for("", "Quest")).unwrap());
    let event = quest.split("Event OnMenuOpenCloseEvent").nth(1).unwrap_or_else(|| panic!("{quest}"));
    let guard = event.find("IsRunning()").unwrap_or_else(|| panic!("{quest}"));
    assert!(guard < event.find("s = 1").unwrap(), "{quest}");
    let object = emit_psc(&lower(&parse_script(src).unwrap(), &ctx("")).unwrap());
    assert!(!object.contains("IsRunning"), "{object}");

    // A stopped quest's GameMode timer stops instead of re-arming; starting the quest again restarts it.
    let src = "short s\nBegin GameMode\nset s to 1\nEnd\n";
    let quest = emit_psc(&lower(&parse_script(src).unwrap(), &ctx_for("", "Quest")).unwrap());
    let timer = quest.split("Event OnTimer").nth(1).unwrap_or_else(|| panic!("{quest}"));
    let guard = timer.find("IsRunning()").unwrap_or_else(|| panic!("{quest}"));
    let guard_end = guard + timer[guard..].find("EndIf").unwrap();
    assert!(guard < timer.find("s = 1").unwrap(), "{quest}");
    assert!(timer[guard..guard_end].contains("Return") && !timer[guard..guard_end].contains("StartTimer"), "{quest}");
    let init = quest.split("Event OnQuestInit").nth(1).unwrap_or_else(|| panic!("{quest}"));
    assert!(init[..init.find("EndEvent").unwrap()].contains("StartTimer"), "{quest}");
    let object = emit_psc(&lower(&parse_script(src).unwrap(), &ctx("")).unwrap());
    assert!(!object.contains("IsRunning"), "{object}");
}

#[test]
fn action_ref_lowers_only_in_events_that_carry_it() {
    let src = "ref r\nBegin OnActivate\nset r to GetActionRef\nEnd\nBegin OnTriggerLeave\nset r to GetActionRef\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(REFERENCE_MAP)).unwrap());
    assert_eq!(psc.matches("r = akActionRef").count(), 2, "{psc}");
    assert!(psc.contains("Event OnTriggerLeave(ObjectReference akActionRef)"), "{psc}");
    let psc = emit_psc(&lower(&parse_script("ref r\nBegin OnLoad\nset r to GetActionRef\nEnd\nBegin OnActivate r\nset r to r\nEnd\n").unwrap(), &ctx(REFERENCE_MAP)).unwrap());
    assert!(psc.contains("ObjectReference B21LastActionRef\n"), "{psc}");
    assert!(psc.contains("r = B21LastActionRef"), "{psc}");
    let activate = psc.split("Event OnActivate").nth(1).unwrap_or_else(|| panic!("{psc}"));
    assert!(activate.find("B21LastActionRef = akActionRef").unwrap() < activate.find("If").unwrap(), "{psc}");
    let psc = emit_psc(&lower(&parse_script("ref r\nBegin OnLoad\nset r to GetActionRef\nEnd\n").unwrap(), &ctx(REFERENCE_MAP)).unwrap());
    assert!(psc.contains("Event OnActivate(ObjectReference akActionRef)\n    B21LastActionRef = akActionRef"), "{psc}");
    let quest = lower(&parse_script("ref r\nBegin OnInit\nset r to GetActionRef\nEnd\n").unwrap(), &ctx_for(REFERENCE_MAP, "Quest")).unwrap_err();
    assert!(quest.to_string().contains("only a reference script"), "{quest}");
}

#[test]
fn a_reference_function_on_a_unique_actor_base_runs_on_its_actor() {
    let mut context = ctx("GetDisabled:\n  papyrus: \"({self}.IsDisabled() as Int)\"\n  arg_kinds: []\n  return_kind: int\n");
    context.target.insert_symbol("Stanley", SymbolMetadata::new("Stanley", "ActorBase"));
    let psc = emit_psc(&lower(&parse_script("short d\nBegin OnLoad\nset d to Stanley.GetDisabled\nEnd\n").unwrap(), &context).unwrap());
    assert!(psc.contains("Stanley.GetUniqueActor().IsDisabled()"), "{psc}");
}

#[test]
fn menu_types_filter_menu_mode_blocks_and_calls() {
    let src = "short s\nBegin MenuMode 1077\nset s to 1\nEnd\nBegin GameMode\nif MenuMode 1009 == 0\nset s to 2\nendif\nEnd\n";
    let map = "MenuMode/1:\n  papyrus: \"Utility.IsInMenuMode()\"\n  arg_kinds: [ignored]\n  return_kind: bool\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(map)).unwrap());
    assert!(psc.contains("If (asMenuName == \"CookingMenu\")"), "{psc}");
    assert!(psc.contains("RegisterForMenuOpenCloseEvent(\"CookingMenu\")"), "{psc}");
    // Vanilla FO4 Papyrus cannot ask whether a menu is open: the script keeps the state from its menu events.
    assert!(psc.contains("If ((B21MenuOpen_DialogueMenu as Int) == 0)"), "{psc}");
    assert!(psc.contains("Bool B21MenuOpen_DialogueMenu = False"), "{psc}");
    assert!(psc.contains("If (asMenuName == \"DialogueMenu\")\n        B21MenuOpen_DialogueMenu = abOpening"), "{psc}");
    assert!(psc.contains("RegisterForMenuOpenCloseEvent(\"DialogueMenu\")"), "{psc}");
    let error = lower(&parse_script("short s\nBegin MenuMode 1075\nset s to 1\nEnd\n").unwrap(), &ctx(map)).unwrap_err();
    assert!(error.to_string().contains("MenuMode filter"), "{error}");
}

#[test]
fn implicit_reference_follows_the_script_target() {
    let src = "ref r\nBegin OnLoad\nset r to GetLinkedRef\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &ctx(REFERENCE_MAP)).unwrap());
    assert!(psc.contains("r = Self.GetLinkedRef()"), "{psc}");
    let effect = "ref r\nBegin ScriptEffectStart\nset r to GetLinkedRef\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(effect).unwrap(), &ctx_for(REFERENCE_MAP, "ActiveMagicEffect")).unwrap());
    assert!(psc.contains("Event OnEffectStart(Actor akTarget, Actor akCaster)"), "{psc}");
    assert!(psc.contains("r = GetTargetActor().GetLinkedRef()"), "{psc}");
    let quest = "ref r\nBegin OnInit\nset r to GetLinkedRef\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(quest).unwrap(), &ctx_for(REFERENCE_MAP, "Quest")).unwrap());
    assert!(psc.contains("r = Game.GetPlayer().GetLinkedRef()"), "{psc}");
}

#[test]
fn get_button_pressed_reads_the_stored_message_box_button_once() {
    let map = "ShowMessage:\n  expansion: \"B21ButtonPressed = {arg0}.Show()\"\n  arg_kinds: [message]\n  return_kind: void\nGetButtonPressed:\n  papyrus: \"B21ButtonPressed\"\n  arg_kinds: []\n  return_kind: int\n";
    let mut context = ctx(map);
    context.target.insert_symbol("Msg", SymbolMetadata::new("Msg", "Message"));
    let src = "short b\nBegin OnActivate\nShowMessage Msg\nset b to GetButtonPressed\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &context).unwrap());
    assert!(psc.contains("Int B21ButtonPressed = -1"), "{psc}");
    assert!(psc.contains("B21ButtonPressed = Msg.Show()"), "{psc}");
    assert!(psc.contains("b = B21ButtonPressed\n    B21ButtonPressed = -1"), "{psc}");
}

#[test]
fn menu_mode_helper_function_shares_the_script_level_button_variable() {
    let map = "ShowMessage:
  expansion: \"B21ButtonPressed = {arg0}.Show()\"
  arg_kinds: [message]
  return_kind: void
GetButtonPressed:
  papyrus: \"B21ButtonPressed\"
  arg_kinds: []
  return_kind: int
";
    let mut context = ctx(map);
    context.target.insert_symbol("Msg", SymbolMetadata::new("Msg", "Message"));
    let src = "short b
Begin MenuMode 1008
ShowMessage Msg
End
Begin GameMode
set b to GetButtonPressed
End
";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &context).unwrap());
    assert!(psc.contains("Int B21ButtonPressed = -1"), "{psc}");
    assert!(psc.contains("Function B21MenuMode0()") && psc.contains("B21ButtonPressed = Msg.Show()"), "{psc}");
    assert!(psc.find("Int B21ButtonPressed").unwrap() < psc.find("Function B21MenuMode0()").unwrap(), "{psc}");

    // FO4's race menu does not stop the game: its block waits for the close.
    let psc = emit_psc(&lower(&parse_script(&src.replace("1008", "1036")).unwrap(), &context).unwrap());
    assert!(psc.contains("(asMenuName == \"LooksMenu\" && !abOpening)") && !psc.contains("While B21MenuOpen_LooksMenu"), "{psc}");
}

// SE38OdditySCRIPT (Oblivion item script): `getIsID SE38Item1` on its own item compares the item's base object.
#[test]
fn get_is_id_on_a_reference_subject_reads_its_base_object() {
    let map = "GetIsID:\n  papyrus: \"({arg0} == {self})\"\n  arg_kinds: [formkey]\n  return_kind: bool\nSetStage:\n  papyrus: \"{arg0}.SetStage({arg1})\"\n  arg_kinds: [quest, int]\n  return_kind: void\n";
    let src = "ref other\nBegin OnLoad\n    if getIsID SE38Item1 == 1\n        set other to other\n    endif\n    if other.GetIsID SE38Item1\n        set other to other\n    endif\nEnd\n";
    let mut item = ctx(map);
    item.target.insert_symbol("SE38Item1", SymbolMetadata::new("SE38Item1", "Book"));
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &item).unwrap());
    assert!(psc.contains("(Self.GetBaseObject() == SE38Item1)"), "{psc}");
    assert!(psc.contains("(other.GetBaseObject() == SE38Item1)"), "{psc}");
    let mut actor = ctx_for(map, "Actor");
    actor.target.insert_symbol("SE38Item1", SymbolMetadata::new("SE38Item1", "Book"));
    let psc = emit_psc(&lower(&parse_script("Begin OnLoad\n    if getIsID SE38Item1 == 1\n    endif\nEnd\n").unwrap(), &actor).unwrap());
    assert!(psc.contains("(SE38Item1 == Self)"), "the actor case keeps the shared template: {psc}");
}

/// TFChapter4Quest05: other scripts set `playonce` (a `ref` the quest only sets to numbers) with `0`, which must stay a number.
#[test]
fn refs_only_set_to_numbers_are_number_members() {
    use fnv_script_native::lower::numeric_ref_member_types;
    let script = parse_script("scn Q\nref playonce\nref holder\nref scale\nbegin gamemode\n\tif playonce == 0\n\t\tset playonce to 1\n\tendif\n\tset playonce to 0\n\tset holder to getlinkedref\n\tset scale to 0.5\nend\n").unwrap();
    let types = numeric_ref_member_types(&script);
    assert_eq!(types.get("playonce"), Some(&"Int"));
    assert_eq!(types.get("scale"), Some(&"Float"));
    assert!(!types.contains_key("holder"), "{types:?}");
}

/// A result script hands a timer quest its event, then starts it: FO4 resets a starting quest's script, so the
/// values are read before the start and set again after it.
#[test]
fn startquest_keeps_the_values_set_before_it() {
    let map = "StartQuest:\n  papyrus: \"{arg0}.Start()\"\n  arg_kinds: [quest]\n  return_kind: void\n";
    let mut context = ctx(map);
    let timer = SymbolMetadata::new("SynthTimer", "FNV_S_000A02")
        .with_static_record_kind("quest")
        .with_typed_member("fTimer", "fTimer", "Float")
        .with_typed_member("nEvent", "nEvent", "Int")
        .with_complete_members();
    context.target.insert_symbol("SynthTimer", timer);
    context.target.insert_symbol("SynthChain", SymbolMetadata::new("SynthChain", "FNV_S_000A03").with_static_record_kind("quest"));
    let src = "short hardcore\nBegin OnActivate\nif hardcore\nset SynthTimer.nEvent to 3\nendif\nset SynthTimer.fTimer to 0.1\nStartQuest SynthTimer\nStartQuest SynthChain\nEnd\n";
    let psc = emit_psc(&lower(&parse_script(src).unwrap(), &context).unwrap());
    let compact = psc.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
    let expected = "If SynthTimer.IsRunning()\nSynthTimer.Start()\nElse\nInt B21Kept1_nEvent = SynthTimer.nEvent\n\
        Float B21Kept1_fTimer = SynthTimer.fTimer\nSynthTimer.Start()\nSynthTimer.nEvent = B21Kept1_nEvent\n\
        SynthTimer.fTimer = B21Kept1_fTimer\nEndIf\nSynthChain.Start()";
    assert!(compact.contains(expected), "{psc}");
}
