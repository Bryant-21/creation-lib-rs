//! Bethesda voice LIP files (FO3, FNV, Skyrim, FO4).
//!
//! A 12-byte header (`1`, expanded size + 16, kind) precedes a zero-run packed body: a `0` byte and a u16 count stand
//! for that many zero bytes. The expanded body is a u32 frame count, an i32 first frame, a u32 target count (kind 13
//! only), then frame-major f32 weights at 30 fps: one per target followed by 17 modifier channels (blink, brow, look,
//! squint, head).
//!
//! FO3/FNV write kind 1 with 16 implicit viseme targets, Skyrim kind 13 with 16, FO4 kind 13 with 43 phoneme targets.
//! FO4 also reads raw morph-weight LIPs ([`PcapLip`]). The FO3/FNV and Skyrim 16 are the same FaceGen visemes and 17
//! modifiers in the same order, so both remap curve for curve onto FO4's tracks.

pub const MODIFIER_CHANNELS: usize = 17;
pub const LEGACY_KIND: u32 = 1;
pub const TARGETED_KIND: u32 = 13;
pub const LEGACY_TARGETS: u32 = 16;
pub const FO4_TARGETS: u32 = 43;
pub const SKYRIM_TARGETS: u32 = 16;

/// Skyrim's 16 kind-13 targets in file order (Aah, BigAah, BMP, ChJSh, DST, Eee, Eh, FV, i, k, N, Oh,
/// OohQ, R, Th, W) → the FO4 phoneme track (`lipgen::phoneme::NAMES` order) each one names:
/// AA, AE, M, SH, T, IY, EH, F, IH, K, N, OW, UW, R, TH, W.
pub const SKYRIM_TO_FO4_TARGETS: [usize; SKYRIM_TARGETS as usize] = [5, 4, 24, 17, 37, 0, 2, 20, 1, 38, 25, 11, 13, 28, 21, 29];

#[derive(Clone, Debug, PartialEq)]
pub struct Lip {
    pub kind: u32,
    pub first_frame: i32,
    pub targets: u32,
    pub frames: u32,
    pub weights: Vec<f32>,
}

impl Lip {
    pub fn channels(&self) -> usize {
        self.targets as usize + MODIFIER_CHANNELS
    }

    pub fn is_fo4_layout(&self) -> bool {
        self.kind == TARGETED_KIND && self.targets == FO4_TARGETS
    }

    pub fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() < 12 {
            return Err(format!("LIP is {} bytes, shorter than its header", data.len()));
        }
        let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let (version, declared, kind) = (word(0), word(4), word(8));
        if version != 1 {
            return Err(format!("unsupported LIP version {version}"));
        }
        let body = expand(&data[12..])?;
        if body.len() + 16 != declared as usize {
            return Err(format!("LIP expands to {} bytes, header declares {}", body.len(), declared.saturating_sub(16)));
        }
        let field = |at: usize| body.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or("LIP body is truncated");
        let (targets, grid_at) = match kind {
            LEGACY_KIND => (LEGACY_TARGETS, 8),
            TARGETED_KIND => (field(8)?, 12),
            other => return Err(format!("unsupported LIP kind {other}")),
        };
        let (frames, first_frame) = (field(0)?, field(4)? as i32);
        let grid = &body[grid_at.min(body.len())..];
        let channels = targets as usize + MODIFIER_CHANNELS;
        if grid.len() != frames as usize * channels * 4 {
            return Err(format!("LIP grid is {} bytes, expected {frames} frames x {channels} channels", grid.len()));
        }
        let weights = grid.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        Ok(Self { kind, first_frame, targets, frames, weights })
    }

    /// A Skyrim 16-target LIP in FO4's 43-target layout, curve for curve ([`SKYRIM_TO_FO4_TARGETS`]);
    /// the 17 modifier channels carry over. `None` for any other layout.
    pub fn skyrim_to_fo4(&self) -> Option<Lip> {
        if self.kind != TARGETED_KIND || self.targets != SKYRIM_TARGETS {
            return None;
        }
        let (from, to) = (self.channels(), FO4_TARGETS as usize + MODIFIER_CHANNELS);
        let mut weights = vec![0.0; self.frames as usize * to];
        for (old, new) in self.weights.chunks_exact(from).zip(weights.chunks_exact_mut(to)) {
            for (i, &target) in SKYRIM_TO_FO4_TARGETS.iter().enumerate() {
                new[target] = old[i];
            }
            new[FO4_TARGETS as usize..].copy_from_slice(&old[SKYRIM_TARGETS as usize..]);
        }
        Some(Lip { kind: TARGETED_KIND, first_frame: self.first_frame, targets: FO4_TARGETS, frames: self.frames, weights })
    }

    pub fn fnv_to_fo4(&self) -> Option<Lip> {
        if self.kind != LEGACY_KIND || self.targets != LEGACY_TARGETS {
            return None;
        }
        Lip { kind: TARGETED_KIND, ..self.clone() }.skyrim_to_fo4()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(12 + self.weights.len() * 4);
        body.extend_from_slice(&self.frames.to_le_bytes());
        body.extend_from_slice(&self.first_frame.to_le_bytes());
        if self.kind != LEGACY_KIND {
            body.extend_from_slice(&self.targets.to_le_bytes());
        }
        for weight in &self.weights {
            body.extend_from_slice(&weight.to_le_bytes());
        }
        let mut out = Vec::with_capacity(body.len() / 2);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32 + 16).to_le_bytes());
        out.extend_from_slice(&self.kind.to_le_bytes());
        pack_into(&body, &mut out);
        out
    }
}

