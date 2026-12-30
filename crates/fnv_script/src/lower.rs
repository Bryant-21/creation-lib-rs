use crate::ast::{BinOp, Block, Expr, FunctionCall, LValue, Script, Stmt, UnaryOp, VarType};
use crate::context::{FnvScriptContext, PropertyKind, ScriptTarget, SymbolMetadata, UNCOMPILED_FORM};
use crate::error::FnvScriptError;
use crate::function_map::EntryShape;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

thread_local! {
    static LOOP_ID: Cell<usize> = const { Cell::new(0) };
    static LOOPS: RefCell<Vec<LoopFlags>> = const { RefCell::new(Vec::new()) };
    /// The FO4 menus whose open state the script reads (`MenuMode 1008`, OnSell's barter check).
    static TRACKED_MENUS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    /// The Bool each filtered MenuMode block's repeat loop holds while it runs (`B21MenuModeLoop<n>`).
    static MENU_LOOPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Lowering a UDF's Global `Call`: its calling reference (`this`, implicit calls) is the `B21This` parameter.
    static IN_UDF: Cell<bool> = const { Cell::new(false) };
    /// The script calls JIP ScriptWait: its blocks do not run while one waits.
    static SCRIPT_WAITS: Cell<bool> = const { Cell::new(false) };
    /// Inline lambdas and deferred UDF calls, hoisted to member functions of the script.
    static LAMBDAS: RefCell<Vec<Function>> = const { RefCell::new(Vec::new()) };
    /// Enclosing `foreach item <- container` loops: (item variable, lowercase; the container's local).
    static INVENTORY_LOOPS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    /// Statements an expression needs before the statement that holds it (the argument array of a dynamic UDF call).
    static HOISTED: RefCell<Vec<IrStmt>> = const { RefCell::new(Vec::new()) };
    static UDF_ARGS_ID: Cell<usize> = const { Cell::new(0) };
    /// Lowercase variables holding a file hash (MD5File/SHA1File) and variables only ever set to string literals.
    static FILE_HASH_VARS: RefCell<(HashSet<String>, HashSet<String>)> = RefCell::new(Default::default());
    /// The members the script sets on other scripts (`set VGenericTimer.nEvent to 3`), by lowercase owner.
    static MEMBER_WRITES: RefCell<HashMap<String, Vec<String>>> = RefCell::new(HashMap::new());
    static QUEST_START_ID: Cell<usize> = const { Cell::new(0) };
}

const FILE_HASH_COMMANDS: [&str; 2] = ["MD5File", "SHA1File"];

fn is_file_hash_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Call(call) if FILE_HASH_COMMANDS.iter().any(|name| call.name.eq_ignore_ascii_case(name)))
}

fn collect_file_hash_vars(stmts: &[Stmt], hashes: &mut HashSet<String>, strings: &mut HashMap<String, bool>) {
    for stmt in stmts {
        match stmt {
            Stmt::Set { target: LValue::Var(name), value } => {
                let name = name.to_ascii_lowercase();
                if is_file_hash_call(value) {
                    hashes.insert(name.clone());
                }
                *strings.entry(name).or_insert(true) &= matches!(value, Expr::String(_));
            }
            Stmt::If { then_branch, elif_branches, else_branch, .. } => {
                collect_file_hash_vars(then_branch, hashes, strings);
                elif_branches.iter().for_each(|(_, body)| collect_file_hash_vars(body, hashes, strings));
                collect_file_hash_vars(else_branch, hashes, strings);
            }
            Stmt::While { body, .. } | Stmt::ForEach { body, .. } => collect_file_hash_vars(body, hashes, strings),
            _ => {}
        }
    }
}

// shortcut: sets inside xNVSE lambdas are not seen; walk Expr::Lambda bodies if a quest hand-off ever sits in one.
fn collect_member_writes(stmts: &[Stmt], writes: &mut HashMap<String, Vec<String>>) {
    for stmt in stmts {
        match stmt {
            Stmt::Set { target: LValue::Member { receiver: Expr::Ident(owner), name }, .. } => {
                let members = writes.entry(owner.to_ascii_lowercase()).or_default();
                if !members.iter().any(|member| member.eq_ignore_ascii_case(name)) {
                    members.push(name.clone());
                }
            }
            Stmt::If { then_branch, elif_branches, else_branch, .. } => {
                collect_member_writes(then_branch, writes);
                elif_branches.iter().for_each(|(_, body)| collect_member_writes(body, writes));
                collect_member_writes(else_branch, writes);
            }
            Stmt::While { body, .. } | Stmt::ForEach { body, .. } => collect_member_writes(body, writes),
            _ => {}
        }
    }
}

/// A file-integrity gate (`if SHA1File path != "5763..."`): Some(true) for `==`, Some(false) for `!=`. Converted
/// files and paths never match the source game's hashes, so such a check always takes its "intact" branch.
fn file_integrity_check(cond: &Expr) -> Option<bool> {
    let Expr::BinOp { op: op @ (BinOp::Eq | BinOp::Ne), lhs, rhs } = cond else { return None };
    FILE_HASH_VARS.with_borrow(|(hashes, strings)| {
        let var = |expr: &Expr, set: &HashSet<String>| matches!(expr, Expr::Ident(name) if set.contains(&name.to_ascii_lowercase()));
        let hash = |expr: &Expr| is_file_hash_call(expr) || var(expr, hashes);
        let constant = |expr: &Expr| matches!(expr, Expr::String(_)) || var(expr, strings);
        ((hash(lhs) && constant(rhs)) || (constant(lhs) && hash(rhs))).then_some(*op == BinOp::Eq)
    })
}

fn inventory_container(expr: &Expr) -> Option<String> {
    let Expr::Ident(name) = expr else { return None };
    INVENTORY_LOOPS.with_borrow(|loops| loops.iter().rev().find(|(var, _)| var.eq_ignore_ascii_case(name)).map(|(_, container)| container.clone()))
}

/// The calling reference of a converted UDF (a JIP handler's projectile or hit target), passed by Fusion's dispatcher.
const UDF_THIS: &str = "B21This";
const SCRIPT_WAITING: &str = "B21ScriptWaiting";
const JIP: &str = "Fusion:JIP";

fn script_waiting_guard() -> IrStmt {
    IrStmt::If { cond: SCRIPT_WAITING.into(), then_branch: vec![IrStmt::Return], elif: Vec::new(), else_branch: Vec::new() }
}

fn calls_command(stmts: &[Stmt], name: &str) -> bool {
    stmts.iter().any(|stmt| match stmt {
        Stmt::Call(call) => call.name.eq_ignore_ascii_case(name),
        Stmt::If { then_branch, elif_branches, else_branch, .. } => {
            calls_command(then_branch, name) || elif_branches.iter().any(|(_, body)| calls_command(body, name)) || calls_command(else_branch, name)
        }
        Stmt::While { body, .. } | Stmt::ForEach { body, .. } => calls_command(body, name),
        _ => false,
    })
}

/// A Bool the script keeps from its menu open/close events: vanilla FO4 Papyrus cannot ask whether a menu is open.
fn menu_open_state(menu: &'static str) -> String {
    TRACKED_MENUS.with_borrow_mut(|menus| {
        if !menus.contains(&menu) {
            menus.push(menu);
        }
    });
    format!("B21MenuOpen_{menu}")
}

/// Papyrus has no break/continue: a loop that uses them gets Bool flags, and the statements after a jump run
/// under `If !flag`.
#[derive(Debug, Clone)]
struct LoopFlags {
    brk: Option<String>,
    cont: Option<String>,
}

const NVSE: &str = "Fusion:NVSE";
/// A UDF's result (`SetFunctionValue`), returned at the end of the converted function.
const FUNCTION_VALUE: &str = "B21FunctionValue";

