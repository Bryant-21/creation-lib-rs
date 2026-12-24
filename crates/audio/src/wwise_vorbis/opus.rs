//! Wwise Opus (`fmt` codec 0x3041) as a standard Ogg Opus stream, for any Opus decoder.
//!
//! The WEM keeps raw Opus packets back to back in `data`, each packet's size in the `seek` table (u16 per
//! packet), and in its 0x12 `fmt` extension the sample count (+0x18), the packet count (+0x1C) and the
//! encoder delay (+0x20, Ogg Opus pre-skip). Packets decode at 48 kHz in 20 ms frames.

use super::ogg::OggWriter;

pub const WWISE_OPUS: u16 = 0x3041;
const FRAME_SAMPLES: u64 = 960;

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or_else(|| format!("WEM is truncated at {at:#x}"))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| format!("WEM is truncated at {at:#x}"))
}

pub fn is_wwise_opus(wem: &[u8]) -> bool {
    chunks(wem).ok().and_then(|chunks| chunks.into_iter().find(|(id, _)| id == b"fmt ")).is_some_and(|(_, fmt)| u16_at(fmt, 0).ok() == Some(WWISE_OPUS))
}

pub fn wem_opus_seconds(wem: &[u8]) -> Option<f64> {
    let chunks = chunks(wem).ok()?;
    let fmt = chunks.into_iter().find(|(id, _)| id == b"fmt ")?.1;
    (u16_at(fmt, 0).ok()? == WWISE_OPUS).then_some(())?;
    Some(u32_at(fmt, 0x18).ok()? as f64 / u32_at(fmt, 4).ok().filter(|rate| *rate > 0)? as f64)
}

fn chunks(wem: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, String> {
    if wem.get(..4) != Some(b"RIFF") || wem.get(8..12) != Some(b"WAVE") {
        return Err("not a RIFF WAVE file".into());
    }
    let mut out = Vec::new();
    let mut at = 12;
    while let Some(id) = wem.get(at..at + 4) {
        let size = u32_at(wem, at + 4)? as usize;
        let body = wem.get(at + 8..at + 8 + size).ok_or("WEM chunk runs past the end of the file")?;
        out.push((id.try_into().unwrap(), body));
        at += 8 + size + size % 2;
    }
    Ok(out)
}

pub fn wem_opus_to_ogg(wem: &[u8]) -> Result<Vec<u8>, String> {
    let chunks = chunks(wem)?;
    let find = |id: &[u8; 4]| chunks.iter().find(|(chunk, _)| chunk == id).map(|(_, body)| *body);
    let fmt = find(b"fmt ").ok_or("missing fmt chunk")?;
    if u16_at(fmt, 0)? != WWISE_OPUS {
        return Err(format!("codec 0x{:04X} is not Wwise Opus", u16_at(fmt, 0)?));
    }
    let channels = u16_at(fmt, 2)?;
    if channels == 0 || channels > 2 {
        return Err(format!("Wwise Opus with {channels} channels needs a channel mapping table"));
    }
    let (samples, packets, pre_skip) = (u32_at(fmt, 0x18)? as u64, u32_at(fmt, 0x1C)? as usize, u16_at(fmt, 0x20)?);
    let seek = find(b"seek").ok_or("missing seek table")?;
    let data = find(b"data").ok_or("missing data chunk")?;
    let mut ogg = OggWriter::new(0x4F50_5553);
    let mut head = b"OpusHead".to_vec();
    head.push(1);
    head.push(channels as u8);
    head.extend(pre_skip.to_le_bytes());
    head.extend(u32_at(fmt, 4)?.to_le_bytes());
    head.extend([0, 0, 0]);
    ogg.packet(&head, 0);
    ogg.flush();
    let mut tags = b"OpusTags".to_vec();
    tags.extend(5u32.to_le_bytes());
    tags.extend(b"Wwise");
    tags.extend(0u32.to_le_bytes());
    ogg.packet(&tags, 0);
    ogg.flush();
    let end = samples + u64::from(pre_skip);
    let mut at = 0;
    for packet in 0..packets {
        let size = u16_at(seek, packet * 2)? as usize;
        let body = data.get(at..at + size).ok_or("Opus packet runs past the data chunk")?;
        at += size;
        ogg.packet(body, ((packet as u64 + 1) * FRAME_SAMPLES).min(end));
    }
    Ok(ogg.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wwise_vorbis::ogg::tests::read_pages;

    #[test]
    fn packets_follow_the_seek_table_and_the_last_granule_ends_at_the_sample_count() {
        let mut fmt = Vec::new();
        fmt.extend(WWISE_OPUS.to_le_bytes());
        fmt.extend(1u16.to_le_bytes());
        fmt.extend(48000u32.to_le_bytes());
        fmt.extend([0; 8]);
        fmt.extend(18u16.to_le_bytes());
        fmt.extend([0; 6]);
        fmt.extend(1000u32.to_le_bytes());
        fmt.extend(2u32.to_le_bytes());
        fmt.extend(312u16.to_le_bytes());
        fmt.extend([1, 0]);
        let mut riff = b"WAVE".to_vec();
        for (id, body) in [(b"fmt ", fmt), (b"seek", vec![3, 0, 2, 0]), (b"data", vec![9, 9, 9, 7, 7])] {
            riff.extend(id);
            riff.extend((body.len() as u32).to_le_bytes());
            riff.extend(body);
        }
        let mut wem = b"RIFF".to_vec();
        wem.extend((riff.len() as u32).to_le_bytes());
        wem.extend(riff);
        assert!(is_wwise_opus(&wem));
        assert_eq!(wem_opus_seconds(&wem), Some(1000.0 / 48000.0));
        let pages = read_pages(&wem_opus_to_ogg(&wem).unwrap());
        assert_eq!(&pages[0].body[..8], b"OpusHead");
        assert_eq!(u16::from_le_bytes([pages[0].body[10], pages[0].body[11]]), 312);
        let last = pages.last().unwrap();
        assert_eq!((last.body.as_slice(), last.granule), (&[9, 9, 9, 7, 7][..], 1312));
    }
}