fn expand(packed: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(packed.len() * 4);
    let mut at = 0;
    while at < packed.len() {
        if packed[at] == 0 {
            let count = packed.get(at + 1..at + 3).ok_or("LIP zero run is truncated")?;
            out.resize(out.len() + u16::from_le_bytes([count[0], count[1]]) as usize, 0);
            at += 3;
        } else {
            out.push(packed[at]);
            at += 1;
        }
    }
    Ok(out)
}

fn pack_into(body: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at < body.len() {
        if body[at] != 0 {
            out.push(body[at]);
            at += 1;
            continue;
        }
        let run = body[at..].iter().take(u16::MAX as usize).take_while(|&&b| b == 0).count();
        out.push(0);
        out.extend_from_slice(&(run as u16).to_le_bytes());
        at += run;
    }
}

/// The LIP inside a FUZ (`FUZE`, version, LIP size, LIP, audio); `None` when it is not a FUZ.
pub fn fuz_lip(fuz: &[u8]) -> Option<&[u8]> {
    if fuz.len() < 12 || &fuz[..4] != b"FUZE" {
        return None;
    }
    let size = u32::from_le_bytes(fuz[8..12].try_into().unwrap()) as usize;
    fuz.get(12..12 + size)
}

pub fn fuz_audio(fuz: &[u8]) -> Option<&[u8]> {
    fuz_lip(fuz).map(|lip| &fuz[12 + lip.len()..])
}

/// A FUZ with the LIP and audio embedded; an empty `lip` gives an audio-only FUZ.
pub fn build_fuz(lip: &[u8], audio: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + lip.len() + audio.len());
    out.extend_from_slice(b"FUZE");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(lip.len() as u32).to_le_bytes());
    out.extend_from_slice(lip);
    out.extend_from_slice(audio);
    out
}

/// FO4's performance-capture LIP: `TOM3`, `u32` file size - 11, `u32` 12, then `u32` frames, `i32` first frame, `u32`
/// channels and frame-major raw f32 morph weights at 30 fps. The game copies a frame straight into the head's
/// animation morph channels (`BSFaceGenMorphData::Morphs` order), with no phoneme table and no modifiers. Vanilla
/// writes 53 channels: the 50 morphs, then 3 always zero.
#[derive(Clone, Debug, PartialEq)]
pub struct PcapLip {
    pub first_frame: i32,
    pub channels: u32,
    pub frames: u32,
    pub weights: Vec<f32>,
}

pub const PCAP_MAGIC: &[u8; 4] = b"TOM3";
pub const PCAP_CHANNELS: u32 = 53;
const PCAP_HEADER: usize = 24;

