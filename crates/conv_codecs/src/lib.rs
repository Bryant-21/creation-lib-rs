//! Byte-exact codecs for the subrecord blobs the conversion edits by hand.
//!
//! Every codec has a strict `parse` (typed view or `None`) and an `encode`. [`Blob::decode`] wraps them so
//! `decode(x).encode() == x` holds for every input: anything the strict parse does not understand, or that would not
//! re-encode identically, is kept as opaque bytes.

pub mod corpus;
pub mod ctda;
mod io;
pub mod mods;
pub mod nvnm;
pub mod obts;
pub mod prps;
pub mod vmad;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Game {
    Fo4,
    Fo76,
    SkyrimSe,
    Fo3,
    Fnv,
    Starfield,
}

impl Game {
    /// Gamebryo-era games: no VMAD/OBTS/OMOD/NVNM, 28-byte CTDA.
    pub fn is_geck(self) -> bool {
        matches!(self, Self::Fo3 | Self::Fnv)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "fo4" => Self::Fo4,
            "fo76" => Self::Fo76,
            "sse" | "skyrimse" => Self::SkyrimSe,
            "fo3" => Self::Fo3,
            "fnv" => Self::Fnv,
            "sf" | "starfield" => Self::Starfield,
            _ => return None,
        })
    }
}

/// `Ctx` carries what the layout depends on (the game, the host record signature).
pub trait Codec: Sized {
    type Ctx: Copy;
    fn parse(data: &[u8], ctx: Self::Ctx) -> Option<Self>;
    fn encode_into(&self, out: &mut Vec<u8>);

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Blob<T> {
    Typed(T),
    Opaque(Vec<u8>),
}

impl<T: Codec> Blob<T> {
    pub fn decode(data: &[u8], ctx: T::Ctx) -> Self {
        match T::parse(data, ctx) {
            Some(value) if value.encode() == data => Self::Typed(value),
            _ => Self::Opaque(data.to_vec()),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Typed(value) => value.encode(),
            Self::Opaque(bytes) => bytes.clone(),
        }
    }

    pub fn typed(&self) -> Option<&T> {
        match self {
            Self::Typed(value) => Some(value),
            Self::Opaque(_) => None,
        }
    }

    pub fn typed_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::Typed(value) => Some(value),
            Self::Opaque(_) => None,
        }
    }
}

/// How a strict parse re-encodes against the input; the corpus gate counts these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundTrip {
    Exact,
    ParseFailed,
    Mismatch,
}

pub fn round_trip<T: Codec>(data: &[u8], ctx: T::Ctx) -> RoundTrip {
    match T::parse(data, ctx) {
        None => RoundTrip::ParseFailed,
        Some(value) if value.encode() == data => RoundTrip::Exact,
        Some(_) => RoundTrip::Mismatch,
    }
}
