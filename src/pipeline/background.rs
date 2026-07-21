use crate::error::Result;
use image::{Rgba, RgbaImage};
use palette::Oklab;
use tracing::info;

use crate::color::oklab::{is_between_oklab, oklab_distance, rgba_to_oklab};
use crate::image_util::flood::flood_fill_from_border;
use crate::image_util::histogram::ColorHistogram;

/// Configuration for background detection and removal.
#[derive(Debug, Clone)]
pub struct BackgroundConfig {
    /// Whether background removal is enabled.
    pub enabled: bool,
    /// Explicit background color (if None, auto-detect from border pixels).
    pub bg_color: Option<[u8; 3]>,
    /// Minimum fraction of border pixels the winning color cluster must
    /// cover for auto-detection (0.0-1.0).
    pub border_threshold: f32,
    /// OKLAB distance threshold for considering a pixel "background color".
    pub color_tolerance: f32,
    /// Use flood-fill from the border instead of global replacement.
    pub flood_fill: bool,
    /// Absorb the 1px AA fringe between background and sprite into the
    /// mask (pixels that interpolate between the two).
    pub defringe: bool,
    /// Chroma keys: colors removed globally (everywhere in the image, no
    /// flood fill, no border detection) within `chroma_tolerance`. Runs
    /// independently of `enabled` and combines with it.
    pub chroma_keys: Vec<[u8; 3]>,
    /// OKLAB match tolerance for chroma keys.
    pub chroma_tolerance: f32,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bg_color: None,
            border_threshold: 0.4,
            color_tolerance: 0.05,
            flood_fill: true,
            defringe: true,
            chroma_keys: Vec::new(),
            chroma_tolerance: 0.05,
        }
    }
}

/// A detected (or explicitly given) background.
#[derive(Debug, Clone, Copy)]
pub struct DetectedBackground {
    /// The heaviest actual border color of the winning cluster (for
    /// reporting).
    pub color: Rgba<u8>,
    /// Weighted OKLAB mean of the cluster — what pixels are matched against.
    pub center: Oklab,
    /// Fraction of border pixels the cluster covers.
    pub coverage: f32,
    /// Match tolerance for the fill: at least the configured tolerance,
    /// stretched up to 2x when the cluster itself is that spread out
    /// (gradient/vignette backgrounds).
    pub fill_tolerance: f32,
}

/// Detect the background color by clustering border pixels in OKLAB.
///
/// AI backgrounds are rarely bit-flat — a subtle vignette yields thousands
/// of unique border RGB values, which made the old exact-histogram approach
/// return nothing. Clustering merges everything within `color_tolerance`
/// of a seed (two-pass, mean-refined), trying the four heaviest seeds.
pub fn detect_background_color(
    image: &RgbaImage,
    config: &BackgroundConfig,
) -> Option<DetectedBackground> {
    let width = image.width();
    let height = image.height();
    if width < 2 || height < 2 {
        return None;
    }

    let border = ColorHistogram::from_pixels(border_pixels(image));
    let entries: Vec<([u8; 4], u32)> = entries_opaque(&border);
    let total: u32 = entries.iter().map(|&(_, n)| n).sum();
    if total == 0 {
        return None;
    }

    let oklabs: Vec<Oklab> = entries
        .iter()
        .map(|&(c, _)| rgba_to_oklab(Rgba(c)))
        .collect();

    let mut best: Option<DetectedBackground> = None;
    for seed in 0..entries.len().min(4) {
        // Pass 1: merge around the seed color.
        let mut center = oklabs[seed];
        for _pass in 0..2 {
            let mut sum = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (i, &(_, n)) in entries.iter().enumerate() {
                if oklab_distance(oklabs[i], center) <= config.color_tolerance {
                    let w = n as f32;
                    sum.0 += oklabs[i].l * w;
                    sum.1 += oklabs[i].a * w;
                    sum.2 += oklabs[i].b * w;
                    sum.3 += w;
                }
            }
            if sum.3 > 0.0 {
                center = Oklab::new(sum.0 / sum.3, sum.1 / sum.3, sum.2 / sum.3);
            }
        }

        // Collect members around the refined center.
        let mut weight = 0u32;
        let mut max_radius = 0.0f32;
        let mut top: Option<([u8; 4], u32)> = None;
        for (i, &(c, n)) in entries.iter().enumerate() {
            let d = oklab_distance(oklabs[i], center);
            if d <= config.color_tolerance {
                weight += n;
                max_radius = max_radius.max(d);
                if top.map(|(_, tn)| n > tn).unwrap_or(true) {
                    top = Some((c, n));
                }
            }
        }

        let coverage = weight as f32 / total as f32;
        if coverage < config.border_threshold {
            continue;
        }
        let candidate = DetectedBackground {
            color: Rgba(top.unwrap().0),
            center,
            coverage,
            fill_tolerance: (config.color_tolerance + max_radius)
                .clamp(config.color_tolerance, 2.0 * config.color_tolerance),
        };
        if best.map(|b| coverage > b.coverage).unwrap_or(true) {
            best = Some(candidate);
        }
    }

    best
}