impl PcapLip {
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() < PCAP_HEADER || &data[..4] != PCAP_MAGIC {
            return Err("not a TOM3 LIP".into());
        }
        let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let (frames, first_frame, channels) = (word(12), word(16) as i32, word(20));
        let grid = &data[PCAP_HEADER..];
        if grid.len() != frames as usize * channels as usize * 4 {
            return Err(format!("TOM3 grid is {} bytes, expected {frames} frames x {channels} channels", grid.len()));
        }
        let weights = grid.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        Ok(Self { first_frame, channels, frames, weights })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let size = PCAP_HEADER + self.weights.len() * 4;
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(PCAP_MAGIC);
        out.extend_from_slice(&(size as u32 - 11).to_le_bytes());
        out.extend_from_slice(&12u32.to_le_bytes());
        out.extend_from_slice(&self.frames.to_le_bytes());
        out.extend_from_slice(&self.first_frame.to_le_bytes());
        out.extend_from_slice(&self.channels.to_le_bytes());
        for weight in &self.weights {
            out.extend_from_slice(&weight.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcap_lip_matches_the_vanilla_header_and_round_trips() {
        let lip = PcapLip { first_frame: -12, channels: PCAP_CHANNELS, frames: 2, weights: (0..106).map(|i| i as f32 / 106.0).collect() };
        let bytes = lip.to_bytes();
        assert_eq!(&bytes[..12], &[b'T', b'O', b'M', b'3', 0xb5, 0x01, 0, 0, 12, 0, 0, 0]);
        assert_eq!(bytes.len(), 24 + 106 * 4);
        assert_eq!(PcapLip::parse(&bytes).unwrap(), lip);
        assert!(PcapLip::parse(&bytes[..bytes.len() - 4]).is_err());
        assert!(PcapLip::parse(&Lip { kind: TARGETED_KIND, first_frame: 0, targets: 43, frames: 0, weights: vec![] }.to_bytes()).is_err());
    }

    #[test]
    fn skyrim_curves_move_to_their_fo4_phoneme_tracks_and_keep_the_modifiers() {
        let channels = (SKYRIM_TARGETS as usize) + MODIFIER_CHANNELS;
        let weights = (0..2 * channels).map(|i| (i % channels) as f32 + 1.0).collect();
        let skyrim = Lip { kind: TARGETED_KIND, first_frame: -3, targets: SKYRIM_TARGETS, frames: 2, weights };
        let fo4 = skyrim.skyrim_to_fo4().unwrap();
        assert!(fo4.is_fo4_layout());
        let frame = &fo4.weights[fo4.channels()..];
        assert_eq!((frame[24], frame[29], frame[3], frame[43], frame[59]), (3.0, 16.0, 0.0, 17.0, 33.0));
        assert_eq!(Lip::parse(&fo4.to_bytes()).unwrap(), fo4);
        assert!(fo4.skyrim_to_fo4().is_none());
        let fnv = Lip { kind: LEGACY_KIND, ..skyrim.clone() };
        assert_eq!(fnv.fnv_to_fo4(), Some(fo4));
        assert!(skyrim.fnv_to_fo4().is_none());
    }

    fn sample(kind: u32, targets: u32, frames: u32) -> Lip {
        let channels = targets as usize + MODIFIER_CHANNELS;
        let weights = (0..frames as usize * channels).map(|i| if i % 5 == 0 { 0.25 * (i % 7) as f32 } else { 0.0 }).collect();
        Lip { kind, first_frame: -5, targets, frames, weights }
    }

    #[test]
    fn long_zero_runs_split() {
        let lip = Lip { kind: TARGETED_KIND, first_frame: 0, targets: FO4_TARGETS, frames: 400, weights: vec![0.0; 400 * 60] };
        let bytes = lip.to_bytes();
        assert_eq!(Lip::parse(&bytes).unwrap(), lip);
    }

    #[test]
    fn rejects_bad_input() {
        let good = sample(LEGACY_KIND, LEGACY_TARGETS, 4).to_bytes();
        let mut wrong_size = good.clone();
        wrong_size[4] ^= 1;
        let mut wrong_kind = good.clone();
        wrong_kind[8] = 9;
        for bad in [&good[..8], &good[..good.len() - 1], &wrong_size[..], &wrong_kind[..]] {
            assert!(Lip::parse(bad).is_err());
        }
    }

    #[test]
    fn finds_the_lip_in_a_fuz() {
        let lip = sample(TARGETED_KIND, FO4_TARGETS, 2).to_bytes();
        let mut fuz = b"FUZE".to_vec();
        fuz.extend_from_slice(&1u32.to_le_bytes());
        fuz.extend_from_slice(&(lip.len() as u32).to_le_bytes());
        fuz.extend_from_slice(&lip);
        fuz.extend_from_slice(b"RIFF");
        assert_eq!(fuz_lip(&fuz), Some(&lip[..]));
        assert_eq!(fuz_lip(b"RIFF...."), None);
        assert_eq!(build_fuz(&lip, b"RIFF"), fuz);
        assert_eq!(fuz_audio(&fuz), Some(&b"RIFF"[..]));
        assert_eq!(fuz_lip(&build_fuz(&[], b"RIFF")), Some(&[][..]));
    }
}
