//! Plain `.pex` -> Papyrus source with default decompile options.

use crate::{decompiler, emitter, pex};
use std::path::Path;

pub fn decompile_pex_to_source(path: &Path) -> Result<String, String> {
    let payload = pex::parse_pex_file(&path.to_string_lossy())?;
    let script = decompiler::decompile(&payload, &decompiler::DecompileOptions::default())?;
    Ok(emitter::emit_script(&script))
}