/// Build the background mask (true = background) without clearing anything.
///
/// Flood-fill mode seeds from the border and expands through matching (or
/// already-transparent) pixels; global mode marks every match. With
/// `defringe`, one dilation step absorbs opaque pixels that interpolate
/// between the background and their sprite-side neighbor — the 1px AA
/// fringe that otherwise survives as a halo.
pub fn build_bg_mask(
    image: &RgbaImage,
    bg: &DetectedBackground,
    config: &BackgroundConfig,
) -> Vec<bool> {
    let width = image.width();
    let height = image.height();

    let matches = |x: u32, y: u32| -> bool {
        let p = *image.get_pixel(x, y);
        if p[3] == 0 {
            return true; // transparent pixels are background by definition
        }
        oklab_distance(rgba_to_oklab(p), bg.center) <= bg.fill_tolerance
    };

    let mut mask = if config.flood_fill {
        flood_fill_from_border(width, height, matches)
    } else {
        let mut m = vec![false; (width * height) as usize];
        for y in 0..height {
            for x in 0..width {
                if matches(x, y) {
                    m[(y * width + x) as usize] = true;
                }
            }
        }
        m
    };

    if config.defringe {
        defringe_pass(image, bg.center, &mut mask);
    }

    mask
}

/// One dilation step: an unmasked opaque pixel 4-adjacent to the mask joins
/// it when its color lies between the background and the opposite-side
/// (sprite) neighbor — i.e., it is a blend of the two.
fn defringe_pass(image: &RgbaImage, center: Oklab, mask: &mut [bool]) {
    let width = image.width();
    let height = image.height();
    let mut additions = Vec::new();

    for y in 0..height {
        for x in 0..width {
            let idx = (y * width + x) as usize;
            if mask[idx] || image.get_pixel(x, y)[3] == 0 {
                continue;
            }
            // Directions: (toward-mask, toward-sprite) opposite pairs.
            let dirs: [((i64, i64), (i64, i64)); 4] = [
                ((-1, 0), (1, 0)),
                ((1, 0), (-1, 0)),
                ((0, -1), (0, 1)),
                ((0, 1), (0, -1)),
            ];
            let p_ok = rgba_to_oklab(*image.get_pixel(x, y));
            for ((mx, my), (sx, sy)) in dirs {
                let (bx, by) = (x as i64 + mx, y as i64 + my);
                let (fx, fy) = (x as i64 + sx, y as i64 + sy);
                if bx < 0 || by < 0 || bx >= width as i64 || by >= height as i64 {
                    continue;
                }
                if !mask[(by as u32 * width + bx as u32) as usize] {
                    continue;
                }
                if fx < 0 || fy < 0 || fx >= width as i64 || fy >= height as i64 {
                    continue;
                }
                let sprite = *image.get_pixel(fx as u32, fy as u32);
                if sprite[3] == 0 || mask[(fy as u32 * width + fx as u32) as usize] {
                    continue;
                }
                if is_between_oklab(p_ok, center, rgba_to_oklab(sprite), 0.5) {
                    additions.push(idx);
                    break;
                }
            }
        }
    }

    for idx in additions {
        mask[idx] = true;
    }
}

