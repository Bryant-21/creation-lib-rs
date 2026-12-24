//! MODS on FO4/FO76/Starfield model hosts: a 4-byte MSWP material-swap FormID.
//! Skyrim/FO3/FNV use the same signature for alternate textures (a different
//! layout), so the corpus gate does not run this codec on those games.

use crate::Codec;
use crate::io::{Put, Reader};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mods {
    pub material_swap: u32,
}

impl Codec for Mods {
    type Ctx = ();

    fn parse(data: &[u8], _: ()) -> Option<Self> {
        if data.len() != 4 {
            return None;
        }
        Some(Self {
            material_swap: Reader::new(data).u32()?,
        })
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        self.material_swap.put(out);
    }
}