const GAME_MODE_DELTA: &str = "B21GameModeDelta";
const GAME_MODE_LAST_CLOCK: &str = "B21GameModeLastClock";
const GAME_MODE_CURRENT_CLOCK: &str = "B21GameModeCurrentClock";
const GAME_MODE_CLOCK: &str = "Fusion:GameMode.GetGameModeClock()";
const GAME_MODE_ACTIVE: &str = "B21GameModeActive";
/// The last message box button (`ShowMessage` stores `Message.Show()`'s result, `GetButtonPressed` reads it).
pub const BUTTON_PRESSED: &str = "B21ButtonPressed";
/// The FO4 menus a `B21MenuMode` block (a TES4 `MenuMode` block, renamed by the Oblivion converter) runs on.
const MENU_MODE_MENUS: [&str; 9] = ["PipboyMenu", "ContainerMenu", "BarterMenu", "SleepWaitMenu", "DialogueMenu", "BookMenu", "LevelUpMenu", "MessageBoxMenu", "LooksMenu"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum StaticKind {
    Int,
    Float,
    String,
    Bool,
    Record(String),
    /// An xNVSE array_var (an `Int` handle).
    Array,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Module {
    pub name: String,
    pub extends: String,
    pub vars: Vec<Var>,
    pub properties: Vec<Property>,
    pub events: Vec<Event>,
    /// xNVSE user-defined functions (`Begin Function {args}`), each a Global `Call` function, and the
    /// `SayToDone` handlers ([`say_to_done_function`]), member functions the said INFOs' end fragments call.
    pub functions: Vec<Function>,
    /// Event blocks dropped in lenient mode (statement losses are `B21 unconverted` comments).
    pub losses: Vec<String>,
}

pub const UNCONVERTED_COMMENT: &str = "B21 unconverted:";

/// The animation event a weapon sends each shot (FO4 behaviors and the converted FNV clips, `conv_anims::weapon_events`).
const WEAPON_FIRE: &str = "weaponFire";

#[derive(Debug, Clone)]
pub struct Var {
    pub name: String,
    pub ty: String,
    pub initial: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Property {
    pub name: String,
    pub ty: String,
    pub kind: PropertyKind,
    pub initial: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub body: Vec<IrStmt>,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    pub return_type: Option<String>,
    pub params: Vec<(String, String)>,
    pub body: Vec<IrStmt>,
    pub global: bool,
}

/// The member function a `Begin SayToDone <topic>` block becomes: FO4 has no said-topic event, so the end fragment
/// of every INFO of that topic calls it on the speaker's script.
pub fn say_to_done_function(topic: &str) -> String {
    format!("B21_SayToDone_{topic}")
}

/// A `Begin SayToDone` block with no topic: the speaker's script registers with Fusion:Geck, which calls this after
/// every line the speaker says.
const SAY_TO_DONE_ANY: &str = "B21_SayToDone";

#[derive(Debug, Clone)]
pub enum IrStmt {
    Assign {
        target: String,
        value: String,
    },
    Expr(String),
    If {
        cond: String,
        then_branch: Vec<IrStmt>,
        elif: Vec<(String, Vec<IrStmt>)>,
        else_branch: Vec<IrStmt>,
    },
    Return,
    Comment(String),
    While {
        cond: String,
        body: Vec<IrStmt>,
    },
}

pub fn lower(script: &Script, ctx: &FnvScriptContext) -> Result<Module, FnvScriptError> {
    LOOP_ID.set(0);
    LOOPS.with_borrow_mut(Vec::clear);
    TRACKED_MENUS.with_borrow_mut(Vec::clear);
    MENU_LOOPS.with_borrow_mut(Vec::clear);
    LAMBDAS.with_borrow_mut(Vec::clear);
    INVENTORY_LOOPS.with_borrow_mut(Vec::clear);
    IN_UDF.set(false);
    HOISTED.with_borrow_mut(Vec::clear);
    UDF_ARGS_ID.set(0);
    let (mut hashes, mut strings) = (HashSet::new(), HashMap::new());
    script.blocks.iter().for_each(|block| collect_file_hash_vars(&block.statements, &mut hashes, &mut strings));
    let strings = strings.into_iter().filter_map(|(name, literal)| literal.then_some(name)).collect();
    FILE_HASH_VARS.set((hashes, strings));
    let mut member_writes = HashMap::new();
    script.blocks.iter().for_each(|block| collect_member_writes(&block.statements, &mut member_writes));
    MEMBER_WRITES.set(member_writes);
    QUEST_START_ID.set(0);
    // A UDF script's variables are locals of its function, not properties.
    let udf_script = script.blocks.iter().any(is_function_block);
    SCRIPT_WAITS.set(!udf_script && script.blocks.iter().any(|block| calls_command(&block.statements, "ScriptWait")));
    let mut declared_vars: HashMap<String, StaticKind> = script
        .variables
        .iter()
        .map(|var| (var.name.to_ascii_lowercase(), static_kind_for_var(var.ty)))
        .collect();
    // A GECK `ref` also holds base forms (`set flakType to FXArtilleryStrike01`); Papyrus types that one Form.
    let mut base_form_refs = Vec::new();
    for block in &script.blocks {
        collect_base_form_refs(&block.statements, ctx, &declared_vars, &mut base_form_refs);
        if udf_script {
            collect_compared_base_forms(&block.statements, ctx, &declared_vars, &mut base_form_refs);
        }
    }
    for name in &ctx.target.form_ref_members {
        if declared_vars.get(name) == Some(&StaticKind::Record("object_reference".into())) && !base_form_refs.contains(name) {
            base_form_refs.push(name.clone());
        }
    }
    for name in &base_form_refs {
        declared_vars.insert(name.clone(), StaticKind::Record("formkey".into()));
    }
    // A ref set from a base-form ref holds base forms too (`set LastArmor to CurrentArmor`).
    loop {
        let mut more = Vec::new();
        for block in &script.blocks {
            collect_base_form_refs(&block.statements, ctx, &declared_vars, &mut more);
        }
        more.retain(|name| !base_form_refs.contains(name));
        if more.is_empty() {
            break;
        }
        for name in more {
            declared_vars.insert(name.clone(), StaticKind::Record("formkey".into()));
            base_form_refs.push(name);
        }
    }
    // A GECK `ref` only ever set to numbers is a number (`set Explode to 1` in MS03MoleRatRepellantScript).
    let mut ref_sets = HashMap::<String, RefSets>::new();
    for block in &script.blocks {
        collect_ref_sets(&block.statements, ctx, &declared_vars, &mut ref_sets);
    }
    let numeric_refs = ref_sets
        .into_iter()
        .filter(|(_, sets)| !sets.record)
        .filter_map(|(name, sets)| Some((name, sets.number?)))
        .collect::<HashMap<_, _>>();
    for (name, kind) in &numeric_refs {
        declared_vars.insert(name.clone(), kind.clone());
    }
    let all_statements = script.blocks.iter().flat_map(|block| block.statements.iter().cloned()).collect::<Vec<_>>();
    let usage = collect_form_only_refs(&all_statements, ctx, &declared_vars);
    for name in &usage.forms {
        declared_vars.insert(name.clone(), StaticKind::Record("formkey".into()));
        base_form_refs.push(name.clone());
    }
    // A `ref` only passed as a number (`SetPos x xpos`, a raycast output) holds one.
    let mut numeric_refs = numeric_refs;
    for (name, kind) in &usage.numbers {
        if declared_vars.get(name) == Some(&StaticKind::Record("object_reference".into())) {
            declared_vars.insert(name.clone(), kind.clone());
            numeric_refs.insert(name.clone(), kind.clone());
        }
    }
    let compared_script_refs = usage.scripts;
    // A `ref` holding GetScript's result holds a converted script's name (Fusion:NVSE.GetScript).
    let mut script_refs = compared_script_refs;
    for block in &script.blocks {
        collect_script_refs(&block.statements, ctx, &declared_vars, &mut script_refs);
    }
    for name in &script_refs {
        declared_vars.insert(name.clone(), StaticKind::String);
    }
    let mut vars = Vec::new();
    let frame_block = |block: &Block| {
        block.event.eq_ignore_ascii_case("GameMode")
            || (ctx.target.base_class == ScriptTarget::MagicEffect && block.event.eq_ignore_ascii_case("ScriptEffectUpdate"))
    };
    let uses_seconds_passed = script
        .blocks
        .iter()
        .any(|block| block.statements.iter().any(uses_seconds_passed_stmt));
    if uses_seconds_passed {
        for name in [
            GAME_MODE_DELTA,
            GAME_MODE_LAST_CLOCK,
            GAME_MODE_CURRENT_CLOCK,
        ] {
            if declared_vars.contains_key(&name.to_ascii_lowercase())
                || ctx
                    .target
                    .symbols()
                    .any(|symbol| symbol.papyrus_name.eq_ignore_ascii_case(name))
            {
                return Err(FnvScriptError::Unsupported {
                    kind: "GetSecondsPassed state",
                    name: name.into(),
                    reason: "source symbol collides with generated elapsed-time state".into(),
                });
            }
            vars.push(Var {
                name: name.into(),
                ty: "Float".into(),
                initial: Some(
                    if name == GAME_MODE_LAST_CLOCK {
                        "-1.0"
                    } else {
                        "0.0"
                    }
                    .into(),
                ),
            });
        }
    }
    // GECK tolerates a variable declared twice; Papyrus rejects the whole script at link time.
    let mut declared_once = HashSet::new();
    let mut properties = script
        .variables
        .iter()
        .filter(|var| !udf_script && declared_once.insert(var.name.to_ascii_lowercase()))
        .map(|var| {
            Ok(Property {
                name: papyrus_variable_name(&var.name),
                ty: if script_refs.contains(&var.name.to_ascii_lowercase()) {
                    "String".into()
                } else if base_form_refs.contains(&var.name.to_ascii_lowercase()) {
                    "Form".into()
                } else if let Some(kind) = numeric_refs.get(&var.name.to_ascii_lowercase()) {
                    if *kind == StaticKind::Float { "Float" } else { "Int" }.into()
                } else if script_refs.contains(&var.name.to_ascii_lowercase()) {
                    "String".into()
                } else {
                    lower_var_type(var.ty)
                },
                kind: PropertyKind::MutableState,
                initial: var
                    .initial
                    .as_ref()
                    .map(|initial| lower_constant_initializer(initial, var.ty))
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>, FnvScriptError>>()?;
    properties.extend(
        ctx.target
            .symbols()
            .filter(|symbol| symbol.property_kind != PropertyKind::Intrinsic)
            .map(|symbol| Property {
                name: symbol.papyrus_name.clone(),
                ty: symbol.papyrus_type.clone(),
                kind: symbol.property_kind,
                initial: None,
            }),
    );
    properties.sort_by(|left, right| left.name.cmp(&right.name));

    let mut events = Vec::new();
    let mut game_mode_body = Vec::new();
    let mut trigger_body = Vec::new();
    let mut losses = Vec::new();
    let mut functions = Vec::new();
    for block in &script.blocks {
        if is_function_block(block) {
            match lower_function(block, script, ctx, &declared_vars) {
                Err(error) if ctx.target.lenient_statements => losses.push(format!("block {}: {error}", block.event)),
                result => functions.push(result?),
            }
        } else if block.event.eq_ignore_ascii_case("SayToDone")
            && let Some(name) = match block.args.as_slice() {
                [Expr::Ident(topic)] => Some(say_to_done_function(topic)),
                [] if ctx.papyrus_extends.eq_ignore_ascii_case("Actor") || ctx.papyrus_extends.eq_ignore_ascii_case("ObjectReference") => {
                    Some(SAY_TO_DONE_ANY.to_string())
                }
                _ => None,
            }
        {
            let mut body = Vec::new();
            // The INFO fragments (or Fusion:Geck) call it whatever lowers, so a failed body still leaves the function.
            if let Err(error) = block.statements.iter().try_for_each(|stmt| lower_stmt(stmt, ctx, &declared_vars, false, &mut body)) {
                if !ctx.target.lenient_statements {
                    return Err(error);
                }
                losses.push(format!("block {} {name}: {error}", block.event));
                body.clear();
            }
            match functions.iter_mut().find(|function: &&mut Function| function.name.eq_ignore_ascii_case(&name)) {
                Some(existing) => existing.body.extend(body),
                None => functions.push(Function { name, return_type: None, params: Vec::new(), body, global: false }),
            }
        } else if block.statements.is_empty() && block.event.eq_ignore_ascii_case("MenuMode") {
            // An empty MenuMode block runs nothing (TFMaleOnlyArmorNote's `Begin MenuMode 1076` only keeps the GECK compiling).
        } else if frame_block(block) {
            for stmt in &block.statements {
                lower_stmt(stmt, ctx, &declared_vars, false, &mut game_mode_body)?;
            }
        } else if block.event.eq_ignore_ascii_case("OnTrigger") {
            match lower_block(block, ctx, &declared_vars) {
                Err(error) if ctx.target.lenient_statements => losses.push(format!("block {}: {error}", block.event)),
                result => trigger_body.extend(result?.body),
            }
        } else {
            match lower_block(block, ctx, &declared_vars).and_then(|event| merge_event(&mut events, event)) {
                Err(error) if ctx.target.lenient_statements => {
                    losses.push(format!("block {}: {error}", block.event));
                }
                result => result?,
            }
        }
    }
    functions.extend(LAMBDAS.take());
    if !trigger_body.is_empty() {
        lower_on_trigger(&mut events, &mut functions, &mut vars, trigger_body, &declared_vars)?;
    }
    // A GECK OnActivate block replaces the object's default activation unless it calls `activate`; FO4 runs the
    // default and then OnActivate, so a radio's `activate` switched it straight back. `Activate(x, true)` ignores the block.
    if matches!(ctx.target.base_class, ScriptTarget::Actor | ScriptTarget::ObjectReference)
        && !ctx.target.result_script
        && events.iter().any(|event| event.name == "OnActivate")
    {
        // OnInit runs once per save: OnLoad also blocks a save that predates the block.
        for lifecycle in ["OnInit", "OnLoad"] {
            let block = IrStmt::Expr("BlockActivation()".into());
            match events.iter_mut().find(|event| event.name == lifecycle) {
                Some(event) => event.body.insert(0, block),
                None => events.push(Event { name: lifecycle.into(), params: Vec::new(), body: vec![block] }),
            }
        }
    }
    if SCRIPT_WAITS.get() {
        if declared_vars.contains_key(&SCRIPT_WAITING.to_ascii_lowercase()) {
            return Err(FnvScriptError::Unsupported { kind: "ScriptWait state", name: SCRIPT_WAITING.into(), reason: "source symbol collides with generated wait state".into() });
        }
        vars.push(Var { name: SCRIPT_WAITING.into(), ty: "Bool".into(), initial: Some("False".into()) });
        if !game_mode_body.is_empty() {
            game_mode_body.insert(0, script_waiting_guard());
        }
    }
    if !game_mode_body.is_empty() {
        if ctx.target.game_mode_native_frames {
            if declared_vars.contains_key(&GAME_MODE_ACTIVE.to_ascii_lowercase())
                || ctx
                    .target
                    .symbols()
                    .any(|symbol| symbol.papyrus_name.eq_ignore_ascii_case(GAME_MODE_ACTIVE))
            {
                return Err(FnvScriptError::Unsupported {
                    kind: "GameMode state",
                    name: GAME_MODE_ACTIVE.into(),
                    reason: "source symbol collides with generated lifecycle state".into(),
                });
            }
            vars.push(Var {
                name: GAME_MODE_ACTIVE.into(),
                ty: "Bool".into(),
                initial: Some("False".into()),
            });
        }
        lower_game_mode(&mut events, game_mode_body, ctx, uses_seconds_passed)?;
    }
    if events.iter().map(|event| &event.body).chain(functions.iter().map(|function| &function.body)).any(|body| body.iter().any(|stmt| ir_mentions(stmt, LAST_ACTION_REF))) {
        if declared_vars.contains_key(&LAST_ACTION_REF.to_ascii_lowercase()) {
            return Err(FnvScriptError::Unsupported {
                kind: "action reference state",
                name: LAST_ACTION_REF.into(),
                reason: "source symbol collides with generated action reference state".into(),
            });
        }
        vars.push(Var { name: LAST_ACTION_REF.into(), ty: "ObjectReference".into(), initial: None });
        let record = IrStmt::Assign { target: LAST_ACTION_REF.into(), value: ACTION_REF.into() };
        let mut recorded = false;
        for event in events.iter_mut().filter(|event| event.params.iter().any(|(name, _)| name == ACTION_REF)) {
            event.body.insert(0, record.clone());
            recorded = true;
        }
        if !recorded {
            events.push(Event { name: "OnActivate".into(), params: vec![(ACTION_REF.into(), "ObjectReference".into())], body: vec![record] });
        }
    }
    // A UDF is a Global function: its message box button is a local.
    for function in functions.iter_mut().filter(|function| function.global && function.body.iter().any(|stmt| ir_mentions(stmt, BUTTON_PRESSED))) {
        function.body.insert(0, IrStmt::Expr(format!("Int {BUTTON_PRESSED} = -1")));
    }
    // Split-out helper functions (MenuMode loops, lambdas) share the script variable with the events.
    if events.iter().any(|event| event.body.iter().any(|stmt| ir_mentions(stmt, BUTTON_PRESSED)))
        || functions.iter().any(|function| !function.global && function.body.iter().any(|stmt| ir_mentions(stmt, BUTTON_PRESSED)))
    {
        if declared_vars.contains_key(&BUTTON_PRESSED.to_ascii_lowercase()) {
            return Err(FnvScriptError::Unsupported {
                kind: "message box state",
                name: BUTTON_PRESSED.into(),
                reason: "source symbol collides with generated message box state".into(),
            });
        }
        vars.push(Var { name: BUTTON_PRESSED.into(), ty: "Int".into(), initial: Some("-1".into()) });
    }
    for looping in MENU_LOOPS.take() {
        vars.push(Var { name: looping, ty: "Bool".into(), initial: Some("False".into()) });
    }
    let tracked_menus = TRACKED_MENUS.with_borrow(Clone::clone);
    if !tracked_menus.is_empty() {
        let mut tracking = Vec::new();
        for menu in &tracked_menus {
            let state = format!("B21MenuOpen_{menu}");
            if declared_vars.contains_key(&state.to_ascii_lowercase()) {
                return Err(FnvScriptError::Unsupported { kind: "menu state", name: state, reason: "source symbol collides with generated menu state".into() });
            }
            tracking.push(IrStmt::If {
                cond: format!("(asMenuName == \"{menu}\")"),
                then_branch: vec![IrStmt::Assign { target: state.clone(), value: "abOpening".into() }],
                elif: Vec::new(),
                else_branch: Vec::new(),
            });
            vars.push(Var { name: state, ty: "Bool".into(), initial: Some("False".into()) });
        }
        match events.iter_mut().find(|event| event.name == "OnMenuOpenCloseEvent") {
            Some(event) => event.body.splice(0..0, tracking).for_each(drop),
            None => events.push(Event {
                name: "OnMenuOpenCloseEvent".into(),
                params: vec![("asMenuName".into(), "String".into()), ("abOpening".into(), "Bool".into())],
                body: tracking,
            }),
        }
    }
    if events.iter().any(|event| event.name == "OnMenuOpenCloseEvent") {
        // A GECK quest script's blocks run only while its quest runs; FO4 delivers the registered menu event to a stopped
        // quest too.
        if ctx.papyrus_extends.eq_ignore_ascii_case("Quest")
            && let Some(event) = events.iter_mut().find(|event| event.name == "OnMenuOpenCloseEvent")
        {
            let guard = IrStmt::If { cond: "!IsRunning()".into(), then_branch: vec![IrStmt::Return], elif: Vec::new(), else_branch: Vec::new() };
            // After the menu state, which stays true to the menus while the quest is stopped.
            event.body.insert(tracked_menus.len(), guard);
        }
        let menu_blocks = script.blocks.iter().filter(|block| map_event_signature(&block.event).is_ok_and(|signature| signature.name == "OnMenuOpenCloseEvent"));
        // An unfiltered MenuMode block runs on every menu; filtered blocks and menu state need only their own.
        let mut menus = if menu_blocks.clone().any(|block| block.args.is_empty()) { MENU_MODE_MENUS.to_vec() } else { Vec::new() };
        let filters = menu_blocks.filter_map(|block| block.args.first()).filter_map(menu_filter);
        for menu in filters.chain(tracked_menus.iter().copied()) {
            if !menus.contains(&menu) {
                menus.push(menu);
            }
        }
        let registrations: Vec<IrStmt> = menus.iter().map(|menu| IrStmt::Expr(format!("RegisterForMenuOpenCloseEvent(\"{menu}\")"))).collect();
        match events.iter_mut().find(|event| event.name == "OnInit") {
            Some(event) => event.body.splice(0..0, registrations).for_each(drop),
            None => events.push(Event { name: "OnInit".into(), params: Vec::new(), body: registrations }),
        }
    }
    if events.iter().any(|event| event.name == "OnAnimationEvent") {
        for (lifecycle, call) in [("OnEquipped", "RegisterForAnimationEvent"), ("OnUnequipped", "UnregisterForAnimationEvent")] {
            let registration = IrStmt::Expr(format!("{call}(akActor, \"{WEAPON_FIRE}\")"));
            match events.iter_mut().find(|event| event.name == lifecycle) {
                Some(event) => event.body.insert(0, registration),
                None => events.push(Event { name: lifecycle.into(), params: vec![("akActor".into(), "Actor".into())], body: vec![registration] }),
            }
        }
    }
    if functions.iter().any(|function| function.name == SAY_TO_DONE_ANY) {
        // OnInit runs once per save: OnLoad also registers a save that predates the registration.
        for lifecycle in ["OnInit", "OnLoad"] {
            let registration = IrStmt::Expr(format!("{GECK}.RegisterForSayToDone(Self, \"{}\")", ctx.script_class_name));
            match events.iter_mut().find(|event| event.name == lifecycle) {
                Some(event) => event.body.insert(0, registration),
                None => events.push(Event { name: lifecycle.into(), params: Vec::new(), body: vec![registration] }),
            }
        }
    }
    // FO4 hit and magic-effect events reach only a registered script, once per registration.
    for remote in ["OnHit", "OnMagicEffectApply"] {
        if !events.iter().any(|event| event.name == remote) {
            continue;
        }
        // A weapon's OnHit is its wielder hitting something with it: Fusion:Geck sends the item OnHit meanwhile.
        if remote == "OnHit" && ctx.target.weapon_item {
            for (lifecycle, call) in [("OnEquipped", "RegisterForOwnerHits(Self, akActor)"), ("OnUnequipped", "UnregisterForOwnerHits(Self)")] {
                let registration = IrStmt::Expr(format!("{GECK}.{call}"));
                match events.iter_mut().find(|event| event.name == lifecycle) {
                    Some(event) => event.body.insert(0, registration),
                    None => events.push(Event { name: lifecycle.into(), params: vec![("akActor".into(), "Actor".into())], body: vec![registration] }),
                }
            }
            continue;
        }
        let lifecycles: &[(&str, &[(&str, &str)])] = if ctx.target.base_class == ScriptTarget::MagicEffect {
            &[("OnEffectStart", &[("akTarget", "Actor"), ("akCaster", "Actor")])]
        } else {
            &[("OnInit", &[]), ("OnLoad", &[])]
        };
        for (lifecycle, params) in lifecycles {
            if let Some(event) = events.iter_mut().find(|event| event.name == *lifecycle) {
                event.body.insert(0, remote_registration(ctx, remote));
            } else {
                events.push(Event {
                    name: (*lifecycle).into(),
                    params: params.iter().map(|(name, ty)| ((*name).into(), (*ty).into())).collect(),
                    body: vec![remote_registration(ctx, remote)],
                });
            }
        }
    }
    remote_actor_registration(&mut events);
    if events.iter().any(|event| event.name == MCM_EVENT)
        && let Some(Expr::String(mod_name)) = script.blocks.iter().find(|block| block.event.eq_ignore_ascii_case(MCM_BLOCK)).and_then(|block| block.args.first())
    {
        // OnInit registers a new game; the player-load event registers a save made before the menu existed (external registrations are not saved).
        let external = IrStmt::Expr(format!("RegisterForExternalEvent(\"{MCM_EVENT}|{mod_name}\", \"{MCM_EVENT}\")"));
        let load_game = IrStmt::Expr("RegisterForRemoteEvent(Game.GetPlayer(), \"OnPlayerLoadGame\")".into());
        match events.iter_mut().find(|event| event.name == "OnInit") {
            Some(event) => event.body.splice(0..0, [external.clone(), load_game]).for_each(drop),
            None => events.push(Event { name: "OnInit".into(), params: Vec::new(), body: vec![external.clone(), load_game] }),
        }
        events.push(Event { name: "Actor.OnPlayerLoadGame".into(), params: vec![("akSender".into(), "Actor".into())], body: vec![external] });
    }

    Ok(Module {
        name: ctx.script_class_name.clone(),
        extends: ctx.papyrus_extends.clone(),
        vars,
        properties,
        events,
        functions,
        losses,
    })
}

/// For a UDF script (`Begin Function {a, b}`), whether each `Call` parameter is Int; None for any other script.
pub fn udf_int_params(script: &Script) -> Option<Vec<bool>> {
    let block = script.blocks.iter().find(|block| is_function_block(block))?;
    let names = match block.args.as_slice() {
        [Expr::MapLit(items)] | [Expr::ArrayLit(items)] => items.as_slice(),
        other => other,
    };
    Some(names.iter().map(|name| matches!(name, Expr::Ident(name) if script.variables.iter()
        .any(|var| var.name.eq_ignore_ascii_case(name) && matches!(var.ty, VarType::Int | VarType::Long | VarType::Short)))).collect())
}

fn is_function_block(block: &Block) -> bool {
    block.event.eq_ignore_ascii_case("Function")
}

/// `Begin Function {a, b}` -> `<T> Function Call(a, b) Global`: the script's other variables become locals and
/// `SetFunctionValue` sets the returned value.
fn lower_function(
    block: &Block,
    script: &Script,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<Function, FnvScriptError> {
    let names = match block.args.as_slice() {
        [Expr::MapLit(items)] | [Expr::ArrayLit(items)] => items.clone(),
        other => other.to_vec(),
    };
    let mut params = Vec::new();
    for name in &names {
        let Expr::Ident(name) = name else {
            return Err(FnvScriptError::Unsupported { kind: "function parameter", name: describe_expr(name), reason: "expected a variable name".into() });
        };
        let var = script.variables.iter().find(|var| var.name.eq_ignore_ascii_case(name)).ok_or_else(|| FnvScriptError::Translate {
            kind: "function parameter",
            name: name.clone(),
        })?;
        params.push((papyrus_variable_name(&var.name), udf_var_type(var, declared_vars)));
    }
    let return_kind = first_function_value(&block.statements).map(|value| infer_static_kind(value, ctx, declared_vars));
    let return_type = return_kind.as_ref().map(|kind| match kind {
        StaticKind::Int | StaticKind::Array | StaticKind::Bool => "Int",
        StaticKind::String => "String",
        StaticKind::Record(_) => "Form",
        StaticKind::Float | StaticKind::Unknown => "Float",
    }.to_string());
    let mut body: Vec<IrStmt> = script
        .variables
        .iter()
        .filter(|var| !params.iter().any(|(name, _)| *name == papyrus_variable_name(&var.name)))
        .map(|var| IrStmt::Expr(format!("{} {}", udf_var_type(var, declared_vars), papyrus_variable_name(&var.name))))
        .collect();
    if let Some(ty) = &return_type {
        body.push(IrStmt::Expr(format!("{ty} {FUNCTION_VALUE}")));
    }
    IN_UDF.set(true);
    let lowered = block.statements.iter().try_for_each(|stmt| lower_stmt(stmt, ctx, declared_vars, false, &mut body));
    IN_UDF.set(false);
    lowered?;
    // Fusion's handler dispatch fills it; `call` leaves it None, as a UDF called with no reference.
    if body.iter().any(|stmt| ir_mentions(stmt, UDF_THIS)) {
        params.push((format!("{UDF_THIS} = None"), "ObjectReference".into()));
    }
    if return_type.is_some() {
        return_function_value(&mut body);
        body.push(IrStmt::Expr(format!("Return {FUNCTION_VALUE}")));
    }
    // xNVSE fills the arguments a caller leaves out (`Call TNWEquip Player` for `{rActor, rForm}`) with zero.
    for (name, ty) in &mut params {
        if !name.contains('=') {
            let default = match ty.as_str() {
                "Int" => "0",
                "Float" => "0.0",
                "String" => "\"\"",
                "Bool" => "False",
                _ => "None",
            };
            name.push_str(&format!(" = {default}"));
        }
    }
    Ok(Function { name: "Call".into(), return_type, params, body, global: true })
}

/// A UDF variable's Papyrus type, with a `ref` that holds base forms or numbers typed as `lower` types properties.
fn udf_var_type(var: &crate::ast::VarDecl, declared_vars: &HashMap<String, StaticKind>) -> String {
    match (var.ty, declared_vars.get(&var.name.to_ascii_lowercase())) {
        (VarType::Ref, Some(StaticKind::Record(kind))) if kind == "formkey" => "Form".into(),
        (VarType::Ref, Some(StaticKind::Int)) => "Int".into(),
        (VarType::Ref, Some(StaticKind::Float)) => "Float".into(),
        (VarType::Ref, Some(StaticKind::String)) => "String".into(),
        _ => lower_var_type(var.ty),
    }
}

fn first_function_value(stmts: &[Stmt]) -> Option<&Expr> {
    stmts.iter().find_map(|stmt| match stmt {
        Stmt::Call(call) if call.name.eq_ignore_ascii_case("SetFunctionValue") => call.args.first(),
        Stmt::If { then_branch, elif_branches, else_branch, .. } => first_function_value(then_branch)
            .or_else(|| elif_branches.iter().find_map(|(_, body)| first_function_value(body)))
            .or_else(|| first_function_value(else_branch)),
        Stmt::While { body, .. } | Stmt::ForEach { body, .. } => first_function_value(body),
        _ => None,
    })
}

fn return_function_value(stmts: &mut [IrStmt]) {
    for stmt in stmts {
        match stmt {
            IrStmt::Return => *stmt = IrStmt::Expr(format!("Return {FUNCTION_VALUE}")),
            IrStmt::If { then_branch, elif, else_branch, .. } => {
                return_function_value(then_branch);
                elif.iter_mut().for_each(|(_, body)| return_function_value(body));
                return_function_value(else_branch);
            }
            IrStmt::While { body, .. } => return_function_value(body),
            _ => {}
        }
    }
}

fn uses_seconds_passed_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(name) => name.eq_ignore_ascii_case("GetSecondsPassed"),
        Expr::Call(call) => {
            call.name.eq_ignore_ascii_case("GetSecondsPassed")
                || call.args.iter().any(uses_seconds_passed_expr)
                || call
                    .receiver
                    .as_deref()
                    .is_some_and(uses_seconds_passed_expr)
        }
        Expr::Member { receiver, name } => {
            name.eq_ignore_ascii_case("GetSecondsPassed") || uses_seconds_passed_expr(receiver)
        }
        Expr::BinOp { lhs, rhs, .. } => {
            uses_seconds_passed_expr(lhs) || uses_seconds_passed_expr(rhs)
        }
        Expr::UnaryOp { operand, .. } => uses_seconds_passed_expr(operand),
        _ => false,
    }
}

fn uses_seconds_passed_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Set { value, .. } => uses_seconds_passed_expr(value),
        Stmt::Call(call) => {
            call.name.eq_ignore_ascii_case("GetSecondsPassed")
                || call.args.iter().any(uses_seconds_passed_expr)
        }
        Stmt::If {
            cond,
            then_branch,
            elif_branches,
            else_branch,
        } => {
            uses_seconds_passed_expr(cond)
                || then_branch.iter().any(uses_seconds_passed_stmt)
                || elif_branches.iter().any(|(cond, body)| {
                    uses_seconds_passed_expr(cond) || body.iter().any(uses_seconds_passed_stmt)
                })
                || else_branch.iter().any(uses_seconds_passed_stmt)
        }
        _ => false,
    }
}

const ACTION_REF: &str = "akActionRef";
const GECK: &str = "Fusion:Geck";

fn fatigue_native(function: &str) -> Option<&'static str> {
    Some(match function {
        "getav" | "getactorvalue" => "GetFatigue",
        "getbaseav" | "getbaseactorvalue" | "getpermav" | "getpermanentactorvalue" => "GetBaseFatigue",
        "damageav" | "damageactorvalue" => "DamageFatigue",
        "restoreav" | "restoreactorvalue" => "RestoreFatigue",
        "modav" | "modactorvalue" => "ModFatigue",
        "setav" | "setactorvalue" => "SetBaseFatigue",
        "forceav" | "forceactorvalue" => "ForceFatigue",
        _ => return None,
    })
}

/// FO3/FNV AI actor values FO4 lacks (Responsibility's karma reaction, Mood's default facial expression). Fusion:Geck
/// keeps them per actor unless the actor-value map names an FO4 one (TES4's Responsibility is FO4's Morality).
pub const FUSION_KEPT_ACTOR_VALUES: [&str; 2] = ["mood", "responsibility"];

/// The Fusion:Geck native a GECK actor-value call on a kept actor value becomes, and the sign of its amount.
fn legacy_actor_value_native(function: &str, actor_value: &str, ctx: &FnvScriptContext) -> Option<(&'static str, &'static str)> {
    let name = actor_value.to_ascii_lowercase();
    if !FUSION_KEPT_ACTOR_VALUES.contains(&name.as_str()) || ctx.actor_value_map.contains_key(&name) {
        return None;
    }
    Some(match function {
        "getav" | "getactorvalue" | "getbaseav" | "getbaseactorvalue" | "getpermav" | "getpermanentactorvalue" => ("GetLegacyActorValue", ""),
        "setav" | "setactorvalue" | "forceav" | "forceactorvalue" => ("SetLegacyActorValue", ""),
        "modav" | "modactorvalue" | "restoreav" | "restoreactorvalue" => ("ModLegacyActorValue", ""),
        "damageav" | "damageactorvalue" => ("ModLegacyActorValue", "-"),
        _ => return None,
    })
}
const LAST_ACTION_REF: &str = "B21LastActionRef";

fn rename_word(text: &mut String, from: &str, to: &str) {
    let mut renamed = String::with_capacity(text.len());
    let mut word = String::new();
    for ch in text.chars().chain(std::iter::once('\0')) {
        if ch == '_' || ch.is_ascii_alphanumeric() {
            word.push(ch);
            continue;
        }
        renamed.push_str(if word == from { to } else { &word });
        word.clear();
        if ch != '\0' {
            renamed.push(ch);
        }
    }
    *text = renamed;
}

fn rename_ir_word(stmt: &mut IrStmt, from: &str, to: &str) {
    match stmt {
        IrStmt::Assign { target, value } => {
            rename_word(target, from, to);
            rename_word(value, from, to);
        }
        IrStmt::Expr(text) => rename_word(text, from, to),
        IrStmt::If { cond, then_branch, elif, else_branch } => {
            rename_word(cond, from, to);
            then_branch.iter_mut().for_each(|stmt| rename_ir_word(stmt, from, to));
            for (cond, body) in elif {
                rename_word(cond, from, to);
                body.iter_mut().for_each(|stmt| rename_ir_word(stmt, from, to));
            }
            else_branch.iter_mut().for_each(|stmt| rename_ir_word(stmt, from, to));
        }
        IrStmt::While { cond, body } => {
            rename_word(cond, from, to);
            body.iter_mut().for_each(|stmt| rename_ir_word(stmt, from, to));
        }
        IrStmt::Return | IrStmt::Comment(_) => {}
    }
}

/// The identifier spellings `body` uses for `name`, matched case-insensitively (GECK names are; Papyrus keeps one).
fn ir_spelling(body: &[IrStmt], name: &str) -> Option<String> {
    fn text(stmt: &IrStmt, out: &mut String) {
        match stmt {
            IrStmt::Assign { target, value } => out.extend([target.as_str(), " ", value.as_str(), " "]),
            IrStmt::Expr(line) => out.extend([line.as_str(), " "]),
            IrStmt::If { cond, then_branch, elif, else_branch } => {
                out.extend([cond.as_str(), " "]);
                then_branch.iter().chain(else_branch).for_each(|stmt| text(stmt, out));
                for (cond, body) in elif {
                    out.extend([cond.as_str(), " "]);
                    body.iter().for_each(|stmt| text(stmt, out));
                }
            }
            IrStmt::While { cond, body } => {
                out.extend([cond.as_str(), " "]);
                body.iter().for_each(|stmt| text(stmt, out));
            }
            IrStmt::Return | IrStmt::Comment(_) => {}
        }
    }
    let mut all = String::new();
    body.iter().for_each(|stmt| text(stmt, &mut all));
    all.split(|ch: char| !(ch == '_' || ch.is_ascii_alphanumeric())).find(|token| token.eq_ignore_ascii_case(name)).map(str::to_string)
}

fn ir_mentions(stmt: &IrStmt, name: &str) -> bool {
    let word = |text: &str| text.split(|ch: char| !(ch == '_' || ch.is_ascii_alphanumeric())).any(|token| token == name);
    match stmt {
        IrStmt::Assign { target, value } => word(target) || word(value),
        IrStmt::Expr(text) => word(text),
        IrStmt::If { cond, then_branch, elif, else_branch } => {
            word(cond)
                || then_branch.iter().any(|stmt| ir_mentions(stmt, name))
                || elif.iter().any(|(cond, body)| word(cond) || body.iter().any(|stmt| ir_mentions(stmt, name)))
                || else_branch.iter().any(|stmt| ir_mentions(stmt, name))
        }
        IrStmt::While { cond, body } => word(cond) || body.iter().any(|stmt| ir_mentions(stmt, name)),
        IrStmt::Return | IrStmt::Comment(_) => false,
    }
}

/// The reference a GECK call without an explicit `ref.` acts on. A magic effect script's is its target; a quest
/// script's is the player.
fn implicit_self(ctx: &FnvScriptContext, _function: &str) -> Result<String, FnvScriptError> {
    if IN_UDF.get() {
        return Ok(UDF_THIS.into());
    }
    match ctx.target.base_class {
        ScriptTarget::MagicEffect => Ok("GetTargetActor()".into()),
        ScriptTarget::Quest => Ok("Game.GetPlayer()".into()),
        _ => Ok("Self".into()),
    }
}

/// The form a script instance runs on, as the Form a native keys per-caller state on.
fn script_form(ctx: &FnvScriptContext) -> &'static str {
    if IN_UDF.get() {
        return UDF_THIS;
    }
    match ctx.target.base_class {
        ScriptTarget::MagicEffect => "GetBaseObject()",
        ScriptTarget::ReferenceAlias => "GetReference()",
        _ => "Self",
    }
}

fn remote_registration(ctx: &FnvScriptContext, event: &str) -> IrStmt {
    let target = match ctx.target.base_class {
        ScriptTarget::ReferenceAlias => "GetReference()",
        // An effect script hears its target's events (DLC03TeslaArmorShockScript's OnHit: the wearer was hit).
        ScriptTarget::MagicEffect => "GetTargetActor()",
        _ => "Self",
    };
    let function = if event == "OnHit" { "RegisterForHitEvent" } else { "RegisterForMagicEffectApplyEvent" };
    IrStmt::Expr(format!("{function}({target})"))
}

/// GECK strings are raw (`"fx\thefrontier\"` is a path); Papyrus reads `\t` as a tab and `\"` as a quote.
fn papyrus_string_literal(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn lower_constant_initializer(expr: &Expr, var_type: VarType) -> Result<String, FnvScriptError> {
    let compatible = matches!(
        (var_type, expr),
        (VarType::Int | VarType::Long | VarType::Short, Expr::Int(_))
            | (VarType::Float, Expr::Int(_) | Expr::Float(_))
            | (VarType::StringVar, Expr::String(_))
    );
    if !compatible {
        return Err(FnvScriptError::Unsupported {
            kind: "variable initializer",
            name: format!("{expr:?}"),
            reason: format!("initializer is not a constant compatible with {var_type:?}"),
        });
    }
    Ok(match expr {
        Expr::Int(value) => value.to_string(),
        Expr::Float(value) => value.to_string(),
        Expr::String(value) => papyrus_string_literal(value),
        _ => unreachable!(),
    })
}

fn collect_base_form_refs(stmts: &[Stmt], ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut Vec<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::Set { target: LValue::Var(name), value } => {
                let name = name.to_ascii_lowercase();
                if declared_vars.get(&name) == Some(&StaticKind::Record("object_reference".into()))
                    // Any non-reference form (`set quest to FFRadioSignals01` in FFRadioSignalSCRIPT).
                    && matches!(infer_static_kind(value, ctx, declared_vars), StaticKind::Record(kind) if !matches!(kind.as_str(), "object_reference" | "actor"))
                    && !out.contains(&name)
                {
                    out.push(name);
                }
            }
            Stmt::If { then_branch, elif_branches, else_branch, .. } => {
                collect_base_form_refs(then_branch, ctx, declared_vars, out);
                for (_, body) in elif_branches {
                    collect_base_form_refs(body, ctx, declared_vars, out);
                }
                collect_base_form_refs(else_branch, ctx, declared_vars, out);
            }
            Stmt::While { body, .. } => collect_base_form_refs(body, ctx, declared_vars, out),
            // `foreach item <- container`: the item is each inventory entry's base form (Fallout 4 keeps no
            // references for items in a container).
            Stmt::ForEach { var, iterable, body } => {
                let name = var.to_ascii_lowercase();
                if declared_vars.get(&name) == Some(&StaticKind::Record("object_reference".into()))
                    && matches!(infer_static_kind(iterable, ctx, declared_vars), StaticKind::Record(_))
                    && !out.contains(&name)
                {
                    out.push(name);
                }
                collect_base_form_refs(body, ctx, declared_vars, out);
            }
            _ => {}
        }
    }
}

/// `ref` variables a condition compares with a non-reference form (`if rNote == SomeNote`) hold base forms.
fn collect_compared_base_forms(stmts: &[Stmt], ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut Vec<String>) {
    fn visit(expr: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut Vec<String>) {
        let Expr::BinOp { op, lhs, rhs } = expr else { return };
        if matches!(op, BinOp::And | BinOp::Or) {
            visit(lhs, ctx, declared_vars, out);
            visit(rhs, ctx, declared_vars, out);
            return;
        }
        if !matches!(op, BinOp::Eq | BinOp::Ne) {
            return;
        }
        for (var, other) in [(lhs, rhs), (rhs, lhs)] {
            if let Expr::Ident(name) = var.as_ref()
                && declared_vars.get(&name.to_ascii_lowercase()) == Some(&StaticKind::Record("object_reference".into()))
                && matches!(infer_static_kind(other, ctx, declared_vars), StaticKind::Record(kind) if !matches!(kind.as_str(), "object_reference" | "actor"))
                && !out.contains(&name.to_ascii_lowercase())
            {
                out.push(name.to_ascii_lowercase());
            }
        }
    }
    for stmt in stmts {
        if let Stmt::If { cond, then_branch, elif_branches, else_branch } = stmt {
            visit(cond, ctx, declared_vars, out);
            collect_compared_base_forms(then_branch, ctx, declared_vars, out);
            for (cond, body) in elif_branches {
                visit(cond, ctx, declared_vars, out);
                collect_compared_base_forms(body, ctx, declared_vars, out);
            }
            collect_compared_base_forms(else_branch, ctx, declared_vars, out);
        }
    }
}

fn is_get_script(value: &Expr) -> bool {
    matches!(value, Expr::Call(FunctionCall { name, .. }) | Expr::Member { name, .. } if name.eq_ignore_ascii_case("GetScript"))
}

fn collect_script_refs(stmts: &[Stmt], ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut Vec<String>) {
    for stmt in stmts {
        match stmt {
            // `ForEach rScript <- ScriptList`: the list holds converted script classes, so the variable holds a name.
            Stmt::ForEach { var, iterable: Expr::Ident(list), body }
                if ctx.target.script_list(list).is_some()
                    && matches!(declared_vars.get(&var.to_ascii_lowercase()), Some(StaticKind::Record(_))) =>
            {
                if !out.contains(&var.to_ascii_lowercase()) {
                    out.push(var.to_ascii_lowercase());
                }
                collect_script_refs(body, ctx, declared_vars, out);
            }
            Stmt::Set { target: LValue::Var(name), value: Expr::Call(FunctionCall { name: function, .. }) | Expr::Member { name: function, .. } }
                if function.eq_ignore_ascii_case("GetScript")
                    && declared_vars.get(&name.to_ascii_lowercase()) == Some(&StaticKind::Record("object_reference".into()))
                    && !out.contains(&name.to_ascii_lowercase()) =>
            {
                out.push(name.to_ascii_lowercase());
            }
            Stmt::If { then_branch, elif_branches, else_branch, .. } => {
                collect_script_refs(then_branch, ctx, declared_vars, out);
                elif_branches.iter().for_each(|(_, body)| collect_script_refs(body, ctx, declared_vars, out));
                collect_script_refs(else_branch, ctx, declared_vars, out);
            }
            Stmt::While { body, .. } | Stmt::ForEach { body, .. } => collect_script_refs(body, ctx, declared_vars, out),
            _ => {}
        }
    }
}

/// How a statement sets a `ref` variable: to a number (Float when any value is one) or to something else but the `0`
/// that clears it.
#[derive(Default)]
struct RefSets {
    number: Option<StaticKind>,
    record: bool,
}

fn collect_ref_sets(stmts: &[Stmt], ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut HashMap<String, RefSets>) {
    for stmt in stmts {
        match stmt {
            Stmt::Set { target: LValue::Var(name), value } => {
                let name = name.to_ascii_lowercase();
                if declared_vars.get(&name) != Some(&StaticKind::Record("object_reference".into())) {
                    continue;
                }
                let entry = out.entry(name).or_default();
                if matches!(value, Expr::Int(0)) {
                    continue;
                }
                match number_kind(value, ctx, declared_vars) {
                    Some(kind) => entry.number = Some(if entry.number == Some(StaticKind::Float) { StaticKind::Float } else { kind }),
                    None => entry.record = true,
                }
            }
            Stmt::If { then_branch, elif_branches, else_branch, .. } => {
                collect_ref_sets(then_branch, ctx, declared_vars, out);
                for (_, body) in elif_branches {
                    collect_ref_sets(body, ctx, declared_vars, out);
                }
                collect_ref_sets(else_branch, ctx, declared_vars, out);
            }
            Stmt::While { body, .. } | Stmt::ForEach { body, .. } => collect_ref_sets(body, ctx, declared_vars, out),
            _ => {}
        }
    }
}

/// The number kind a value gives a `ref` variable it is set to: literals, arithmetic and numeric command results
/// (`set xpos to Ref.GetPos X`).
fn number_kind(value: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Option<StaticKind> {
    // Another script's variable read by name into a `ref`: a reference (GetVariableForm), not a number.
    if let Expr::Member { receiver, name } = value
        && by_name_variable(receiver, name, ctx)
    {
        return None;
    }
    match infer_static_kind(value, ctx, declared_vars) {
        StaticKind::Int | StaticKind::Bool => Some(StaticKind::Int),
        StaticKind::Float => Some(StaticKind::Float),
        StaticKind::Unknown if matches!(value, Expr::BinOp { op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod, .. }) => Some(StaticKind::Float),
        _ => None,
    }
}

/// The number type of a `ref` another script sets from outside, judged from the literals this script sets it to
/// (the type its Papyrus property gets, which the setting scripts' member assignments must agree with).
pub fn numeric_ref_member_types(script: &Script) -> HashMap<String, &'static str> {
    let ctx = FnvScriptContext {
        function_map: crate::function_map::FunctionMap::from_yaml("").expect("an empty function map parses"),
        actor_value_map: HashMap::new(),
        mod_prefix: String::new(),
        strict: false,
        script_class_name: String::new(),
        target: crate::context::TargetMetadata::for_extends("ObjectReference"),
        papyrus_extends: "ObjectReference".into(),
    };
    let declared_vars: HashMap<String, StaticKind> = script.variables.iter().map(|var| (var.name.to_ascii_lowercase(), static_kind_for_var(var.ty))).collect();
    let mut sets = HashMap::new();
    for block in &script.blocks {
        collect_ref_sets(&block.statements, &ctx, &declared_vars, &mut sets);
    }
    sets.into_iter()
        .filter(|(_, sets)| !sets.record)
        .filter_map(|(name, sets)| Some((name, if sets.number? == StaticKind::Float { "Float" } else { "Int" })))
        .collect()
}

/// `ref` variables used only where a command takes a base form (`PlaceAtMe SpawnCar`) hold base forms, which other
/// scripts set to ActorBases and Weathers. Variables compared with a script name hold that converted script's name.
fn collect_form_only_refs(stmts: &[Stmt], ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> RefUsage {
    let mut uses = RefUses { ctx, declared_vars, form: HashSet::new(), other: HashSet::new(), script: HashSet::new(), float: HashSet::new(), int: HashSet::new() };
    uses.stmts(stmts);
    let mut forms: Vec<String> = uses.form.difference(&uses.other).filter(|name| !uses.script.contains(*name)).cloned().collect();
    let mut scripts: Vec<String> = uses.script.difference(&uses.other).cloned().collect();
    let mut numbers: Vec<(String, StaticKind)> = uses
        .float
        .union(&uses.int)
        .filter(|name| !uses.other.contains(*name) && !uses.form.contains(*name) && !uses.script.contains(*name))
        .map(|name| (name.clone(), if uses.float.contains(name) { StaticKind::Float } else { StaticKind::Int }))
        .collect();
    forms.sort();
    scripts.sort();
    numbers.sort_by(|left, right| left.0.cmp(&right.0));
    RefUsage { forms, scripts, numbers }
}

struct RefUsage {
    forms: Vec<String>,
    scripts: Vec<String>,
    numbers: Vec<(String, StaticKind)>,
}

struct RefUses<'a> {
    ctx: &'a FnvScriptContext,
    declared_vars: &'a HashMap<String, StaticKind>,
    form: HashSet<String>,
    other: HashSet<String>,
    script: HashSet<String>,
    /// Passed where a command takes a number (`SetPos x xpos`) or writes one (`GetRayCastPos outX outY outZ`).
    float: HashSet<String>,
    int: HashSet<String>,
}

impl RefUses<'_> {
    fn ref_var(&self, expr: &Expr) -> Option<String> {
        let Expr::Ident(name) = expr else { return None };
        let name = name.to_ascii_lowercase();
        (self.declared_vars.get(&name) == Some(&StaticKind::Record("object_reference".into()))).then_some(name)
    }

    fn is_script_name(&self, expr: &Expr) -> bool {
        matches!(expr, Expr::Ident(name) if self.ctx.target.udf_class(name).is_some())
    }

    fn stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            match stmt {
                Stmt::Set { target, value } => {
                    match target {
                        LValue::Var(name) => {
                            if self.ref_var(&Expr::Ident(name.clone())).is_some() && is_get_script(value) {
                                self.script.insert(name.to_ascii_lowercase());
                            }
                            // Another script's `ref` member is declared a reference whatever its owner turned it into (a Form).
                            if !matches!(value, Expr::Member { .. }) && matches!(infer_static_kind(value, self.ctx, self.declared_vars), StaticKind::Record(kind) if matches!(kind.as_str(), "object_reference" | "actor")) {
                                self.other.insert(name.to_ascii_lowercase());
                            }
                        }
                        LValue::Member { receiver, .. } => self.expr(receiver),
                        LValue::Index { base, key } => {
                            self.expr(base);
                            self.expr(key);
                        }
                    }
                    self.expr(value);
                }
                Stmt::If { cond, then_branch, elif_branches, else_branch } => {
                    self.condition(cond);
                    self.stmts(then_branch);
                    for (cond, body) in elif_branches {
                        self.condition(cond);
                        self.stmts(body);
                    }
                    self.stmts(else_branch);
                }
                Stmt::Call(call) => self.call(call),
                Stmt::While { cond, body } => {
                    self.condition(cond);
                    self.stmts(body);
                }
                Stmt::ForEach { iterable, body, .. } => {
                    self.expr(iterable);
                    self.stmts(body);
                }
                Stmt::Return | Stmt::ScriptBlockEnd | Stmt::Break | Stmt::Continue => {}
            }
        }
    }

    /// A bare variable as a condition tests it against 0: neutral.
    fn condition(&mut self, expr: &Expr) {
        if self.ref_var(expr).is_none() {
            self.expr(expr);
        }
    }

    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Ident(_) => {
                if let Some(name) = self.ref_var(expr) {
                    self.other.insert(name);
                }
            }
            Expr::BinOp { op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, lhs, rhs } => {
                for (side, other) in [(lhs, rhs), (rhs, lhs)] {
                    match self.ref_var(side) {
                        Some(_) if matches!(**other, Expr::Int(_)) => {}
                        Some(name) if matches!(**other, Expr::Float(_)) => {
                            self.float.insert(name);
                        }
                        Some(name) if self.is_script_name(other) => {
                            self.script.insert(name);
                        }
                        _ => self.expr(side),
                    }
                }
            }
            // `if (rSound && bPlay)` tests the variable against 0 like a bare condition does: neutral.
            Expr::BinOp { op: BinOp::And | BinOp::Or, lhs, rhs } => {
                self.condition(lhs);
                self.condition(rhs);
            }
            // A variable in arithmetic is a number.
            Expr::BinOp { op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod, lhs, rhs } => {
                for side in [lhs, rhs] {
                    match self.ref_var(side) {
                        Some(name) => {
                            self.float.insert(name);
                        }
                        None => self.expr(side),
                    }
                }
            }
            Expr::BinOp { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            Expr::UnaryOp { operand, .. } => self.condition(operand),
            Expr::Member { receiver, .. } => self.expr(receiver),
            Expr::Call(call) => self.call(call),
            Expr::Index { base, key } => {
                self.expr(base);
                self.expr(key);
            }
            Expr::Slice { low, high } => {
                self.expr(low);
                self.expr(high);
            }
            Expr::Pair { key, value } => {
                self.expr(key);
                self.expr(value);
            }
            Expr::ArrayLit(items) | Expr::MapLit(items) => items.iter().for_each(|item| self.expr(item)),
            Expr::Lambda(block) => self.stmts(&block.statements),
            Expr::ArrowLambda { body, .. } => self.expr(body),
            Expr::Assign { value, .. } => self.expr(value),
            Expr::Int(_) | Expr::Float(_) | Expr::String(_) => {}
        }
    }

    fn call(&mut self, call: &FunctionCall) {
        if let Some(receiver) = &call.receiver {
            self.expr(receiver);
        }
        let entry = self.ctx.function_map.get_for_arity(&call.name, call.args.len());
        let outputs = OUT_VAR_COMMANDS.iter().find(|command| command.name.eq_ignore_ascii_case(&call.name)).map_or(0, |command| command.outputs);
        // More arguments than the map knows (JIP `ModelHasBlock rForm "x"`): lowering drops or stubs the call, and its
        // argument kinds do not line up with the arguments.
        let unaligned = entry.is_some_and(|entry| call.args.len() > entry.arg_kinds.len());
        for (index, arg) in call.args.iter().enumerate() {
            let kind = entry.and_then(|entry| entry.arg_kinds.get(index)).map(String::as_str);
            match self.ref_var(arg) {
                Some(name) if index < outputs => {
                    self.float.insert(name);
                }
                Some(name) if kind == Some("formkey") => {
                    self.form.insert(name);
                }
                Some(name) if kind == Some("float") => {
                    self.float.insert(name);
                }
                Some(name) if kind == Some("int") => {
                    self.int.insert(name);
                }
                // An unconverted command, or one that takes any value, says nothing about what the variable holds.
                Some(_) if unaligned || (entry.is_none() && self.ctx.function_map.extender_stub(&call.name).is_some()) || matches!(kind, Some("var" | "ignored")) => {}
                Some(name) => {
                    self.other.insert(name);
                }
                None => self.expr(arg),
            }
        }
    }
}