/// Build a chroma-key mask: every pixel within `tolerance` of any key is
/// marked, globally — no flood fill, no border detection. With `defringe`,
/// one dilation per key absorbs the AA fringe around keyed regions.
pub fn build_chroma_mask(
    image: &RgbaImage,
    keys: &[[u8; 3]],
    tolerance: f32,
    defringe: bool,
) -> Vec<bool> {
    let width = image.width();
    let height = image.height();
    let mut mask = vec![false; (width * height) as usize];
    if keys.is_empty() {
        return mask;
    }

    let key_oklabs: Vec<Oklab> = keys
        .iter()
        .map(|k| rgba_to_oklab(Rgba([k[0], k[1], k[2], 255])))
        .collect();

    for y in 0..height {
        for x in 0..width {
            let p = *image.get_pixel(x, y);
            if p[3] == 0 {
                mask[(y * width + x) as usize] = true;
                continue;
            }
            let ok = rgba_to_oklab(p);
            if key_oklabs
                .iter()
                .any(|k| oklab_distance(ok, *k) <= tolerance)
            {
                mask[(y * width + x) as usize] = true;
            }
        }
    }

    if defringe {
        for key in &key_oklabs {
            defringe_pass(image, *key, &mut mask);
        }
    }

    mask
}

/// Clear masked pixels to transparent. Returns the count cleared.
pub fn apply_bg_mask(image: &mut RgbaImage, mask: &[bool]) -> u32 {
    let width = image.width();
    let mut removed = 0u32;
    for (y, x) in (0..image.height()).flat_map(|y| (0..width).map(move |x| (y, x))) {
        if mask[(y * width + x) as usize] && image.get_pixel(x, y)[3] != 0 {
            image.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            removed += 1;
        }
    }
    removed
}

/// Resolve the background for a config: explicit color or auto-detected.
pub fn resolve_background(
    image: &RgbaImage,
    config: &BackgroundConfig,
) -> Option<DetectedBackground> {
    if let Some(rgb) = config.bg_color {
        let color = Rgba([rgb[0], rgb[1], rgb[2], 255]);
        Some(DetectedBackground {
            color,
            center: rgba_to_oklab(color),
            coverage: 1.0,
            fill_tolerance: config.color_tolerance,
        })
    } else {
        detect_background_color(image, config)
    }
}

/// Compatibility wrapper: detect + mask + apply in one call (used by the
/// sprite-sheet path, which operates on standalone images).
pub fn remove_background(
    image: &mut RgbaImage,
    config: &BackgroundConfig,
) -> Result<Option<Rgba<u8>>> {
    if !config.enabled {
        return Ok(None);
    }
    let Some(bg) = resolve_background(image, config) else {
        info!("No dominant border color detected, skipping background removal");
        return Ok(None);
    };

    let mask = build_bg_mask(image, &bg, config);
    let removed = apply_bg_mask(image, &mask);
    info!(
        removed,
        total = image.width() * image.height(),
        r = bg.color[0],
        g = bg.color[1],
        b = bg.color[2],
        "Background removal complete"
    );
    Ok(Some(bg.color))
}

/// Check if a pixel matches the background color within tolerance.
pub fn is_bg_pixel(image: &RgbaImage, x: u32, y: u32, bg_oklab: Oklab, tolerance: f32) -> bool {
    let pixel = *image.get_pixel(x, y);
    if pixel[3] == 0 {
        return false; // Already transparent
    }
    oklab_distance(rgba_to_oklab(pixel), bg_oklab) <= tolerance
}

/// Auto-detect the dominant border color (cluster-based).
///
/// Compatibility shim for callers that only need a representative color.
pub fn detect_border_color(image: &RgbaImage, threshold: f32) -> Option<Rgba<u8>> {
    let config = BackgroundConfig {
        border_threshold: threshold,
        ..Default::default()
    };
    detect_background_color(image, &config).map(|bg| bg.color)
}

