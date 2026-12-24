//! The minimal type environment codegen needs.
//!
//! Not a port of swftools' `builtin.c`: that is 8,951 lines of generated C that
//! cannot be regenerated (its Adobe `.abc` inputs are absent) and stubs out every
//! builtin method's parameter list. A widget only needs the ancestor chain of a
//! few display-list types.
//!
//! The chain sets scope depths: a class's script initialiser pushes one scope
//! per ancestor before `newclass`, and every method body must declare the
//! resulting depth. These ancestors match the `StaticProtectedNs` entries the
//! HUDFramework widget `WeaponCND.swf` records for `flash.display.MovieClip`,
//! and reproduce its depths (`cinit` 9, `iinit` 10).

use crate::ast::{BinOp, TypeRef};

/// `(qualified name, qualified superclass)`. `Object` is the root and is the
/// only entry with no superclass.
const BUILTIN_HIERARCHY: &[(&str, &str)] = &[
    ("Object", ""),
    ("flash.events.EventDispatcher", "Object"),
    ("flash.events.Event", "Object"),
    (
        "flash.display.DisplayObject",
        "flash.events.EventDispatcher",
    ),
    (
        "flash.display.InteractiveObject",
        "flash.display.DisplayObject",
    ),
    (
        "flash.display.DisplayObjectContainer",
        "flash.display.InteractiveObject",
    ),
    (
        "flash.display.Sprite",
        "flash.display.DisplayObjectContainer",
    ),
    ("flash.display.MovieClip", "flash.display.Sprite"),
    ("flash.text.TextField", "flash.display.InteractiveObject"),
    ("flash.display.Shape", "flash.display.DisplayObject"),
    (
        "flash.display.SimpleButton",
        "flash.display.InteractiveObject",
    ),
];

/// Types that need no import and have no meaningful ancestry for scope-chain purposes: a widget never uses them as a base class.
pub const TOP_LEVEL_TYPES: &[&str] = &[
    "Object", "Class", "Function", "Boolean", "Number", "int", "uint", "String", "Array", "Date",
    "Error", "RegExp", "XML", "XMLList", "Math", "JSON", "void",
];

/// Number properties of the display list, recognised by name because the type of most objects is unknown here.
pub const DISPLAY_NUMBERS: &[&str] = &[
    "x",
    "y",
    "width",
    "height",
    "alpha",
    "rotation",
    "scaleX",
    "scaleY",
    "textWidth",
    "textHeight",
    "mouseX",
    "mouseY",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Numeric {
    /// `int` or `uint`.
    Integer,
    Number,
}

pub fn declared_numeric(ty: &TypeRef) -> Option<Numeric> {
    match ty {
        TypeRef::Named(name) => match name.joined().as_str() {
            "Number" => Some(Numeric::Number),
            "int" | "uint" => Some(Numeric::Integer),
            _ => None,
        },
        _ => None,
    }
}

/// What an arithmetic operator leaves behind. Scaleform makes a Number of everything but a sum of two integers
/// and the bit operators, whatever the operands are.
pub fn binary_numeric(op: BinOp, lhs: Option<Numeric>, rhs: Option<Numeric>) -> Option<Numeric> {
    match op {
        BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => Some(Numeric::Number),
        BinOp::Add => merged_numeric(lhs, rhs),
        BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr | BinOp::UShr => {
            Some(Numeric::Integer)
        }
        _ => None,
    }
}

pub fn merged_numeric(a: Option<Numeric>, b: Option<Numeric>) -> Option<Numeric> {
    match (a?, b?) {
        (Numeric::Integer, Numeric::Integer) => Some(Numeric::Integer),
        _ => Some(Numeric::Number),
    }
}

pub fn builtin_super(qualified: &str) -> Option<&'static str> {
    BUILTIN_HIERARCHY
        .iter()
        .find(|(name, _)| *name == qualified)
        .map(|(_, sup)| *sup)
}

/// A name with no dot lives in the unnamed package.
pub fn split_qualified(qualified: &str) -> (&str, &str) {
    match qualified.rfind('.') {
        Some(i) => (&qualified[..i], &qualified[i + 1..]),
        None => ("", qualified),
    }
}
