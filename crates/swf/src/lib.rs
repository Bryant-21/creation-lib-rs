//! SWF tooling. The byte-exact editors (container, tag-stream splice, SymbolClass, char-ID remap, ABC
//! synthesis, `tag_edit`) treat untouched tags as opaque byte spans. The typed document model (`parser`,
//! `writer`, `tags`, `shapes`, `project`, `svg_io`) re-encodes what it parses, so it must not be used to
//! edit real menu SWFs.

pub mod abc;
pub mod abc_edit;
pub mod abc_inspect;
pub mod abc_rename;
pub mod class_abc;
pub mod container;
pub mod decompile;
pub mod inject;
pub mod library_assets;
pub mod markers;
pub mod method_source;
pub mod parser;
pub mod project;
pub mod render;
pub mod shape;
pub mod shapes;
pub mod stage_render;
pub mod svg_io;
pub mod symbolclass;
pub mod tag_edit;
pub mod tags;
pub mod timeline;
pub mod trace;
pub mod types;
pub mod writer;

use container::{Signature, assemble, decompress, split_tags};
use symbolclass::parse_symbol_table;

/// Every class name defined by a DoABC in this movie body, and every name a SymbolClass entry binds to: the
/// two halves the validator compares.
pub fn class_and_symbol_names(body: &[u8]) -> Result<(Vec<String>, Vec<String>), String> {
    let spans = split_tags(body)?;
    let mut defined = Vec::new();
    let mut bound = Vec::new();
    for span in &spans {
        if span.code == abc::DO_ABC_DEFINE || span.code == abc::DO_ABC {
            defined.extend(abc::parse_abc_class_names(
                span.code,
                &body[span.body_range()],
            )?);
        } else if span.code == 76 {
            for e in parse_symbol_table(&body[span.body_range()])? {
                bound.push(e.name);
            }
        }
    }
    Ok((defined, bound))
}

