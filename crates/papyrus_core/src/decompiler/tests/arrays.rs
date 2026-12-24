use super::*;
use crate::profile::Game;

fn rebuilt(source: &str, options: &DecompileOptions) -> (String, Vec<u8>) {
    let compile = |source: &str, game| {
        let compiled = crate::compiler::compile_source(source, &[], game, None);
        assert!(compiled.ok, "{:?}\n{source}", compiled.diagnostics);
        compiled.pex_bytes.unwrap()
    };
    let original = parse_pex_bytes(&compile(source, Game::Starfield)).unwrap();
    let text = crate::emitter::emit_script(&decompile(&original, options).unwrap());
    let pex = compile(&text, Game::Fo4);
    (text, pex)
}

#[test]
fn array_methods_survive_the_port() {
    let source = "Scriptname Arrays
Struct Row
Int Key
String Text
EndStruct
Row[] Property Rows Auto
Int[] Property Values Auto
Int Function Edit(Int value)
Values.Add(value)
Values.Insert(value, 0)
Values.Remove(1)
Values.RemoveLast()
Int at = Values.Find(value)
at += Values.RFind(value)
at += Rows.FindStruct(\"Key\", value)
Values.Clear()
Return at
EndFunction
Row[] Function Matching(Int value)
Return Rows.GetAllMatchingStructs(\"Key\", value)
EndFunction
";
    let options = DecompileOptions { fo4_api_compat: true, ..DecompileOptions::default() };
    let (text, _) = rebuilt(source, &options);
    for wanted in [
        "Values.Add(value, 1)",
        "Values.Insert(value, 0)",
        "Values.Remove(1, 1)",
        "Values.RemoveLast()",
        "Values.Find(value, 0)",
        "Values.RFind(value, -1)",
        "Rows.FindStruct(\"Key\", value, 0)",
        "Values.Clear()",
        "new Row[0]",
        ">= 0",
    ] {
        assert!(text.contains(wanted), "{wanted} missing in\n{text}");
    }
    assert!(!text.contains("ARRAY_"), "{text}");

    // The Starfield pair only sets the Fusion natives.
    let options = DecompileOptions { fusion_fo76: Some(Default::default()), ..DecompileOptions::default() };
    let (text, _) = rebuilt(source, &options);
    assert!(text.contains("new Row[0]") && !text.contains("GetAllMatchingStructs"), "{text}");
}

#[test]
fn property_write_keeps_the_object_it_writes_to() {
    let source = "Scriptname Writes
Writes Property Other Auto
Bool Property Ready Auto
Writes Function Get()
Return Other
EndFunction
Function Mark()
(Get() as Writes).Ready = True
EndFunction
";
    let (text, _) = rebuilt(source, &DecompileOptions::default());
    let write = text.lines().find(|line| line.contains(".Ready = ")).unwrap_or_else(|| panic!("{text}"));
    let object = write.trim().split(".Ready").next().unwrap();
    assert!(text.contains(&format!("{object} = ")), "{object} is never set in\n{text}");
}