fn lower_var_type(var_type: VarType) -> String {
    match var_type {
        VarType::Int | VarType::Long | VarType::Short => "Int".into(),
        VarType::Float => "Float".into(),
        VarType::Ref => "ObjectReference".into(),
        VarType::StringVar => "String".into(),
        VarType::ArrayVar => "Int".into(),
    }
}

fn static_kind_for_var(var_type: VarType) -> StaticKind {
    match var_type {
        VarType::Int | VarType::Long | VarType::Short => StaticKind::Int,
        VarType::Float => StaticKind::Float,
        VarType::Ref => StaticKind::Record("object_reference".into()),
        VarType::StringVar => StaticKind::String,
        VarType::ArrayVar => StaticKind::Array,
    }
}

fn lower_block(
    block: &Block,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<Event, FnvScriptError> {
    if block.event.eq_ignore_ascii_case(MCM_BLOCK) {
        return lower_mcm_change(block, ctx, declared_vars);
    }
    let signature = map_event_signature(&block.event)?;
    let action_ref = signature.params.iter().any(|(name, _)| name == ACTION_REF);
    let mut body = Vec::new();
    for stmt in &block.statements {
        lower_stmt(stmt, ctx, declared_vars, action_ref, &mut body)?;
    }
    if block.statements.iter().any(uses_seconds_passed_stmt) {
        body.splice(0..0, seconds_passed_sample());
    }
    // JIP runs none of a waiting script's blocks.
    if SCRIPT_WAITS.get() {
        body.insert(0, script_waiting_guard());
    }
    // An object script on a mixed or unprovable base still runs actor blocks when its reference is an actor: FO4 gives
    // an ObjectReference script those events by remote registration (`remote_actor_registration`).
    let remote_actor = ctx.target.base_class == ScriptTarget::ObjectReference && ACTOR_EVENTS.contains(&signature.name.as_str());
    if !remote_actor {
        validate_event_target(&signature.name, ctx.target.base_class)?;
    }
    // The GECK compiles no parameter for ScriptEffect blocks and runs them on every effect. Other blocks take one
    // parameter: the GECK compiles the first and ignores the rest.
    let filters = if block.event.to_ascii_lowercase().starts_with("scripteffect") { &[][..] } else { &block.args[..block.args.len().min(1)] };
    if signature.name == "OnMenuOpenCloseEvent"
        && let Some(filter) = filters.first()
    {
        let menu = menu_filter(filter).ok_or_else(|| FnvScriptError::Unsupported {
            kind: "MenuMode filter",
            name: describe_expr(filter),
            reason: "the menu type has no FO4 menu".into(),
        })?;
        // The GECK runs a MenuMode block every frame its menu is up: the block becomes a function the open event repeats
        // until the menu closes. It also runs once on close, so a container script still sees the last transfer.
        let index = MENU_LOOPS.with_borrow(Vec::len);
        let (function, looping) = (format!("B21MenuMode{index}"), format!("B21MenuModeLoop{index}"));
        LAMBDAS.with_borrow_mut(|lambdas| lambdas.push(Function { name: function.clone(), return_type: None, params: Vec::new(), body, global: false }));
        MENU_LOOPS.with_borrow_mut(|loops| loops.push(looping.clone()));
        let open = menu_open_state(menu);
        let repeat = IrStmt::While {
            cond: open.clone(),
            body: vec![
                IrStmt::Expr("Utility.WaitMenuMode(0.0333)".into()),
                IrStmt::If { cond: open, then_branch: vec![IrStmt::Expr(format!("{function}()"))], elif: Vec::new(), else_branch: Vec::new() },
            ],
        };
        let start = IrStmt::If {
            cond: format!("(abOpening && !{looping})"),
            then_branch: vec![
                IrStmt::Assign { target: looping.clone(), value: "True".into() },
                repeat,
                IrStmt::Assign { target: looping, value: "False".into() },
            ],
            elif: Vec::new(),
            else_branch: Vec::new(),
        };
        // The source race menu stops the game, so what its block starts plays out once the menu closes; FO4's does not.
        let (cond, then_branch) = if menu == "LooksMenu" {
            (format!("(asMenuName == \"{menu}\" && !abOpening)"), vec![IrStmt::Expr(format!("{function}()"))])
        } else {
            (format!("(asMenuName == \"{menu}\")"), vec![IrStmt::Expr(format!("{function}()")), start])
        };
        body = vec![IrStmt::If {
            cond,
            then_branch,
            elif: Vec::new(),
            else_branch: Vec::new(),
        }];
    } else if let Some(filter) = filters.first() {
        let Some(filter_param) = signature.filter_param else {
            return Err(FnvScriptError::Unsupported {
                kind: "event filter",
                name: block.event.clone(),
                reason: "FO4 event has no compatible source-reference filter".into(),
            });
        };
        let filter_value = lower_expr(filter, ctx, declared_vars)?;
        let list_filter = matches!(filter, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("FormList")));
        body = vec![IrStmt::If {
            cond: if list_filter {
                format!("{filter_value}.HasForm({filter_param})")
            } else {
                format!("({filter_param} == {filter_value})")
            },
            then_branch: body,
            elif: Vec::new(),
            else_branch: Vec::new(),
        }];
    }
    // FO4 reports removal from a container through the same event.
    if block.event.eq_ignore_ascii_case("OnFire") {
        body = vec![IrStmt::If { cond: format!("(asEventName == \"{WEAPON_FIRE}\")"), then_branch: body, elif: Vec::new(), else_branch: Vec::new() }];
    }
    if block.event.eq_ignore_ascii_case("OnAdd") && block.args.is_empty() {
        body = vec![IrStmt::If { cond: "(akNewContainer != None)".into(), then_branch: body, elif: Vec::new(), else_branch: Vec::new() }];
    }
    // TES4 OnDrop: the item left a container for the world.
    if block.event.eq_ignore_ascii_case("OnDrop") {
        body = vec![IrStmt::If { cond: "(akNewContainer == None)".into(), then_branch: body, elif: Vec::new(), else_branch: Vec::new() }];
    }
    // GECK OnSell [seller]: the item went from the seller to a vendor through the barter menu.
    if block.event.eq_ignore_ascii_case("OnSell") {
        body = vec![IrStmt::If { cond: format!("(akNewContainer != None && {})", menu_open_state("BarterMenu")), then_branch: body, elif: Vec::new(), else_branch: Vec::new() }];
    }
    if matches!(signature.name.as_str(), "OnHit" | "OnMagicEffectApply") && !(ctx.target.weapon_item && signature.name == "OnHit") {
        body.insert(0, remote_registration(ctx, &signature.name));
    }
    if signature.name == "OnCombatStateChanged" {
        body = vec![IrStmt::If {
            cond: format!(
                "(aeCombatState == {})",
                if block.event.eq_ignore_ascii_case("OnStartCombat") {
                    1
                } else {
                    0
                }
            ),
            then_branch: body,
            elif: Vec::new(),
            else_branch: Vec::new(),
        }];
    }
    if remote_actor {
        return Ok(Event {
            name: format!("Actor.{}", signature.name),
            params: std::iter::once(("akSender".to_string(), "Actor".to_string())).chain(signature.params).collect(),
            body,
        });
    }
    Ok(Event {
        name: signature.name,
        params: signature.params,
        body,
    })
}

/// Block the MCM converter writes (`Begin McmSettingChange "<mod>" <optionVar> <valueVar> "b2" "f3" ...`): one token per menu
/// option, the kind letter (`b` checkbox, `f` slider) then the FNV option number.
pub const MCM_BLOCK: &str = "McmSettingChange";
const MCM_EVENT: &str = "OnMCMSettingChange";

/// FO4 MCM tells the mod which setting changed; the FNV body reads the option number and new value from two script variables.
fn lower_mcm_change(block: &Block, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<Event, FnvScriptError> {
    let bad = |reason: &str| FnvScriptError::Unsupported { kind: "MCM block", name: block.event.clone(), reason: reason.into() };
    let [Expr::String(_), Expr::Ident(option_var), Expr::Ident(value_var), tokens @ ..] = block.args.as_slice() else {
        return Err(bad("expected a mod name, the option variable, the value variable and option tokens"));
    };
    let (option_var, value_var) = (papyrus_variable_name(option_var), papyrus_variable_name(value_var));
    let value_is_int = matches!(declared_vars.get(&value_var.to_ascii_lowercase()), Some(StaticKind::Int));
    // MCM is an optional runtime mod: called by name, so the script compiles without its MCM.psc header.
    let mut body = vec![
        IrStmt::Expr("Var[] B21McmArgs = new Var[2]".into()),
        IrStmt::Expr("B21McmArgs[0] = asModName".into()),
        IrStmt::Expr("B21McmArgs[1] = asId".into()),
    ];
    for token in tokens {
        let Expr::String(token) = token else { return Err(bad("option tokens are strings")) };
        let (kind, number) = token.split_at(1);
        let (read, id) = match kind {
            "b" => ("((Utility.CallGlobalFunction(\"MCM\", \"GetModSettingBool\", B21McmArgs) as Bool) as Int)", format!("bOpt{number}:Main")),
            "f" => ("(Utility.CallGlobalFunction(\"MCM\", \"GetModSettingFloat\", B21McmArgs) as Float)", format!("fOpt{number}:Main")),
            _ => return Err(bad("option token kind is b or f")),
        };
        let value = if value_is_int && kind == "f" { format!("({read} as Int)") } else { read.to_string() };
        body.push(IrStmt::If {
            cond: format!("(asId == \"{id}\")"),
            then_branch: vec![
                IrStmt::Assign { target: option_var.clone(), value: number.into() },
                IrStmt::Assign { target: value_var.clone(), value },
            ],
            elif: Vec::new(),
            else_branch: Vec::new(),
        });
    }
    for stmt in &block.statements {
        lower_stmt(stmt, ctx, declared_vars, false, &mut body)?;
    }
    Ok(Event { name: MCM_EVENT.into(), params: vec![("asModName".into(), "String".into()), ("asId".into(), "String".into())], body })
}

const ACTOR_EVENTS: &[&str] = &["OnDeath", "OnCombatStateChanged", "OnPackageStart", "OnPackageEnd", "OnPackageChange", "OnItemEquipped", "OnItemUnequipped"];

/// `If (Self as Actor)` registration of each `Actor.<event>` remote event, run as the reference initializes and loads.
fn remote_actor_registration(events: &mut Vec<Event>) {
    let remote: Vec<String> = events.iter().filter_map(|event| event.name.strip_prefix("Actor.")).map(str::to_string).collect();
    if remote.is_empty() {
        return;
    }
    let registration = IrStmt::If {
        cond: "(Self as Actor)".into(),
        then_branch: remote.iter().map(|event| IrStmt::Expr(format!("RegisterForRemoteEvent(Self as Actor, \"{event}\")"))).collect(),
        elif: Vec::new(),
        else_branch: Vec::new(),
    };
    for lifecycle in ["OnInit", "OnLoad"] {
        match events.iter_mut().find(|event| event.name == lifecycle) {
            Some(event) => event.body.insert(0, registration.clone()),
            None => events.push(Event { name: lifecycle.into(), params: Vec::new(), body: vec![registration.clone()] }),
        }
    }
}

fn fo4_menu_for_type(menu_type: i64) -> Option<&'static str> {
    Some(match menu_type {
        1001 => "MessageBoxMenu",
        // 1: the four Pip-Boy menus.
        1 | 1002 | 1003 | 1023 => "PipboyMenu",
        1004 => "HUDMenu",
        1007 => "LoadingMenu",
        1008 => "ContainerMenu",
        1009 => "DialogueMenu",
        1012 => "SleepWaitMenu",
        1013 => "PauseMenu",
        1014 => "LockpickingMenu",
        1027 | 1084 => "LevelUpMenu",
        1035 | 1061 => "ExamineMenu",
        1053 => "BarterMenu",
        1055 | 1057 => "TerminalMenu",
        1036 => "LooksMenu",
        // FNV's CharGen menu is its SPECIAL and tag-skill picker (SetSPECIALPoints, AddSPECIALPoints, AddTagSkills).
        1048 => "SPECIALMenu",
        1056 => "VATSMenu",
        // shortcut: FO4 chemistry and cooking stations share this menu; a weapon/armor recipe bench is ExamineMenu.
        1077 => "CookingMenu",
        _ => return None,
    })
}

fn menu_filter(filter: &Expr) -> Option<&'static str> {
    match filter {
        Expr::Int(menu_type) => fo4_menu_for_type(*menu_type),
        _ => None,
    }
}

struct EventSignature {
    name: String,
    params: Vec<(String, String)>,
    filter_param: Option<&'static str>,
}

fn map_event_signature(name: &str) -> Result<EventSignature, FnvScriptError> {
    let signature = match name.to_ascii_lowercase().as_str() {
        "onstartcombat" | "oncombatend" => EventSignature {
            name: "OnCombatStateChanged".into(),
            params: vec![
                ("akTarget".into(), "Actor".into()),
                ("aeCombatState".into(), "Int".into()),
            ],
            filter_param: if name.eq_ignore_ascii_case("OnStartCombat") {
                Some("akTarget")
            } else {
                None
            },
        },
        "onhit" | "onhitwith" => EventSignature {
            name: "OnHit".into(),
            params: vec![
                ("akTarget".into(), "ObjectReference".into()),
                ("akAggressor".into(), "ObjectReference".into()),
                ("akSource".into(), "Form".into()),
                ("akProjectile".into(), "Projectile".into()),
                ("abPowerAttack".into(), "Bool".into()),
                ("abSneakAttack".into(), "Bool".into()),
                ("abBashAttack".into(), "Bool".into()),
                ("abHitBlocked".into(), "Bool".into()),
                ("apMaterial".into(), "String".into()),
            ],
            filter_param: Some(if name.eq_ignore_ascii_case("OnHitWith") {
                "akSource"
            } else {
                "akAggressor"
            }),
        },
        "onactivate" => EventSignature {
            name: "OnActivate".into(),
            params: vec![("akActionRef".into(), "ObjectReference".into())],
            filter_param: Some("akActionRef"),
        },
        // OnTrigger's per-frame repeat is `lower_on_trigger`; this gives its blocks the entry's parameter and filter.
        "ontriggerenter" | "ontrigger" => EventSignature {
            name: "OnTriggerEnter".into(),
            params: vec![("akActionRef".into(), "ObjectReference".into())],
            filter_param: Some("akActionRef"),
        },
        "ontriggerleave" => EventSignature {
            name: "OnTriggerLeave".into(),
            params: vec![("akActionRef".into(), "ObjectReference".into())],
            filter_param: Some("akActionRef"),
        },
        "onopen" | "onclose" => EventSignature {
            name: if name.eq_ignore_ascii_case("OnOpen") { "OnOpen" } else { "OnClose" }.into(),
            params: vec![("akActionRef".into(), "ObjectReference".into())],
            filter_param: Some("akActionRef"),
        },
        "ongrab" => EventSignature {
            name: "OnGrab".into(),
            params: Vec::new(),
            filter_param: None,
        },
        "onrelease" => EventSignature {
            name: "OnRelease".into(),
            params: Vec::new(),
            filter_param: None,
        },
        "onmagiceffecthit" => EventSignature {
            name: "OnMagicEffectApply".into(),
            params: vec![
                ("akTarget".into(), "ObjectReference".into()),
                ("akCaster".into(), "ObjectReference".into()),
                ("akEffect".into(), "MagicEffect".into()),
            ],
            filter_param: Some("akEffect"),
        },
        "onactorequip" | "onactorunequip" => EventSignature {
            name: if name.eq_ignore_ascii_case("OnActorEquip") { "OnItemEquipped" } else { "OnItemUnequipped" }.into(),
            params: vec![("akBaseObject".into(), "Form".into()), ("akReference".into(), "ObjectReference".into())],
            filter_param: Some("akBaseObject"),
        },
        "ondestructionstagechange" => EventSignature {
            name: "OnDestructionStageChanged".into(),
            params: vec![("aiOldStage".into(), "Int".into()), ("aiCurrentStage".into(), "Int".into())],
            filter_param: Some("aiCurrentStage"),
        },
        "onadd" | "ondrop" | "onsell" => EventSignature {
            name: "OnContainerChanged".into(),
            params: vec![
                ("akNewContainer".into(), "ObjectReference".into()),
                ("akOldContainer".into(), "ObjectReference".into()),
            ],
            filter_param: Some(if name.eq_ignore_ascii_case("OnAdd") { "akNewContainer" } else { "akOldContainer" }),
        },
        // FO4 has no weapon-fired event: the wielder's `weaponFire` animation event, registered while it is equipped.
        "onfire" => EventSignature {
            name: "OnAnimationEvent".into(),
            params: vec![("akSource".into(), "ObjectReference".into()), ("asEventName".into(), "String".into())],
            filter_param: None,
        },
        "onequip" | "onunequip" => EventSignature {
            name: if name.eq_ignore_ascii_case("OnEquip") { "OnEquipped" } else { "OnUnequipped" }.into(),
            params: vec![("akActor".into(), "Actor".into())],
            filter_param: Some("akActor"),
        },
        "onpackagestart" => EventSignature {
            name: "OnPackageStart".into(),
            params: vec![("akNewPackage".into(), "Package".into())],
            filter_param: Some("akNewPackage"),
        },
        // FO4 raises OnPackageEnd only from AIProcess::PackageDone, when the package completes, as GECK OnPackageDone;
        // a package that is swapped out unfinished raises OnPackageChange.
        "onpackageend" | "onpackagedone" => EventSignature {
            name: "OnPackageEnd".into(),
            params: vec![("akOldPackage".into(), "Package".into())],
            filter_param: Some("akOldPackage"),
        },
        "onpackagechange" => EventSignature {
            name: "OnPackageChange".into(),
            params: vec![("akOldPackage".into(), "Package".into())],
            filter_param: Some("akOldPackage"),
        },
        "onreset" => EventSignature {
            name: "OnReset".into(),
            params: Vec::new(),
            filter_param: None,
        },
        "scripteffectstart" => EventSignature {
            name: "OnEffectStart".into(),
            params: vec![("akTarget".into(), "Actor".into()), ("akCaster".into(), "Actor".into())],
            filter_param: None,
        },
        "scripteffectfinish" => EventSignature {
            name: "OnEffectFinish".into(),
            params: vec![("akTarget".into(), "Actor".into()), ("akCaster".into(), "Actor".into())],
            filter_param: None,
        },
        "ondeath" => EventSignature {
            name: "OnDeath".into(),
            params: vec![("akKiller".into(), "Actor".into())],
            filter_param: Some("akKiller"),
        },
        "onload" => EventSignature {
            name: "OnLoad".into(),
            params: Vec::new(),
            filter_param: None,
        },
        "oninit" => EventSignature {
            name: "OnInit".into(),
            params: Vec::new(),
            filter_param: None,
        },
        "onquestinit" => EventSignature {
            name: "OnQuestInit".into(),
            params: Vec::new(),
            filter_param: None,
        },
        // shortcut: TES4 MenuMode runs every frame a menu is up; here the block runs as each menu opens and closes.
        "b21menumode" | "menumode" => EventSignature {
            name: "OnMenuOpenCloseEvent".into(),
            params: vec![("asMenuName".into(), "String".into()), ("abOpening".into(), "Bool".into())],
            filter_param: None,
        },
        _ => {
            return Err(FnvScriptError::Translate {
                kind: "event",
                name: name.to_string(),
            });
        }
    };
    Ok(signature)
}

