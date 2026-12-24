use fnv_script_native::error::FnvScriptError;
use fnv_script_native::parser::parse_script;

#[test]
fn stray_top_level_terminator_returns_bounded_parse_error() {
    let error = parse_script("End\n").unwrap_err();

    assert!(matches!(error, FnvScriptError::Parse { .. }));
    assert!(error.to_string().contains("no forward progress"));
}

#[test]
fn a_branch_after_else_is_unreachable_and_leaves_the_else_body_alone() {
    let script = parse_script("scn T\nbegin OnInit\nif a\nFirst\nelse\nSecond\nelseif b\nDead\nelse\nDeadToo\nendif\nend\n").unwrap();
    let fnv_script_native::ast::Stmt::If { elif_branches, else_branch, .. } = &script.blocks[0].statements[0] else { panic!("expected an if") };
    assert!(elif_branches.is_empty());
    let [fnv_script_native::ast::Stmt::Call(call)] = else_branch.as_slice() else { panic!("{else_branch:?}") };
    assert_eq!(call.name, "Second");
}

#[test]
fn tes4_block_commas_stray_backticks_and_a_variable_named_eval_parse() {
    use fnv_script_native::ast::{Expr, Stmt};
    let script = parse_script("scn T\nshort Eval\nBegin OnAlarm 3, player\nif Eval == 0\nset Eval to 1\nendif`\nend\n").unwrap();
    assert_eq!(script.blocks[0].args.len(), 2);
    let [Stmt::If { cond: Expr::BinOp { lhs, .. }, .. }] = script.blocks[0].statements.as_slice() else { panic!("{:?}", script.blocks[0].statements) };
    assert!(matches!(lhs.as_ref(), Expr::Ident(name) if name == "Eval"));
}

fn nvse_block(body: &str) -> Vec<fnv_script_native::ast::Stmt> {
    let src = format!("scn T\narray_var a\narray_var e\nstring_var s\nint i\nBegin GameMode\n{body}\nEnd\n");
    let script = parse_script(&src).unwrap();
    assert_eq!(script.variables[0].ty, fnv_script_native::ast::VarType::ArrayVar);
    script.blocks.into_iter().next().unwrap().statements
}

#[test]
fn parse_nvse_let_subscripts_and_compound_assignment() {
    use fnv_script_native::ast::{BinOp, Expr, LValue, Stmt};
    let stmts = nvse_block("let a[\"k\"] := 5\nlet i += a[0]\nlet i := a->hp\nlet i := 2 ^ 3");
    assert!(matches!(&stmts[0], Stmt::Set { target: LValue::Index { key: Expr::String(k), .. }, value: Expr::Int(5) } if k == "k"));
    assert!(matches!(&stmts[1], Stmt::Set { target: LValue::Var(_), value: Expr::BinOp { op: BinOp::Add, rhs, .. } } if matches!(rhs.as_ref(), Expr::Index { .. })));
    assert!(matches!(&stmts[2], Stmt::Set { value: Expr::Index { key, .. }, .. } if matches!(key.as_ref(), Expr::String(k) if k == "hp")));
    assert!(matches!(&stmts[3], Stmt::Set { value: Expr::BinOp { op: BinOp::Pow, .. }, .. }));
}

#[test]
fn parse_nvse_literals_pairs_slices_and_tostring() {
    use fnv_script_native::ast::{Expr, Stmt, UnaryOp};
    let stmts = nvse_block("let a := [1, 2]\nlet a := {\"x\"::1}\nar_Erase a[1:2]\nlet s := \"n \" + $i\nlet i := ar_Size a");
    assert!(matches!(&stmts[0], Stmt::Set { value: Expr::ArrayLit(items), .. } if items.len() == 2));
    assert!(matches!(&stmts[1], Stmt::Set { value: Expr::MapLit(items), .. } if matches!(items[0], Expr::Pair { .. })));
    assert!(matches!(&stmts[2], Stmt::Call(call) if matches!(&call.args[0], Expr::Index { key, .. } if matches!(key.as_ref(), Expr::Slice { .. }))));
    assert!(matches!(&stmts[3], Stmt::Set { value: Expr::BinOp { rhs, .. }, .. } if matches!(rhs.as_ref(), Expr::UnaryOp { op: UnaryOp::ToString, .. })));
    assert!(matches!(&stmts[4], Stmt::Set { value: Expr::Call(call), .. } if call.name == "ar_Size" && call.args.len() == 1));
}

