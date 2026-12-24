//! A class implementing `widgets.IWidget` with a real `processMessage`
//! body that dispatches on a command and calls a method on `this`.

use as3_native::{Stage, compile_sources};

/// The interface in a package of its own, saved with a UTF-8 BOM and CRLF line
/// ends, as Flash editors write `.as` files.
pub const IWIDGET: &str = "\u{feff}package widgets\r
{\r
    public interface IWidget\r
    {\r
        function processMessage(command:String, params:Array):void;\r
    }\r
}\r
";

pub const WIDGET: &str = r#"
package {
    import flash.display.MovieClip;
    import widgets.IWidget;

    public class B21_Widget extends MovieClip implements IWidget {
        public function B21_Widget() {
            this.gotoAndStop(1);
        }

        public function processMessage(command:String, params:Array):void {
            if (command == "show") {
                this.gotoAndStop(2);
            } else if (command == "hide") {
                this.gotoAndStop(1);
            } else {
                this.reset();
            }
        }

        public function reset():void {
            this.gotoAndStop(1);
        }
    }
}
"#;

/// Source order must not matter: the interface has to be defined before the
/// class that implements it regardless of how the files are passed in.
#[test]
fn the_widget_compiles_in_either_file_order() {
    let abc = compile_sources(&[IWIDGET, WIDGET]).expect("widget should compile");
    assert_eq!(&abc[..4], &[0x10, 0x00, 0x2E, 0x00], "ABC 46.16");
    for name in [
        "widgets",
        "IWidget",
        "processMessage",
        "B21_Widget",
        "gotoAndStop",
        "show",
        "hide",
        "reset",
    ] {
        assert!(
            abc.windows(name.len()).any(|w| w == name.as_bytes()),
            "{name:?} is absent from the emitted ABC"
        );
    }
    assert_eq!(abc, compile_sources(&[WIDGET, IWIDGET]).unwrap());
}

/// The obligation an `implements` creates has to be checked here, not in the
/// player; an interface whose members are unknown cannot be checked at all.
#[test]
fn unsatisfied_or_unknown_interfaces_are_refused() {
    let missing_method = WIDGET.replace(
        "public function processMessage",
        "public function somethingElse",
    );
    let wrong_arity = WIDGET.replace(
        "processMessage(command:String, params:Array)",
        "processMessage(command:String)",
    );
    let class_as_interface = r#"
    package {
        public class Base { public function Base() { } }
        public class Derived extends Object implements Base {
            public function Derived() { }
        }
    }
    "#;
    let cases: [(Vec<&str>, Option<Stage>, &[&str]); 4] = [
        (
            vec![IWIDGET, &missing_method],
            Some(Stage::Codegen),
            &["does not implement", "processMessage"],
        ),
        (vec![IWIDGET, &wrong_arity], Some(Stage::Codegen), &["parameter"]),
        (vec![WIDGET], Some(Stage::Unsupported), &["not declared in this file"]),
        (vec![class_as_interface], None, &["is a class, not an interface"]),
    ];
    for (sources, stage, needles) in cases {
        let err = compile_sources(&sources).unwrap_err();
        if let Some(stage) = stage {
            assert_eq!(err.stage, stage, "{err}");
        }
        for needle in needles {
            assert!(err.message.contains(needle), "{err}");
        }
    }
}