fn validate_event_target(name: &str, target: ScriptTarget) -> Result<(), FnvScriptError> {
    let compatible = match name {
        "OnActivate" | "OnTriggerEnter" | "OnTriggerLeave" | "OnContainerChanged" | "OnReset" | "OnLoad"
        | "OnEquipped" | "OnUnequipped" | "OnOpen" | "OnClose" | "OnGrab" | "OnRelease" | "OnDestructionStageChanged" | "OnAnimationEvent" | "OnMagicEffectApply" => matches!(
            target,
            ScriptTarget::Actor | ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias
        ),
        // An effect script registers for its target's hits.
        "OnHit" => matches!(target, ScriptTarget::Actor | ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias | ScriptTarget::MagicEffect),
        "OnDeath" | "OnCombatStateChanged" | "OnPackageStart" | "OnPackageEnd" | "OnPackageChange" | "OnItemEquipped" | "OnItemUnequipped" => {
            matches!(target, ScriptTarget::Actor | ScriptTarget::ReferenceAlias)
        }
        "OnQuestInit" => target == ScriptTarget::Quest,
        "OnEffectStart" | "OnEffectFinish" => target == ScriptTarget::MagicEffect,
        "OnInit" | "OnMenuOpenCloseEvent" => true,
        _ => false,
    };
    if compatible {
        Ok(())
    } else {
        Err(FnvScriptError::Unsupported {
            kind: "event target",
            name: name.into(),
            reason: format!("event is not valid for {target:?}"),
        })
    }
}

fn merge_event(events: &mut Vec<Event>, event: Event) -> Result<(), FnvScriptError> {
    if let Some(existing) = events
        .iter_mut()
        .find(|existing| existing.name.eq_ignore_ascii_case(&event.name))
    {
        if existing.params != event.params {
            return Err(FnvScriptError::Unsupported {
                kind: "event",
                name: event.name,
                reason: "duplicate event blocks lower to incompatible signatures".into(),
            });
        }
        existing.body.extend(event.body);
    } else {
        events.push(event);
    }
    Ok(())
}

const TRIGGER_FUNCTION: &str = "B21OnTrigger";
const TRIGGER_REFS: &str = "B21TriggerRefs";

/// GECK OnTrigger runs every frame a reference stays inside the trigger; FO4 reports only the entry. The blocks become
/// one function that OnTriggerEnter repeats until OnTriggerLeave, unload or disable.
fn lower_on_trigger(
    events: &mut Vec<Event>,
    functions: &mut Vec<Function>,
    vars: &mut Vec<Var>,
    body: Vec<IrStmt>,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<(), FnvScriptError> {
    for name in [TRIGGER_FUNCTION, TRIGGER_REFS] {
        if declared_vars.contains_key(&name.to_ascii_lowercase()) {
            return Err(FnvScriptError::Unsupported { kind: "OnTrigger state", name: name.into(), reason: "source symbol collides with generated trigger state".into() });
        }
    }
    let param = vec![(ACTION_REF.to_string(), "ObjectReference".to_string())];
    functions.push(Function { name: TRIGGER_FUNCTION.into(), return_type: None, params: param.clone(), body, global: false });
    vars.push(Var { name: TRIGGER_REFS.into(), ty: "ObjectReference[]".into(), initial: None });
    let inside = format!("{TRIGGER_REFS}.Find({ACTION_REF})");
    let leave = IrStmt::If {
        cond: format!("({TRIGGER_REFS} && {inside} >= 0)"),
        then_branch: vec![IrStmt::Expr(format!("{TRIGGER_REFS}.Remove({inside})"))],
        elif: Vec::new(),
        else_branch: Vec::new(),
    };
    let repeat = vec![
        IrStmt::If {
            cond: format!("!{TRIGGER_REFS}"),
            then_branch: vec![IrStmt::Assign { target: TRIGGER_REFS.into(), value: "new ObjectReference[0]".into() }],
            elif: Vec::new(),
            else_branch: Vec::new(),
        },
        IrStmt::If {
            cond: format!("({inside} < 0)"),
            then_branch: vec![
                IrStmt::Expr(format!("{TRIGGER_REFS}.Add({ACTION_REF})")),
                IrStmt::While {
                    cond: format!("({inside} >= 0 && Self.Is3DLoaded() && !Self.IsDisabled())"),
                    body: vec![IrStmt::Expr(format!("{TRIGGER_FUNCTION}({ACTION_REF})")), IrStmt::Expr("Utility.Wait(0.0333)".into())],
                },
                leave.clone(),
            ],
            elif: Vec::new(),
            else_branch: Vec::new(),
        },
    ];
    // After the script's own OnTriggerEnter blocks: the repeat only returns once the reference is gone.
    match events.iter_mut().find(|event| event.name == "OnTriggerEnter") {
        Some(event) => event.body.extend(repeat),
        None => events.push(Event { name: "OnTriggerEnter".into(), params: param.clone(), body: repeat }),
    }
    // GECK keeps a seated actor in the trigger it sat down in; FO4 seats it off the spot and reports it gone.
    let seated = IrStmt::While {
        cond: format!("(({ACTION_REF} as Actor) && ({ACTION_REF} as Actor).GetSitState() != 0 && Self.Is3DLoaded() && !Self.IsDisabled())"),
        body: vec![IrStmt::Expr("Utility.Wait(0.25)".into())],
    };
    match events.iter_mut().find(|event| event.name == "OnTriggerLeave") {
        Some(event) => event.body.splice(0..0, [seated, leave]).for_each(drop),
        None => events.push(Event { name: "OnTriggerLeave".into(), params: param, body: vec![seated, leave] }),
    }
    Ok(())
}

fn lower_game_mode(
    events: &mut Vec<Event>,
    mut body: Vec<IrStmt>,
    ctx: &FnvScriptContext,
    uses_seconds_passed: bool,
) -> Result<(), FnvScriptError> {
    if !ctx.target.game_mode_timer_seconds.is_finite() || ctx.target.game_mode_timer_seconds <= 0.0
    {
        return Err(FnvScriptError::Unsupported {
            kind: "GameMode timer",
            name: ctx.target.game_mode_timer_seconds.to_string(),
            reason: "timer interval must be a finite positive number of seconds".into(),
        });
    }
    let restart = timer_start(ctx);
    if uses_seconds_passed {
        body.splice(0..0, seconds_passed_sample());
    }
    restart_before_returns(&mut body, &restart);
    body.push(IrStmt::Expr(restart.clone()));
    if ctx.target.game_mode_native_frames {
        body.insert(
            0,
            IrStmt::If {
                cond: "!Fusion:GameMode.CanRunGameMode()".into(),
                then_branch: vec![IrStmt::Expr(restart.clone()), IrStmt::Return],
                elif: Vec::new(),
                else_branch: Vec::new(),
            },
        );
        body.insert(
            0,
            IrStmt::If {
                cond: format!("!{GAME_MODE_ACTIVE}"),
                then_branch: vec![IrStmt::Return],
                elif: Vec::new(),
                else_branch: Vec::new(),
            },
        );
    } else {
        // GECK GameMode never runs while a menu is open.
        body.insert(
            0,
            IrStmt::If {
                cond: "!Fusion:GameMode.CanRunGameMode()".into(),
                then_branch: vec![IrStmt::Expr(restart.clone()), IrStmt::Return],
                elif: Vec::new(),
                else_branch: Vec::new(),
            },
        );
    }
    if matches!(ctx.target.base_class, ScriptTarget::Actor | ScriptTarget::ObjectReference) {
        // GECK object GameMode blocks only run while the reference is loaded; without this, OnInit's timer runs them
        // in unloaded cells. No restart: OnLoad starts the timer again. A carried item has no 3D but runs while its
        // holder is loaded, and nothing restarts an item in a container, so it keeps polling.
        let carried = if ctx.target.base_class == ScriptTarget::ObjectReference {
            vec![IrStmt::If {
                cond: "!Self.GetContainer()".into(),
                then_branch: vec![IrStmt::Return],
                elif: vec![("!Self.GetContainer().Is3DLoaded()".into(), vec![IrStmt::Expr(restart.clone()), IrStmt::Return])],
                else_branch: Vec::new(),
            }]
        } else {
            vec![IrStmt::Return]
        };
        body.insert(
            0,
            IrStmt::If {
                cond: "!Self.Is3DLoaded()".into(),
                then_branch: carried,
                elif: Vec::new(),
                else_branch: Vec::new(),
            },
        );
    }
    if ctx.target.base_class == ScriptTarget::Quest {
        // A GECK quest script runs only while its quest runs; FO4 keeps firing a stopped quest's timer. No restart:
        // OnQuestInit starts it again when the quest does.
        body.insert(0, IrStmt::If { cond: "!IsRunning()".into(), then_branch: vec![IrStmt::Return], elif: Vec::new(), else_branch: Vec::new() });
    }

    merge_event(
        events,
        Event {
            name: "OnTimer".into(),
            params: vec![("aiTimerID".into(), "Int".into())],
            body: vec![IrStmt::If {
                cond: format!("(aiTimerID == {})", ctx.target.game_mode_timer_id),
                then_branch: body,
                elif: Vec::new(),
                else_branch: Vec::new(),
            }],
        },
    )?;

    let lifecycle_events: &[&str] = match ctx.target.base_class {
        ScriptTarget::Quest => &["OnQuestInit"],
        ScriptTarget::Actor | ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias => {
            &["OnInit", "OnLoad"]
        }
        ScriptTarget::MagicEffect => &["ScriptEffectStart"],
        ScriptTarget::Other => {
            return Err(FnvScriptError::Unsupported {
                kind: "GameMode",
                name: ctx.papyrus_extends.clone(),
                reason: "target base class has no verified recurring-timer lifecycle".into(),
            });
        }
    };

    for source_event in lifecycle_events {
        let signature = map_event_signature(source_event)?;
        let event_name = &signature.name;
        let mut start_body = Vec::new();
        if ctx.target.game_mode_native_frames {
            start_body.push(IrStmt::Assign {
                target: GAME_MODE_ACTIVE.into(),
                value: "True".into(),
            });
        }
        if uses_seconds_passed {
            start_body.push(IrStmt::Assign {
                target: GAME_MODE_LAST_CLOCK.into(),
                value: GAME_MODE_CLOCK.into(),
            });
        }
        start_body.push(IrStmt::Expr(restart.clone()));
        if let Some(event) = events
            .iter_mut()
            .find(|event| event.name.eq_ignore_ascii_case(event_name))
        {
            event.body.splice(0..0, start_body);
        } else {
            events.push(Event {
                name: signature.name,
                params: signature.params,
                body: start_body,
            });
        }
    }
    if ctx.target.game_mode_native_frames {
        merge_event(
            events,
            Event {
                name: "OnUnload".into(),
                params: Vec::new(),
                body: vec![
                    IrStmt::Assign {
                        target: GAME_MODE_ACTIVE.into(),
                        value: "False".into(),
                    },
                    IrStmt::Expr("Fusion:GameMode.CancelGameMode(Self)".into()),
                ],
            },
        )?;
    }
    Ok(())
}

/// GECK GetSecondsPassed: the time since this script last ran, whichever block ran it.
fn seconds_passed_sample() -> Vec<IrStmt> {
    vec![
        IrStmt::Assign { target: GAME_MODE_CURRENT_CLOCK.into(), value: GAME_MODE_CLOCK.into() },
        IrStmt::Assign { target: GAME_MODE_DELTA.into(), value: "0.0".into() },
        IrStmt::If {
            cond: format!("({GAME_MODE_LAST_CLOCK} >= 0.0 && {GAME_MODE_CURRENT_CLOCK} >= {GAME_MODE_LAST_CLOCK})"),
            then_branch: vec![IrStmt::Assign {
                target: GAME_MODE_DELTA.into(),
                value: format!("({GAME_MODE_CURRENT_CLOCK} - {GAME_MODE_LAST_CLOCK})"),
            }],
            elif: Vec::new(),
            else_branch: Vec::new(),
        },
        IrStmt::Assign { target: GAME_MODE_LAST_CLOCK.into(), value: GAME_MODE_CURRENT_CLOCK.into() },
    ]
}

fn timer_start(ctx: &FnvScriptContext) -> String {
    if ctx.target.game_mode_native_frames {
        return format!(
            "Fusion:GameMode.RequestNextGameMode(Self, {})",
            ctx.target.game_mode_timer_id
        );
    }
    let interval = ctx
        .target
        .game_mode_timer_interval
        .clone()
        .unwrap_or_else(|| format_float(ctx.target.game_mode_timer_seconds));
    format!("StartTimer({interval}, {})", ctx.target.game_mode_timer_id)
}

fn format_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn restart_before_returns(statements: &mut Vec<IrStmt>, restart: &str) {
    let mut index = 0;
    while index < statements.len() {
        match &mut statements[index] {
            IrStmt::Return => {
                statements.insert(index, IrStmt::Expr(restart.to_string()));
                index += 2;
            }
            IrStmt::If {
                then_branch,
                elif,
                else_branch,
                ..
            } => {
                restart_before_returns(then_branch, restart);
                for (_, body) in elif {
                    restart_before_returns(body, restart);
                }
                restart_before_returns(else_branch, restart);
                index += 1;
            }
            IrStmt::While { body, .. } => {
                restart_before_returns(body, restart);
                index += 1;
            }
            _ => index += 1,
        }
    }
}

fn lower_stmt(
    stmt: &Stmt,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    action_ref: bool,
    out: &mut Vec<IrStmt>,
) -> Result<(), FnvScriptError> {
    let mark = out.len();
    let hoist_mark = HOISTED.with_borrow(Vec::len);
    let lowered = lower_stmt_exact(stmt, ctx, declared_vars, action_ref, out).and_then(|()| {
        let hoisted = HOISTED.with_borrow_mut(|hoisted| hoisted.split_off(hoist_mark));
        out.splice(mark..mark, hoisted);
        // GECK's GetActionRef/IsActionRef keep the last activating ref; FO4 hands it only to the activation and
        // trigger events, which store it for a reference's other blocks (`lower` declares the state).
        if action_ref || !out[mark..].iter().any(|stmt| ir_mentions(stmt, ACTION_REF)) {
            return Ok(());
        }
        if ctx.target.result_script || !matches!(ctx.target.base_class, ScriptTarget::Actor | ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias) {
            return Err(FnvScriptError::Unsupported {
                kind: "action reference",
                name: ACTION_REF.into(),
                reason: "only a reference script keeps an activating reference between blocks".into(),
            });
        }
        out[mark..].iter_mut().for_each(|stmt| rename_ir_word(stmt, ACTION_REF, LAST_ACTION_REF));
        Ok(())
    });
    match lowered {
        // FO3/FNV never ran this statement as written (its form has no SCRO entry), so the faithful translation is none.
        Err(FnvScriptError::NeverCompiled { .. }) => {
            HOISTED.with_borrow_mut(|hoisted| hoisted.truncate(hoist_mark));
            out.truncate(mark);
            Ok(())
        }
        Err(error) if ctx.target.lenient_statements || matches!(error, FnvScriptError::Stub { .. }) => {
            HOISTED.with_borrow_mut(|hoisted| hoisted.truncate(hoist_mark));
            out.truncate(mark);
            // An unbound form's receipt keeps the statement's command so receipts group by command.
            let command = match (stmt, &error) {
                (Stmt::Call(call), FnvScriptError::Translate { kind: "form reference", .. }) => format!("{}: ", call.name),
                _ => String::new(),
            };
            out.push(IrStmt::Comment(format!("{UNCONVERTED_COMMENT} {command}{}", error.to_string().replace(['\r', '\n'], " "))));
            Ok(())
        }
        result => result,
    }
}

fn lower_stmt_exact(
    stmt: &Stmt,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    action_ref: bool,
    out: &mut Vec<IrStmt>,
) -> Result<(), FnvScriptError> {
    match stmt {
        Stmt::Set { target: LValue::Index { base, key }, value } => {
            let array = lower_expr_as(base, &StaticKind::Array, ctx, declared_vars)?;
            let key = lower_expr(key, ctx, declared_vars)?;
            let setter = if infer_static_kind(value, ctx, declared_vars) == StaticKind::Array { "ar_SetArrayAt" } else { "ar_SetAt" };
            let value = lower_expr(value, ctx, declared_vars)?;
            out.push(IrStmt::Expr(format!("{NVSE}.{setter}({array}, {key}, {value})")));
        }
        Stmt::Set { target, value: source_value } => {
            if let LValue::Member { receiver, name } = target
                && let Some(member) = removed_member(receiver, name, ctx)
            {
                out.push(IrStmt::Comment(format!("{member}: the script there no longer declares it, so the GECK writes nothing")));
                return Ok(());
            }
            let want = match target {
                LValue::Var(name) => declared_vars
                    .get(&name.to_ascii_lowercase())
                    .cloned()
                    .or_else(|| ctx.target.symbol(name).map(|symbol| static_kind_for_value_type(&symbol.papyrus_type)))
                    .unwrap_or(StaticKind::Unknown),
                LValue::Member { receiver, name } => {
                    infer_static_kind(&Expr::Member { receiver: Box::new(receiver.clone()), name: name.clone() }, ctx, declared_vars)
                }
                LValue::Index { .. } => StaticKind::Unknown,
            };
            let value = match source_value {
                // A variable the script there no longer declares reads as 0 (GomorrahCasinoEnterTriggerREF.Follower1).
                Expr::Member { receiver, name } if removed_member(receiver, name, ctx).is_some() => match want {
                    StaticKind::Record(_) => "None".into(),
                    StaticKind::String => "\"\"".into(),
                    _ => "0".into(),
                },
                _ => lower_expr_as(source_value, &want, ctx, declared_vars)?,
            };
            let coerce = |target: &StaticKind, value: String| coerce_assignment(target, source_value, value, ctx, declared_vars);
            match target {
                LValue::Index { .. } => unreachable!("handled above"),
                LValue::Var(name) if declared_vars.get(&name.to_ascii_lowercase()) == Some(&StaticKind::Array) => {
                    let name = papyrus_variable_name(name);
                    out.push(IrStmt::Assign { value: format!("{NVSE}.ar_Assign({name}, {value})"), target: name });
                }
                LValue::Var(name) if declared_vars.contains_key(&name.to_ascii_lowercase()) => {
                    let value = coerce(&declared_vars[&name.to_ascii_lowercase()], value);
                    let read_button = value == BUTTON_PRESSED;
                    out.push(IrStmt::Assign { target: papyrus_variable_name(name), value });
                    out.extend(ctx.target.package_watchers("", name).iter().cloned().map(IrStmt::Expr));
                    // GECK GetButtonPressed returns a button once, then -1.
                    if read_button {
                        out.push(IrStmt::Assign { target: BUTTON_PRESSED.into(), value: "-1".into() });
                    }
                }
                LValue::Var(name) => {
                    let symbol = ctx.target.symbol(name).ok_or_else(|| FnvScriptError::Translate {
                        kind: "variable",
                        name: name.clone(),
                    })?;
                    if is_global(symbol) {
                        out.push(IrStmt::Expr(format!("{}.SetValue({value})", symbol.papyrus_name)));
                    } else {
                        let value = coerce(&static_kind_for_value_type(&symbol.papyrus_type), value);
                        out.push(IrStmt::Assign { target: symbol.papyrus_name.clone(), value });
                        out.extend(ctx.target.package_watchers("", name).iter().cloned().map(IrStmt::Expr));
                    }
                }
                LValue::Member { receiver, name } if by_name_variable(receiver, name, ctx) => {
                    // The native is picked by the value's static type: a form goes through SetVariableForm, a global gives its number.
                    let global = matches!(source_value, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(is_global));
                    let native = if !global && matches!(infer_static_kind(source_value, ctx, declared_vars), StaticKind::Record(_)) { "SetVariableForm" } else { "SetVariable" };
                    let value = coerce(&StaticKind::Float, value);
                    out.push(IrStmt::Expr(format!("{NVSE}.{native}({}, \"{}\", {value})", lower_expr(receiver, ctx, declared_vars)?, papyrus_variable_name(name))));
                }
                LValue::Member { receiver, name } => {
                    let member = infer_static_kind(&Expr::Member { receiver: Box::new(receiver.clone()), name: name.clone() }, ctx, declared_vars);
                    out.push(IrStmt::Assign {
                        target: lower_member(receiver, name, ctx, declared_vars)?,
                        value: coerce(&member, value),
                    });
                    if let Expr::Ident(owner) = receiver
                        && let Some(symbol) = ctx.target.symbol(owner)
                    {
                        let class = symbol.member_cast().unwrap_or(&symbol.papyrus_type);
                        out.extend(ctx.target.package_watchers(class, name).iter().cloned().map(IrStmt::Expr));
                    }
                }
            }
        }
        Stmt::If {
            cond,
            then_branch,
            elif_branches,
            else_branch,
        } => {
            if let Some(intact) = file_integrity_check(cond) {
                out.push(IrStmt::Comment("file-integrity check passes: converted files never match the source game's file hashes".into()));
                let taken = match (intact, elif_branches.split_first()) {
                    (true, _) => then_branch.clone(),
                    (false, Some(((cond, body), rest))) => vec![Stmt::If {
                        cond: cond.clone(),
                        then_branch: body.clone(),
                        elif_branches: rest.to_vec(),
                        else_branch: else_branch.clone(),
                    }],
                    (false, None) => else_branch.clone(),
                };
                return lower_stmts(&taken, ctx, declared_vars, action_ref, out);
            }
            let out_var_cond = match cond {
                Expr::Call(call) => lower_out_var_call(call, ctx, declared_vars, out)?,
                _ => None,
            };
            let mut then_ir = Vec::new();
            lower_stmts(then_branch, ctx, declared_vars, action_ref, &mut then_ir)?;
            let mut elif = Vec::new();
            for (cond_expr, body) in elif_branches {
                let mut lowered = Vec::new();
                lower_stmts(body, ctx, declared_vars, action_ref, &mut lowered)?;
                elif.push((lower_expr(cond_expr, ctx, declared_vars)?, lowered));
            }
            let mut else_ir = Vec::new();
            lower_stmts(else_branch, ctx, declared_vars, action_ref, &mut else_ir)?;
            out.push(IrStmt::If {
                cond: match out_var_cond {
                    Some(filled) => filled,
                    None => lower_expr(cond, ctx, declared_vars)?,
                },
                then_branch: then_ir,
                elif,
                else_branch: else_ir,
            });
        }
        Stmt::Call(call) => {
            if lower_out_var_call(call, ctx, declared_vars, out)?.is_some() {
                return Ok(());
            }
            if let Some(entry) = ctx.function_map.get(&call.name).filter(|entry| entry.comment_out)
                && let EntryShape::Drop { reason, .. } = &entry.shape
            {
                out.push(IrStmt::Comment(format!("{} dropped: {reason}", call.name)));
                return Ok(());
            }
            // JIP ScriptWait frames: the rest of the block runs after the wait on the same (latent) Papyrus thread,
            // which keeps its locals and loop state; the flag keeps the script's other blocks out meanwhile.
            if call.name.eq_ignore_ascii_case("ScriptWait") && call.args.len() == 1 && call.receiver.is_none() {
                let frames = lower_typed_arg(&call.args[0], "float", ctx, declared_vars, &call.name)?;
                // shortcut: a frame is 1/60 s, FNV's usual rate; the wait is game time, paused in menus as JIP's is.
                let wait = IrStmt::Expr(format!("Utility.Wait({frames} / 60.0)"));
                if SCRIPT_WAITS.get() {
                    out.push(IrStmt::Assign { target: SCRIPT_WAITING.into(), value: "True".into() });
                    out.push(wait);
                    out.push(IrStmt::Assign { target: SCRIPT_WAITING.into(), value: "False".into() });
                } else {
                    out.push(wait);
                }
                return Ok(());
            }
            if call.name.eq_ignore_ascii_case("SetFunctionValue") && call.args.len() == 1 {
                out.push(IrStmt::Assign { target: FUNCTION_VALUE.into(), value: lower_expr(&call.args[0], ctx, declared_vars)? });
                return Ok(());
            }
            let lowered = lower_call(call, ctx, declared_vars)?;
            if let Some(index) = ctx.function_map.get_for_arity(&call.name, call.args.len()).and_then(|entry| entry.assign_back)
                && let Some(Expr::Ident(var)) = call.args.get(index)
                && declared_vars.contains_key(&var.to_ascii_lowercase())
            {
                out.push(IrStmt::Assign { target: papyrus_variable_name(var), value: lowered });
                return Ok(());
            }
            let mark = out.len();
            for line in lowered.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(comment) = trimmed.strip_prefix(';') {
                    out.push(IrStmt::Comment(comment.trim_start().to_string()));
                } else {
                    out.push(IrStmt::Expr(trimmed.to_string()));
                }
            }
            if call.name.eq_ignore_ascii_case("StartQuest") {
                let start = out.split_off(mark);
                out.extend(carry_quest_variables(call, start, ctx, declared_vars)?);
            }
        }
        Stmt::Return => out.push(IrStmt::Return),
        Stmt::ScriptBlockEnd => {}
        Stmt::While { cond, body } => {
            // `While -1 < (iKey -= 1)`: the assignment runs before the first test and after each pass.
            let mut assignments = Vec::new();
            let cond = hoist_assignments(cond, &mut assignments);
            let mut step = Vec::new();
            for assignment in &assignments {
                lower_stmt(assignment, ctx, declared_vars, action_ref, out)?;
                lower_stmt(assignment, ctx, declared_vars, action_ref, &mut step)?;
            }
            let cond = lower_expr(&cond, ctx, declared_vars)?;
            lower_loop(next_loop_id(), body, cond, Vec::new(), step, ctx, declared_vars, action_ref, out)?;
        }
        Stmt::ForEach { var, iterable, body } => lower_foreach(var, iterable, body, ctx, declared_vars, action_ref, out)?,
        Stmt::Break | Stmt::Continue => {
            let flag = LOOPS.with_borrow(|loops| {
                loops.last().and_then(|flags| if matches!(stmt, Stmt::Break) { flags.brk.clone() } else { flags.cont.clone() })
            });
            let Some(flag) = flag else {
                return Err(FnvScriptError::Unsupported {
                    kind: "loop jump",
                    name: format!("{stmt:?}"),
                    reason: "break/continue outside a while or foreach loop".into(),
                });
            };
            out.push(IrStmt::Assign { target: flag, value: "True".into() });
        }
    }
    Ok(())
}