#[test]
fn parse_nvse_loops_eval_and_udf_blocks() {
    use fnv_script_native::ast::{Expr, Stmt};
    let stmts = nvse_block(
        "while i < 3\n  let i += 1\n  if i == 2\n    continue\n  endif\n  break\nloop\nforeach e <- a\n  PrintToConsole \"%g\" i\nloop\nif eval (i > 1)\n  let i := 0\nendif\nint j := ar_Size a",
    );
    assert!(matches!(&stmts[0], Stmt::While { body, .. } if body.len() == 3 && matches!(body[2], Stmt::Break)));
    assert!(matches!(&stmts[1], Stmt::ForEach { var, iterable: Expr::Ident(a), .. } if var == "e" && a == "a"));
    assert!(matches!(&stmts[2], Stmt::If { .. }));
    assert!(matches!(&stmts[3], Stmt::Set { value: Expr::Call(_), .. }));

    let udf = parse_script("scn U\nint x\nBegin Function {x}\nSetFunctionValue x\nEnd\n").unwrap();
    assert_eq!(udf.blocks[0].event, "Function");
    assert!(matches!(&udf.blocks[0].args[0], Expr::MapLit(params) if params == &[Expr::Ident("x".into())]));
    let call = parse_script("scn C\nint i\nBegin GameMode\nlet i := call U 1\nEnd\n").unwrap();
    assert!(matches!(&call.blocks[0].statements[0], Stmt::Set { value: Expr::Call(call), .. } if call.name == "call" && call.args.len() == 2));
}

#[test]
fn geck_lenient_lines_parse() {
    let script = parse_script("scn T\n------------\nshort MS03a 0\nSHORT x //note\nint 1stFloorDetect\n=====\nBegin GameMode\nset Other.1stFloorAlarm to 1\nend\n").unwrap();
    assert_eq!(script.variables.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["MS03a", "x", "v1stFloorDetect"]);
    assert_eq!(script.blocks.len(), 1);
}

#[test]
fn geck_tolerated_source_lines_parse() {
    use fnv_script_native::ast::{BinOp, Expr, Stmt};
    let script = parse_script(
        "scn T\n:Ref ID: SynthRef\nshort AlreadyPlayed\t\tx=a note on the declaration\nshort rank\nshort n\nbegin onLoad\n\
         if rank == 0\n\tsetDestroyed 1\nelse if rank == 1\n\tsetDestroyed 0\nendif\n.activate player\n\
         :----------\nset rank to (player.addperk SynthChallengePerk)\nset n to (Other.n -1)\n\
         if ( MenuMode 1009 != 1 )\n\tgetfurnituremarkerid == 26\n\tShowMessage SynthUnlockMSG:\nendif\nend\n",
    )
    .unwrap();
    assert_eq!(script.variables.len(), 3);
    let stmts = &script.blocks[0].statements;
    assert!(matches!(&stmts[0], Stmt::If { elif_branches, else_branch, .. } if elif_branches.is_empty() && else_branch.len() == 1));
    assert!(matches!(&stmts[1], Stmt::Call(call) if call.name == "activate" && call.receiver.is_none() && call.args.len() == 1));
    assert!(matches!(&stmts[2], Stmt::Set { value: Expr::Call(call), .. } if call.name == "addperk" && call.receiver.is_some() && call.args.len() == 1));
    assert!(matches!(&stmts[3], Stmt::Set { value: Expr::BinOp { op: BinOp::Sub, rhs, .. }, .. } if matches!(rhs.as_ref(), Expr::Int(1))));
    let Stmt::If { cond, then_branch, .. } = &stmts[4] else { panic!("{:?}", stmts[4]) };
    assert!(matches!(cond, Expr::BinOp { lhs, .. } if matches!(lhs.as_ref(), Expr::Call(call) if call.name == "MenuMode" && call.args == [Expr::Int(1009)])));
    assert!(matches!(&then_branch[0], Stmt::Call(call) if call.name == "getfurnituremarkerid" && call.args.is_empty()));
    assert!(matches!(&then_branch[1], Stmt::Call(call) if call.name == "ShowMessage" && call.args.len() == 1));
}