/// SymbolClass export names in this movie body that no DoABC defines, in file
/// order and de-duplicated. Empty means every binding resolves.
pub fn unbacked_symbol_class_names(body: &[u8]) -> Result<Vec<String>, String> {
    let (defined, bound) = class_and_symbol_names(body)?;
    let defined: std::collections::HashSet<&str> = defined.iter().map(String::as_str).collect();
    let mut out: Vec<String> = Vec::new();
    for name in bound {
        if !defined.contains(name.as_str()) && !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

fn sig_str(s: Signature) -> &'static str {
    match s {
        Signature::Uncompressed => "FWS",
        Signature::Zlib => "CWS",
        Signature::Lzma => "ZWS",
    }
}

/// `(signature, version, file_length_field, decompressed_total, num_tags)`.
pub fn swf_info(data: &[u8]) -> Result<(String, u8, usize, usize, usize), String> {
    let movie = decompress(data)?;
    let spans = split_tags(&movie.body)?;
    let file_length = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    Ok((
        sig_str(movie.signature).to_string(),
        movie.version,
        file_length,
        movie.body.len() + 8,
        spans.len(),
    ))
}

/// `(character_id, export_name)` for every SymbolClass (tag 76) entry, in file
/// order. FO4 binds REFR.TNAM marker types to icons by this order.
pub fn list_symbols(data: &[u8]) -> Result<Vec<(u16, String)>, String> {
    let movie = decompress(data)?;
    let mut out = Vec::new();
    for span in &split_tags(&movie.body)? {
        if span.code == 76 {
            for e in parse_symbol_table(&movie.body[span.body_range()])? {
                out.push((e.character_id, e.name));
            }
        }
    }
    Ok(out)
}

/// `(tag_code, count)` sorted by code.
pub fn tag_histogram(data: &[u8]) -> Result<Vec<(u16, usize)>, String> {
    let movie = decompress(data)?;
    let mut counts: std::collections::BTreeMap<u16, usize> = std::collections::BTreeMap::new();
    for s in &split_tags(&movie.body)? {
        *counts.entry(s.code).or_default() += 1;
    }
    Ok(counts.into_iter().collect())
}

/// True when the tag splitter consumes the whole movie body and ends on an End tag.
pub fn roundtrip_ok(data: &[u8]) -> Result<bool, String> {
    let movie = decompress(data)?;
    let spans = split_tags(&movie.body)?;
    let consumed = spans.last().map(|s| s.end()).unwrap_or(0);
    let ends_clean = spans.last().map(|s| s.code == 0).unwrap_or(false);
    Ok(consumed == movie.body.len() && ends_clean)
}

/// For each DoABC tag, the constant-pool string table (where every AS3 class name lives):
/// `(tag_code, minor, major, int_count, uint_count, double_count, strings)`.
pub fn abc_string_pools(
    data: &[u8],
) -> Result<Vec<(u16, u16, u16, u32, u32, u32, Vec<String>)>, String> {
    let movie = decompress(data)?;
    let mut out = Vec::new();
    for span in &split_tags(&movie.body)? {
        if span.code == abc::DO_ABC_DEFINE || span.code == abc::DO_ABC {
            let pool = abc::parse_abc_strings(span.code, &movie.body[span.body_range()])?;
            out.push((
                span.code,
                pool.minor,
                pool.major,
                pool.int_count,
                pool.uint_count,
                pool.double_count,
                pool.strings,
            ));
        }
    }
    Ok(out)
}

/// Fully-qualified names of every class defined by a DoABC tag in this SWF, in file order.
pub fn abc_class_names(data: &[u8]) -> Result<Vec<String>, String> {
    let movie = decompress(data)?;
    let (defined, _) = class_and_symbol_names(&movie.body)?;
    Ok(defined)
}

/// SymbolClass export names that no DoABC in the same SWF defines. A non-empty result is a dangling binding:
/// the engine has a character id pointing at a class that does not exist, so constructing that symbol fails.
pub fn unbacked_symbol_classes(data: &[u8]) -> Result<Vec<String>, String> {
    let movie = decompress(data)?;
    unbacked_symbol_class_names(&movie.body)
}

/// Build a `DoABCDefine` (tag 82) body defining one `flash.display.MovieClip` subclass with an empty
/// constructor per name. The caller writes the tag header and must place the tag before the SymbolClass that
/// binds these names.
pub fn build_movieclip_class_doabc(names: &[String]) -> Result<Vec<u8>, String> {
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let abc = class_abc::build_movieclip_class_abc(&refs)?;
    Ok(class_abc::do_abc_define_body(&abc))
}

/// Compile ActionScript 3 source files to a `DoABCDefine` (tag 82) tag *body*.
/// Order does not matter: types are sorted so a base class or interface is
/// defined before whatever depends on it.
pub fn compile_as3_do_abc(sources: &[String]) -> Result<Vec<u8>, String> {
    let refs: Vec<&str> = sources.iter().map(String::as_str).collect();
    class_abc::compile_sources_to_do_abc(&refs)
}

pub fn compile_as3_class_names(sources: &[String]) -> Result<Vec<String>, String> {
    let refs: Vec<&str> = sources.iter().map(String::as_str).collect();
    let body = class_abc::compile_sources_to_do_abc(&refs)?;
    abc::parse_abc_class_names(abc::DO_ABC_DEFINE, &body)
}

/// Inject the named symbols and their closures from `src` into `dst`; returns the re-assembled SWF bytes.
pub fn inject_symbols_into(src: &[u8], dst: &[u8], names: &[String]) -> Result<Vec<u8>, String> {
    let src_movie = decompress(src)?;
    let dst_movie = decompress(dst)?;
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let out = inject::inject_symbols(&src_movie, &dst_movie, &name_refs)?;
    assemble(out.signature, out.version, &out.body)
}

/// Like [`inject_symbols_into`] but each entry is `(source_symbol, export_name)`, so a symbol can be
/// registered in `dst` under a different export name than it has in `src`.
pub fn inject_symbols_renamed_into(
    src: &[u8],
    dst: &[u8],
    pairs: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let src_movie = decompress(src)?;
    let dst_movie = decompress(dst)?;
    let pair_refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(s, e)| (s.as_str(), e.as_str()))
        .collect();
    let out = inject::inject_symbols_renamed(&src_movie, &dst_movie, &pair_refs)?;
    assemble(out.signature, out.version, &out.body)
}

