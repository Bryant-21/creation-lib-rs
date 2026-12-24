//! Pins deflate output so a flate2 backend swap cannot silently change shipped archive/record bytes.
use flate2::{Compress, Compression, write::ZlibEncoder};
use std::io::Write;

fn sample() -> Vec<u8> {
    let mut state = 0x1234_5678_u32;
    let mut out = Vec::with_capacity(300_000);
    while out.len() < 300_000 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let run = (state >> 28) as usize + 1;
        let byte = if state & 0x0010_0000 != 0 { (state >> 8) as u8 } else { b"BA2 record payload "[(state >> 12) as usize % 19] };
        out.extend(std::iter::repeat(byte).take(run));
    }
    out
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3))
}

fn deflate(level: u32, window_bits: u8) -> (usize, u64) {
    let mut encoder = ZlibEncoder::new_with_compress(Vec::new(), Compress::new_with_window_bits(Compression::new(level), true, window_bits));
    encoder.write_all(&sample()).unwrap();
    let bytes = encoder.finish().unwrap();
    (bytes.len(), fnv(&bytes))
}

#[test]
fn deflate_bytes_match_golden() {
    let got: Vec<_> = [(1, 12), (6, 12), (9, 12), (1, 15), (6, 15), (9, 15)].iter().map(|&(l, w)| deflate(l, w)).collect();
    println!("{got:?}");
    assert_eq!(got, GOLDEN);
}

const GOLDEN: [(usize, u64); 6] = [(104741, 4941154901254283016), (72267, 2127055871232238507), (66749, 5485002233177464416), (113284, 11738912597812823514), (73147, 7923125897769269515), (67285, 4845391674380332051)];