/// Iterator over the image's border pixels.
fn border_pixels(image: &RgbaImage) -> impl Iterator<Item = [u8; 4]> + '_ {
    let width = image.width();
    let height = image.height();
    let top_bottom = (0..width).flat_map(move |x| [(x, 0), (x, height - 1)]);
    let sides = (1..height.saturating_sub(1)).flat_map(move |y| [(0, y), (width - 1, y)]);
    top_bottom
        .chain(sides)
        .map(move |(x, y)| image.get_pixel(x, y).0)
}

/// Opaque histogram entries in deterministic order.
fn entries_opaque(hist: &ColorHistogram) -> Vec<([u8; 4], u32)> {
    hist.sorted_entries()
        .into_iter()
        .filter(|&(c, _)| c[3] > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bordered_image() -> RgbaImage {
        // 8x8 image: gray border, colored interior
        let gray = Rgba([128, 128, 128, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);

        let mut img = RgbaImage::new(8, 8);
        for pixel in img.pixels_mut() {
            *pixel = gray;
        }
        for y in 2..6 {
            for x in 2..6 {
                img.put_pixel(x, y, if (x + y) % 2 == 0 { red } else { blue });
            }
        }
        img
    }

    #[test]
    fn test_detect_border_color() {
        let img = make_bordered_image();
        let detected = detect_border_color(&img, 0.4);
        assert_eq!(detected, Some(Rgba([128, 128, 128, 255])));
    }

    #[test]
    fn test_detect_gradient_background() {
        // Vertical gradient border (unique color per row): the exact
        // histogram found nothing here; clustering must succeed.
        let mut img = RgbaImage::new(12, 12);
        for y in 0..12 {
            let v = 200 + (y * 2) as u8;
            for x in 0..12 {
                img.put_pixel(x, y, Rgba([v, v, v, 255]));
            }
        }
        // Sprite in the middle
        for y in 4..8 {
            for x in 4..8 {
                img.put_pixel(x, y, Rgba([200, 30, 30, 255]));
            }
        }
        let bg = detect_background_color(&img, &BackgroundConfig::default())
            .expect("gradient background must be detected");
        assert!(bg.coverage > 0.9, "coverage {}", bg.coverage);
    }

    #[test]
    fn test_flood_fill_removes_border() {
        let mut img = make_bordered_image();
        let config = BackgroundConfig {
            enabled: true,
            ..Default::default()
        };

        let result = remove_background(&mut img, &config).unwrap();
        assert!(result.is_some());

        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(7, 7)[3], 0);
        assert_eq!(img.get_pixel(0, 3)[3], 0);
        assert_ne!(img.get_pixel(3, 3)[3], 0);
    }

    #[test]
    fn test_interior_bg_survives_flood_fill() {
        // A bg-colored region fully enclosed by the sprite must survive.
        let gray = Rgba([128, 128, 128, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let mut img = RgbaImage::from_pixel(9, 9, gray);
        for y in 2..7 {
            for x in 2..7 {
                img.put_pixel(x, y, red);
            }
        }
        img.put_pixel(4, 4, gray); // enclosed gray

        let config = BackgroundConfig {
            enabled: true,
            ..Default::default()
        };
        remove_background(&mut img, &config).unwrap();
        assert_eq!(*img.get_pixel(4, 4), gray, "enclosed bg must survive");
        assert_eq!(img.get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn test_global_removal() {
        let gray = Rgba([128, 128, 128, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let mut img = RgbaImage::new(4, 4);
        for pixel in img.pixels_mut() {
            *pixel = gray;
        }
        img.put_pixel(1, 1, red);
        img.put_pixel(2, 2, gray);

        let config = BackgroundConfig {
            enabled: true,
            flood_fill: false,
            ..Default::default()
        };

        remove_background(&mut img, &config).unwrap();
        assert_eq!(img.get_pixel(2, 2)[3], 0);
        assert_eq!(*img.get_pixel(1, 1), red);
    }

    #[test]
    fn test_explicit_bg_color() {
        let mut img = RgbaImage::from_pixel(4, 4, Rgba([50, 100, 150, 255]));
        img.put_pixel(2, 2, Rgba([255, 0, 0, 255]));

        let config = BackgroundConfig {
            enabled: true,
            bg_color: Some([50, 100, 150]),
            flood_fill: false,
            ..Default::default()
        };

        remove_background(&mut img, &config).unwrap();
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(*img.get_pixel(2, 2), Rgba([255, 0, 0, 255]));
    }

    #[test]
    fn test_no_dominant_border() {
        // Border colors spread over a huge range — no cluster wins.
        let mut img = RgbaImage::new(6, 6);
        let mut val = 0u16;
        for y in 0..6 {
            for x in 0..6 {
                img.put_pixel(
                    x,
                    y,
                    Rgba([
                        (val * 37 % 256) as u8,
                        (val * 91 % 256) as u8,
                        (val * 151 % 256) as u8,
                        255,
                    ]),
                );
                val += 1;
            }
        }
        assert!(detect_background_color(&img, &BackgroundConfig::default()).is_none());
    }

    #[test]
    fn test_chroma_mask_multiple_keys_global() {
        // Magenta and green keys removed everywhere — including regions not
        // connected to the border — while other colors survive.
        let magenta = Rgba([255, 0, 255, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let red = Rgba([200, 30, 30, 255]);
        let mut img = RgbaImage::from_pixel(6, 6, red);
        img.put_pixel(2, 2, magenta); // interior, not border-connected
        img.put_pixel(3, 3, green);
        img.put_pixel(0, 0, magenta);

        let mask = build_chroma_mask(&img, &[[255, 0, 255], [0, 255, 0]], 0.05, false);
        assert!(mask[(2 * 6 + 2) as usize], "interior magenta keyed");
        assert!(mask[(3 * 6 + 3) as usize], "interior green keyed");
        assert!(mask[0], "border magenta keyed");
        assert!(!mask[1], "red must survive");

        let mut cleared = img.clone();
        let removed = apply_bg_mask(&mut cleared, &mask);
        assert_eq!(removed, 3);
        assert_eq!(cleared.get_pixel(2, 2)[3], 0);
        assert_eq!(*cleared.get_pixel(1, 1), red);
    }

    #[test]
    fn test_chroma_tolerance_matches_near_colors() {
        let near_key = Rgba([250, 5, 250, 255]); // close to pure magenta
        let img = RgbaImage::from_pixel(2, 2, near_key);
        let tight = build_chroma_mask(&img, &[[255, 0, 255]], 0.005, false);
        let loose = build_chroma_mask(&img, &[[255, 0, 255]], 0.08, false);
        assert!(!tight[0], "tight tolerance must not match");
        assert!(loose[0], "loose tolerance must match");
    }

    #[test]
    fn test_defringe_absorbs_blend_pixels() {
        // White bg | fringe (bg/sprite blend) | red sprite. The fringe
        // column must join the mask.
        let white = Rgba([255, 255, 255, 255]);
        let blend = Rgba([255, 128, 128, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let mut img = RgbaImage::new(7, 5);
        for y in 0..5 {
            for x in 0..7 {
                img.put_pixel(
                    x,
                    y,
                    match x {
                        0..=1 => white,
                        2 => blend,
                        3..=4 => red,
                        5 => blend,
                        _ => white,
                    },
                );
            }
        }

        let config = BackgroundConfig {
            enabled: true,
            ..Default::default()
        };
        let bg = resolve_background(&img, &config).unwrap();
        let mask = build_bg_mask(&img, &bg, &config);
        for y in 0..5u32 {
            assert!(mask[(y * 7 + 2) as usize], "left fringe not absorbed");
            assert!(mask[(y * 7 + 5) as usize], "right fringe not absorbed");
            assert!(!mask[(y * 7 + 3) as usize], "sprite must stay");
        }
    }
}
