//! b21clip: one sampled clip per file, little endian. Layout is documented in mods/fusion-framework-fo4/docs/animation-bridge.md ("b21clip format").

pub const MAGIC: &[u8; 4] = b"B21C";

#[derive(Debug, Clone, PartialEq)]
pub enum Channel<const N: usize> {
    Absent,
    Constant([f32; N]),
    Sampled(Vec<[f32; N]>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub bone: String,
    pub translation: Channel<3>,
    /// Quaternions as w, x, y, z.
    pub rotation: Channel<4>,
    pub scale: Channel<1>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub time: f32,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub duration: f32,
    pub frame_count: u32,
    pub accumulation_root: String,
    pub tracks: Vec<Track>,
    pub events: Vec<Event>,
}

const ABSENT: u8 = 0;
const CONSTANT: u8 = 1;
const SAMPLED: u8 = 2;

fn put_str(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u16).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn put_f32s(out: &mut Vec<u8>, values: &[f32]) {
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

pub fn quantize_unit(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

pub fn dequantize_unit(value: i16) -> f32 {
    f32::from(value) / 32767.0
}

pub fn write(clip: &Clip) -> Vec<u8> {
    let frames = clip.frame_count as usize;
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&clip.duration.to_le_bytes());
    out.extend_from_slice(&clip.frame_count.to_le_bytes());
    put_str(&mut out, &clip.accumulation_root);
    out.extend_from_slice(&(clip.tracks.len() as u16).to_le_bytes());
    for track in &clip.tracks {
        put_str(&mut out, &track.bone);
        let mode = |sampled: bool, constant: bool| if sampled { SAMPLED } else if constant { CONSTANT } else { ABSENT };
        out.push(mode(matches!(track.translation, Channel::Sampled(_)), matches!(track.translation, Channel::Constant(_))));
        out.push(mode(matches!(track.rotation, Channel::Sampled(_)), matches!(track.rotation, Channel::Constant(_))));
        out.push(mode(matches!(track.scale, Channel::Sampled(_)), matches!(track.scale, Channel::Constant(_))));
        match &track.translation {
            Channel::Absent => {}
            Channel::Constant(value) => put_f32s(&mut out, value),
            Channel::Sampled(values) => {
                assert_eq!(values.len(), frames);
                values.iter().for_each(|value| put_f32s(&mut out, value));
            }
        }
        match &track.rotation {
            Channel::Absent => {}
            Channel::Constant(value) => put_f32s(&mut out, value),
            Channel::Sampled(values) => {
                assert_eq!(values.len(), frames);
                for value in values {
                    for component in value {
                        out.extend_from_slice(&quantize_unit(*component).to_le_bytes());
                    }
                }
            }
        }
        match &track.scale {
            Channel::Absent => {}
            Channel::Constant(value) => put_f32s(&mut out, value),
            Channel::Sampled(values) => {
                assert_eq!(values.len(), frames);
                values.iter().for_each(|value| put_f32s(&mut out, value));
            }
        }
    }
    out.extend_from_slice(&(clip.events.len() as u16).to_le_bytes());
    for event in &clip.events {
        out.extend_from_slice(&event.time.to_le_bytes());
        put_str(&mut out, &event.text);
    }
    out
}

/// Reference reader: mirrors the C++ BridgeClip reader.
pub fn read(bytes: &[u8]) -> Result<Clip, String> {
    let mut cursor = 0usize;
    let mut take = |count: usize| -> Result<&[u8], String> {
        let slice = bytes.get(cursor..cursor + count).ok_or("truncated b21clip")?;
        cursor += count;
        Ok(slice)
    };
    if take(4)? != MAGIC {
        return Err("bad b21clip magic".into());
    }
    macro_rules! f32 { () => { f32::from_le_bytes(take(4)?.try_into().unwrap()) } }
    macro_rules! u16 { () => { u16::from_le_bytes(take(2)?.try_into().unwrap()) } }
    macro_rules! string { () => {{ let len = u16!() as usize; String::from_utf8(take(len)?.to_vec()).map_err(|e| e.to_string())? }} }
    let duration = f32!();
    let frame_count = u32::from_le_bytes(take(4)?.try_into().unwrap());
    let accumulation_root = string!();
    let track_count = u16!();
    let mut tracks = Vec::with_capacity(track_count as usize);
    for _ in 0..track_count {
        let bone = string!();
        let modes = take(3)?.to_vec();
        let translation = match modes[0] {
            ABSENT => Channel::Absent,
            CONSTANT => Channel::Constant([f32!(), f32!(), f32!()]),
            SAMPLED => Channel::Sampled((0..frame_count).map(|_| Ok([f32!(), f32!(), f32!()])).collect::<Result<_, String>>()?),
            other => return Err(format!("bad channel mode {other}")),
        };
        let rotation = match modes[1] {
            ABSENT => Channel::Absent,
            CONSTANT => Channel::Constant([f32!(), f32!(), f32!(), f32!()]),
            SAMPLED => Channel::Sampled(
                (0..frame_count)
                    .map(|_| {
                        let mut value = [0.0; 4];
                        for component in &mut value {
                            *component = dequantize_unit(i16::from_le_bytes(take(2)?.try_into().unwrap()));
                        }
                        Ok(value)
                    })
                    .collect::<Result<_, String>>()?,
            ),
            other => return Err(format!("bad channel mode {other}")),
        };
        let scale = match modes[2] {
            ABSENT => Channel::Absent,
            CONSTANT => Channel::Constant([f32!()]),
            SAMPLED => Channel::Sampled((0..frame_count).map(|_| Ok([f32!()])).collect::<Result<_, String>>()?),
            other => return Err(format!("bad channel mode {other}")),
        };
        tracks.push(Track { bone, translation, rotation, scale });
    }
    let event_count = u16!();
    let mut events = Vec::with_capacity(event_count as usize);
    for _ in 0..event_count {
        let time = f32!();
        let text = string!();
        events.push(Event { time, text });
    }
    if cursor != bytes.len() {
        return Err("trailing bytes after b21clip".into());
    }
    Ok(Clip { duration, frame_count, accumulation_root, tracks, events })
}
