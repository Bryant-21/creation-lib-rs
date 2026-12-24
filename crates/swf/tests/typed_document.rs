//! Typed document layer: synthetic movies, `.swfproj` scripts, and the
//! preserving writer.

use serde_json::json;
use swf_native::container::{Signature, assemble, decompress};
use swf_native::parser::parse_swf;
use swf_native::project::load_project_file;
use swf_native::tags::SwfTag;
use swf_native::types::{BitWriter, Rect};
use swf_native::writer::{write_swf, write_swf_preserving};
use swf_native::{abc_class_names, abc_string_pools, unbacked_symbol_classes};

fn tag(code: u16, body: &[u8], long: bool) -> Vec<u8> {
    let mut out = swf_native::container::write_tag_header(code, body.len(), long);
    out.extend_from_slice(body);
    out
}

fn minimal_movie() -> Vec<u8> {
    let mut w = BitWriter::new();
    Rect { xmin: 0, xmax: 11000, ymin: 0, ymax: 8000 }.write(&mut w);
    w.align();
    w.write_ui16(30 << 8);
    w.write_ui16(1);
    let mut body = w.into_bytes();
    body.extend(tag(69, &[0, 0, 0, 0], false));
    body.extend(tag(9, &[0x33, 0x33, 0x33], false));
    body.extend(tag(1, &[], true));
    body.extend(tag(0, &[], false));
    assemble(Signature::Zlib, 17, &body).unwrap()
}

#[test]
fn minimal_movie_parses_and_round_trips() {
    let doc = parse_swf(&minimal_movie()).unwrap();
    assert_eq!(doc.header.version, 17);
    assert_eq!((doc.header.frame_size.width_px(), doc.header.frame_size.height_px()), (550, 400));
    assert_eq!(doc.background_color.r, 0x33);
    assert_eq!(doc.main_timeline.frame_count(), 1);

    let again = parse_swf(&write_swf(&doc, None).unwrap()).unwrap();
    assert_eq!(again.header.version, doc.header.version);
    assert_eq!(again.header.frame_size, doc.header.frame_size);
    assert_eq!(again.background_color, doc.background_color);
    assert_eq!(again.tags, doc.tags);
    assert_eq!(again.main_timeline, doc.main_timeline);
}

#[test]
fn preserving_writer_keeps_long_headers_and_edits_what_changed() {
    let original = minimal_movie();
    let mut doc = parse_swf(&original).unwrap();
    assert_eq!(decompress(&write_swf_preserving(&doc, None).unwrap()).unwrap().body, decompress(&original).unwrap().body);
    // The re-encoding writer shortens the long ShowFrame header.
    assert_ne!(decompress(&write_swf(&doc, None).unwrap()).unwrap().body, decompress(&original).unwrap().body);

    doc.tags[1] = SwfTag::SetBackgroundColor(swf_native::types::Rgba::new(1, 2, 3, 255));
    let edited = parse_swf(&write_swf_preserving(&doc, None).unwrap()).unwrap();
    assert_eq!(edited.background_color.r, 1);
}

const IWIDGET: &str = "package widgets {\n    public interface IWidget {\n        function processMessage(command:String, params:Array):void;\n    }\n}\n";
const WIDGET: &str = "package {\n    import flash.display.MovieClip;\n    import widgets.IWidget;\n\n    public class B21_TestWidget extends MovieClip implements IWidget {\n        public function B21_TestWidget() { }\n\n        public function processMessage(command:String, params:Array):void {\n            if (command == \"set\") {\n                this.gotoAndStop(params[0]);\n            }\n        }\n    }\n}\n";

fn project_dir(scripts: serde_json::Value, exports: serde_json::Value) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Widget.as"), WIDGET).unwrap();
    std::fs::write(dir.path().join("IWidget.as"), IWIDGET).unwrap();
    let path = dir.path().join("widget.swfproj");
    let project = json!({"canvas": [64, 24], "stage": [{}], "scripts": scripts, "exports": exports});
    std::fs::write(&path, project.to_string()).unwrap();
    (dir, path)
}

#[test]
fn widget_project_packs_with_its_class_backed() {
    let (_dir, path) = project_dir(json!(["Widget.as", "IWidget.as"]), json!([{"character": 0, "class": "B21_TestWidget"}]));
    let data = write_swf(&load_project_file(&path).unwrap(), None).unwrap();
    assert!(abc_class_names(&data).unwrap().contains(&"B21_TestWidget".to_string()));
    assert!(unbacked_symbol_classes(&data).unwrap().is_empty());
    let strings: Vec<String> = abc_string_pools(&data).unwrap().into_iter().flat_map(|p| p.6).collect();
    for expected in ["IWidget", "processMessage", "gotoAndStop", "set"] {
        assert!(strings.iter().any(|s| s == expected), "{expected} missing from packed ABC");
    }
}
