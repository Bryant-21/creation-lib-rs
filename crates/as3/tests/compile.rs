//! AS3 source text through to an ABC block.
//!
//! The byte-exact lock here is authoritative for a single class: its scope
//! depths and script-initialiser shape match what `WeaponCND.swf` (a
//! HUDFramework widget the engine loads) declares for its `MovieClip` subclass.
//! `swf_native::class_abc` reaches the same bytes by compiling generated AS3, as the swf crate's
//! `as3_equivalence` test asserts.

use as3_native::{Stage, compile_source};

const DYNAMIC_MAIN: &str = r#"
package {
    import flash.display.MovieClip;
    public dynamic class Main extends MovieClip {
        public function Main() { }
    }
}
"#;

/// Full byte lock. The scope depths and the script-initialiser shape here are not invented: `WeaponCND.swf`'s
/// own `Main`, a `MovieClip` subclass the engine loads, declares `iinit` at scope 10..11, `cinit` at 9, and a
/// 39-byte script initialiser running at scope 1..9. All four match below.
#[rustfmt::skip]
const EXPECTED_DYNAMIC_MAIN: &[u8] = &[
    0x10, 0x00, 0x2E, 0x00, // minor 16, major 46
    0x00, 0x00, 0x00,       // int / uint / double pools: empty
    0x0C,                   // string_count 12 => 11 entries
    0x0D, b'f', b'l', b'a', b's', b'h', b'.', b'd', b'i', b's', b'p', b'l', b'a', b'y',
    0x09, b'M', b'o', b'v', b'i', b'e', b'C', b'l', b'i', b'p',
    0x00,                   // "": the unnamed package's namespace name
    0x06, b'O', b'b', b'j', b'e', b'c', b't',
    0x0C, b'f', b'l', b'a', b's', b'h', b'.', b'e', b'v', b'e', b'n', b't', b's',
    0x0F, b'E', b'v', b'e', b'n', b't', b'D', b'i', b's', b'p', b'a', b't', b'c', b'h',
          b'e', b'r',
    0x0D, b'D', b'i', b's', b'p', b'l', b'a', b'y', b'O', b'b', b'j', b'e', b'c', b't',
    0x11, b'I', b'n', b't', b'e', b'r', b'a', b'c', b't', b'i', b'v', b'e', b'O', b'b',
          b'j', b'e', b'c', b't',
    0x16, b'D', b'i', b's', b'p', b'l', b'a', b'y', b'O', b'b', b'j', b'e', b'c', b't',
          b'C', b'o', b'n', b't', b'a', b'i', b'n', b'e', b'r',
    0x06, b'S', b'p', b'r', b'i', b't', b'e',
    0x04, b'M', b'a', b'i', b'n',
    0x04,                   // namespace_count 4 => 3 entries
    0x16, 0x01,             // PackageNamespace "flash.display"
    0x16, 0x03,             // PackageNamespace ""
    0x16, 0x05,             // PackageNamespace "flash.events"
    0x00,                   // ns_set_count
    0x09,                   // multiname_count 9 => 8 entries
    0x07, 0x01, 0x02,       // QName flash.display::MovieClip
    0x07, 0x02, 0x04,       // QName ::Object
    0x07, 0x03, 0x06,       // QName flash.events::EventDispatcher
    0x07, 0x01, 0x07,       // QName flash.display::DisplayObject
    0x07, 0x01, 0x08,       // QName flash.display::InteractiveObject
    0x07, 0x01, 0x09,       // QName flash.display::DisplayObjectContainer
    0x07, 0x01, 0x0A,       // QName flash.display::Sprite
    0x07, 0x02, 0x0B,       // QName ::Main
    0x03,                   // method_count: iinit, cinit, script init
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00,                   // metadata_count
    0x01,                   // class_count
    0x08, 0x01, 0x00, 0x00, 0x00, 0x00, // instance: Main : MovieClip, dynamic, iinit 0
    0x01, 0x00,             // class: cinit 1, no traits
    0x01,                   // script_count
    0x02,                   // script init = method 2
    0x01,                   // one trait
    0x08, 0x04, 0x01, 0x00, // Class trait: Main, slot 1, class 0
    0x03,                   // method_body_count
    // iinit: max_stack 1, locals 1, scope 10..11, matching WeaponCND's Main to the byte
    0x00, 0x01, 0x01, 0x0A, 0x0B, 0x06, 0xD0, 0x30, 0xD0, 0x49, 0x00, 0x47, 0x00, 0x00,
    // cinit: returnvoid only, at the captured depth 9
    0x01, 0x00, 0x01, 0x09, 0x09, 0x01, 0x47, 0x00, 0x00,
    // script init: global scope, then MovieClip's seven ancestors, then the class
    0x02, 0x02, 0x01, 0x01, 0x09, 0x27,
    0xD0, 0x30, 0x65, 0x00,
    0x60, 0x02, 0x30, 0x60, 0x03, 0x30, 0x60, 0x04, 0x30, 0x60, 0x05, 0x30,
    0x60, 0x06, 0x30, 0x60, 0x07, 0x30, 0x60, 0x01, 0x30,
    0x60, 0x01, 0x58, 0x00,
    0x1D, 0x1D, 0x1D, 0x1D, 0x1D, 0x1D, 0x1D,
    0x68, 0x08, 0x47, 0x00, 0x00,
];

#[test]
fn a_dynamic_class_compiles_to_the_locked_bytes() {
    assert_eq!(compile_source(DYNAMIC_MAIN).unwrap(), EXPECTED_DYNAMIC_MAIN);
    let explicit_super =
        compile_source(&DYNAMIC_MAIN.replace("Main() { }", "Main() { super(); }")).unwrap();
    assert_eq!(explicit_super, EXPECTED_DYNAMIC_MAIN);
}

#[test]
fn unsupported_or_unresolvable_sources_are_refused() {
    let cases: Vec<(String, Stage, &[&str])> = vec![
        // No import and no qualification: the name has nowhere to come from.
        (
            "package { public class Foo extends MovieClip { public function Foo() { } } }".into(),
            Stage::Unsupported,
            &["cannot resolve type `MovieClip`"],
        ),
        (
            "package { import flash.display.*; \
             public class Foo extends MovieClip { public function Foo() { } } }"
                .into(),
            Stage::Unsupported,
            &["wildcard import", "flash.display.*"],
        ),
        // Unknown ancestry cannot get a correct scope chain, so it is not guessed.
        (
            "package { import a.b.Unknown; \
             public class Foo extends Unknown { public function Foo() { } } }"
                .into(),
            Stage::Unsupported,
            &["no known ancestry"],
        ),
        (
            DYNAMIC_MAIN.replace("Main() { }", "Main() { with (this) { } }"),
            Stage::Unsupported,
            &["`with` statements"],
        ),
        (
            DYNAMIC_MAIN.replace("Main() { }", "Main():void { }"),
            Stage::Parse,
            &["return type"],
        ),
    ];
    for (src, stage, needles) in cases {
        let err = compile_source(&src).unwrap_err();
        assert_eq!(err.stage, stage, "{src}");
        for needle in needles {
            assert!(err.message.contains(needle), "{err}");
        }
    }
}