/// The GECK compiles `( t < 75 waveA == 0 )` to the postfix `t 75 waveA < 0 ==`.
#[test]
fn a_missing_operator_in_parentheses_reads_as_geck_postfix() {
    use fnv_script_native::ast::{BinOp, Expr, Stmt};
    let script = parse_script("scn T\nfloat t\nshort waveA\nbegin GameMode\nIF ( t < 75 waveA == 0 )\nset waveA to 1\nENDIF\nend\n").unwrap();
    let Stmt::If { cond, .. } = &script.blocks[0].statements[0] else { panic!() };
    let Expr::BinOp { op: BinOp::Eq, lhs, rhs } = cond else { panic!("{cond:?}") };
    assert!(matches!(**rhs, Expr::Int(0)), "{cond:?}");
    assert!(matches!(&**lhs, Expr::BinOp { op: BinOp::Lt, lhs, rhs } if matches!(**lhs, Expr::Int(75)) && matches!(&**rhs, Expr::Ident(name) if name == "waveA")), "{cond:?}");
}

#[test]
fn dangling_branches_after_endif_continue_the_block_chain() {
    use fnv_script_native::ast::Stmt;
    let fire = "scn SynthFireTriggerScript\nref rFollowerToFire\nBEGIN OnActivate\n\tset rFollowerToFire to GetActionREF\n\tif (rFollowerToFire.GetIsReference SynthChalkREF)\n\t\tset SynthChalkREF.Waiting to 0;\n\telseif (rFollowerToFire.GetIsReference SynthCloudREF)\n\t\tset SynthCloudREF.Waiting to 0;\n\tendif\n\n\telseif (rFollowerToFire.GetIsReference SynthWatcherREF)\n\t\tset SynthWatcherREF.Waiting to 0;\n\tendif\n\trFollowerToFire.ResetAI\nEND\n";
    let stmts = &parse_script(fire).unwrap().blocks[0].statements;
    assert_eq!(stmts.len(), 3, "{stmts:?}");
    assert!(matches!(&stmts[1], Stmt::If { elif_branches, else_branch, .. } if elif_branches.len() == 2 && else_branch.is_empty()), "{stmts:?}");
    let vance = "scn SynthSpeakerScript\nshort SynthSpeechProg\nbegin GameMode\n\telseif ( SynthSpeechProg == 2 )\n\t\tSay SynthSpeech 1\n\telseif ( SynthSpeechProg == 3 )\n\t\tSay SynthSpeech 1\n\tendif\nend\n";
    let stmts = &parse_script(vance).unwrap().blocks[0].statements;
    assert!(matches!(stmts.as_slice(), [Stmt::If { elif_branches, .. }] if elif_branches.len() == 1), "{stmts:?}");
    let empty_else = "scn SynthPanelScript\nshort activationState\nBEGIN GAMEMODE\n\tIF activationState == 0\n\t\tset activationState to 1\n\tENDIF\n\n\tELSE\n\t\t;Do Nothing\n\n\tENDIF\nEND\n";
    let stmts = &parse_script(empty_else).unwrap().blocks[0].statements;
    assert!(matches!(stmts.as_slice(), [Stmt::If { elif_branches, else_branch, .. }] if elif_branches.is_empty() && else_branch.is_empty()), "{stmts:?}");
}

#[test]
fn geck_ignored_characters_parse_as_compiled() {
    let info = parse_script("\u{7f};Use code in Quest Stage\r\nSetStage SynthQuest 40\r\n").unwrap();
    assert_eq!(info.blocks[0].statements.len(), 1);
    let stage = parse_script("RemoveImageSpaceModifier SynthWhiteISFX;\nApplyImageSpaceModifier SynthFadeISFX *\n").unwrap();
    let fnv_script_native::ast::Stmt::Call(call) = &stage.blocks[0].statements[1] else { panic!("{:?}", stage.blocks[0].statements) };
    assert_eq!(call.args.len(), 1, "{call:?}");
    let red = parse_script("scn SynthBannerScript\nshort followingPlayer\nshort DoOnce\n!!!!!!!!!!!!!!!!!!!!!!!!\n\nBegin GameMode\n\tset DoOnce to 1\nEnd\n").unwrap();
    assert_eq!((red.variables.len(), red.blocks.len()), (2, 1));
}

