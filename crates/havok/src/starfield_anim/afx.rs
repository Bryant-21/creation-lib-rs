//! `.afx` sidecar: plain XML next to each `.af` holding the clip tag, flags, events, foley and
//! variable windows. Element order and formatting (tabs, CRLF, one line per event/audio/variable,
//! no XML declaration, no trailing newline) follow the vanilla files.

use std::fmt::Write as _;

use crate::error::{HavokError, HavokResult};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfxData {
    pub is_state: bool,
    pub tag: String,
    pub filename: String,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub rampin: Option<i32>,
    pub rampout: Option<i32>,
    pub priority: Option<i32>,
    pub compression: Option<i32>,
    pub flags: Vec<String>,
    pub events: Vec<AfxEvent>,
    pub audios: Vec<AfxAudio>,
    pub variables: Vec<AfxVariable>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfxEvent {
    pub frame: i32,
    pub name: String,
    pub payload: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfxAudio {
    pub frame: i32,
    pub foley: String,
    pub command: Option<String>,
    pub node: Option<String>,
    /// Kept as written (`-2.14`) so the text round-trips exactly.
    pub pos: Option<[String; 3]>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfxVariable {
    pub name: String,
    pub start: i32,
    pub end: i32,
}

pub fn parse_afx_str(text: &str) -> HavokResult<AfxData> {
    let doc = roxmltree::Document::parse(text)
        .map_err(|err| invalid(format!("invalid .afx XML: {err}")))?;
    let root = doc.root_element();
    Ok(AfxData {
        is_state: child_text(root, "is_state") == "1",
        tag: child_text(root, "tag"),
        filename: child_text(root, "filename"),
        prefix: optional_text(root, "prefix"),
        suffix: optional_text(root, "suffix"),
        rampin: optional_number(root, "rampin")?,
        rampout: optional_number(root, "rampout")?,
        priority: optional_number(root, "priority")?,
        compression: optional_number(root, "compression")?,
        flags: list(root, "flags", "flag")
            .map(|flag| text_of(flag))
            .collect(),
        events: list(root, "events", "event")
            .map(|event| {
                Ok(AfxEvent {
                    frame: number(event, "frame")?,
                    name: child_text(event, "name"),
                    payload: child_text(event, "payload"),
                })
            })
            .collect::<HavokResult<_>>()?,
        audios: list(root, "audios", "audio")
            .map(|audio| {
                Ok(AfxAudio {
                    frame: number(audio, "frame")?,
                    foley: child_text(audio, "foley"),
                    command: optional_text(audio, "command"),
                    node: optional_text(audio, "node"),
                    pos: child(audio, "pos").map(|pos| {
                        [
                            child_text(pos, "x"),
                            child_text(pos, "y"),
                            child_text(pos, "z"),
                        ]
                    }),
                })
            })
            .collect::<HavokResult<_>>()?,
        variables: list(root, "variables", "variable")
            .map(|variable| {
                Ok(AfxVariable {
                    name: child_text(variable, "name"),
                    start: number(variable, "start")?,
                    end: number(variable, "end")?,
                })
            })
            .collect::<HavokResult<_>>()?,
    })
}

pub fn write_afx(afx: &AfxData) -> String {
    let mut out = String::from("<root>\r\n");
    let mut line = |tag: &str, value: &str| {
        let _ = write!(out, "\t<{tag}>{}</{tag}>\r\n", escape(value));
    };
    line("is_state", if afx.is_state { "1" } else { "0" });
    line("tag", &afx.tag);
    line("filename", &afx.filename);
    for (tag, value) in [("prefix", &afx.prefix), ("suffix", &afx.suffix)] {
        if let Some(value) = value {
            line(tag, value);
        }
    }
    for (tag, value) in [
        ("rampin", afx.rampin),
        ("rampout", afx.rampout),
        ("priority", afx.priority),
        ("compression", afx.compression),
    ] {
        if let Some(value) = value {
            line(tag, &value.to_string());
        }
    }
    if !afx.flags.is_empty() {
        out.push_str("\t<flags>\r\n");
        for flag in &afx.flags {
            let _ = write!(out, "\t\t<flag>{}</flag>\r\n", escape(flag));
        }
        out.push_str("\t</flags>\r\n");
    }
    if !afx.events.is_empty() {
        out.push_str("\t<events>\r\n");
        for event in &afx.events {
            let _ = write!(
                out,
                "\t\t<event><frame>{}</frame><name>{}</name><payload>{}</payload></event>\r\n",
                event.frame,
                escape(&event.name),
                escape(&event.payload)
            );
        }
        out.push_str("\t</events>\r\n");
    }
    if !afx.audios.is_empty() {
        out.push_str("\t<audios>\r\n");
        for audio in &afx.audios {
            let _ = write!(
                out,
                "\t\t<audio><frame>{}</frame><foley>{}</foley>",
                audio.frame,
                escape(&audio.foley)
            );
            if let Some(command) = &audio.command {
                let _ = write!(out, "<command>{}</command>", escape(command));
            }
            if let Some(node) = &audio.node {
                let _ = write!(out, "<node>{}</node>", escape(node));
            }
            if let Some([x, y, z]) = &audio.pos {
                let _ = write!(out, "<pos><x>{x}</x><y>{y}</y><z>{z}</z></pos>");
            }
            out.push_str("</audio>\r\n");
        }
        out.push_str("\t</audios>\r\n");
    }
    if !afx.variables.is_empty() {
        out.push_str("\t<variables>\r\n");
        for variable in &afx.variables {
            let _ = write!(
                out,
                "\t\t<variable><name>{}</name><start>{}</start><end>{}</end></variable>\r\n",
                escape(&variable.name),
                variable.start,
                variable.end
            );
        }
        out.push_str("\t</variables>\r\n");
    }
    out.push_str("</root>");
    out
}

fn invalid(message: String) -> HavokError {
    HavokError::InvalidInput(message)
}

fn child<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    tag: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(tag))
}

fn text_of(node: roxmltree::Node<'_, '_>) -> String {
    node.text().unwrap_or_default().trim().to_owned()
}

fn child_text(node: roxmltree::Node<'_, '_>, tag: &str) -> String {
    child(node, tag).map(text_of).unwrap_or_default()
}

fn optional_text(node: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    child(node, tag).map(text_of)
}

fn number(node: roxmltree::Node<'_, '_>, tag: &str) -> HavokResult<i32> {
    let text = child_text(node, tag);
    text.parse()
        .map_err(|_| invalid(format!(".afx <{tag}> is not a whole number: {text:?}")))
}

fn optional_number(node: roxmltree::Node<'_, '_>, tag: &str) -> HavokResult<Option<i32>> {
    child(node, tag).map(|_| number(node, tag)).transpose()
}

fn list<'a, 'input: 'a>(
    root: roxmltree::Node<'a, 'input>,
    group: &'a str,
    item: &'a str,
) -> impl Iterator<Item = roxmltree::Node<'a, 'input>> + 'a {
    child(root, group).into_iter().flat_map(move |group| {
        group
            .children()
            .filter(move |child| child.has_tag_name(item))
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOST_DOWN: &str = "<root>\r\n\t<is_state>1</is_state>\r\n\t<tag>ThrustUp</tag>\r\n\t<filename>ThrustUp_Drift.af</filename>\r\n\t<suffix>Drift</suffix>\r\n\t<flags>\r\n\t\t<flag>Additive</flag>\r\n\t</flags>\r\n</root>";
    const MELEE_POWER: &str = "<root>\r\n\t<is_state>0</is_state>\r\n\t<tag>HeavySwing</tag>\r\n\t<filename>HeavySwing.af</filename>\r\n\t<rampin>5</rampin>\r\n\t<rampout>12</rampout>\r\n\t<flags>\r\n\t\t<flag>Motion Driven</flag>\r\n\t</flags>\r\n\t<events>\r\n\t\t<event><frame>0</frame><name>WeaponSwing</name><payload></payload></event>\r\n\t\t<event><frame>18</frame><name>HitFrame</name><payload></payload></event>\r\n\t</events>\r\n\t<variables>\r\n\t\t<variable><name>bDontAllowBlock</name><start>0</start><end>30</end></variable>\r\n\t</variables>\r\n</root>";
    const SHIELD_PLAY: &str = "<root>\r\n\t<is_state>0</is_state>\r\n\t<tag>StateA_Play</tag>\r\n\t<filename>StateA_Play.af</filename>\r\n\t<audios>\r\n\t\t<audio><frame>2</frame><foley>B21_TestHatchClose</foley><node>Hatch01</node></audio>\r\n\t\t<audio><frame>40</frame><foley>B21_TestHatchClose</foley><command>Stop</command><node>Hatch01</node></audio>\r\n\t</audios>\r\n</root>";

    #[test]
    fn parses_flags_events_variables_and_audio() {
        let boost = parse_afx_str(BOOST_DOWN).unwrap();
        assert!(boost.is_state);
        assert_eq!(
            (boost.tag.as_str(), boost.suffix.as_deref()),
            ("ThrustUp", Some("Drift"))
        );
        assert_eq!(boost.flags, ["Additive"]);

        let melee = parse_afx_str(MELEE_POWER).unwrap();
        assert_eq!((melee.rampin, melee.rampout), (Some(5), Some(12)));
        assert_eq!(
            melee.events[1],
            AfxEvent {
                frame: 18,
                name: "HitFrame".into(),
                payload: String::new()
            }
        );
        assert_eq!(
            melee.variables[0],
            AfxVariable {
                name: "bDontAllowBlock".into(),
                start: 0,
                end: 30
            }
        );

        let shield = parse_afx_str(SHIELD_PLAY).unwrap();
        assert_eq!(shield.audios[1].command.as_deref(), Some("Stop"));
        assert_eq!(shield.audios[1].node.as_deref(), Some("Hatch01"));
    }

    #[test]
    fn sidecar_text_rewrites_byte_identical() {
        for text in [BOOST_DOWN, MELEE_POWER, SHIELD_PLAY] {
            assert_eq!(write_afx(&parse_afx_str(text).unwrap()), text);
        }
    }

}