/// GECK quests keep their variables over a stop and a start, and scripts hand a quest values before starting it
/// (`set VGenericTimer.nEvent to 3`, `StartQuest VGenericTimer`). FO4 resets the script of a quest that starts without
/// Run Once, so a stopped quest's variables this script sets are read before the start and set again after it. A
/// running quest is left alone.
fn carry_quest_variables(
    call: &FunctionCall,
    start: Vec<IrStmt>,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<Vec<IrStmt>, FnvScriptError> {
    let [quest @ Expr::Ident(name)] = call.args.as_slice() else { return Ok(start) };
    let Some(symbol) = ctx.target.symbol(name) else { return Ok(start) };
    let members = MEMBER_WRITES.with_borrow(|writes| writes.get(&name.to_ascii_lowercase()).cloned()).unwrap_or_default();
    let id = QUEST_START_ID.get() + 1;
    let (mut restart, mut restores) = (Vec::new(), Vec::new());
    for member in members {
        let ty = symbol.member_type(&member).and_then(|ty| papyrus_param_type(&static_kind_for_value_type(ty)));
        let (Some(papyrus_name), Some(ty)) = (symbol.member(&member), ty) else { continue };
        let kept = format!("B21Kept{id}_{papyrus_name}");
        let variable = lower_member(quest, &member, ctx, declared_vars)?;
        restart.push(IrStmt::Assign { target: format!("{ty} {kept}"), value: variable.clone() });
        restores.push(IrStmt::Assign { target: variable, value: kept });
    }
    if restart.is_empty() {
        return Ok(start);
    }
    QUEST_START_ID.set(id);
    restart.extend(start.iter().cloned());
    restart.extend(restores);
    let running = format!("{}.IsRunning()", lower_expr(quest, ctx, declared_vars)?);
    Ok(vec![IrStmt::If { cond: running, then_branch: start, elif: Vec::new(), else_branch: restart }])
}

/// `expr` with each assignment it contains replaced by its target, the assignments collected in evaluation order.
fn hoist_assignments(expr: &Expr, out: &mut Vec<Stmt>) -> Expr {
    match expr {
        Expr::Assign { target, value } => {
            out.push(Stmt::Set { target: (**target).clone(), value: (**value).clone() });
            match target.as_ref() {
                LValue::Var(name) => Expr::Ident(name.clone()),
                LValue::Member { receiver, name } => Expr::Member { receiver: Box::new(receiver.clone()), name: name.clone() },
                LValue::Index { base, key } => Expr::Index { base: Box::new(base.clone()), key: Box::new(key.clone()) },
            }
        }
        Expr::BinOp { op, lhs, rhs } => {
            let lhs = hoist_assignments(lhs, out);
            Expr::BinOp { op: *op, lhs: Box::new(lhs), rhs: Box::new(hoist_assignments(rhs, out)) }
        }
        Expr::UnaryOp { op, operand } => Expr::UnaryOp { op: *op, operand: Box::new(hoist_assignments(operand, out)) },
        other => other.clone(),
    }
}

fn next_loop_id() -> usize {
    LOOP_ID.with(|id| {
        id.set(id.get() + 1);
        id.get()
    })
}

fn jumps(stmt: &Stmt, brk: bool) -> bool {
    match stmt {
        Stmt::Break => brk,
        Stmt::Continue => !brk,
        Stmt::If { then_branch, elif_branches, else_branch, .. } => {
            then_branch.iter().any(|stmt| jumps(stmt, brk))
                || elif_branches.iter().any(|(_, body)| body.iter().any(|stmt| jumps(stmt, brk)))
                || else_branch.iter().any(|stmt| jumps(stmt, brk))
        }
        _ => false,
    }
}

/// Statements of a branch or loop body: inside a loop, whatever follows a `break`/`continue` runs only while
/// neither flag is set.
fn lower_stmts(
    stmts: &[Stmt],
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    action_ref: bool,
    out: &mut Vec<IrStmt>,
) -> Result<(), FnvScriptError> {
    for (index, stmt) in stmts.iter().enumerate() {
        lower_stmt(stmt, ctx, declared_vars, action_ref, out)?;
        if index + 1 < stmts.len() && (jumps(stmt, true) || jumps(stmt, false)) {
            let guard = LOOPS.with_borrow(|loops| {
                loops.last().map(|flags| {
                    [&flags.brk, &flags.cont].into_iter().flatten().map(|flag| format!("!{flag}")).collect::<Vec<_>>().join(" && ")
                })
            });
            if let Some(guard) = guard.filter(|guard| !guard.is_empty()) {
                let mut rest = Vec::new();
                lower_stmts(&stmts[index + 1..], ctx, declared_vars, action_ref, &mut rest)?;
                out.push(IrStmt::If { cond: guard, then_branch: rest, elif: Vec::new(), else_branch: Vec::new() });
                return Ok(());
            }
        }
    }
    Ok(())
}

/// A Papyrus `While` for an xNVSE loop: `setup` runs before it, `head` starts each pass and `step` ends it
/// (after the body, so it runs on `continue` too).
#[allow(clippy::too_many_arguments)]
fn lower_loop(
    id: usize,
    body: &[Stmt],
    cond: String,
    head: Vec<IrStmt>,
    step: Vec<IrStmt>,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    action_ref: bool,
    out: &mut Vec<IrStmt>,
) -> Result<(), FnvScriptError> {
    let flags = LoopFlags {
        brk: body.iter().any(|stmt| jumps(stmt, true)).then(|| format!("B21Break{id}")),
        cont: body.iter().any(|stmt| jumps(stmt, false)).then(|| format!("B21Continue{id}")),
    };
    let mut loop_body = head;
    if let Some(cont) = &flags.cont {
        loop_body.push(IrStmt::Assign { target: format!("Bool {cont}"), value: "False".into() });
    }
    LOOPS.with_borrow_mut(|loops| loops.push(flags.clone()));
    let lowered = lower_stmts(body, ctx, declared_vars, action_ref, &mut loop_body);
    LOOPS.with_borrow_mut(|loops| loops.pop());
    lowered?;
    loop_body.extend(step);
    let cond = match &flags.brk {
        Some(brk) => {
            out.push(IrStmt::Assign { target: format!("Bool {brk}"), value: "False".into() });
            format!("!{brk} && {cond}")
        }
        None => cond,
    };
    out.push(IrStmt::While { cond, body: loop_body });
    Ok(())
}

/// `foreach var <- iterable`: a string_var walks its characters; an array walks `ar_Keys`, and `var` (an
/// array_var) gets NVSE's `{"key"::k, "value"::v}` element map each pass.
fn lower_foreach(
    var: &str,
    iterable: &Expr,
    body: &[Stmt],
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    action_ref: bool,
    out: &mut Vec<IrStmt>,
) -> Result<(), FnvScriptError> {
    let var_kind = declared_vars
        .get(&var.to_ascii_lowercase())
        .cloned()
        .ok_or_else(|| FnvScriptError::Translate { kind: "variable", name: var.to_string() })?;
    let var = papyrus_variable_name(var);
    let id = next_loop_id();
    let index = format!("B21Index{id}");
    let iterable_kind = infer_static_kind(iterable, ctx, declared_vars);
    if iterable_kind == StaticKind::String {
        let text = format!("B21Text{id}");
        out.push(IrStmt::Assign { target: format!("String {text}"), value: lower_expr(iterable, ctx, declared_vars)? });
        out.push(IrStmt::Assign { target: format!("Int {index}"), value: "0".into() });
        let head = vec![IrStmt::Assign { target: var, value: format!("{NVSE}.sv_SubString({text}, {index}, 1)") }];
        let step = vec![IrStmt::Assign { target: index.clone(), value: format!("{index} + 1") }];
        return lower_loop(id, body, format!("{index} < {NVSE}.sv_Length({text})"), head, step, ctx, declared_vars, action_ref, out);
    }
    // A FormList of script forms: the variable takes each converted script's class name (`Call rScript` then calls
    // that class by name), since Fallout 4 has no script forms to hold.
    if var_kind == StaticKind::String
        && let Expr::Ident(list) = iterable
        && let Some(classes) = ctx.target.script_list(list)
    {
        let names = format!("B21Scripts{id}");
        out.push(IrStmt::Expr(format!("String[] {names} = new String[{}]", classes.len().max(1))));
        out.extend(classes.iter().enumerate().map(|(at, class)| IrStmt::Expr(format!("{names}[{at}] = \"{class}\""))));
        out.push(IrStmt::Assign { target: format!("Int {index}"), value: "0".into() });
        let head = vec![IrStmt::Assign { target: var, value: format!("{names}[{index}]") }];
        let step = vec![IrStmt::Assign { target: index.clone(), value: format!("{index} + 1") }];
        return lower_loop(id, body, format!("{index} < {}", classes.len()), head, step, ctx, declared_vars, action_ref, out);
    }
    // xNVSE walks a FormList's forms.
    if matches!(var_kind, StaticKind::Record(_))
        && matches!(iterable, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("FormList")))
    {
        let list = format!("B21List{id}");
        out.push(IrStmt::Assign { target: format!("FormList {list}"), value: lower_expr(iterable, ctx, declared_vars)? });
        out.push(IrStmt::Assign { target: format!("Int {index}"), value: "0".into() });
        let head = vec![IrStmt::Assign { target: var.clone(), value: format!("{list}.GetAt({index})") }];
        let step = vec![IrStmt::Assign { target: index.clone(), value: format!("{index} + 1") }];
        return lower_loop(id, body, format!("{index} < {list}.GetSize()"), head, step, ctx, declared_vars, action_ref, out);
    }
    // A container: the item variable takes each inventory entry's base form; calls on it that need the entry
    // (IsEquipped, Get/SetCurrentHealth) go through the container (lower_construct).
    if matches!(iterable_kind, StaticKind::Record(_)) && matches!(var_kind, StaticKind::Record(_)) {
        let container = format!("B21Container{id}");
        out.push(IrStmt::Assign { target: format!("ObjectReference {container}"), value: lower_expr(iterable, ctx, declared_vars)? });
        out.push(IrStmt::Assign { target: format!("Int {index}"), value: "0".into() });
        let head = vec![IrStmt::Assign { target: var.clone(), value: format!("{NVSE}.GetInventoryObject({container}, {index})") }];
        let step = vec![IrStmt::Assign { target: index.clone(), value: format!("{index} + 1") }];
        INVENTORY_LOOPS.with_borrow_mut(|loops| loops.push((var.to_ascii_lowercase(), container.clone())));
        let lowered = lower_loop(id, body, format!("{index} < {NVSE}.GetNumItems({container})"), head, step, ctx, declared_vars, action_ref, out);
        INVENTORY_LOOPS.with_borrow_mut(|loops| loops.pop());
        return lowered;
    }
    if matches!(iterable_kind, StaticKind::Record(_)) || var_kind != StaticKind::Array {
        return Err(FnvScriptError::Unsupported {
            kind: "foreach",
            name: var,
            reason: "only an array_var iterating an array, or a string_var, is supported (not container references)".into(),
        });
    }
    let (array, keys, key, ty) = (format!("B21Array{id}"), format!("B21Keys{id}"), format!("B21Key{id}"), format!("B21Type{id}"));
    out.push(IrStmt::Assign { target: format!("Int {array}"), value: lower_expr_as(iterable, &StaticKind::Array, ctx, declared_vars)? });
    out.push(IrStmt::Assign { target: format!("Int {keys}"), value: format!("{NVSE}.ar_Keys({array})") });
    out.push(IrStmt::Assign { target: format!("Int {index}"), value: "0".into() });
    let read = |getter: &str, from: &str, at: &str| format!("{NVSE}.{getter}({from}, {at})");
    let set_value = |getter: &str| IrStmt::Expr(format!("{NVSE}.ar_SetAt({var}, \"value\", {})", read(getter, &array, &key)));
    let head = vec![
        IrStmt::Expr(format!("Var {key}")),
        IrStmt::If {
            cond: format!("{} == \"String\"", read("ar_TypeAt", &keys, &index)),
            then_branch: vec![IrStmt::Assign { target: key.clone(), value: read("ar_GetStringAt", &keys, &index) }],
            elif: Vec::new(),
            else_branch: vec![IrStmt::Assign { target: key.clone(), value: read("ar_GetFloatAt", &keys, &index) }],
        },
        IrStmt::Assign { target: var.clone(), value: format!("{NVSE}.ar_Assign({var}, {NVSE}.ar_Construct(\"stringmap\"))") },
        IrStmt::Expr(format!("{NVSE}.ar_SetAt({var}, \"key\", {key})")),
        IrStmt::Assign { target: format!("String {ty}"), value: read("ar_TypeAt", &array, &key) },
        IrStmt::If {
            cond: format!("{ty} == \"String\""),
            then_branch: vec![set_value("ar_GetStringAt")],
            elif: vec![
                (format!("{ty} == \"Form\""), vec![set_value("ar_GetFormAt")]),
                (format!("{ty} == \"Number\""), vec![set_value("ar_GetFloatAt")]),
            ],
            else_branch: vec![IrStmt::Expr(format!("{NVSE}.ar_SetArrayAt({var}, \"value\", {})", read("ar_GetArrayAt", &array, &key)))],
        },
    ];
    let step = vec![IrStmt::Assign { target: index.clone(), value: format!("{index} + 1") }];
    lower_loop(id, body, format!("{index} < {NVSE}.ar_Size({keys})"), head, step, ctx, declared_vars, action_ref, out)
}

/// `expr` lowered for a place that wants `want`: an array element read picks the typed `ar_Get*At`.
fn lower_expr_as(
    expr: &Expr,
    want: &StaticKind,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    match expr {
        Expr::Index { base, key } => lower_index(base, key, want, ctx, declared_vars),
        // A ref variable read from another script by name.
        Expr::Member { receiver, name } if matches!(want, StaticKind::Record(_)) && by_name_variable(receiver, name, ctx) => {
            let call = format!("{NVSE}.GetVariableForm({}, \"{}\")", lower_expr(receiver, ctx, declared_vars)?, papyrus_variable_name(name));
            Ok(cast_form(want, call))
        }
        _ => lower_expr(expr, ctx, declared_vars),
    }
}

fn lower_index(
    base: &Expr,
    key: &Expr,
    want: &StaticKind,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    if matches!(key, Expr::Slice { .. }) {
        return Err(FnvScriptError::Unsupported {
            kind: "array slice",
            name: describe_expr(base),
            reason: "only ar_Erase takes a slice".into(),
        });
    }
    let array = lower_expr_as(base, &StaticKind::Array, ctx, declared_vars)?;
    let key = lower_expr(key, ctx, declared_vars)?;
    Ok(match want {
        StaticKind::Int | StaticKind::Bool => format!("{NVSE}.ar_GetIntAt({array}, {key})"),
        StaticKind::String => format!("{NVSE}.ar_GetStringAt({array}, {key})"),
        StaticKind::Array => format!("{NVSE}.ar_GetArrayAt({array}, {key})"),
        StaticKind::Record(_) => cast_form(want, format!("{NVSE}.ar_GetFormAt({array}, {key})")),
        StaticKind::Float | StaticKind::Unknown => format!("{NVSE}.ar_GetFloatAt({array}, {key})"),
    })
}

fn cast_form(want: &StaticKind, call: String) -> String {
    match want {
        StaticKind::Record(kind) if kind == "actor" => format!("({call} as Actor)"),
        StaticKind::Record(kind) if kind == "object_reference" => format!("({call} as ObjectReference)"),
        _ => call,
    }
}

fn lower_udf_call(
    call: &FunctionCall,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    let known = matches!(call.args.first(), Some(Expr::Ident(udf)) if ctx.target.udf_class(udf).is_some());
    if !known && let Some(script) = call.args.first().filter(|first| dynamic_udf_script(first, declared_vars)) {
        return lower_dynamic_udf_call(script, &call.args[1..], ctx, declared_vars);
    }
    let Some(Expr::Ident(udf)) = call.args.first() else {
        return Err(FnvScriptError::Unsupported {
            kind: "call",
            name: call.args.first().map(describe_expr).unwrap_or_default(),
            reason: "only a named user-defined function script can be called".into(),
        });
    };
    let Some(class) = ctx.target.udf_class(udf) else {
        return Err(FnvScriptError::Stub { plugin: "xNVSE user-defined function".into(), name: udf.clone() });
    };
    let args = call.args[1..]
        .iter()
        .enumerate()
        .map(|(index, arg)| udf_arg(udf, index, arg, ctx, declared_vars).map(|(value, _)| value))
        .collect::<Result<Vec<_>, FnvScriptError>>()?;
    Ok(format!("{class}.Call({})", args.join(", ")))
}

