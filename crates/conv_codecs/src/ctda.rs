//! CTDA condition codec and the condition span: a CTDA followed by its
//! CIS1/CIS2 string-parameter companions. Layout per the esp schema
//! `struct:B,B,B,B,I,H,B,B,I,I,I,I,i`: 32 bytes in FO4, FO76, Skyrim SE and
//! Starfield. FO3/FNV write the same prefix without `param3` (28 bytes), and
//! older FO3 conditions also stop before `reference` (24) or `run_on` (20).
//!
//! Parameters stay raw u32: their meaning depends on the function id.

use crate::io::{Put, Reader};
use crate::{Codec, Game};

pub const CTDA_LEN: usize = 32;
/// Type-byte flag: the comparison value is a GLOB FormID, not a float.
pub const FLAG_USE_GLOBAL: u8 = 0x04;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ctda {
    /// High 3 bits = compare operator, low 5 bits = flags (OR, use aliases,
    /// use global, use pack data, swap subject/target).
    pub type_flags: u8,
    pub unused: [u8; 3],
    /// f32 bits, or a GLOB FormID when [`FLAG_USE_GLOBAL`] is set.
    pub comparison: u32,
    pub function: u16,
    pub unused2: [u8; 2],
    pub param1: u32,
    pub param2: u32,
    pub run_on: u32,
    pub reference: u32,
    pub param3: i32,
    /// On-disk length: 32, or 20/24/28 for FO3/FNV. Fields past it read as 0
    /// and are not written; set it to [`CTDA_LEN`] when emitting FO4.
    pub size: u8,
}

impl Ctda {
    pub fn operator(&self) -> u8 {
        self.type_flags >> 5
    }

    pub fn uses_global(&self) -> bool {
        self.type_flags & FLAG_USE_GLOBAL != 0
    }

    pub fn comparison_f32(&self) -> f32 {
        f32::from_bits(self.comparison)
    }
}

pub fn sizes(game: Game) -> &'static [usize] {
    if game.is_geck() {
        &[20, 24, 28]
    } else {
        &[CTDA_LEN]
    }
}

impl Codec for Ctda {
    type Ctx = Game;

    fn parse(data: &[u8], game: Game) -> Option<Self> {
        if !sizes(game).contains(&data.len()) {
            return None;
        }
        let mut r = Reader::new(data);
        let head = (
            r.u8()?,
            r.array()?,
            r.u32()?,
            r.u16()?,
            r.array()?,
            r.u32()?,
            r.u32()?,
        );
        let mut tail = [0u32; 3];
        for v in &mut tail {
            if !r.is_empty() {
                *v = r.u32()?;
            }
        }
        Some(Self {
            type_flags: head.0,
            unused: head.1,
            comparison: head.2,
            function: head.3,
            unused2: head.4,
            param1: head.5,
            param2: head.6,
            run_on: tail[0],
            reference: tail[1],
            param3: tail[2] as i32,
            size: data.len() as u8,
        })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        let start = out.len();
        self.type_flags.put(out);
        self.unused.put(out);
        self.comparison.put(out);
        self.function.put(out);
        self.unused2.put(out);
        self.param1.put(out);
        self.param2.put(out);
        self.run_on.put(out);
        self.reference.put(out);
        self.param3.put(out);
        out.truncate(start + usize::from(self.size));
    }
}

pub const CTDA: [u8; 4] = *b"CTDA";
pub const CIS1: [u8; 4] = *b"CIS1";
pub const CIS2: [u8; 4] = *b"CIS2";

#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub ctda: crate::Blob<Ctda>,
    pub companions: Vec<([u8; 4], Vec<u8>)>,
}

impl Condition {
    fn companion(&self, sig: [u8; 4]) -> Option<&[u8]> {
        self.companions
            .iter()
            .find(|(s, _)| *s == sig)
            .map(|(_, bytes)| zstring(bytes))
    }

    /// CIS1 string without its NUL terminator.
    pub fn cis1(&self) -> Option<&[u8]> {
        self.companion(CIS1)
    }

