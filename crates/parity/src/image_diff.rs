use std::path::Path;

use crate::error::ParityError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDiff {
    pub width: u32,
    pub height: u32,
    /// Pixels where some channel differs by more than the tolerance.
    pub differing_pixels: u64,
    pub max_channel_delta: u8,
    /// Location of the first pixel over tolerance, row-major.
    pub first_difference: Option<(u32, u32)>,
}

impl ImageDiff {
    pub fn is_match(&self) -> bool {
        self.differing_pixels == 0
    }
}

/// A channel may differ by up to `tolerance` before the pixel counts as different. Mismatched dimensions are an error,
/// not a diff.
pub fn diff_png(expected: &Path, actual: &Path, tolerance: u8) -> Result<ImageDiff, ParityError> {
    let exp = open_rgba(expected)?;
    let act = open_rgba(actual)?;
    if exp.dimensions() != act.dimensions() {
        return Err(ParityError::ImageSize {
            expected: exp.dimensions(),
            actual: act.dimensions(),
        });
    }
    let (width, height) = exp.dimensions();
    let mut diff = ImageDiff {
        width,
        height,
        differing_pixels: 0,
        max_channel_delta: 0,
        first_difference: None,
    };
    for (x, y, exp_px) in exp.enumerate_pixels() {
        let act_px = act.get_pixel(x, y);
        let delta = exp_px
            .0
            .iter()
            .zip(act_px.0.iter())
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        diff.max_channel_delta = diff.max_channel_delta.max(delta);
        if delta > tolerance {
            diff.differing_pixels += 1;
            diff.first_difference.get_or_insert((x, y));
        }
    }
    Ok(diff)
}

fn open_rgba(path: &Path) -> Result<image::RgbaImage, ParityError> {
    image::open(path)
        .map(|img| img.to_rgba8())
        .map_err(|source| ParityError::Image {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};

    use super::*;

    fn write_png(path: &Path, width: u32, height: u32, fill: Rgba<u8>) {
        RgbaImage::from_pixel(width, height, fill).save(path).unwrap();
    }

    #[test]
    fn single_pixel_difference_respects_tolerance() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        write_png(&a, 4, 4, Rgba([100, 100, 100, 255]));
        let mut changed = RgbaImage::from_pixel(4, 4, Rgba([100, 100, 100, 255]));
        changed.put_pixel(2, 1, Rgba([100, 105, 100, 255]));
        changed.save(&b).unwrap();

        let strict = diff_png(&a, &b, 4).unwrap();
        assert_eq!(strict.differing_pixels, 1);
        assert_eq!(strict.max_channel_delta, 5);
        assert_eq!(strict.first_difference, Some((2, 1)));
        assert!(!strict.is_match());

        let lenient = diff_png(&a, &b, 5).unwrap();
        assert!(lenient.is_match());
        assert_eq!(lenient.max_channel_delta, 5);
    }

    #[test]
    fn alpha_difference_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        write_png(&a, 2, 2, Rgba([0, 0, 0, 255]));
        write_png(&b, 2, 2, Rgba([0, 0, 0, 0]));
        let diff = diff_png(&a, &b, 0).unwrap();
        assert_eq!(diff.differing_pixels, 4);
        assert_eq!(diff.max_channel_delta, 255);
    }

    #[test]
    fn dimension_mismatch_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.png"), dir.path().join("b.png"));
        write_png(&a, 2, 2, Rgba([0, 0, 0, 255]));
        write_png(&b, 3, 2, Rgba([0, 0, 0, 255]));
        let err = diff_png(&a, &b, 0).unwrap_err();
        assert!(matches!(err, ParityError::ImageSize { expected: (2, 2), actual: (3, 2) }), "{err}");
    }
}