/// Argument `index` of a call to the UDF `udf`, and its kind: the GECK converts what it passes to an int parameter (a
/// float, a global's value), Papyrus needs the cast.
fn udf_arg(udf: &str, index: usize, arg: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<(String, StaticKind), FnvScriptError> {
    let lowered = lower_expr(arg, ctx, declared_vars)?;
    let kind = infer_static_kind(arg, ctx, declared_vars);
    if ctx.target.udf_int_params(udf).get(index) == Some(&true) && kind != StaticKind::Int {
        return Ok((format!("(({lowered}) as Int)"), StaticKind::Int));
    }
    Ok((lowered, kind))
}

/// The value kind of an xNVSE/JIP command lowered by [`lower_construct`] rather than the function map.
fn construct_kind(name: &str) -> Option<StaticKind> {
    Some(match name.to_ascii_lowercase().as_str() {
        "getgameloaded" | "getgamerestarted" | "getpcfasttravelled" => StaticKind::Int,
        "gethitattacker" | "this" => StaticKind::Record("object_reference".into()),
        "getself" if IN_UDF.get() => StaticKind::Record("object_reference".into()),
        "gethitweapon" => StaticKind::Record("formkey".into()),
        "getscript" => StaticKind::String,
        "getvariable" | "getarrayvalue" => StaticKind::Float,
        "hasvariable" => StaticKind::Bool,
        "getselfmodindex" => StaticKind::Int,
        "getcurrenthealth" if INVENTORY_LOOPS.with_borrow(|loops| !loops.is_empty()) => StaticKind::Float,
        "isequipped" if INVENTORY_LOOPS.with_borrow(|loops| !loops.is_empty()) => StaticKind::Bool,
        _ => return None,
    })
}

/// `ListGetFormIndex Scripts name` / `name.IsInList Scripts` on a script name (GetScript's result) and a FormList of
/// script forms: the converted classes' names, searched as text. shortcut: the result is a position in that text, not
/// the list index; its sign (found or -1) is what the mods test.
fn script_list_find(list: &Expr, name: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<Option<String>, FnvScriptError> {
    if infer_static_kind(name, ctx, declared_vars) != StaticKind::String {
        return Ok(None);
    }
    let Expr::Ident(list_name) = list else { return Ok(None) };
    let Some(classes) = ctx.target.script_list(list_name) else {
        return Err(FnvScriptError::Unsupported { kind: "script list", name: list_name.clone(), reason: "the FormList holds no converted script forms".into() });
    };
    let name = lower_expr(name, ctx, declared_vars)?;
    Ok(Some(format!("{NVSE}.sv_Find(\"|{}|\", \"|\" + {name} + \"|\")", classes.join("|"))))
}

/// JIP's handler-registration commands: (source name, the UDF's arguments after `addRemove`, as argument kinds).
const JIP_HANDLERS: &[(&str, &[&str])] = &[
    ("SetOnCriticalHitEventHandler", &["formkey", "formkey", "formkey"]),
    ("SetOnDialogTopicEventHandler", &["formkey"]),
    ("SetOnQuestStageEventHandler", &["formkey", "int"]),
    ("SetOnFastTravelEventHandler", &[]),
    ("SetOnLocationDiscoverEventHandler", &[]),
    ("SetOnNoteAddedEventHandler", &[]),
    ("SetOnProjectileImpactEventHandler", &["formkey"]),
    ("SetGameMainLoopCallback", &["int", "int"]),
    ("SetOnMenuOpenEventHandler", &["int"]),
    ("SetOnMenuCloseEventHandler", &["int"]),
    ("SetOnControlDownEventHandler", &["int"]),
    ("SetOnControlUpEventHandler", &["int"]),
    ("SetOnKeyDownEventHandler", &["int"]),
    ("SetOnCrippledLimbEventHandler", &["formkey"]),
    ("SetOnPlayGroupEventHandler", &["formkey", "anim_group"]),
    ("SetOnAnimActionEventHandler", &["formkey", "int"]),
];

/// JohnnyGuitar's handler-registration commands, and whether their last argument filters on a quest (else a mode).
const JOHNNY_HANDLERS: &[(&str, bool)] = &[
    ("SetJohnnyOnStartQuestEventHandler", true),
    ("SetJohnnyOnStopQuestEventHandler", true),
    ("SetJohnnyOnCompleteQuestEventHandler", true),
    ("SetJohnnyOnFailQuestEventHandler", true),
    ("SetOnStartQuestEventHandler", true),
    ("SetOnStopQuestEventHandler", true),
    ("SetOnCompleteQuestEventHandler", true),
    ("SetOnFailQuestEventHandler", true),
    ("SetJohnnyOnRenderUpdateEventHandler", false),
];

/// The converted script a UDF argument names, as the Papyrus string Fusion's handler registry keys on.
fn udf_class_arg(expr: &Expr, ctx: &FnvScriptContext) -> Result<String, FnvScriptError> {
    let Expr::Ident(udf) = expr else {
        return Err(FnvScriptError::Unsupported { kind: "handler function", name: describe_expr(expr), reason: "expected a user-defined function script".into() });
    };
    ctx.target
        .udf_class(udf)
        .map(|class| format!("\"{class}\""))
        .ok_or_else(|| FnvScriptError::Stub { plugin: "xNVSE user-defined function".into(), name: udf.clone() })
}

/// xNVSE/JIP commands that are script constructs rather than library calls: game-load state keyed on the script,
/// a UDF's calling reference, event-handler registration naming a UDF script, and deferred calls of inline lambdas.
fn lower_construct(call: &FunctionCall, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<Option<String>, FnvScriptError> {
    let lower_name = call.name.to_ascii_lowercase();
    let subject = |call: &FunctionCall| match &call.receiver {
        Some(receiver) => lower_expr(receiver, ctx, declared_vars),
        None => implicit_self(ctx, &call.name),
    };
    Ok(Some(match lower_name.as_str() {
        // NVSE answers once per script (the script form, not each reference running it) per load / per session.
        "getgameloaded" | "getgamerestarted" if call.args.is_empty() => {
            let native = if lower_name == "getgameloaded" { "GetGameLoaded" } else { "GetGameRestarted" };
            format!("{NVSE}.{native}(\"{}\")", ctx.script_class_name)
        }
        "gethitattacker" | "gethitweapon" if call.args.is_empty() => {
            let native = if lower_name == "gethitattacker" { "GetHitAttacker" } else { "GetHitWeapon" };
            format!("{JIP}.{native}({})", subject(call)?)
        }
        "this" => if IN_UDF.get() { UDF_THIS.into() } else { "Self".into() },
        // An FNV stat FO4 does not track ("Caravan Games Won"): Fusion keeps the FNV counters.
        "getpcmiscstat" if let [Expr::String(stat)] = call.args.as_slice()
            && lower_typed_arg(&call.args[0], "misc_stat", ctx, declared_vars, &call.name).is_err() =>
        {
            format!("{GECK}.GetPCMiscStat({})", papyrus_string_literal(stat))
        }
        // JIP answers each calling script once per fast travel; the caller is this script's form.
        "getpcfasttravelled" if call.args.is_empty() => format!("{JIP}.GetPCFastTravelled({})", script_form(ctx)),
        "getscript" if call.args.is_empty() => format!("{NVSE}.GetScript({})", subject(call)?),
        // Script-name arguments are the converted classes (an identifier naming a SCPT lowers to its class name).
        "setscript" if matches!(call.args.len(), 1 | 2) => {
            let form = match call.args.get(1) {
                Some(form) => lower_expr(form, ctx, declared_vars)?,
                None => subject(call)?,
            };
            format!("{NVSE}.SetScript({}, {form})", udf_class_arg(&call.args[0], ctx)?)
        }
        "setscriptdisabled" if call.args.len() == 2 => format!(
            "{JIP}.SetScriptDisabled({}, {})",
            udf_class_arg(&call.args[0], ctx)?,
            lower_typed_arg(&call.args[1], "bool", ctx, declared_vars, &call.name)?
        ),
        "showtextinputmenu" if matches!(call.args.len(), 3 | 4) => {
            let mut args = vec![udf_class_arg(&call.args[0], ctx)?];
            for (arg, kind) in call.args[1..].iter().zip(["float", "float", "string"]) {
                args.push(lower_typed_arg(arg, kind, ctx, declared_vars, &call.name)?);
            }
            format!("{JIP}.ShowTextInputMenu({})", args.join(", "))
        }
        // Papyrus scripts belong to no plugin: the converted plugin keeps the source plugin's name.
        "getselfmodindex" if call.args.is_empty() => match &ctx.target.source_plugin {
            Some(plugin) => format!("{JIP}.GetSelfModIndex(\"{plugin}\")"),
            None => return Err(FnvScriptError::Unsupported { kind: "mod index", name: call.name.clone(), reason: "the script's source plugin is unknown".into() }),
        },
        // Another script's variable by name: `ref.GetVariable "name" [quest]`.
        "getvariable" | "hasvariable" | "setvariable" if !call.args.is_empty() => {
            let value_args = usize::from(lower_name == "setvariable");
            if call.args.len() < 1 + value_args || call.args.len() > 2 + value_args {
                return Err(FnvScriptError::Unsupported { kind: "function arity", name: call.name.clone(), reason: "expected a name, a value for SetVariable, and an optional quest".into() });
            }
            let form = match call.args.get(1 + value_args) {
                Some(quest) => lower_expr(quest, ctx, declared_vars)?,
                None => subject(call)?,
            };
            let name = match &call.args[0] {
                Expr::String(name) => format!("\"{}\"", papyrus_variable_name(name)),
                // shortcut: a computed name is looked up as written, not renamed as the converter renames keywords.
                other => lower_typed_arg(other, "string", ctx, declared_vars, &call.name)?,
            };
            let native = match lower_name.as_str() {
                "getvariable" => "GetVariable",
                "hasvariable" => "HasVariable",
                _ => "SetVariable",
            };
            match value_args {
                1 => format!("{NVSE}.{native}({form}, {name}, {})", lower_typed_arg(&call.args[1], "float", ctx, declared_vars, &call.name)?),
                _ => format!("{NVSE}.{native}({form}, {name})"),
            }
        }
        "getarrayvalue" if call.args.len() == 2 => lower_index(&call.args[0], &call.args[1], &StaticKind::Float, ctx, declared_vars)?,
        name if OUT_VAR_COMMANDS.iter().any(|command| command.name.eq_ignore_ascii_case(name)) => {
            return Err(FnvScriptError::Unsupported { kind: "output variables", name: call.name.clone(), reason: "lowered only as a statement or an If condition".into() });
        }
        "isequipped" if call.args.is_empty() && let Some(container) = call.receiver.as_deref().and_then(inventory_container) => {
            format!("({container} as Actor).IsEquipped({})", lower_expr(call.receiver.as_deref().unwrap(), ctx, declared_vars)?)
        }
        "getcurrenthealth" | "setcurrenthealth" if let Some(container) = call.receiver.as_deref().and_then(inventory_container) => {
            let item = lower_expr(call.receiver.as_deref().unwrap(), ctx, declared_vars)?;
            match call.args.as_slice() {
                [] if lower_name == "getcurrenthealth" => format!("{NVSE}.GetInventoryItemHealth({container}, {item})"),
                [health] if lower_name == "setcurrenthealth" => {
                    format!("{NVSE}.SetInventoryItemHealth({container}, {item}, {})", lower_typed_arg(health, "float", ctx, declared_vars, &call.name)?)
                }
                _ => return Ok(None),
            }
        }
        "listgetformindex" if let [list, name] = call.args.as_slice() && let Some(found) = script_list_find(list, name, ctx, declared_vars)? => found,
        "isinlist" if let ([list], Some(name)) = (call.args.as_slice(), call.receiver.as_deref())
            && let Some(found) = script_list_find(list, name, ctx, declared_vars)? =>
        {
            format!("({found} >= 0)")
        }
        "getself" if IN_UDF.get() => UDF_THIS.into(),
        "seteventhandler" | "removeeventhandler" if call.args.len() >= 2 => {
            let native = if lower_name == "seteventhandler" { "SetEventHandler" } else { "RemoveEventHandler" };
            let event = lower_typed_arg(&call.args[0], "string", ctx, declared_vars, &call.name)?;
            let udf = handler_arg(&call.args[1], ctx, declared_vars)?;
            let (mut first, mut second) = ("None".to_string(), "None".to_string());
            for filter in &call.args[2..] {
                let Expr::Pair { key, value } = filter else {
                    return Err(FnvScriptError::Unsupported { kind: "event filter", name: describe_expr(filter), reason: "expected \"first\"::value or \"second\"::value".into() });
                };
                let slot = match key.as_ref() {
                    Expr::String(key) | Expr::Ident(key) if matches!(key.to_ascii_lowercase().as_str(), "first" | "ref") => &mut first,
                    Expr::String(key) | Expr::Ident(key) if matches!(key.to_ascii_lowercase().as_str(), "second" | "object") => &mut second,
                    other => return Err(FnvScriptError::Unsupported { kind: "event filter", name: describe_expr(other), reason: "only the first and second argument filters are supported".into() }),
                };
                *slot = lower_expr(value, ctx, declared_vars)?;
            }
            format!("{NVSE}.{native}({event}, {udf}, {first}, {second})")
        }
        name if let Some((native, extras)) = JIP_HANDLERS.iter().find(|(native, _)| native.eq_ignore_ascii_case(name)) => {
            if call.args.len() < 2 || call.args.len() > 2 + extras.len() {
                return Err(FnvScriptError::Unsupported { kind: "function arity", name: call.name.clone(), reason: format!("expected 2 to {} arguments", 2 + extras.len()) });
            }
            let mut args = vec![handler_arg(&call.args[0], ctx, declared_vars)?, lower_typed_arg(&call.args[1], "int", ctx, declared_vars, &call.name)?];
            for (arg, kind) in call.args[2..].iter().zip(extras.iter()) {
                args.push(match *kind {
                    "int" => lower_typed_arg(arg, kind, ctx, declared_vars, &call.name)?,
                    // An FNV animation group, by name (`Equip`, `JumpLand`).
                    "anim_group" => lower_typed_arg(arg, "anim_group", ctx, declared_vars, &call.name)?,
                    _ => lower_expr(arg, ctx, declared_vars)?,
                });
            }
            format!("{JIP}.{native}({})", args.join(", "))
        }
        "callafterseconds" | "callafter" | "callafterframes" | "callwhen" | "callwhile" if call.args.len() >= 2 => lower_deferred_call(call, ctx, declared_vars)?,
        // xNVSE DispatchEventAlt: runs the handlers SetEventHandler registered for a mod-defined event.
        "dispatcheventalt" | "dispatchevent" if call.args.len() == 1 => {
            format!("{NVSE}.DispatchEventAlt({})", lower_typed_arg(&call.args[0], "string", ctx, declared_vars, &call.name)?)
        }
        // JohnnyGuitar's handlers take `addRemove` first: `SetJohnnyOnStartQuestEventHandler 1 udf flags quest`.
        name if let Some((native, filter)) = JOHNNY_HANDLERS.iter().find(|(native, _)| native.eq_ignore_ascii_case(name)) => {
            if call.args.len() < 2 || call.args.len() > 4 {
                return Err(FnvScriptError::Unsupported { kind: "function arity", name: call.name.clone(), reason: "expected 2 to 4 arguments".into() });
            }
            let mut args = vec![handler_arg(&call.args[1], ctx, declared_vars)?, lower_typed_arg(&call.args[0], "int", ctx, declared_vars, &call.name)?];
            match (*filter, call.args.get(3)) {
                (true, Some(quest)) => args.push(lower_expr(quest, ctx, declared_vars)?),
                // JohnnyGuitar ignores the third argument; the fourth holds the mode flags.
                (false, _) => args.push(call.args.get(3).map_or(Ok("0".to_string()), |mode| lower_typed_arg(mode, "int", ctx, declared_vars, &call.name))?),
                _ => {}
            }
            // The unprefixed spellings are JohnnyGuitar's aliases (`SetOnCompleteQuestEventHandler`).
            let native = if native.starts_with("SetJohnny") { native.to_string() } else { native.replacen("SetOn", "SetJohnnyOn", 1) };
            format!("Fusion:JohnnyGuitar.{native}({})", args.join(", "))
        }
        "setactoranimationpath" if (3..=6).contains(&call.args.len()) => lower_set_actor_animation_path(call, ctx, declared_vars)?,
        _ => return Ok(None),
    }))
}

/// One frame of FNV's usual 60 fps, the poll interval of CallWhen / CallWhile.
const FRAME_SECONDS: &str = "0.0166667";

fn papyrus_param_type(kind: &StaticKind) -> Option<&'static str> {
    Some(match kind {
        StaticKind::Int | StaticKind::Array => "Int",
        StaticKind::Float => "Float",
        StaticKind::Bool => "Bool",
        StaticKind::String => "String",
        StaticKind::Record(kind) if kind == "object_reference" || kind == "actor" => "ObjectReference",
        StaticKind::Record(_) => "Form",
        StaticKind::Unknown => return None,
    })
}

fn lambda_params(lambda: &Expr) -> Vec<String> {
    let args = match lambda {
        Expr::Lambda(block) => block.args.as_slice(),
        Expr::ArrowLambda { params, .. } => params.as_slice(),
        _ => &[],
    };
    let items = match args {
        [Expr::MapLit(items) | Expr::ArrayLit(items)] => items.as_slice(),
        other => other,
    };
    items.iter().filter_map(|item| if let Expr::Ident(name) = item { Some(name.clone()) } else { None }).collect()
}

/// A lambda's body as statements: a `Begin Function` block's, or an arrow lambda's command or assignment.
fn lambda_statements(lambda: &Expr) -> Result<Vec<Stmt>, FnvScriptError> {
    Ok(match lambda {
        Expr::Lambda(block) => block.statements.clone(),
        Expr::ArrowLambda { body, .. } => vec![match body.as_ref() {
            Expr::Call(command) => Stmt::Call(command.clone()),
            Expr::Member { receiver, name } => Stmt::Call(FunctionCall { name: name.clone(), receiver: Some(receiver.clone()), args: Vec::new() }),
            Expr::Ident(name) => Stmt::Call(FunctionCall { name: name.clone(), receiver: None, args: Vec::new() }),
            Expr::Assign { target, value } => Stmt::Set { target: (**target).clone(), value: (**value).clone() },
            other => return Err(FnvScriptError::Unsupported { kind: "lambda", name: describe_expr(other), reason: "an arrow lambda run as code must be a command or an assignment".into() }),
        }],
        other => return Err(FnvScriptError::Unsupported { kind: "lambda", name: describe_expr(other), reason: "expected a lambda".into() }),
    })
}

/// A handler lambda (`SetEventHandler "X" (Begin Function {args} ...)`) becomes a Global function of this script,
/// named to Fusion's handler registry as `Class.B21LambdaN`; its parameters take the event's arguments.
/// shortcut: it cannot read the registering script's own variables (a Global function has no instance); such a
/// lambda is reported unsupported rather than run against defaults.
fn lower_handler_lambda(lambda: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<String, FnvScriptError> {
    let unsupported = |reason: &str| FnvScriptError::Unsupported { kind: "handler lambda", name: describe_expr(lambda), reason: reason.into() };
    let names = lambda_params(lambda);
    let statements = lambda_statements(lambda)?;
    let id = next_loop_id();
    let was_udf = IN_UDF.replace(true);
    let mut chunks = Vec::new();
    let lowered = statements.iter().try_for_each(|stmt| {
        let mut chunk = Vec::new();
        lower_stmt(stmt, ctx, declared_vars, false, &mut chunk)?;
        chunks.push(chunk);
        Ok(())
    });
    IN_UDF.set(was_udf);
    lowered?;
    // A variable the lambda declares (`ref rArmor = Player.GetEqObj 2`) is set before anything reads it: a parameter
    // with a default stands in for the local.
    let lambda_local = |var: &str| {
        let local = papyrus_variable_name(var);
        chunks.iter().find(|chunk| ir_spelling(chunk, &local).is_some()).is_some_and(|chunk| {
            matches!(chunk.first(), Some(IrStmt::Assign { target, value }) if target.eq_ignore_ascii_case(&local) && !ir_mentions(&IrStmt::Expr(value.to_ascii_lowercase()), &local.to_ascii_lowercase()))
        })
    };
    let mut body: Vec<IrStmt> = chunks.concat();
    let mut params = Vec::new();
    for name in &names {
        let kind = declared_vars.get(&name.to_ascii_lowercase()).cloned().unwrap_or(StaticKind::Unknown);
        let ty = papyrus_param_type(&kind).ok_or_else(|| unsupported("a parameter has no known type"))?;
        let local = papyrus_variable_name(name);
        let param = format!("B21Arg_{local}");
        while let Some(spelling) = ir_spelling(&body, &local) {
            body.iter_mut().for_each(|stmt| rename_ir_word(stmt, &spelling, &param));
        }
        params.push((param, ty.to_string()));
    }
    let mut captured: Vec<&String> = declared_vars.keys().filter(|var| !names.iter().any(|name| name.eq_ignore_ascii_case(var)) && ir_spelling(&body, &papyrus_variable_name(var)).is_some()).collect();
    captured.sort();
    for var in captured {
        if !lambda_local(var) {
            return Err(unsupported(&format!("it reads the script's variable {var}, which a handler function cannot reach")));
        }
        let ty = declared_vars.get(var).and_then(papyrus_param_type).ok_or_else(|| unsupported("a local has no known type"))?;
        let default = match ty {
            "Int" => "0",
            "Float" => "0.0",
            "Bool" => "False",
            "String" => "\"\"",
            _ => "None",
        };
        let local = papyrus_variable_name(var);
        let spelling = ir_spelling(&body, &local).unwrap_or(local);
        params.push((format!("{spelling} = {default}"), ty.to_string()));
    }
    if body.iter().any(|stmt| ir_mentions(stmt, UDF_THIS)) {
        params.push((format!("{UDF_THIS} = None"), "ObjectReference".into()));
    }
    let name = format!("B21Lambda{id}");
    LAMBDAS.with_borrow_mut(|lambdas| lambdas.push(Function { name: name.clone(), return_type: None, params, body, global: true }));
    Ok(format!("\"{}.{name}\"", ctx.script_class_name))
}

/// A handler argument: a UDF script (its class) or a lambda (a generated function of this script).
fn handler_arg(expr: &Expr, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<String, FnvScriptError> {
    match expr {
        Expr::Lambda(_) | Expr::ArrowLambda { .. } => lower_handler_lambda(expr, ctx, declared_vars),
        other => udf_class_arg(other, ctx),
    }
}

/// xNVSE's deferred calls (`CallAfterSeconds s fn`, `CallAfter`, `CallAfterFrames`, `CallWhen fn cond`, `CallWhile`) take
/// optional `runFlags` and, for a UDF, its arguments. A generated function waits on its own thread, then runs the
/// lambda or calls the UDF. In a script with an instance it is a member function, so the lambda shares the script's
/// variables; in a UDF it is a Global function that receives the variables it reads by value.
/// shortcut: assignments to those UDF variables stay inside the lambda; runFlags (also run in menus) are ignored,
/// as Utility.Wait counts unpaused game time.
fn lower_deferred_call(call: &FunctionCall, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<String, FnvScriptError> {
    let unsupported = |reason: &str| FnvScriptError::Unsupported { kind: "deferred call", name: call.name.clone(), reason: reason.into() };
    if ctx.target.result_script {
        return Err(unsupported("a deferred call needs a script, not a result fragment"));
    }
    let lower_name = call.name.to_ascii_lowercase();
    let conditional = matches!(lower_name.as_str(), "callwhen" | "callwhile");
    let (function, rest) = if conditional { (&call.args[0], &call.args[2..]) } else { (&call.args[1], &call.args[2..]) };
    let udf_args = rest.get(1..).unwrap_or_default();
    let lambda = matches!(function, Expr::Lambda(_) | Expr::ArrowLambda { .. });
    if lambda && (!udf_args.is_empty() || !lambda_params(function).is_empty()) {
        return Err(unsupported("a deferred lambda takes no arguments"));
    }
    let global = IN_UDF.get();
    let id = next_loop_id();
    let mut params: Vec<(String, String)> = Vec::new();
    let mut values: Vec<String> = Vec::new();
    let mut body = Vec::new();
    if !conditional {
        let delay = if lower_name == "callafterframes" {
            format!("({} / 60.0)", lower_typed_arg(&call.args[0], "float", ctx, declared_vars, &call.name)?)
        } else {
            lower_typed_arg(&call.args[0], "float", ctx, declared_vars, &call.name)?
        };
        params.push(("afDelay".into(), "Float".into()));
        values.push(delay);
        body.push(IrStmt::Expr("Utility.Wait(afDelay)".into()));
    }
    let mut run = Vec::new();
    if lambda {
        for stmt in lambda_statements(function)? {
            lower_stmt(&stmt, ctx, declared_vars, false, &mut run)?;
        }
    } else {
        let class = udf_class_arg(function, ctx)?.trim_matches('"').to_string();
        let mut args = Vec::new();
        let udf = match function { Expr::Ident(name) => name.as_str(), _ => "" };
        for (index, arg) in udf_args.iter().enumerate() {
            let (value, kind) = udf_arg(udf, index, arg, ctx, declared_vars)?;
            let ty = papyrus_param_type(&kind).ok_or_else(|| unsupported("an argument's type cannot be proven"))?;
            params.push((format!("B21Arg{index}"), ty.into()));
            values.push(value);
            args.push(format!("B21Arg{index}"));
        }
        run.push(IrStmt::Expr(format!("{class}.Call({})", args.join(", "))));
    }
    if conditional {
        let cond = match &call.args[1] {
            Expr::ArrowLambda { params, body: cond } if lambda_params(&call.args[1]).is_empty() && params.len() <= 1 => lower_expr(cond, ctx, declared_vars)?,
            Expr::Lambda(_) | Expr::ArrowLambda { .. } => return Err(unsupported("a condition lambda must be `({} => expr)`")),
            udf => format!("({}.Call() as Bool)", udf_class_arg(udf, ctx)?.trim_matches('"')),
        };
        let frame = IrStmt::Expr(format!("Utility.Wait({FRAME_SECONDS})"));
        if lower_name == "callwhen" {
            body.push(IrStmt::While { cond: format!("!({cond})"), body: vec![frame] });
            body.extend(run);
        } else {
            run.push(frame);
            body.push(IrStmt::While { cond, body: run });
        }
    } else {
        body.extend(run);
    }
    if global {
        // The UDF's own variables the function reads arrive as arguments (B21This: the calling reference).
        let mut captured: Vec<(String, String)> = declared_vars
            .iter()
            .filter_map(|(var, kind)| Some((ir_spelling(&body, &papyrus_variable_name(var))?, papyrus_param_type(kind)?.to_string())))
            .collect();
        captured.sort();
        if body.iter().any(|stmt| ir_mentions(stmt, UDF_THIS)) {
            captured.push((UDF_THIS.into(), "ObjectReference".into()));
        }
        for (name, ty) in captured {
            values.push(name.clone());
            params.push((name, ty));
        }
    }
    let name = format!("B21Lambda{id}");
    LAMBDAS.with_borrow_mut(|lambdas| lambdas.push(Function { name: name.clone(), return_type: None, params, body, global }));
    let args = format!("B21LambdaArgs{id}");
    let mut text = format!("Var[] {args} = new Var[{}]", values.len().max(1));
    for (index, value) in values.iter().enumerate() {
        text.push_str(&format!("\n{args}[{index}] = {value}"));
    }
    if global {
        text.push_str(&format!("\nUtility.CallGlobalFunctionNoWait(\"{}\", \"{name}\", {args})", ctx.script_class_name));
    } else {
        text.push_str(&format!("\nCallFunctionNoWait(\"{name}\", {args})"));
    }
    Ok(text)
}

/// kNVSE `[ref.]SetActorAnimationPath firstPerson enable path [poll] [({} => condition)] [matchBaseGroupId]`: no
/// reference means every actor, and the condition lambda becomes a Bool member function Fusion:kNVSE asks by name.
fn lower_set_actor_animation_path(call: &FunctionCall, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> Result<String, FnvScriptError> {
    let unsupported = |reason: &str| FnvScriptError::Unsupported { kind: "animation override", name: call.name.clone(), reason: reason.into() };
    let mut args = vec![match &call.receiver {
        Some(receiver) => format!("{} as Actor", lower_expr(receiver, ctx, declared_vars)?),
        None => "None".into(),
    }];
    for (arg, kind) in call.args.iter().take(4).zip(["int", "int", "string", "int"]) {
        args.push(lower_typed_arg(arg, kind, ctx, declared_vars, &call.name)?);
    }
    if args.len() == 4 {
        args.push("0".into());
    }
    match call.args.get(4) {
        None => args.extend(["None".into(), "\"\"".into()]),
        Some(Expr::ArrowLambda { params, body }) if matches!(params.as_slice(), [Expr::MapLit(items)] if items.is_empty()) => {
            if ctx.target.result_script {
                return Err(unsupported("a condition lambda needs the calling script's instance"));
            }
            let condition = lower_expr(body, ctx, declared_vars)?;
            let name = format!("B21Lambda{}", next_loop_id());
            let body = vec![IrStmt::Expr(format!("Return ({condition}) as Bool"))];
            // In a UDF (a Global function) the condition is a Global function too, which Fusion:kNVSE calls by the
            // script's class name; it cannot see the UDF's variables or its calling reference.
            let global = IN_UDF.get();
            if global {
                if let Some(var) = declared_vars.keys().find(|var| ir_spelling(&body, &papyrus_variable_name(var)).is_some()) {
                    return Err(unsupported(&format!("the condition reads the function's variable {var}, which the condition function cannot reach")));
                }
                if body.iter().any(|stmt| ir_mentions(stmt, UDF_THIS)) {
                    return Err(unsupported("the condition reads the function's calling reference, which the condition function cannot reach"));
                }
            }
            LAMBDAS.with_borrow_mut(|lambdas| lambdas.push(Function { name: name.clone(), return_type: Some("Bool".into()), params: Vec::new(), body, global }));
            let owner = if global { format!("\"{}\"", ctx.script_class_name) } else { "Self".into() };
            args.extend([owner, format!("\"{name}\"")]);
        }
        Some(_) => return Err(unsupported("the condition must be a lambda without parameters ({} => condition)")),
    }
    if let Some(group) = call.args.get(5) {
        args.push(lower_typed_arg(group, "int", ctx, declared_vars, &call.name)?);
    }
    Ok(format!("Fusion:kNVSE.SetActorAnimationPath({})", args.join(", ")))
}

/// Commands that write their results into output variables; the Fusion native returns them as a Float[] instead,
/// empty when there is no result (JIP's raycast missed).
struct OutVarCommand {
    name: &'static str,
    native: &'static str,
    outputs: usize,
    takes_reference: bool,
    arg_kinds: &'static [&'static str],
}

const OUT_VAR_COMMANDS: &[OutVarCommand] = &[
    OutVarCommand { name: "GetRayCastPos", native: "Fusion:JIP.GetRayCastPos", outputs: 3, takes_reference: true, arg_kinds: &["float", "int", "string", "float"] },
    OutVarCommand { name: "GetCameraTranslation", native: "Fusion:JohnnyGuitar.GetCameraTranslation", outputs: 3, takes_reference: false, arg_kinds: &["bool"] },
];

/// `cmd outX outY outZ args`: the native's array into a temp, copied into the output variables when it has them.
/// Returns the condition the command's own result stood for (the array was filled).
fn lower_out_var_call(call: &FunctionCall, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>, out: &mut Vec<IrStmt>) -> Result<Option<String>, FnvScriptError> {
    let Some(command) = OUT_VAR_COMMANDS.iter().find(|command| command.name.eq_ignore_ascii_case(&call.name)) else {
        return Ok(None);
    };
    let unsupported = |reason: &str| FnvScriptError::Unsupported { kind: "output variables", name: call.name.clone(), reason: reason.into() };
    if call.args.len() < command.outputs || call.args.len() > command.outputs + command.arg_kinds.len() {
        return Err(unsupported("wrong number of arguments"));
    }
    let mut args = Vec::new();
    if command.takes_reference {
        args.push(match &call.receiver {
            Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
            None => implicit_self(ctx, &call.name)?,
        });
    }
    for (arg, kind) in call.args[command.outputs..].iter().zip(command.arg_kinds) {
        args.push(lower_typed_arg(arg, kind, ctx, declared_vars, &call.name)?);
    }
    let array = format!("B21Out{}", next_loop_id());
    let mut copies = Vec::new();
    for (index, output) in call.args[..command.outputs].iter().enumerate() {
        let Expr::Ident(name) = output else { return Err(unsupported("an output argument must be a variable")) };
        let value = match declared_vars.get(&name.to_ascii_lowercase()) {
            Some(StaticKind::Float) => format!("{array}[{index}]"),
            Some(StaticKind::Int) => format!("{array}[{index}] as Int"),
            // A global (TFDCDrive's `GetRayCastPos carCollisionX ...`).
            None if let Some(symbol) = ctx.target.symbol(name).filter(|symbol| is_global(symbol)) => {
                copies.push(IrStmt::Expr(format!("{}.SetValue({array}[{index}])", symbol.papyrus_name)));
                continue;
            }
            _ => return Err(unsupported("an output variable must be a declared float or int, or a global")),
        };
        copies.push(IrStmt::Assign { target: papyrus_variable_name(name), value });
    }
    let filled = format!("({array}.Length >= {})", command.outputs);
    out.push(IrStmt::Expr(format!("Float[] {array} = {}({})", command.native, args.join(", "))));
    out.push(IrStmt::If { cond: filled.clone(), then_branch: copies, elif: Vec::new(), else_branch: Vec::new() });
    Ok(Some(filled))
}

fn numeric_kind(kind: StaticKind) -> StaticKind {
    if kind == StaticKind::Bool { StaticKind::Int } else { kind }
}

/// `Call <script name> args` names the UDF by a String value (a `CompileScript` result), not by a script form.
fn dynamic_udf_script(script: &Expr, declared_vars: &HashMap<String, StaticKind>) -> bool {
    match script {
        Expr::Ident(name) => declared_vars.get(&name.to_ascii_lowercase()) == Some(&StaticKind::String),
        _ => true,
    }
}

/// `Call (CompileScript "x.txt") args` -> `Utility.CallGlobalFunction(name, "Call", args)`; the argument array is built
/// in statements ahead of the one holding the call.
fn lower_dynamic_udf_call(
    script: &Expr,
    args: &[Expr],
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    let script = lower_expr(script, ctx, declared_vars)?;
    let args = args.iter().map(|arg| lower_expr(arg, ctx, declared_vars)).collect::<Result<Vec<_>, _>>()?;
    let id = UDF_ARGS_ID.with(|id| {
        id.set(id.get() + 1);
        id.get()
    });
    let array = format!("B21UdfArgs{id}");
    HOISTED.with_borrow_mut(|hoisted| {
        hoisted.push(IrStmt::Expr(format!("Var[] {array} = new Var[{}]", args.len())));
        hoisted.extend(args.iter().enumerate().map(|(index, arg)| IrStmt::Expr(format!("{array}[{index}] = {arg}"))));
    });
    Ok(format!("Utility.CallGlobalFunction({script}, \"Call\", {array})"))
}

fn lower_expr(
    expr: &Expr,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    match expr {
        Expr::Int(value) => Ok(value.to_string()),
        Expr::Float(value) => Ok(value.to_string()),
        Expr::String(value) => Ok(papyrus_string_literal(value)),
        Expr::Ident(name) => lower_ident(name, ctx, declared_vars),
        Expr::Member { receiver, name } => {
            if construct_kind(name).is_some() {
                return lower_call(&FunctionCall { name: name.clone(), receiver: Some(receiver.clone()), args: Vec::new() }, ctx, declared_vars);
            }
            // `ref.IsScripted`: the `Name/0` entry when the bare name takes an argument.
            if !names_declared_member(receiver, name, ctx)
                && let Some(entry) = ctx.function_map.get_for_arity(name, 0)
                && entry.arg_kinds.is_empty()
            {
                return lower_call(
                    &FunctionCall {
                        name: name.clone(),
                        receiver: Some(receiver.clone()),
                        args: Vec::new(),
                    },
                    ctx,
                    declared_vars,
                );
            }
            if removed_member(receiver, name, ctx).is_some() {
                return Ok("0".into());
            }
            lower_member(receiver, name, ctx, declared_vars)
        }
        Expr::BinOp { op: BinOp::Pow, lhs, rhs } => Ok(format!(
            "Math.Pow({}, {})",
            lower_expr_as(lhs, &StaticKind::Float, ctx, declared_vars)?,
            lower_expr_as(rhs, &StaticKind::Float, ctx, declared_vars)?
        )),
        Expr::BinOp { op: op @ (BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr), lhs, rhs } => Ok(format!(
            "Math.{}({}, {})",
            match op {
                BinOp::BitAnd => "LogicalAnd",
                BinOp::BitOr => "LogicalOr",
                BinOp::Shl => "LeftShift",
                _ => "RightShift",
            },
            lower_expr_as(lhs, &StaticKind::Int, ctx, declared_vars)?,
            lower_expr_as(rhs, &StaticKind::Int, ctx, declared_vars)?
        )),
        // GECK tests a reference against 0; Papyrus has no Int-to-object cast.
        Expr::BinOp { op: op @ (BinOp::Eq | BinOp::Ne), lhs, rhs }
            if matches!(**rhs, Expr::Int(0))
                && matches!(infer_static_kind(lhs, ctx, declared_vars), StaticKind::Record(_))
                && !matches!(&**lhs, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(is_global)) =>
        {
            Ok(format!("({} {} None)", lower_expr(lhs, ctx, declared_vars)?, lower_binop(*op)))
        }
        // In an expression GECK's extra argument stays an operand of the next operator: `(GetStage Q 110 != 1)` is
        // `GetStage(Q) 110 1 !=` (its SCDA), so the comparison reads 110 and the call's value is never read.
        Expr::BinOp { op, lhs, rhs } if extra_call_operand(lhs, ctx).is_some() => lower_expr(
            &Expr::BinOp { op: *op, lhs: Box::new(extra_call_operand(lhs, ctx).unwrap().clone()), rhs: rhs.clone() },
            ctx,
            declared_vars,
        ),
        // An array element read compared with or added to a typed value reads that type.
        Expr::BinOp { op, lhs, rhs } => {
            let numeric = !matches!(op, BinOp::And | BinOp::Or);
            let operand = |side: &Expr, other: &Expr| -> Result<String, FnvScriptError> {
                let other_kind = infer_static_kind(other, ctx, declared_vars);
                // GECK conditions return numbers (`IsSoundPlaying x == 0`, `a + IsInList b`); a Papyrus Bool needs the cast.
                if numeric && infer_static_kind(side, ctx, declared_vars) == StaticKind::Bool {
                    return Ok(format!("({} as Int)", lower_expr(side, ctx, declared_vars)?));
                }
                let other_kind = if numeric && other_kind == StaticKind::Bool { StaticKind::Int } else { other_kind };
                lower_expr_as(side, &other_kind, ctx, declared_vars)
            };
            Ok(format!("({} {} {})", operand(lhs, rhs)?, lower_binop(*op), operand(rhs, lhs)?))
        }
        Expr::UnaryOp { op: UnaryOp::ToString, operand } => match infer_static_kind(operand, ctx, declared_vars) {
            StaticKind::String => lower_expr(operand, ctx, declared_vars),
            StaticKind::Record(_) => Ok(format!("{NVSE}.sv_Construct(\"%n\", {})", lower_expr(operand, ctx, declared_vars)?)),
            _ if matches!(operand.as_ref(), Expr::Index { .. }) => lower_expr_as(operand, &StaticKind::String, ctx, declared_vars),
            _ => Ok(format!("({} as String)", lower_expr(operand, ctx, declared_vars)?)),
        },
        Expr::Index { base, key } => lower_index(base, key, &StaticKind::Unknown, ctx, declared_vars),
        Expr::ArrayLit(items) => {
            if items.len() > 20 {
                return Err(FnvScriptError::Unsupported { kind: "array literal", name: describe_expr(expr), reason: "ar_List takes at most 20 elements".into() });
            }
            if items.is_empty() {
                return Ok(format!("{NVSE}.ar_Construct(\"array\")"));
            }
            let items = items.iter().map(|item| lower_expr(item, ctx, declared_vars)).collect::<Result<Vec<_>, _>>()?;
            Ok(format!("{NVSE}.ar_List({})", items.join(", ")))
        }
        Expr::MapLit(items) => {
            if items.len() > 10 {
                return Err(FnvScriptError::Unsupported { kind: "map literal", name: describe_expr(expr), reason: "ar_Map takes at most 10 pairs".into() });
            }
            if items.is_empty() {
                return Ok(format!("{NVSE}.ar_Construct(\"map\")"));
            }
            let mut args = Vec::new();
            for item in items {
                let Expr::Pair { key, value } = item else {
                    return Err(FnvScriptError::Unsupported { kind: "map literal", name: describe_expr(item), reason: "map elements are key::value pairs".into() });
                };
                args.push(lower_expr(key, ctx, declared_vars)?);
                args.push(lower_expr(value, ctx, declared_vars)?);
            }
            Ok(format!("{NVSE}.ar_Map({})", args.join(", ")))
        }
        Expr::Slice { .. } | Expr::Pair { .. } | Expr::Lambda(_) | Expr::ArrowLambda { .. } | Expr::Assign { .. } => Err(FnvScriptError::Unsupported {
            kind: "expression",
            name: describe_expr(expr),
            reason: "a slice, key::value pair or lambda is only valid as a subscript or command argument".into(),
        }),
        Expr::UnaryOp { op, operand } => Ok(format!(
            "{}{}",
            match op {
                UnaryOp::Neg => "-",
                UnaryOp::Not => "!",
                UnaryOp::ToString => unreachable!("lowered above"),
            },
            lower_expr(operand, ctx, declared_vars)?
        )),
        Expr::Call(call) => lower_call(call, ctx, declared_vars),
    }
}

fn lower_binop(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::Pow => unreachable!("lowered to Math.Pow"),
        BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr => unreachable!("lowered to Math natives"),
    }
}

fn lower_ident(
    name: &str,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    if declared_vars.contains_key(&name.to_ascii_lowercase()) {
        return Ok(papyrus_variable_name(name));
    }
    // An effect script's `this` is the actor it runs on; its own Self is the ActiveMagicEffect, which is no Form.
    if ctx.target.base_class == ScriptTarget::MagicEffect && !IN_UDF.get() && (name.eq_ignore_ascii_case("self") || name.eq_ignore_ascii_case("this")) {
        return Ok("GetTargetActor()".into());
    }
    if name.eq_ignore_ascii_case("self") {
        return Ok(name.to_string());
    }
    if construct_kind(name).is_some() {
        return lower_call(&FunctionCall { name: name.to_string(), receiver: None, args: Vec::new() }, ctx, declared_vars);
    }
    if let Some(symbol) = ctx.target.symbol(name) {
        if is_global(symbol) {
            return Ok(format!("{}.GetValue()", symbol.papyrus_name));
        }
        return Ok(symbol.papyrus_name.clone());
    }
    // A script form as a value (`if rScript == SomeScript`, SetScript's argument): Fallout 4 scripts are named
    // types, so it is the converted script's name, as Fusion:NVSE.GetScript returns it.
    if let Some(class) = ctx.target.udf_class(name) {
        return Ok(format!("\"{class}\""));
    }
    match lower_zero_arg_symbol(name, ctx)? {
        Some(rewritten) => Ok(rewritten),
        None => Err(unbound_form(ctx, name).unwrap_or_else(|| unmapped_function(ctx, name))),
    }
}

// A name the script's references table holds but no FO4 form backs is not a missing function.
fn unbound_form(ctx: &FnvScriptContext, name: &str) -> Option<FnvScriptError> {
    ctx.target.unbound_form(name).map(|reason| match reason {
        UNCOMPILED_FORM => FnvScriptError::NeverCompiled { name: name.to_string() },
        _ => FnvScriptError::Translate { kind: "form reference", name: format!("{name} ({reason})") },
    })
}

// A GECK global name reads and writes its value; FO4 holds a GlobalVariable form.
fn is_global(symbol: &SymbolMetadata) -> bool {
    symbol.papyrus_type.eq_ignore_ascii_case("GlobalVariable")
}

/// `Ref.var` naming a variable Ref's script no longer declares: the calling script compiled against an older version
/// (its SCDA still points at the dropped variable's index), so FO3/FNV read 0 there and write nothing.
fn removed_member(receiver: &Expr, name: &str, ctx: &FnvScriptContext) -> Option<String> {
    let Expr::Ident(owner) = receiver else { return None };
    if ctx.function_map.get(name).is_some() || ctx.function_map.extender_stub(name).is_some() {
        return None;
    }
    ctx.target.symbol(owner).filter(|symbol| symbol.lacks_member(name)).map(|_| format!("{owner}.{name}"))
}

/// `Ref.var` on a reference or quest whose script class the conversion could not learn: the variable is read and
/// written by name through xNVSE GetVariable / SetVariable, which see the converted script's FNV-named property.
fn by_name_variable(receiver: &Expr, name: &str, ctx: &FnvScriptContext) -> bool {
    let Expr::Ident(owner) = receiver else { return false };
    // The player holds no script: `Player.Name` is a command.
    if owner.eq_ignore_ascii_case("player") || owner.eq_ignore_ascii_case("playerref")
        || ctx.function_map.get(name).is_some() || ctx.function_map.extender_stub(name).is_some()
    {
        return false;
    }
    ctx.target.symbol(owner).is_some_and(|symbol| {
        symbol.member(name).is_none()
            && !symbol.lacks_member(name)
            && symbol.member_cast().is_none()
            && matches!(symbol.papyrus_type.as_str(), "Actor" | "ObjectReference" | "Quest")
    })
}

fn lower_member(
    receiver: &Expr,
    name: &str,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    let Expr::Ident(source_receiver) = receiver else {
        return Err(FnvScriptError::Unsupported {
            kind: "member",
            name: name.to_string(),
            reason: "nested member receiver has no target metadata".into(),
        });
    };
    let Some(symbol) = ctx.target.symbol(source_receiver) else {
        if let Some(error) = unbound_form(ctx, source_receiver) {
            return Err(error);
        }
        return Err(FnvScriptError::Translate {
            kind: "member receiver",
            name: source_receiver.clone(),
        });
    };
    if by_name_variable(receiver, name, ctx) {
        return Ok(format!("{NVSE}.GetVariable({}, \"{}\")", lower_expr(receiver, ctx, declared_vars)?, papyrus_variable_name(name)));
    }
    let Some(member) = symbol.member(name) else {
        return Err(FnvScriptError::Translate {
            kind: "member",
            name: format!("{source_receiver}.{name}"),
        });
    };
    let lowered_receiver = lower_expr(receiver, ctx, declared_vars)?;
    // Through ObjectReference: an Actor receiver and a script extending ObjectReference are siblings to the compiler.
    Ok(match symbol.member_cast() {
        Some(class) => format!("(({lowered_receiver} as ObjectReference) as {class}).{member}"),
        None => format!("{lowered_receiver}.{member}"),
    })
}

/// A script's variable hides the command of the same name: the compiled `TGExpelled.PayFine` reads the variable.
fn names_declared_member(receiver: &Expr, name: &str, ctx: &FnvScriptContext) -> bool {
    matches!(receiver, Expr::Ident(receiver) if ctx.target.symbol(receiver).is_some_and(|symbol| symbol.member(name).is_some()))
}

fn lower_zero_arg_symbol(
    name: &str,
    ctx: &FnvScriptContext,
) -> Result<Option<String>, FnvScriptError> {
    // `if GetCurrentPackage == X`: the `Name/0` entry when the bare name takes an argument.
    let Some(entry) = ctx.function_map.get_for_arity(name, 0) else {
        return Ok(None);
    };
    if !entry.arg_kinds.is_empty() {
        return Ok(None);
    }

    match &entry.shape {
        EntryShape::Papyrus { template } | EntryShape::Expansion { template } => {
            if template.contains("{arg") {
                return Ok(None);
            }
            let rendered = if template.contains("{self}") { template.replace("{self}", &implicit_self(ctx, &entry.name)?) } else { template.clone() };
            let rendered = render_health(rendered, ctx, &entry.name)?;
            if rendered.lines().count() != 1 {
                return Err(FnvScriptError::Unsupported {
                    kind: "expression expansion",
                    name: entry.name.clone(),
                    reason: "multi-line expansion cannot be used as an expression".into(),
                });
            }
            Ok(Some(rendered))
        }
        EntryShape::Drop { reason, .. } => Err(FnvScriptError::Drop {
            kind: "function",
            name: entry.name.clone(),
            reason: reason.clone(),
        }),
    }
}

/// The literal after a call's last parameter, for a call given one argument more than its function takes.
fn extra_call_operand<'a>(expr: &'a Expr, ctx: &FnvScriptContext) -> Option<&'a Expr> {
    let Expr::Call(call) = expr else { return None };
    extra_call_argument(call, ctx)
}

fn extra_call_argument<'a>(call: &'a FunctionCall, ctx: &FnvScriptContext) -> Option<&'a Expr> {
    let arity = ctx.function_map.get(&call.name)?.arg_kinds.len();
    let last = call.args.last().filter(|last| matches!(last, Expr::Int(_) | Expr::Float(_)))?;
    (call.args.len() == arity + 1 && ctx.function_map.get(&format!("{}/{}", call.name, call.args.len())).is_none()).then_some(last)
}