#[test]
fn mod_script_expression_forms_parse() {
    use fnv_script_native::ast::{BinOp, Expr, Stmt};
    let src = "scn T\nshort i\nfloat f\nstring_var s\nBegin GameMode\nset i to GetRandomPercent * (10-3+1)\nlet i := i & (1 << 2)\nset f to 7 * fsin f\nif WeaponHasFlag 4 i\nendif\nPrintToConsole $s\nif i && && f\nendif\nif i == 1, f == 1\nendif\nset i to + 1\nset f to rand -.3, .3\nMarker.enable'\nEnd\n";
    let stmts = &parse_script(src).unwrap().blocks[0].statements;
    assert_eq!(stmts.len(), 10, "{stmts:?}");
    assert!(matches!(&stmts[0], Stmt::Set { value: Expr::BinOp { op: BinOp::Mul, rhs, .. }, .. }
        if matches!(rhs.as_ref(), Expr::BinOp { op: BinOp::Add, lhs, .. } if matches!(lhs.as_ref(), Expr::BinOp { op: BinOp::Sub, .. }))), "{:?}", stmts[0]);
    assert!(matches!(&stmts[1], Stmt::Set { value: Expr::BinOp { op: BinOp::BitAnd, rhs, .. }, .. } if matches!(rhs.as_ref(), Expr::BinOp { op: BinOp::Shl, .. })), "{:?}", stmts[1]);
    assert!(matches!(&stmts[2], Stmt::Set { value: Expr::BinOp { rhs, .. }, .. } if matches!(rhs.as_ref(), Expr::Call(c) if c.args.len() == 1)), "{:?}", stmts[2]);
    assert!(matches!(&stmts[3], Stmt::If { cond: Expr::Call(c), .. } if c.args.len() == 2), "{:?}", stmts[3]);
    assert!(matches!(&stmts[6], Stmt::If { cond: Expr::BinOp { op: BinOp::Eq, lhs, .. }, .. } if matches!(lhs.as_ref(), Expr::Ident(n) if n == "f")), "{:?}", stmts[6]);
    assert!(matches!(&stmts[8], Stmt::Set { value: Expr::Call(c), .. } if c.args.len() == 2), "{:?}", stmts[8]);
    assert!(matches!(&stmts[9], Stmt::Call(c) if c.args.is_empty()), "{:?}", stmts[9]);
}

fn grouped(expr: &fnv_script_native::ast::Expr) -> String {
    use fnv_script_native::ast::{BinOp, Expr};
    match expr {
        Expr::BinOp { op, lhs, rhs } => {
            let op = match op {
                BinOp::And => "&&", BinOp::Or => "||", BinOp::Eq => "==", BinOp::Ne => "!=", BinOp::Lt => "<", BinOp::Le => "<=",
                BinOp::Gt => ">", BinOp::Ge => ">=", BinOp::Add => "+", BinOp::Sub => "-", BinOp::Mul => "*", BinOp::Div => "/",
                BinOp::Mod => "%", BinOp::Pow => "^", BinOp::BitAnd => "&", BinOp::BitOr => "|", BinOp::Shl => "<<", BinOp::Shr => ">>",
            };
            format!("({} {op} {})", grouped(lhs), grouped(rhs))
        }
        Expr::UnaryOp { operand, .. } => format!("-{}", grouped(operand)),
        Expr::Ident(name) => name.clone(),
        Expr::Int(value) => value.to_string(),
        Expr::Member { receiver, name } => format!("{}.{name}", grouped(receiver)),
        Expr::Call(call) => {
            let receiver = call.receiver.as_deref().map(|r| format!("{}.", grouped(r))).unwrap_or_default();
            let args: Vec<String> = call.args.iter().map(grouped).collect();
            format!("[{receiver}{} {}]", call.name, args.join(" "))
        }
        other => format!("{other:?}"),
    }
}

fn first_value(event: &str, line: &str) -> String {
    use fnv_script_native::ast::Stmt;
    let endif = if line.starts_with("if") { "endif\n" } else { "" };
    let script = parse_script(&format!("scn T\nint x\nbegin {event}\n{line}\n{endif}end\n")).unwrap();
    match &script.blocks[0].statements[0] {
        Stmt::If { cond, .. } => grouped(cond),
        Stmt::Set { value, .. } => grouped(value),
        other => panic!("{other:?}"),
    }
}

