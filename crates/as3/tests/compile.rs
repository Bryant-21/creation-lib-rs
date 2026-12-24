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

/// Every method starts with `getlocal0; pushscope`; `expected` is what follows it.
fn assert_method_code(signature: &str, body: &str, expected: &[u8]) {
    let source = format!(
        "package {{ public class Foo {{ \
         public function Foo() {{ }} public function f({signature}):* {{ {body} }} }} }}"
    );
    let abc = compile_source(&source).unwrap();
    let code = [&[0xD0, 0x30], expected].concat();
    assert!(
        abc.windows(code.len()).any(|window| window == code),
        "{signature} {{ {body} }} did not compile to {expected:02X?}"
    );
}

/// Where two paths leave an integer and a Number, Scaleform takes the merged value for a Number and reads the
/// integer's bits as a double. 0x2F is pushdouble (entry 1 of the pool), 0x75 is convert_d.
#[test]
#[rustfmt::skip]
fn an_integer_that_meets_a_number_becomes_a_number() {
    assert_method_code("c:Boolean, mark:Number", "return c ? mark : 0;",
        &[0xD1, 0x12, 5, 0, 0, 0xD2, 0x10, 2, 0, 0, 0x2F, 1, 0x48]);
    assert_method_code("c:Boolean, n:int", "return c ? n : 0.5;",
        &[0xD1, 0x12, 6, 0, 0, 0xD2, 0x75, 0x10, 2, 0, 0, 0x2F, 1, 0x48]);
    // A product is a Number even when both factors are integers.
    assert_method_code("c:Boolean, n:int", "return c ? n * n : n;",
        &[0xD1, 0x12, 7, 0, 0, 0xD2, 0xD2, 0xA2, 0x10, 2, 0, 0, 0xD2, 0x75, 0x48]);
    assert_method_code("mark:Number", "return mark || 1;",
        &[0xD1, 0x2A, 0x11, 3, 0, 0, 0x29, 0x2F, 1, 0x48]);

    assert_method_code("", "var width:Number = 10; return width;",
        &[0x2F, 1, 0x63, 1, 0xD1, 0x48]);
    assert_method_code("width:Number, n:int", "width = n; return width;",
        &[0xD2, 0x75, 0x2A, 0x63, 1, 0x29, 0xD1, 0x48]);
    assert_method_code("c:Boolean, n:int", "var width:Number = c ? 1 : n; width += n; return width;",
        &[0xD1, 0x12, 6, 0, 0, 0x2F, 1, 0x10, 2, 0, 0, 0xD2, 0x75, 0x63, 3,
          0x62, 3, 0xD2, 0xA0, 0x2A, 0x63, 3, 0x29, 0xD3, 0x48]);
    // Nothing says what an Object holds, so it may be an integer.
    assert_method_code("o:Object", "var width:Number = o; return width;",
        &[0xD1, 0x75, 0x63, 2, 0xD2, 0x48]);
    // Scaleform refuses a method where null and a number meet, so an unset Number starts as NaN.
    assert_method_code("c:Boolean, mark:Number", "var width:Number; if (c) width = mark; return width;",
        &[0x2F, 1, 0x63, 3, 0xD1, 0x12, 5, 0, 0, 0xD2, 0x2A, 0x63, 3, 0x29, 0xD3, 0x48]);
}

#[test]
fn a_number_is_recognised_wherever_it_comes_from() {
    let compile = |number: &str, zero: &str| {
        compile_source(&format!(
            "package {{ import flash.display.MovieClip; public class Foo {{ private var size:Number; \
             public function Foo() {{ }} \
             public function get wide():Number {{ return size; }} \
             public function measure():Number {{ return size; }} \
             public function f(c:Boolean, n:int, clip:MovieClip):* {{ return c ? {number} : {zero}; }} }} }}"
        ))
        .unwrap()
    };
    for number in [
        "size",
        "this.size",
        "wide",
        "measure()",
        "this.measure()",
        "Math.abs(n)",
        "Math.PI",
        "Number(n)",
        "Number.MAX_VALUE",
        "-n",
        "n - 1",
        "n + 0.5",
        "clip.width",
        "(n > 1 ? size : 2)",
    ] {
        assert_eq!(compile(number, "0"), compile(number, "0.0"), "{number}");
    }
}

#[test]
#[rustfmt::skip]
fn integers_that_meet_only_integers_stay_integers() {
    assert_method_code("c:Boolean, n:int", "return c ? n : 0;",
        &[0xD1, 0x12, 5, 0, 0, 0xD2, 0x10, 2, 0, 0, 0x24, 0, 0x48]);
    // `negate` would leave a Number.
    assert_method_code("c:Boolean, n:int", "return c ? n : -1;",
        &[0xD1, 0x12, 5, 0, 0, 0xD2, 0x10, 2, 0, 0, 0x24, 0xFF, 0x48]);
    assert_method_code("c:Boolean, mark:Number", "var i:int = c ? 1 : 0; i = i & 3; return i;",
        &[0xD1, 0x12, 6, 0, 0, 0x24, 1, 0x10, 2, 0, 0, 0x24, 0, 0x63, 3,
          0xD3, 0x24, 3, 0xA8, 0x2A, 0x63, 3, 0x29, 0xD3, 0x48]);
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
