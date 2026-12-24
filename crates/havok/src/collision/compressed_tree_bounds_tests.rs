use super::*;

#[test]
fn node_quantization_matches_fo4_at_rounding_boundaries() {
    // OG's SIMD decoder reconstructs nibble 11 one ULP above this coordinate.
    let point = f32::from_bits(0x3f09_0fdb);
    assert_eq!(pack_compressed_axis(0.0, 1.0, point, 1.0), 0xa0);
    assert_eq!(pack_compressed_axis(-1.0, 0.0, -1.0, -point), 0x0a);

    let (min, _) = unpack_compressed_axis(0.0, 11.0, 0x10);
    assert_eq!(min, 11.0 * (1.0_f32 / 226.0));
}

#[test]
fn both_nibbles_choose_the_tightest_representable_bounds() {
    for (lo, hi) in [(-20.0, 10.0), (0.0, 1.0), (9999.0, 9999.001)] {
        for low in 0..=32 {
            for high in low..=32 {
                let min = lo + (hi - lo) * (low as f32 / 32.0);
                let max = lo + (hi - lo) * (high as f32 / 32.0);
                let lower = (0..16)
                    .rfind(|n| unpack_compressed_axis(lo, hi, n << 4).0 <= min)
                    .unwrap();
                let upper = (0..16)
                    .rfind(|n| unpack_compressed_axis(lo, hi, *n).1 >= max)
                    .unwrap();
                assert_eq!(pack_compressed_axis(lo, hi, min, max), (lower << 4) | upper);
            }
        }
    }
}