    pub fn cis2(&self) -> Option<&[u8]> {
        self.companion(CIS2)
    }

    pub fn to_subrecords(&self) -> Vec<([u8; 4], Vec<u8>)> {
        let mut out = vec![(CTDA, self.ctda.encode())];
        out.extend(self.companions.iter().cloned());
        out
    }
}

fn zstring(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(&[0]).unwrap_or(bytes)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConditionSpan {
    pub start: usize,
    pub end: usize,
    pub condition: Condition,
}

/// Each CTDA owns the CIS1/CIS2 subrecords directly after it; companions with no CTDA before them are not part of any
/// span.
pub fn condition_spans(subrecords: &[([u8; 4], &[u8])], game: Game) -> Vec<ConditionSpan> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < subrecords.len() {
        let (sig, data) = subrecords[i];
        if sig != CTDA {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut companions = Vec::new();
        while let Some(&(sig, data)) = subrecords.get(i)
            && (sig == CIS1 || sig == CIS2)
        {
            companions.push((sig, data.to_vec()));
            i += 1;
        }
        spans.push(ConditionSpan {
            start,
            end: i,
            condition: Condition {
                ctda: crate::Blob::decode(data, game),
                companions,
            },
        });
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RoundTrip, round_trip};

    fn ctda_bytes() -> Vec<u8> {
        let mut b = vec![0x64, 0xAA, 0xBB, 0xCC];
        1.0f32.put(&mut b);
        58u16.put(&mut b);
        b.extend_from_slice(&[0x11, 0x22]);
        for v in [0x0001_2345u32, 7, 2, 0x0000_0014] {
            v.put(&mut b);
        }
        (-1i32).put(&mut b);
        b
    }

    #[test]
    fn ctda_round_trips_and_exposes_fields() {
        let b = ctda_bytes();
        assert_eq!(round_trip::<Ctda>(&b, Game::Fo4), RoundTrip::Exact);
        let c = Ctda::parse(&b, Game::Fo4).unwrap();
        assert_eq!(c.function, 58);
        assert_eq!(c.operator(), 3);
        assert!(c.uses_global());
        assert_eq!(c.comparison_f32(), 1.0);
        assert_eq!(
            round_trip::<Ctda>(&b[..28], Game::Fo4),
            RoundTrip::ParseFailed
        );
    }

    #[test]
    fn geck_sizes_round_trip_and_widen_to_fo4() {
        let b = ctda_bytes();
        for len in [20, 24, 28] {
            assert_eq!(round_trip::<Ctda>(&b[..len], Game::Fnv), RoundTrip::Exact);
        }
        assert_eq!(round_trip::<Ctda>(&b, Game::Fo3), RoundTrip::ParseFailed);
        let mut c = Ctda::parse(&b[..20], Game::Fo3).unwrap();
        assert_eq!((c.run_on, c.reference, c.param3), (0, 0, 0));
        c.size = CTDA_LEN as u8;
        assert_eq!(c.encode().len(), CTDA_LEN);
    }

    #[test]
    fn spans_group_companions() {
        let b = ctda_bytes();
        let subs: Vec<([u8; 4], &[u8])> = vec![
            (*b"CITC", &[2, 0, 0, 0]),
            (CTDA, &b),
            (CIS2, b"Foo\0"),
            (CIS1, b"Bar\0"),
            (CTDA, &b),
            (*b"NEXT", &[]),
        ];
        let spans = condition_spans(&subs, Game::Fo4);
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].start, spans[0].end), (1, 4));
        assert_eq!(spans[0].condition.cis1(), Some(&b"Bar"[..]));
        assert_eq!(spans[0].condition.cis2(), Some(&b"Foo"[..]));
        let re: Vec<_> = spans[0].condition.to_subrecords();
        assert_eq!(re.len(), 3);
        assert_eq!(re[1], (CIS2, b"Foo\0".to_vec()));
        assert_eq!((spans[1].start, spans[1].end), (4, 5));
    }
}