/// Geck.exe's operator table puts `||` tighter than `&&`: `&&` 1, `||` 2, comparisons 3, `+ -` 4, `* / %` 5.
#[test]
fn geck_binds_or_tighter_than_and() {
    // `elseif ((GetAnimAction < 2) || (GetAnimAction > 6)) && (Cloaked == 0)`.
    assert_eq!(first_value("GameMode", "if GetAnimAction < 2 || GetAnimAction > 6 && Cloaked == 0"),
        "(((GetAnimAction < 2) || (GetAnimAction > 6)) && (Cloaked == 0))");
    assert_eq!(first_value("GameMode", "if SynthPatrol.GuardState == 12 || SynthPatrol.GuardState == 13 && GetDead == 0"),
        "(((SynthPatrol.GuardState == 12) || (SynthPatrol.GuardState == 13)) && (GetDead == 0))");
    assert_eq!(first_value("GameMode", "if getobjectivecompleted synthobjectives 90 || getobjectivecompleted synthobjectives 95 && synthhub.ibuyslaves != 3"),
        "(([getobjectivecompleted synthobjectives 90] || [getobjectivecompleted synthobjectives 95]) && (synthhub.ibuyslaves != 3))");
    assert_eq!(first_value("GameMode", "if GetStage SynthQuestB == 0 && GetObjectiveDisplayed Q 60 == 1 || GetObjectiveDisplayed Q 70 == 1 && DoOnce == 0"),
        "((([GetStage SynthQuestB] == 0) && (([GetObjectiveDisplayed Q 60] == 1) || ([GetObjectiveDisplayed Q 70] == 1))) && (DoOnce == 0))");
}

#[test]
fn geck_precedence_levels() {
    assert_eq!(first_value("GameMode", "if a && b || c"), "(a && (b || c))");
    assert_eq!(first_value("GameMode", "if a || b == c"), "(a || (b == c))");
    assert_eq!(first_value("GameMode", "if a == b < c"), "((a == b) < c)");
    assert_eq!(first_value("GameMode", "if a < b + c"), "(a < (b + c))");
    assert_eq!(first_value("GameMode", "set x to a - b * c % d"), "(a - ((b * c) % d))");
    assert_eq!(first_value("GameMode", "set x to a - b - c"), "((a - b) - c)");
    assert_eq!(first_value("GameMode", "set x to -a * b"), "(-a * b)");
}

/// xNVSE's `s_operators` (ScriptUtils.cpp): `||` 5, `&&` 7, `== !=` 13, `< > <= >=` 15, `|` 16, `&` 17, `<< >>` 18,
/// `+ -` 19, `* / %` 21, `^` 23, all left-associative.
#[test]
fn nvse_expressions_use_xnvse_precedence() {
    assert_eq!(first_value("GameMode", "let x := a || b && c"), "(a || (b && c))");
    assert_eq!(first_value("GameMode", "let x := a == b < c"), "(a == (b < c))");
    assert_eq!(first_value("GameMode", "let x := a == b | c"), "(a == (b | c))");
    assert_eq!(first_value("GameMode", "let x := a | b & c"), "(a | (b & c))");
    assert_eq!(first_value("GameMode", "let x := a & b << c"), "(a & (b << c))");
    assert_eq!(first_value("GameMode", "let x := a << b + c"), "(a << (b + c))");
    assert_eq!(first_value("GameMode", "let x := a + b * c"), "(a + (b * c))");
    assert_eq!(first_value("GameMode", "let x := a * b ^ c"), "(a * (b ^ c))");
    assert_eq!(first_value("GameMode", "let x := a ^ b ^ c"), "((a ^ b) ^ c)");
    // `if eval`, `x = ...` and a `_` compiler-override block compile with xNVSE's parser; a plain `if` does not.
    assert_eq!(first_value("GameMode", "if eval a || b && c"), "(a || (b && c))");
    assert_eq!(first_value("GameMode", "x = a || b && c"), "(a || (b && c))");
    assert_eq!(first_value("_GameMode", "if a || b && c"), "(a || (b && c))");
    assert_eq!(first_value("GameMode", "if a || b && c"), "((a || b) && c)");
}