/// An arithmetic expression whose first operand is a negative literal (`-1.5 * Q.Offset`): what follows a variable
/// or a command's last parameter in `x -1.5 * y`, which the GECK compiled as a subtraction.
fn leads_with_negative_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Int(value) => *value < 0,
        Expr::Float(value) => *value < 0.0,
        Expr::BinOp { op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod, lhs, .. } => leads_with_negative_literal(lhs),
        _ => false,
    }
}

fn lower_call(
    call: &FunctionCall,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> Result<String, FnvScriptError> {
    if let Some(lowered) = lower_construct(call, ctx, declared_vars)? {
        return Ok(lowered);
    }
    if call.name.eq_ignore_ascii_case("IsIdlePlayingEx") && matches!(call.args.first(), Some(Expr::Ident(idle)) if ctx.target.is_skipped_idle(idle)) {
        return Ok("False".into());
    }
    // `set ypos to player.getpos y -750`: a command given one more argument than it takes, a negative literal, is the
    // command's value less that literal.
    if let Some((last, rest)) = call.args.split_last()
        && leads_with_negative_literal(last)
        && ctx.function_map.get(&format!("{}/{}", call.name, call.args.len())).is_none()
        && ctx.function_map.get(&call.name).is_some_and(|entry| entry.arg_kinds.len() == rest.len())
    {
        let command = Expr::Call(FunctionCall { name: call.name.clone(), receiver: call.receiver.clone(), args: rest.to_vec() });
        return lower_expr(&Expr::BinOp { op: BinOp::Add, lhs: Box::new(command), rhs: Box::new(last.clone()) }, ctx, declared_vars);
    }
    // `if GetObjectiveDisplayed ALSQ11 1 1`: a number getter's extra literal stays on the GECK's stack and is what the
    // condition reads ([`extra_call_operand`]); the getter's own value is never read.
    if let Some(operand) = extra_call_argument(call, ctx)
        && ctx.function_map.get(&call.name).is_some_and(|entry| matches!(entry.return_kind.as_str(), "int" | "float" | "bool"))
    {
        return lower_expr(operand, ctx, declared_vars);
    }
    // `set ballcount to ballcount -1`, `Ref.ActorCount -1`: a variable and a negative literal, which the GECK compiled
    // as a subtraction.
    if let [arg] = call.args.as_slice()
        && leads_with_negative_literal(arg)
        && ctx.function_map.get(&call.name).is_none()
    {
        let variable = match &call.receiver {
            None => declared_vars.contains_key(&call.name.to_ascii_lowercase()).then(|| Expr::Ident(call.name.clone())),
            Some(receiver) => matches!(&**receiver, Expr::Ident(owner) if ctx.target.symbol(owner).is_some_and(|symbol| symbol.member(&call.name).is_some()))
                .then(|| Expr::Member { receiver: receiver.clone(), name: call.name.clone() }),
        };
        if let Some(variable) = variable {
            return lower_expr(&Expr::BinOp { op: BinOp::Add, lhs: Box::new(variable), rhs: Box::new(arg.clone()) }, ctx, declared_vars);
        }
    }
    // `set CamFOV to CamFOV 60`: a variable and a literal leave the literal on top of the GECK's stack, which is the value.
    if let [arg @ (Expr::Int(_) | Expr::Float(_))] = call.args.as_slice()
        && call.receiver.is_none()
        && ctx.function_map.get(&call.name).is_none()
        && declared_vars.contains_key(&call.name.to_ascii_lowercase())
    {
        return lower_expr(arg, ctx, declared_vars);
    }
    // GetIsID compares the subject's base object, and a reference never equals its base in Papyrus: a reference reads
    // it with GetBaseObject, an actor with GetActorBase. Other subjects keep the function map's template.
    if call.name.eq_ignore_ascii_case("getisid") && call.args.len() == 1 {
        let kind = match &call.receiver {
            Some(receiver) => infer_static_kind(receiver, ctx, declared_vars),
            None if matches!(ctx.target.base_class, ScriptTarget::ObjectReference | ScriptTarget::Actor) => static_kind_for_target(ctx.target.base_class),
            None => StaticKind::Unknown,
        };
        let getter = match &kind {
            StaticKind::Record(kind) if kind == "object_reference" => Some("GetBaseObject"),
            StaticKind::Record(kind) if kind == "actor" => Some("GetActorBase"),
            _ => None,
        };
        if let Some(getter) = getter {
            let subject = match &call.receiver {
                Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
                None => "Self".into(),
            };
            let base = lower_typed_arg(&call.args[0], "formkey", ctx, declared_vars, &call.name)?;
            return Ok(format!("({subject}.{getter}() == {base})"));
        }
    }
    // A quest's escort is FO4's plain teammate, not the hired companion the function map's SetPlayerTeammate makes,
    // whose follow package would override its Escort package.
    if call.name.eq_ignore_ascii_case("setplayerteammate")
        && let (Some(receiver), [teammate]) = (&call.receiver, call.args.as_slice())
        && matches!(&**receiver, Expr::Ident(name) if ctx.target.quest_teammates.contains(&name.to_ascii_lowercase()))
    {
        let actor = lower_expr(receiver, ctx, declared_vars)?;
        let teammate = lower_typed_arg(teammate, "int", ctx, declared_vars, &call.name)?;
        return Ok(format!("({actor} as Actor).SetPlayerTeammate({teammate} != 0)"));
    }
    // The GECK ignores this command's argument and compiles it out of the script's references, so a name that binds to
    // no package, or to another record of the script, is dropped too.
    if call.name.eq_ignore_ascii_case("removescriptpackage")
        && matches!(call.args.as_slice(), [Expr::Ident(name)] if ctx.target.symbol(name).is_none_or(|symbol| !symbol.papyrus_type.eq_ignore_ascii_case("Package")))
    {
        return lower_call(&FunctionCall { name: call.name.clone(), receiver: call.receiver.clone(), args: Vec::new() }, ctx, declared_vars);
    }
    // FO4 AddItem rejects a FormList at runtime; shortcut: adds the first entry, enough for the one-weapon lists of the companion quest.
    if call.name.eq_ignore_ascii_case("additem")
        && call.args.len() == 2
        && matches!(&call.args[0], Expr::Ident(name) if ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("FormList")))
    {
        let subject = match &call.receiver {
            Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
            None => "Self".into(),
        };
        let list = lower_typed_arg(&call.args[0], "formkey", ctx, declared_vars, &call.name)?;
        let count = lower_typed_arg(&call.args[1], "int", ctx, declared_vars, &call.name)?;
        return Ok(format!("{subject}.AddItem({list}.GetAt(0), {count})"));
    }
    // An idle or navmesh argument is text the game looks up when the line runs. The converter binds text that names a
    // record and flags the rest unbound when it was not converted, so text it left alone names no record.
    if matches!(call.name.to_ascii_lowercase().as_str(), "playidle" | "enablenavmesh" | "disablenavmesh")
        && let [Expr::Ident(name)] = call.args.as_slice()
        && ctx.target.symbol(name).is_none()
        && ctx.target.unbound_form(name).is_none()
    {
        return Ok(format!("; {} {name}: no record has that name or FormID, so the GECK call does nothing", call.name));
    }
    // GECK `Ref.Activate` with no ActionRef activates Ref with Ref's own ActionRef (what last activated it); a quest or
    // result script keeps no activation event of its own, so Fusion:Geck records it.
    if call.name.eq_ignore_ascii_case("activate")
        && call.args.is_empty()
        && let Some(receiver) = &call.receiver
        && (ctx.target.result_script || !matches!(ctx.target.base_class, ScriptTarget::Actor | ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias))
    {
        let subject = lower_expr(receiver, ctx, declared_vars)?;
        return Ok(format!("{subject}.Activate({GECK}.GetActionRef({subject}), true)"));
    }
    // FO4 Papyrus casts and dispels spells only; an enchantment goes through Fusion:Geck, which takes any magic item.
    if matches!(call.name.to_ascii_lowercase().as_str(), "cios" | "castimmediateonself" | "dispel")
        && matches!(call.args.as_slice(), [Expr::Ident(name)] if ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("Enchantment")))
    {
        let subject = match &call.receiver {
            Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
            None => implicit_self(ctx, &call.name)?,
        };
        let item = lower_typed_arg(&call.args[0], "formkey", ctx, declared_vars, &call.name)?;
        return Ok(if call.name.eq_ignore_ascii_case("dispel") {
            format!("{GECK}.Dispel({subject} as Actor, {item})")
        } else {
            format!("{GECK}.CastImmediateOnSelf({subject}, {item})")
        });
    }
    match call.name.to_ascii_lowercase().as_str() {
        "tostring" if call.args.len() == 1 => {
            return lower_expr(&Expr::UnaryOp { op: UnaryOp::ToString, operand: Box::new(call.args[0].clone()) }, ctx, declared_vars);
        }
        "typeof" if matches!(call.args.as_slice(), [Expr::Index { .. }]) => {
            let [Expr::Index { base, key }] = call.args.as_slice() else { unreachable!() };
            let array = lower_expr_as(base, &StaticKind::Array, ctx, declared_vars)?;
            return Ok(format!("{NVSE}.ar_TypeAt({array}, {})", lower_expr(key, ctx, declared_vars)?));
        }
        "call" => return lower_udf_call(call, ctx, declared_vars),
        "menumode" if call.args.len() == 1 && !ctx.target.result_script && let Some(menu) = menu_filter(&call.args[0]) => {
            return Ok(menu_open_state(menu));
        }
        // FO4's Fatigue actor value is Survival tiredness; the FNV pool (knockout at 0, regeneration) is Fusion:Geck's.
        name if fatigue_native(name).is_some()
            && matches!(call.args.first(), Some(Expr::Ident(av)) if av.eq_ignore_ascii_case("fatigue")) =>
        {
            let native = fatigue_native(name).unwrap_or_default();
            let subject = match &call.receiver {
                Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
                None => implicit_self(ctx, &call.name)?,
            };
            return match call.args.get(1) {
                Some(amount) => Ok(format!("{GECK}.{native}({subject} as Actor, {})", lower_typed_arg(amount, "float", ctx, declared_vars, &call.name)?)),
                None => Ok(format!("{GECK}.{native}({subject} as Actor)")),
            };
        }
        name if let Some(Expr::Ident(av)) = call.args.first()
            && let Some((native, sign)) = legacy_actor_value_native(name, av, ctx) =>
        {
            let subject = match &call.receiver {
                Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
                None => implicit_self(ctx, &call.name)?,
            };
            let canonical = if av.eq_ignore_ascii_case("mood") { "Mood" } else { "Responsibility" };
            return match call.args.get(1) {
                Some(amount) => {
                    let amount = lower_typed_arg(amount, "float", ctx, declared_vars, &call.name)?;
                    let amount = if sign.is_empty() { amount } else { format!("{sign}({amount})") };
                    Ok(format!("{GECK}.{native}({subject} as Actor, \"{canonical}\", {amount})"))
                }
                None => Ok(format!("{GECK}.{native}({subject} as Actor, \"{canonical}\")")),
            };
        }
        // `ar_Erase arr[key]` / `ar_Erase arr[low:high]`.
        "ar_erase" if matches!(call.args.as_slice(), [Expr::Index { .. }]) => {
            let [Expr::Index { base, key }] = call.args.as_slice() else { unreachable!() };
            let mut args = vec![base.as_ref().clone()];
            match key.as_ref() {
                Expr::Slice { low, high } => args.extend([low.as_ref().clone(), high.as_ref().clone()]),
                key => args.push(key.clone()),
            }
            return lower_call(&FunctionCall { name: call.name.clone(), receiver: call.receiver.clone(), args }, ctx, declared_vars);
        }
        _ => {}
    }
    // `ar_Map "a"::1 "b"::2`: each pair is two arguments.
    if call.args.iter().any(|arg| matches!(arg, Expr::Pair { .. })) {
        let args = call
            .args
            .iter()
            .flat_map(|arg| match arg {
                Expr::Pair { key, value } => vec![key.as_ref().clone(), value.as_ref().clone()],
                arg => vec![arg.clone()],
            })
            .collect();
        return lower_call(&FunctionCall { name: call.name.clone(), receiver: call.receiver.clone(), args }, ctx, declared_vars);
    }
    if matches!(call.name.to_ascii_lowercase().as_str(), "pms" | "playmagicshadervisuals") && call.args.len() == 1 {
        let mut with_duration = call.clone();
        with_duration.args.push(Expr::Float(-1.0));
        return lower_call(&with_duration, ctx, declared_vars);
    }
    let entry = ctx
        .function_map
        .get_for_arity(&call.name, call.args.len())
        .ok_or_else(|| unmapped_function(ctx, &call.name))?;
    // xNVSE format string + values: the library command takes the finished text from sv_Construct.
    if entry.arg_kinds.last().is_some_and(|kind| kind == "format") && call.args.len() > entry.arg_kinds.len() {
        let mut collapsed = call.clone();
        let values = collapsed.args.split_off(entry.arg_kinds.len() - 1);
        collapsed.args.push(Expr::Call(FunctionCall { name: "sv_Construct".into(), receiver: None, args: values }));
        return lower_call(&collapsed, ctx, declared_vars);
    }
    // A format string without values still carries escapes (%r newline, %q quote, %%): sv_Construct expands them.
    if entry.arg_kinds.last().is_some_and(|kind| kind == "format")
        && call.args.len() == entry.arg_kinds.len()
        && let Some(Expr::String(text)) = call.args.last()
        && text.contains('%')
    {
        let mut expanded = call.clone();
        let format = expanded.args.pop().unwrap();
        expanded.args.push(Expr::Call(FunctionCall { name: "sv_Construct".into(), receiver: None, args: vec![format] }));
        return lower_call(&expanded, ctx, declared_vars);
    }

    if matches!(
        call.name.to_ascii_lowercase().as_str(),
        "kill" | "killactor"
    ) && matches!(call.args.len(), 0 | 2 | 3)
    {
        let receiver = match &call.receiver {
            Some(value) => lower_expr(value, ctx, declared_vars)?,
            None => implicit_self(ctx, &call.name)?,
        };
        return if call.args.is_empty() {
            Ok(format!("({receiver} as Actor).Kill()"))
        } else {
            let killer = lower_typed_arg(
                &call.args[0],
                "object_reference",
                ctx,
                declared_vars,
                &call.name,
            )?;
            let limb = lower_typed_arg(&call.args[1], "int", ctx, declared_vars, &call.name)?;
            Ok(format!(
                "B21_ConversionCreature.KillActorWithLimb({receiver} as Actor, {killer} as Actor, {limb})"
            ))
        };
    }

    let missing = entry.arg_kinds.len().saturating_sub(call.args.len());
    if missing > 0 && missing <= entry.defaults.len() {
        let mut completed = call.clone();
        for (value, kind) in entry.defaults[entry.defaults.len() - missing..].iter().zip(&entry.arg_kinds[call.args.len()..]) {
            completed.args.push(if kind == "float" { Expr::Float(*value) } else { Expr::Int(*value as i64) });
        }
        return lower_call(&completed, ctx, declared_vars);
    }
    // GECK compiled a command's parameters by count and dropped the rest (`SCAOnActor Player`).
    // shortcut: only for parameterless commands, where the map cannot have left a GECK parameter out; others need GECK arities.
    if entry.arg_kinds.is_empty() && !call.args.is_empty() {
        let mut compiled = call.clone();
        compiled.args.clear();
        return lower_call(&compiled, ctx, declared_vars);
    }
    if call.args.len() != entry.arg_kinds.len() {
        if let Some(plugin) = ctx.function_map.extender_stub(&call.name) {
            return Err(FnvScriptError::Stub { plugin: plugin.into(), name: format!("{} with {} argument(s)", call.name, call.args.len()) });
        }
        return Err(FnvScriptError::Unsupported {
            kind: "function arity",
            name: entry.name.clone(),
            reason: format!(
                "expected {} argument(s), got {}",
                entry.arg_kinds.len(),
                call.args.len()
            ),
        });
    }

    let template_uses_self = matches!(&entry.shape, EntryShape::Papyrus { template } | EntryShape::Expansion { template } if template.contains("{self}"));
    let self_value = match &call.receiver {
        // GECK ran a reference function called on a unique actor's base (`Stanley.GetInSameCell`) on its reference.
        Some(receiver) if matches!(&**receiver, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("ActorBase"))) => {
            format!("{}.GetUniqueActor()", lower_expr(receiver, ctx, declared_vars)?)
        }
        // A ref variable that holds base forms (a Form) reaches the reference commands through a cast.
        Some(receiver) if matches!(&**receiver, Expr::Ident(name) if declared_vars.get(&name.to_ascii_lowercase()) == Some(&StaticKind::Record("formkey".into()))) => {
            format!("({} as ObjectReference)", lower_expr(receiver, ctx, declared_vars)?)
        }
        Some(receiver) => lower_expr(receiver, ctx, declared_vars)?,
        None if template_uses_self => implicit_self(ctx, &entry.name)?,
        None => "Self".into(),
    };
    let args = call
        .args
        .iter()
        .zip(&entry.arg_kinds)
        .map(|(expr, expected)| lower_typed_arg(expr, expected, ctx, declared_vars, &entry.name))
        .collect::<Result<Vec<_>, _>>()?;

    match &entry.shape {
        EntryShape::Papyrus { template } | EntryShape::Expansion { template } => {
            let mut rendered = render_health(template.clone(), ctx, &entry.name)?;
            rendered = rendered.replace("{self}", &self_value);
            for (index, arg) in args.iter().enumerate() {
                rendered = rendered.replace(&format!("{{arg{index}}}"), arg);
            }
            if rendered.contains("{arg") {
                return Err(FnvScriptError::Unsupported {
                    kind: "function template",
                    name: entry.name.clone(),
                    reason: "unresolved argument placeholder after rendering".into(),
                });
            }
            Ok(rendered)
        }
        EntryShape::Drop { reason, .. } => Err(FnvScriptError::Drop {
            kind: "function",
            name: entry.name.clone(),
            reason: reason.clone(),
        }),
    }
}