/// `(shape id, named id)` for every shape fill style naming a non-bitmap character.
pub fn dangling_bitmap_fills(data: &[u8]) -> Result<Vec<(u16, u16)>, String> {
    let movie = decompress(data)?;
    shape::dangling_bitmap_fills(&movie.body)
}

pub fn render_symbol_png(data: &[u8], name: &str, frame: u16, scale: f32) -> Result<Vec<u8>, String> {
    render::render_symbol_png(data, name, frame, scale)
}

pub fn sprite_frame_bounds(
    data: &[u8],
    owner: u16,
    frames: &[u16],
) -> Result<Vec<Option<[f32; 4]>>, String> {
    stage_render::sprite_frame_bounds(data, owner, frames)
}

/// `(png, bounds, warnings)` for one stage frame.
pub fn render_frame_image(
    data: &[u8],
    frame: u16,
    owner: u16,
    fonts: &[Vec<u8>],
) -> Result<(Vec<u8>, Vec<f32>, Vec<String>), String> {
    let image = stage_render::render(data, frame, owner, fonts)?;
    Ok((image.png, image.bounds.to_vec(), image.warnings))
}

pub fn recover_as3_method_source(data: &[u8], class: &str, method: &str) -> Result<String, String> {
    method_source::recover(data, class, method).map(|value| value.to_string())
}

pub fn replace_as3_method_source(
    data: &[u8],
    class: &str,
    method: &str,
    source: &str,
) -> Result<Vec<u8>, String> {
    method_source::replace(data, class, method, source)
}

pub fn replace_as3_classes(
    data: &[u8],
    sources: &std::collections::BTreeMap<String, String>,
    dependencies: &[Vec<u8>],
) -> Result<Vec<u8>, String> {
    abc_edit::replace_classes(data, sources, dependencies)
}

pub fn augment_as3_classes(
    data: &[u8],
    sources: &std::collections::BTreeMap<String, String>,
    dependencies: &[Vec<u8>],
) -> Result<Vec<u8>, String> {
    abc_edit::augment_classes(data, sources, dependencies)
}

pub fn rename_as3_classes(data: &[u8], prefix: &str, keep: &[String]) -> Result<Vec<u8>, String> {
    abc_rename::rename_classes(data, prefix, keep)
}

pub fn patch_as3_method(
    data: &[u8],
    class_name: &str,
    method_name: &str,
    pattern: &str,
    replacement: &str,
    expected_matches: usize,
) -> Result<Vec<u8>, String> {
    abc_edit::patch_method_count(data, class_name, method_name, pattern, replacement, expected_matches)
}

pub fn abc_class_outline(data: &[u8], class_name: &str) -> Result<String, String> {
    abc_inspect::class_outline(data, class_name).map(|v| v.to_string())
}

pub fn abc_disassemble(data: &[u8], class_name: &str, method: Option<&str>) -> Result<String, String> {
    abc_inspect::disassemble(data, class_name, method).map(|v| v.to_string())
}

pub fn abc_class_references(data: &[u8], class_name: &str, transitive: bool) -> Result<String, String> {
    abc_inspect::class_references(data, class_name, transitive).map(|v| v.to_string())
}

/// AS3 source for one class, or for one of its methods (`name`, `get name`, `constructor`, ...).
pub fn abc_decompile(data: &[u8], class_name: &str, method: Option<&str>) -> Result<String, String> {
    match method {
        Some(method) => decompile::decompile_method(data, class_name, method),
        None => decompile::decompile_class(data, class_name),
    }
}

/// Every class as `(qualified name, source)`, and how many methods fell back to disassembly.
pub fn abc_decompile_movie(data: &[u8]) -> Result<(Vec<(String, String)>, usize), String> {
    decompile::decompile_movie(data)
}
