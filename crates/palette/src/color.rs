//! Hand ports of the colour conversions taken from cv2 and skimage.

/// `cv2.cvtColor(rgb, COLOR_RGB2HSV)` hue channel for 8-bit input (0..=179), using OpenCV's
/// fixed-point tables so values match bit for bit.
pub fn hue_u8([r, g, b]: [u8; 3]) -> u8 {
    const SHIFT: i32 = 12;
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let v = r.max(g).max(b);
    let diff = v - r.min(g).min(b);
    let hdiv = if diff == 0 {
        0
    } else {
        (((180i64 << SHIFT) as f64) / (6.0 * diff as f64)).round_ties_even() as i32
    };
    let vr = if v == r { -1 } else { 0 };
    let vg = if v == g { -1 } else { 0 };
    let mut h = (vr & (g - b)) + (!vr & ((vg & (b - r + 2 * diff)) + (!vg & (r - g + 4 * diff))));
    h = (h * hdiv + (1 << (SHIFT - 1))) >> SHIFT;
    if h < 0 {
        h += 180;
    }
    h as u8
}

/// CIE L* of an sRGB colour (D65, 2 degrees), as `skimage.color.rgb2lab` computes it.
pub fn lab_l(rgb: [u8; 3]) -> f32 {
    let lin = |c: u8| {
        let c = (c as f32 / 255.0) as f64;
        if c > 0.04045 { ((c + 0.055) / 1.055).powf(2.4) } else { c / 12.92 }
    };
    let (r, g, b) = (lin(rgb[0]), lin(rgb[1]), lin(rgb[2]));
    let y = 0.212671 * r + 0.715160 * g + 0.072169 * b;
    let fy = if y > 0.008856 { y.cbrt() } else { 7.787 * y + 16.0 / 116.0 };
    (116.0 * fy - 16.0) as f32
}