fn lower_typed_arg(
    expr: &Expr,
    expected: &str,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
    function_name: &str,
) -> Result<String, FnvScriptError> {
    if expected == "actor_value" {
        return lower_actor_value(expr, ctx, function_name);
    }
    if expected == "ignored" {
        return Ok(String::new());
    }
    // A converted `.bik` is a `.bk2` under `B21Legacy` (the same path `conv_core::legacy_assets::legacy_video_relative`
    // gives the file the asset pass copies); PlayBink opens it relative to Data\Video.
    if expected == "video"
        && let Expr::String(file) = expr
    {
        let relative = file.replace('\\', "/");
        let relative = relative.trim_start_matches('/');
        let relative = relative.get(..6).filter(|head| head.eq_ignore_ascii_case("video/")).map_or(relative, |_| &relative[6..]);
        return Ok(match relative.len().checked_sub(4).filter(|at| relative.is_char_boundary(*at)) {
            Some(at) if relative[at..].eq_ignore_ascii_case(".bik") => format!("\"B21Legacy/{}.bk2\"", &relative[..at]),
            _ => format!("\"{relative}\""),
        });
    }
    // `PrintC testmix`: a bare word that names no variable or form is the text itself (no SCRO entry backs it).
    if expected == "format"
        && let Expr::Ident(text) = expr
        && !declared_vars.contains_key(&text.to_ascii_lowercase())
        && ctx.target.symbol(text).is_none()
    {
        return Ok(papyrus_string_literal(text));
    }
    let expected = if matches!(expected, "format" | "video") { "string" } else { expected };
    if let Expr::Index { base, key } = expr {
        let want = match expected {
            "int" | "bool" => StaticKind::Int,
            "float" | "var" => StaticKind::Float,
            "string" => StaticKind::String,
            "array" => StaticKind::Array,
            "object_reference" => StaticKind::Record("object_reference".into()),
            _ => StaticKind::Record("formkey".into()),
        };
        return lower_index(base, key, &want, ctx, declared_vars);
    }
    if expected == "var" {
        return lower_expr(expr, ctx, declared_vars);
    }
    if expected == "axis" {
        return match expr {
            // The GECK reads only the first letter: `player.getangle zang` is Z (TFVertibird script 712ED7).
            Expr::Ident(axis) | Expr::String(axis) if matches!(axis.as_bytes().first().map(u8::to_ascii_uppercase), Some(b'X' | b'Y' | b'Z')) => Ok(axis[..1].to_ascii_uppercase()),
            _ => Err(argument_kind_error(function_name, expected, "an expression that is not X, Y or Z")),
        };
    }
    if expected == "misc_stat" {
        // FO4 counters for the same stat (its Pip-Boy names); FNV-only stats have none.
        let fo4 = match expr {
            Expr::String(stat) => match stat.to_ascii_lowercase().as_str() {
                "bobbleheads found" => Some("Bobbleheads Collected"),
                "corpses eaten" => Some("Corpses Eaten"),
                "robots disabled" => Some("Robots Disabled"),
                "sandman kills" => Some("Sandman Kills"),
                "times addicted" => Some("Times Addicted"),
                "locations discovered" => Some("Locations Discovered"),
                "people killed" => Some("People Killed"),
                "creatures killed" => Some("Creatures Killed"),
                "speech successes" => Some("Speech Successes"),
                "computers hacked" => Some("Computers Hacked"),
                "locks picked" => Some("Locks Picked"),
                "pants exploded" => Some("Pants Exploded"),
                _ => None,
            },
            _ => None,
        };
        return fo4.map(|stat| format!("\"{stat}\"")).ok_or_else(|| argument_kind_error(function_name, expected, &format!("'{}', which FO4 does not track", describe_expr(expr))));
    }
    if expected == "anim_group" {
        let Expr::Ident(group) = expr else {
            return Err(argument_kind_error(function_name, expected, "a non-identifier expression"));
        };
        return Ok(format!("\"{group}\""));
    }
    // A GECK keyword or record name FO4 has no form for (a game setting, a challenge, a radio action): its text.
    if expected == "name" {
        return match expr {
            Expr::Ident(text) | Expr::String(text) => Ok(format!("\"{text}\"")),
            Expr::Int(value) => Ok(format!("\"{value}\"")),
            _ => Err(argument_kind_error(function_name, expected, "an expression that is not a name")),
        };
    }
    if expected == "sex" {
        return match expr {
            Expr::Ident(sex) if sex.eq_ignore_ascii_case("male") => Ok("0".into()),
            Expr::Ident(sex) if sex.eq_ignore_ascii_case("female") => Ok("1".into()),
            _ => Err(argument_kind_error(function_name, expected, "an expression that is not Male or Female")),
        };
    }
    // FO4's Actor.SetCriticalStage numbers the stages as GECK names them.
    if expected == "crit_stage" {
        let Expr::Ident(stage) = expr else {
            return Err(argument_kind_error(function_name, expected, "a non-identifier expression"));
        };
        return match stage.to_ascii_lowercase().as_str() {
            "none" => Ok("0".into()),
            "goostart" => Ok("1".into()),
            "gooend" => Ok("2".into()),
            "disintegratestart" => Ok("3".into()),
            "disintegrateend" => Ok("4".into()),
            _ => Err(argument_kind_error(function_name, expected, &format!("'{stage}', which is not a critical stage"))),
        };
    }

    // A unique actor's base passed where a reference is taken (`Say Topic 1 DABoethiaVoice 1`) is its one reference.
    if expected == "object_reference"
        && let Expr::Ident(name) = expr
        && !declared_vars.contains_key(&name.to_ascii_lowercase())
        && ctx.target.symbol(name).is_some_and(|symbol| symbol.papyrus_type.eq_ignore_ascii_case("ActorBase"))
    {
        return Ok(format!("{}.GetUniqueActor()", lower_expr(expr, ctx, declared_vars)?));
    }
    // A raw FormID: GECK reads the digits as hex. The player's base (7) and reference (14) keep their ids in FO4
    // (`set playerclone to Marker.placeatme 7`).
    if matches!(expected, "formkey" | "object_reference") && let Expr::Int(value) = expr {
        match (expected, value) {
            ("formkey", 7) => return Ok("Game.GetForm(0x00000007)".into()),
            (_, 14) => return Ok("Game.GetPlayer()".into()),
            _ => {}
        }
    }
    // A global passed where a number is expected reads as its value (`.GetValue()`, a Float); GECK coerces it to an
    // integer argument, Papyrus needs the cast.
    if matches!(expected, "int" | "float") && matches!(expr, Expr::Ident(name) if ctx.target.symbol(name).is_some_and(is_global)) {
        let value = lower_expr(expr, ctx, declared_vars)?;
        return Ok(if expected == "int" { format!("({value} as Int)") } else { value });
    }
    let actual = infer_static_kind(expr, ctx, declared_vars);
    // GECK truncates a float passed where it takes an integer (`Player.AddItem Caps001 VMS22.MACash`); Papyrus casts.
    if expected == "int" && actual == StaticKind::Float {
        return Ok(format!("({} as Int)", lower_expr(expr, ctx, declared_vars)?));
    }
    // GECK commands return numbers, so a "bool" result passed as a number is its 0/1 (`AuxVarSetFlt "x" (GetSoundTraitNumeric ...)`).
    if matches!(expected, "int" | "float") && actual == StaticKind::Bool {
        let ty = if expected == "int" { "Int" } else { "Float" };
        return Ok(format!("(({}) as {ty})", lower_expr(expr, ctx, declared_vars)?));
    }
    // A number in a variable passed as a form is a FormID to the GECK (`set bLight to Player.AttachLight ...`, which
    // returns 1, then `SetLightTraitNumeric bLight 4 lScale` names form 00000001).
    if matches!(expected, "formkey" | "object_reference") && matches!(actual, StaticKind::Int | StaticKind::Bool) && matches!(expr, Expr::Ident(_)) {
        let form = format!("Game.GetForm({} as Int)", lower_expr(expr, ctx, declared_vars)?);
        return Ok(if expected == "formkey" { form } else { format!("({form} as ObjectReference)") });
    }
    // A ref variable that held forms of several types is a Form; the GECK passed whatever quest it held.
    // So is a command's form result (`GetQuestRunning (GetFormFromMod "x.esm" "63E3")`).
    if expected == "quest" && actual == StaticKind::Record("formkey".into()) && matches!(expr, Expr::Ident(_) | Expr::Call(_)) {
        return Ok(format!("({} as Quest)", lower_expr(expr, ctx, declared_vars)?));
    }
    match &actual {
        StaticKind::Unknown if !ctx.strict => {}
        // A name the script's references table holds but no FO4 form backs: say why, not that its kind is unknown.
        StaticKind::Unknown if matches!(expr, Expr::Ident(name) if unbound_form(ctx, name).is_some()) => {
            let Expr::Ident(name) = expr else { unreachable!() };
            return Err(unbound_form(ctx, name).unwrap_or_else(|| unmapped_function(ctx, name)));
        }
        StaticKind::Unknown => {
            return Err(argument_kind_error(
                function_name,
                expected,
                &format!(
                    "expression '{}' whose kind cannot be proven from the script context",
                    describe_expr(expr)
                ),
            ));
        }
        actual if !kind_is_compatible(expected, actual) => {
            return Err(argument_kind_error(
                function_name,
                expected,
                &format!("a statically known {} value", describe_static_kind(actual)),
            ));
        }
        _ => {}
    }
    // A GLOB passed where the function takes a form is the GlobalVariable itself, not its value.
    if !matches!(expected, "int" | "float" | "bool" | "string")
        && let Expr::Ident(name) = expr
        && !declared_vars.contains_key(&name.to_ascii_lowercase())
        && let Some(symbol) = ctx.target.symbol(name).filter(|symbol| is_global(symbol))
    {
        return Ok(symbol.papyrus_name.clone());
    }
    lower_expr(expr, ctx, declared_vars)
}

/// `{health}` is the Health actor value as `GetAV Health` lowers it, so a script variable named `Health` keeps its name.
fn render_health(template: String, ctx: &FnvScriptContext, function_name: &str) -> Result<String, FnvScriptError> {
    if !template.contains("{health}") {
        return Ok(template);
    }
    Ok(template.replace("{health}", &lower_actor_value(&Expr::Ident("Health".into()), ctx, function_name)?))
}

fn lower_actor_value(
    expr: &Expr,
    ctx: &FnvScriptContext,
    function_name: &str,
) -> Result<String, FnvScriptError> {
    let Expr::Ident(source_name) = expr else {
        return Err(argument_kind_error(
            function_name,
            "actor_value",
            "a non-identifier expression",
        ));
    };
    let mapped = ctx
        .actor_value_map
        .get(&source_name.to_ascii_lowercase())
        .or_else(|| {
            ctx.actor_value_map
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(source_name))
                .map(|(_, mapped)| mapped)
        })
        .ok_or_else(|| FnvScriptError::Translate {
            kind: "actor value",
            name: source_name.clone(),
        })?;
    // A global native that hands out the actor value (FNV/FO3 Karma: `FusionFramework:Karma`) needs no property.
    if let Some(call) = mapped.strip_suffix("()")
        && call.split_once('.').is_some_and(|(script, function)| script.split(':').all(is_papyrus_identifier) && is_papyrus_identifier(function))
    {
        return Ok(mapped.clone());
    }
    // The property a script variable of the same name displaced (`Float Health` beside `GetAV Health`).
    if let Some(symbol) = ctx.target.symbol(source_name)
        && symbol.property_kind != PropertyKind::Intrinsic
        && symbol.papyrus_type.eq_ignore_ascii_case("ActorValue")
        && !symbol.papyrus_name.eq_ignore_ascii_case(mapped)
        && is_papyrus_identifier(&symbol.papyrus_name)
    {
        return Ok(symbol.papyrus_name.clone());
    }
    // A lenient script binds only the actor values it has an FO4 property for; the rest stay comments.
    if ctx.target.lenient_statements && ctx.target.symbol(source_name).is_none() && ctx.target.symbol(mapped).is_none() {
        return Err(FnvScriptError::Translate { kind: "actor value", name: source_name.clone() });
    }
    if !is_papyrus_identifier(mapped) {
        return Err(FnvScriptError::Unsupported {
            kind: "actor value mapping",
            name: source_name.clone(),
            reason: format!("mapped value '{mapped}' is not a Papyrus identifier"),
        });
    }
    Ok(mapped.clone())
}

fn infer_static_kind(
    expr: &Expr,
    ctx: &FnvScriptContext,
    declared_vars: &HashMap<String, StaticKind>,
) -> StaticKind {
    match expr {
        Expr::Int(_) => StaticKind::Int,
        Expr::Float(_) => StaticKind::Float,
        Expr::String(_) => StaticKind::String,
        Expr::Ident(name) => {
            // A GECK variable may be called `Self` (`ref Self`); it lowers to `SelfVar`, as in lower_ident.
            if let Some(kind) = declared_vars.get(&name.to_ascii_lowercase()) {
                return kind.clone();
            }
            if name.eq_ignore_ascii_case("self") || (name.eq_ignore_ascii_case("this") && !IN_UDF.get()) {
                return static_kind_for_target(ctx.target.base_class);
            }
            if let Some(kind) = construct_kind(name) {
                return kind;
            }
            if let Some(symbol) = ctx.target.symbol(name) {
                if symbol.papyrus_name.eq_ignore_ascii_case("self") {
                    return static_kind_for_target(ctx.target.base_class);
                }
                if let Some(record_kind) = symbol.static_record_kind() {
                    return StaticKind::Record(record_kind.to_string());
                }
                return static_kind_for_papyrus_type(&symbol.papyrus_type);
            }
            if ctx.target.udf_class(name).is_some() {
                return StaticKind::String;
            }
            ctx.function_map
                .get_for_arity(name, 0)
                .filter(|entry| entry.arg_kinds.is_empty())
                .map(|entry| static_kind_for_return_kind(&entry.return_kind))
                .unwrap_or(StaticKind::Unknown)
        }
        Expr::Member { name, .. } if construct_kind(name).is_some() => construct_kind(name).unwrap_or(StaticKind::Unknown),
        // `ref.IsReference`: lower_expr calls a map entry without arguments, so it has the entry's return kind.
        Expr::Member { receiver, name } if !names_declared_member(receiver, name, ctx)
            && let Some(entry) = ctx.function_map.get_for_arity(name, 0).filter(|entry| entry.arg_kinds.is_empty()) =>
        {
            static_kind_for_return_kind(&entry.return_kind)
        }
        Expr::Member { receiver, name } if by_name_variable(receiver, name, ctx) => StaticKind::Float,
        Expr::Member { receiver, name } => match receiver.as_ref() {
            Expr::Ident(receiver) => ctx
                .target
                .symbol(receiver)
                .and_then(|symbol| symbol.member_type(name))
                .map_or(StaticKind::Unknown, static_kind_for_value_type),
            _ => StaticKind::Unknown,
        },
        Expr::BinOp { op, lhs, rhs } => match op {
            BinOp::Pow => StaticKind::Float,
            BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr => StaticKind::Int,
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => StaticKind::Bool,
            BinOp::Add => match (
                numeric_kind(infer_static_kind(lhs, ctx, declared_vars)),
                numeric_kind(infer_static_kind(rhs, ctx, declared_vars)),
            ) {
                (StaticKind::String, _) | (_, StaticKind::String) => StaticKind::String,
                (StaticKind::Float, StaticKind::Int | StaticKind::Float)
                | (StaticKind::Int, StaticKind::Float) => StaticKind::Float,
                (StaticKind::Int, StaticKind::Int) => StaticKind::Int,
                _ => StaticKind::Unknown,
            },
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => match (
                numeric_kind(infer_static_kind(lhs, ctx, declared_vars)),
                numeric_kind(infer_static_kind(rhs, ctx, declared_vars)),
            ) {
                (StaticKind::Float, StaticKind::Int | StaticKind::Float)
                | (StaticKind::Int, StaticKind::Float) => StaticKind::Float,
                (StaticKind::Int, StaticKind::Int) => StaticKind::Int,
                _ => StaticKind::Unknown,
            },
        },
        Expr::ArrayLit(_) | Expr::MapLit(_) => StaticKind::Array,
        Expr::Index { .. } | Expr::Slice { .. } | Expr::Pair { .. } | Expr::Lambda(_) | Expr::ArrowLambda { .. } | Expr::Assign { .. } => StaticKind::Unknown,
        Expr::Call(call) if call.name.eq_ignore_ascii_case("ToString") => StaticKind::String,
        Expr::Call(call) if construct_kind(&call.name).is_some() => construct_kind(&call.name).unwrap_or(StaticKind::Unknown),
        Expr::UnaryOp { op, operand } => match op {
            UnaryOp::ToString => StaticKind::String,
            UnaryOp::Not => StaticKind::Bool,
            UnaryOp::Neg => match infer_static_kind(operand, ctx, declared_vars) {
                StaticKind::Int => StaticKind::Int,
                StaticKind::Float => StaticKind::Float,
                _ => StaticKind::Unknown,
            },
        },
        Expr::Call(call) => ctx
            .function_map
            .get_for_arity(&call.name, call.args.len())
            .map(|entry| static_kind_for_return_kind(&entry.return_kind))
            .unwrap_or(StaticKind::Unknown),
    }
}

fn static_kind_for_target(target: ScriptTarget) -> StaticKind {
    match target {
        ScriptTarget::Quest => StaticKind::Record("quest".into()),
        ScriptTarget::Actor => StaticKind::Record("actor".into()),
        ScriptTarget::ObjectReference | ScriptTarget::ReferenceAlias => {
            StaticKind::Record("object_reference".into())
        }
        ScriptTarget::MagicEffect => StaticKind::Record("actor".into()),
        ScriptTarget::Other => StaticKind::Unknown,
    }
}

fn static_kind_for_papyrus_type(papyrus_type: &str) -> StaticKind {
    let normalized = papyrus_type.to_ascii_lowercase();
    let record_kind = match normalized.as_str() {
        "actor" => Some("actor"),
        "faction" => Some("faction"),
        "form" => Some("formkey"),
        "spell" | "explosion" | "magiceffect" | "actorbase" | "weapon" | "armor" | "ammo"
        | "potion" | "miscobject" | "globalvariable" | "effectshader" | "imagespacemodifier"
        | "idle" | "formlist" | "sound" | "combatstyle" | "book" | "key" | "light" | "race" | "activator" | "container"
        | "door" | "static" | "flora" | "furniture" | "leveleditem" | "leveledactor" | "weather" | "cell" | "worldspace"
        | "holotape" | "musictype" | "voicetype" | "encounterzone" | "terminal" | "class" | "keyword" | "enchantment" => Some("formkey"),
        "message" => Some("message"),
        "objectreference" | "referencealias" => Some("object_reference"),
        "package" => Some("package"),
        "perk" => Some("perk"),
        "quest" => Some("quest"),
        "topic" => Some("topic"),
        _ if normalized.ends_with("questscript") => Some("quest"),
        _ => None,
    };
    record_kind
        .map(|kind| StaticKind::Record(kind.into()))
        .unwrap_or(StaticKind::Unknown)
}

fn static_kind_for_value_type(papyrus_type: &str) -> StaticKind {
    match papyrus_type.to_ascii_lowercase().as_str() {
        "array" => StaticKind::Array,
        "int" => StaticKind::Int,
        "float" => StaticKind::Float,
        "string" => StaticKind::String,
        "bool" => StaticKind::Bool,
        _ => static_kind_for_papyrus_type(papyrus_type),
    }
}

/// GECK assignment converts: a `short` truncates whatever it is given and a `ref` set to 0 is cleared.
/// Papyrus needs the cast (or `None`) spelled out.
fn coerce_assignment(target: &StaticKind, expr: &Expr, value: String, ctx: &FnvScriptContext, declared_vars: &HashMap<String, StaticKind>) -> String {
    match target {
        StaticKind::Int if infer_static_kind(expr, ctx, declared_vars) != StaticKind::Int => format!("({value}) as Int"),
        StaticKind::Record(_) if matches!(expr, Expr::Int(0)) => "None".into(),
        // A base form into another script's `ref` member (its owner cannot know a sibling script sets it to one).
        StaticKind::Record(kind) if kind == "object_reference" && infer_static_kind(expr, ctx, declared_vars) == StaticKind::Record("formkey".into()) => {
            format!("({value} as ObjectReference)")
        }
        _ => value,
    }
}

fn static_kind_for_return_kind(return_kind: &str) -> StaticKind {
    match return_kind.trim().to_ascii_lowercase().as_str() {
        "int" => StaticKind::Int,
        "float" => StaticKind::Float,
        "string" => StaticKind::String,
        "bool" => StaticKind::Bool,
        "array" => StaticKind::Array,
        "actor" | "faction" | "formkey" | "message" | "object" | "object_reference" | "package"
        | "perk" | "quest" | "reputation" | "topic" => {
            StaticKind::Record(return_kind.trim().to_ascii_lowercase())
        }
        _ => StaticKind::Unknown,
    }
}

fn kind_is_compatible(expected: &str, actual: &StaticKind) -> bool {
    match (expected, actual) {
        ("int" | "array", StaticKind::Int | StaticKind::Array)
        | ("float", StaticKind::Float | StaticKind::Int)
        | ("string", StaticKind::String)
        | ("bool", StaticKind::Bool | StaticKind::Int) => true,
        ("object", StaticKind::Record(actual)) => matches!(
            actual.as_str(),
            "actor" | "formkey" | "object" | "object_reference"
        ),
        ("object_reference", StaticKind::Record(actual)) => {
            matches!(actual.as_str(), "actor" | "object" | "object_reference")
        }
        ("formkey", StaticKind::Record(_)) => true,
        ("reputation", StaticKind::Record(actual)) => {
            matches!(actual.as_str(), "faction" | "reputation")
        }
        (expected, StaticKind::Record(actual)) => expected == actual,
        _ => false,
    }
}

fn describe_static_kind(kind: &StaticKind) -> &str {
    match kind {
        StaticKind::Int => "int",
        StaticKind::Float => "float",
        StaticKind::String => "string",
        StaticKind::Bool => "bool",
        StaticKind::Record(kind) => kind,
        StaticKind::Array => "array",
        StaticKind::Unknown => "unknown",
    }
}

fn argument_kind_error(function_name: &str, expected: &str, actual: &str) -> FnvScriptError {
    FnvScriptError::Unsupported {
        kind: "function argument",
        name: function_name.into(),
        reason: format!("expected {expected}, got {actual}"),
    }
}

const PAPYRUS_KEYWORDS: [&str; 46] = [
    "as", "auto", "autoreadonly", "betaonly", "bool", "const", "customevent", "debugonly", "else", "elseif", "endevent",
    "endfunction", "endgroup", "endif", "endproperty", "endstate", "endstruct", "endwhile", "event", "extends", "false",
    "float", "function", "global", "group", "if", "import", "int", "is", "length", "native", "new", "none", "parent",
    "property", "return", "scriptname", "self", "state", "string", "struct", "true", "var", "while", "hidden", "conditional",
];

/// A GECK variable may be named like a Papyrus keyword (`state`, `self`); the property takes a `Var` suffix.
pub fn papyrus_variable_name(name: &str) -> String {
    if PAPYRUS_KEYWORDS.contains(&name.to_ascii_lowercase().as_str()) {
        format!("{name}Var")
    } else {
        name.to_string()
    }
}

fn is_papyrus_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(first) if first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn describe_expr(expr: &Expr) -> String {
    match expr {
        Expr::Int(value) => value.to_string(),
        Expr::Float(value) => value.to_string(),
        Expr::String(value) => format!("\"{value}\""),
        Expr::Ident(name) => name.clone(),
        Expr::Member { name, .. } => format!("<member>.{name}"),
        Expr::BinOp { .. } => "<binary expression>".into(),
        Expr::UnaryOp { .. } => "<unary expression>".into(),
        Expr::Call(call) => format!("{}(...)", call.name),
        Expr::Index { .. } => "<array element>".into(),
        Expr::Slice { .. } => "<slice>".into(),
        Expr::Pair { .. } => "<pair>".into(),
        Expr::ArrayLit(_) => "<array literal>".into(),
        Expr::MapLit(_) => "<map literal>".into(),
        Expr::Lambda(_) | Expr::ArrowLambda { .. } => "<lambda>".into(),
        Expr::Assign { .. } => "<assignment>".into(),
    }
}

/// A call no map entry covers: a per-statement stub for a script-extender command, else a translation error.
fn unmapped_function(ctx: &FnvScriptContext, name: &str) -> FnvScriptError {
    match ctx.function_map.extender_stub(name) {
        Some(plugin) => FnvScriptError::Stub { plugin: plugin.into(), name: name.into() },
        None => FnvScriptError::Translate { kind: "function", name: name.into() },
    }
}
