use thiserror::Error;

#[derive(Debug, Error)]
pub enum FnvScriptError {
    #[error("script parse error at line {line}, col {col}: {msg}")]
    Parse {
        line: usize,
        col: usize,
        msg: String,
    },
    #[error("script translation error: unmapped {kind} '{name}'")]
    Translate { kind: &'static str, name: String },
    /// A statement naming a form its compiled script never referenced (no SCRO entry). The GECK compiled the
    /// script whole, so FO3/FNV never ran that text.
    #[error("statement naming '{name}' never compiled")]
    NeverCompiled { name: String },
    #[error("script translation error: unsupported {kind} '{name}' ({reason})")]
    Unsupported {
        kind: &'static str,
        name: String,
        reason: String,
    },
    #[error("script translation drop: {kind} '{name}' ({reason})")]
    Drop {
        kind: &'static str,
        name: String,
        reason: String,
    },
    /// A script-extender command (xNVSE, JIP LN, JohnnyGuitar, SUP) the target library lacks. The statement becomes
    /// a `B21 unconverted` comment even in strict mode.
    #[error("script translation stub: {plugin} command '{name}' has no FO4 implementation")]
    Stub { plugin: String, name: String },
    #[error("formkey resolution error: {0}")]
    FormKey(String),
    #[error("vmad synth error: {0}")]
    VmadSynth(String),
    #[error("decompile error: {0}")]
    Decompile(String),
}
