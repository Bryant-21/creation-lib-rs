//! PRPS actor-value properties: FO4 rows are `u32 AVIF, f32 value` (8 bytes), FO76 rows add a `u32 curve table`
//! FormID (12 bytes). Starfield writes the curve table from form version 152 on (xEdit `wbFromVersion(152, ...)`), so
//! its records mix both widths. Skyrim/FO3/FNV have no PRPS.

use crate::io::{Put, Reader};
use crate::{Codec, Game};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Row {
    pub actor_value: u32,
    pub value: f32,
    /// FO76 and Starfield >= v152 only; `None` in 8-byte rows.
    pub curve_table: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prps {
    pub curve_tables: bool,
    pub rows: Vec<Row>,
}

/// Whether PRPS rows in a record of this game and form version (header bytes 20..22) carry a curve table.
pub fn has_curve_tables(game: Game, form_version: u16) -> bool {
    match game {
        Game::Fo76 => true,
        Game::Starfield => form_version >= 152,
        _ => false,
    }
}

impl Codec for Prps {
    /// Source game and the host record's form version.
    type Ctx = (Game, u16);

    fn parse(data: &[u8], (game, form_version): (Game, u16)) -> Option<Self> {
        let curve_tables = has_curve_tables(game, form_version);
        let row_len = if curve_tables { 12 } else { 8 };
        if !data.len().is_multiple_of(row_len) {
            return None;
        }
        let mut r = Reader::new(data);
        let mut rows = Vec::with_capacity(data.len() / row_len);
        while !r.is_empty() {
            rows.push(Row {
                actor_value: r.u32()?,
                value: r.f32()?,
                curve_table: if curve_tables { Some(r.u32()?) } else { None },
            });
        }
        Some(Self { curve_tables, rows })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        for row in &self.rows {
            row.actor_value.put(out);
            row.value.put(out);
            if self.curve_tables {
                row.curve_table.unwrap_or(0).put(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RoundTrip, round_trip};

    #[test]
    fn row_sizes_per_game() {
        let fo4 = [1u8, 0, 0, 0, 0, 0, 0x80, 0x3F];
        assert_eq!(round_trip::<Prps>(&fo4, (Game::Fo4, 131)), RoundTrip::Exact);
        assert_eq!(
            round_trip::<Prps>(&fo4, (Game::Fo76, 0)),
            RoundTrip::ParseFailed
        );
        let fo76 = [1u8, 0, 0, 0, 0, 0, 0x80, 0x3F, 9, 0, 0, 0];
        let p = Prps::parse(&fo76, (Game::Fo76, 0)).unwrap();
        assert_eq!(p.rows[0].curve_table, Some(9));
        assert_eq!(p.encode(), fo76);
        assert_eq!(
            round_trip::<Prps>(&fo4, (Game::Starfield, 151)),
            RoundTrip::Exact
        );
        assert_eq!(
            round_trip::<Prps>(&fo76, (Game::Starfield, 152)),
            RoundTrip::Exact
        );
    }
}
