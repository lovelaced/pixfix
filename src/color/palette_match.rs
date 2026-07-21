//! Nearest-palette-color matching with hyAB distance and per-unique-color
//! memoization.

use image::{Rgba, RgbaImage};
use palette::Oklab;
use std::collections::HashMap;

use crate::color::oklab::{oklab_hyab, rgba_to_oklab};

/// Snaps pixels to a fixed palette.
///
/// Distance is hyAB (see [`oklab_hyab`]): in the sparse-palette regime the
/// city-block lightness term tracks perception better than Euclidean OKLAB.
/// Lookups are memoized per unique RGB — post-snap images have a few hundred
/// uniques, so the expensive sRGB→OKLAB conversion and palette scan run per
/// unique color, not per pixel.
///
/// Alpha policy: pixels with alpha 0 are untouched; all others are
/// color-matched with their alpha preserved. There is no transparent palette
/// slot — transparency only ever comes from input alpha and background
/// removal.
pub struct PaletteMatcher {
    palette_oklab: Vec<Oklab>,
    palette_rgba: Vec<Rgba<u8>>,
    cache: HashMap<[u8; 3], usize>,
}

impl PaletteMatcher {
    pub fn new(palette_rgb: &[[u8; 3]]) -> Self {
        Self::from_parts(palette_to_oklab(palette_rgb), palette_to_rgba(palette_rgb))
    }

    pub fn from_parts(palette_oklab: Vec<Oklab>, palette_rgba: Vec<Rgba<u8>>) -> Self {
        assert_eq!(palette_oklab.len(), palette_rgba.len());
        assert!(!palette_oklab.is_empty(), "palette must not be empty");
        Self {
            palette_oklab,
            palette_rgba,
            cache: HashMap::new(),
        }
    }

    /// Nearest palette entry for an RGB color: (palette index, RGBA).
    pub fn nearest(&mut self, rgb: [u8; 3]) -> (usize, Rgba<u8>) {
        let idx = match self.cache.get(&rgb) {
            Some(&idx) => idx,
            None => {
                let p_ok = rgba_to_oklab(Rgba([rgb[0], rgb[1], rgb[2], 255]));
                let idx = self
                    .palette_oklab
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        oklab_hyab(p_ok, **a).total_cmp(&oklab_hyab(p_ok, **b))
                    })
                    .map(|(i, _)| i)
                    .unwrap();
                self.cache.insert(rgb, idx);
                idx
            }
        };
        (idx, self.palette_rgba[idx])
    }

    /// Snap every non-transparent pixel to the palette, preserving alpha.
    /// Returns the number of unique colors encountered (cache size).
    pub fn snap_image(&mut self, image: &mut RgbaImage) -> usize {
        for pixel in image.pixels_mut() {
            if pixel[3] == 0 {
                continue;
            }
            let (_, matched) = self.nearest([pixel[0], pixel[1], pixel[2]]);
            *pixel = Rgba([matched[0], matched[1], matched[2], pixel[3]]);
        }
        self.cache.len()
    }
}

/// Convert a palette of RGB colors to OKLAB.
pub fn palette_to_oklab(palette: &[[u8; 3]]) -> Vec<Oklab> {
    palette
        .iter()
        .map(|c| rgba_to_oklab(Rgba([c[0], c[1], c[2], 255])))
        .collect()
}

/// Convert a palette of RGB colors to RGBA (fully opaque).
pub fn palette_to_rgba(palette: &[[u8; 3]]) -> Vec<Rgba<u8>> {
    palette
        .iter()
        .map(|c| Rgba([c[0], c[1], c[2], 255]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snap_to_exact_palette_colors() {
        let palette = [[255u8, 0, 0], [0, 0, 255]];
        let mut matcher = PaletteMatcher::new(&palette);

        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, Rgba([250, 10, 10, 255])); // near red
        img.put_pixel(1, 0, Rgba([10, 10, 250, 128])); // near blue, semi-alpha

        matcher.snap_image(&mut img);
        assert_eq!(*img.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        // Color snapped, alpha preserved
        assert_eq!(*img.get_pixel(1, 0), Rgba([0, 0, 255, 128]));
    }

    #[test]
    fn test_transparent_pixels_untouched() {
        let palette = [[255u8, 0, 0]];
        let mut matcher = PaletteMatcher::new(&palette);
        let mut img = RgbaImage::from_pixel(1, 1, Rgba([12, 34, 56, 0]));
        matcher.snap_image(&mut img);
        assert_eq!(*img.get_pixel(0, 0), Rgba([12, 34, 56, 0]));
    }

    #[test]
    fn test_hyab_matches_brute_force() {
        // Parity check: the memoized matcher agrees with a direct hyAB scan.
        let palette = [
            [0u8, 0, 0],
            [255, 255, 255],
            [200, 40, 40],
            [40, 60, 200],
            [30, 120, 60],
            [230, 200, 60],
        ];
        let mut matcher = PaletteMatcher::new(&palette);
        let oklabs = palette_to_oklab(&palette);

        let mut seed = 7u32;
        for _ in 0..1000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let rgb = [(seed >> 8) as u8, (seed >> 16) as u8, (seed >> 24) as u8];
            let p_ok = rgba_to_oklab(Rgba([rgb[0], rgb[1], rgb[2], 255]));
            let expected = oklabs
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| oklab_hyab(p_ok, **a).total_cmp(&oklab_hyab(p_ok, **b)))
                .map(|(i, _)| i)
                .unwrap();
            assert_eq!(matcher.nearest(rgb).0, expected);
        }
    }

    #[test]
    fn test_hyab_prefers_matching_lightness() {
        // A dark saturated blue must snap to dark navy, not to a mid-gray
        // whose Euclidean OKLAB distance is competitive via chroma.
        let navy = [20u8, 24, 60];
        let gray = [95u8, 95, 105];
        let mut matcher = PaletteMatcher::new(&[navy, gray]);
        let (idx, _) = matcher.nearest([25, 30, 90]);
        assert_eq!(idx, 0, "dark blue should match navy on lightness");
    }
}
