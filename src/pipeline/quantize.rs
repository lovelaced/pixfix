use crate::error::{NormalizeError, Result};
use image::Rgba;
use palette::Oklab;
use tracing::info;

use crate::color::kmeans::{kmeans_weighted, weighted_medoids, KmeansConfig};
use crate::color::oklab::rgba_to_oklab;
use crate::color::palette_match::{palette_to_oklab, palette_to_rgba, PaletteMatcher};
use crate::color::palettes;
use crate::image_util::histogram::ColorHistogram;
use crate::pipeline::PipelineState;

/// How auto-extracted palette entries are derived from their clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaletteCentroid {
    /// The most representative *actual* color of each cluster (weighted
    /// medoid). Never invents averaged colors — pixel art wants real ones.
    #[default]
    Medoid,
    /// The cluster's weighted OKLAB mean, converted back to sRGB.
    Mean,
}

/// Configuration for color quantization.
#[derive(Debug, Clone)]
pub struct QuantizeConfig {
    /// Number of colors to extract (for auto-extract mode).
    pub num_colors: Option<u32>,
    /// Predefined palette name (e.g., "pico-8").
    pub palette_name: Option<String>,
    /// Custom palette as RGB triplets.
    pub custom_palette: Option<Vec<[u8; 3]>>,
    /// Maximum k-means iterations.
    pub max_iterations: usize,
    /// RNG seed — the only source of randomness in quantization.
    pub seed: u64,
    /// How auto-extracted palette entries are derived.
    pub centroid_mode: PaletteCentroid,
    /// Whether to skip quantization entirely.
    pub skip: bool,
}

impl Default for QuantizeConfig {
    fn default() -> Self {
        Self {
            num_colors: None,
            palette_name: None,
            custom_palette: None,
            max_iterations: 50,
            seed: 0,
            centroid_mode: PaletteCentroid::default(),
            skip: false,
        }
    }
}

/// Quantize the image colors.
///
/// Three modes:
/// 1. Predefined palette: snap all pixels to the named palette
/// 2. Custom palette: snap all pixels to the provided colors
/// 3. Auto-extract: weighted k-means over unique colors in OKLAB, then snap
pub fn quantize_colors(state: &mut PipelineState, config: &QuantizeConfig) -> Result<()> {
    if config.skip {
        return Ok(());
    }

    let histogram = ColorHistogram::from_image(&state.image);
    let unique_before = histogram.unique_colors();

    // Determine the target palette
    let Some((palette_oklab, palette_rgba)) =
        resolve_palette(&histogram, config, &state.dither_pairs)?
    else {
        // No quantization mode specified
        return Ok(());
    };

    // Snap all pixels to the palette
    let mut matcher = PaletteMatcher::from_parts(palette_oklab, palette_rgba);
    warn_collapsed_dither_pairs(&mut matcher, &state.dither_pairs);
    matcher.snap_image(&mut state.image);

    let unique_after = ColorHistogram::from_image(&state.image).unique_colors();
    state.diagnostics.unique_colors_before = Some(unique_before as u32);
    state.diagnostics.unique_colors_after = Some(unique_after as u32);
    info!(colors = unique_after, "Quantization complete");

    Ok(())
}

/// A resolved palette: parallel OKLAB and RGBA entries.
pub(crate) type ResolvedPalette = (Vec<Oklab>, Vec<Rgba<u8>>);

/// Resolve the target palette for the configured mode, or `None` when no
/// quantization mode is set. `histogram` only feeds auto-extraction, so the
/// animated path can pass a histogram merged across all frames and share
/// the result.
pub(crate) fn resolve_palette(
    histogram: &ColorHistogram,
    config: &QuantizeConfig,
    dither_pairs: &[crate::pipeline::DitherPair],
) -> Result<Option<ResolvedPalette>> {
    if let Some(ref name) = config.palette_name {
        // Mode 1: Predefined palette
        let pal = palettes::find_palette(name).ok_or_else(|| {
            let available: Vec<&str> = palettes::ALL_PALETTES.iter().map(|p| p.slug).collect();
            NormalizeError::Palette(format!(
                "unknown palette '{}'. Available: {}",
                name,
                available.join(", ")
            ))
        })?;
        info!(
            palette = pal.name,
            colors = pal.colors.len(),
            "Using predefined palette"
        );
        Ok(Some((
            palette_to_oklab(pal.colors),
            palette_to_rgba(pal.colors),
        )))
    } else if let Some(ref custom) = config.custom_palette {
        // Mode 2: Custom palette
        info!(colors = custom.len(), "Using custom palette");
        Ok(Some((palette_to_oklab(custom), palette_to_rgba(custom))))
    } else if let Some(num) = config.num_colors {
        // Mode 3: Auto-extract via weighted k-means
        if num < 2 {
            return Err(NormalizeError::Palette(format!(
                "number of colors must be >= 2, got {}",
                num
            )));
        }
        info!(target_colors = num, "Auto-extracting palette via k-means");
        extract_palette(histogram, num as usize, config, dither_pairs).map(Some)
    } else {
        Ok(None)
    }
}

/// With a fixed palette, dither pairs can't be pinned — warn when a
/// detected pair collapses onto a single palette entry.
pub(crate) fn warn_collapsed_dither_pairs(
    matcher: &mut PaletteMatcher,
    dither_pairs: &[crate::pipeline::DitherPair],
) {
    for pair in dither_pairs {
        if matcher.nearest(pair.a_rgb).0 == matcher.nearest(pair.b_rgb).0 {
            tracing::warn!(
                a = ?pair.a_rgb,
                b = ?pair.b_rgb,
                "dither pair collapses to one palette color; the pattern will flatten"
            );
        }
    }
}

/// Extract a palette from the image's color histogram using weighted
/// k-means over unique colors in OKLAB space.
///
/// Clustering the histogram is exact (no subsampling), fast, and — because
/// weights enter both the k-means++ init and the centroid means — rare but
/// structural colors like 1px outlines keep their influence.
fn extract_palette(
    histogram: &ColorHistogram,
    num_colors: usize,
    config: &QuantizeConfig,
    dither_pairs: &[crate::pipeline::DitherPair],
) -> Result<ResolvedPalette> {
    let entries = histogram.opaque_rgb_counts();
    if entries.is_empty() {
        return Err(NormalizeError::Palette(
            "no opaque pixels to extract palette from".to_string(),
        ));
    }

    let points: Vec<Oklab> = entries
        .iter()
        .map(|&(rgb, _)| rgba_to_oklab(Rgba([rgb[0], rgb[1], rgb[2], 255])))
        .collect();
    let weights: Vec<u32> = entries.iter().map(|&(_, count)| count).collect();

    // Pin detected dither-pair colors as fixed centroids so k-means cannot
    // merge the partners; cap so pins never crowd out the requested budget.
    let usable_pairs = dither_pairs.iter().take(num_colors / 2);
    let mut pinned_oklab: Vec<Oklab> = Vec::new();
    let mut pinned_rgb: Vec<[u8; 3]> = Vec::new();
    for pair in usable_pairs {
        for (rgb, ok) in [(pair.a_rgb, pair.a_oklab), (pair.b_rgb, pair.b_oklab)] {
            if !pinned_rgb.contains(&rgb) {
                pinned_rgb.push(rgb);
                pinned_oklab.push(ok);
            }
        }
    }
    if !pinned_rgb.is_empty() {
        info!(pinned = pinned_rgb.len(), "Pinning dither-pair colors");
    }

    let result = kmeans_weighted(
        &points,
        &weights,
        &pinned_oklab,
        &KmeansConfig {
            k: num_colors,
            max_iterations: config.max_iterations,
            seed: config.seed,
        },
    );
    let k = result.centroids.len();
    let n_pinned = pinned_oklab.len().min(k);

    let (palette_oklab, palette_rgba) = match config.centroid_mode {
        PaletteCentroid::Medoid => {
            // Pinned entries keep their exact pair colors; free clusters
            // take their weighted medoid — the exact RGB comes from the
            // histogram entry, no OKLAB->sRGB roundtrip.
            let medoids = weighted_medoids(&points, &weights, &result.assignments, k);
            let mut oklabs: Vec<Oklab> = pinned_oklab.clone();
            let mut rgbas: Vec<Rgba<u8>> = pinned_rgb
                .iter()
                .map(|rgb| Rgba([rgb[0], rgb[1], rgb[2], 255]))
                .collect();
            for (c, m) in medoids.into_iter().enumerate().skip(n_pinned) {
                if let Some(m) = m {
                    let rgb = entries[m].0;
                    oklabs.push(points[m]);
                    rgbas.push(Rgba([rgb[0], rgb[1], rgb[2], 255]));
                } else {
                    let _ = c;
                }
            }
            (oklabs, rgbas)
        }
        PaletteCentroid::Mean => {
            let rgbas: Vec<Rgba<u8>> = result
                .centroids
                .iter()
                .map(|c| {
                    use palette::{IntoColor, Srgb};
                    let srgb: Srgb = (*c).into_color();
                    Rgba([
                        (srgb.red.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (srgb.green.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (srgb.blue.clamp(0.0, 1.0) * 255.0).round() as u8,
                        255,
                    ])
                })
                .collect();
            (result.centroids, rgbas)
        }
    };

    if palette_oklab.is_empty() {
        return Err(NormalizeError::Palette(
            "palette extraction produced no colors".to_string(),
        ));
    }

    Ok((palette_oklab, palette_rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbaImage;

    #[test]
    fn test_quantize_predefined_palette() {
        // Create image with colors near PICO-8 red and blue
        let mut img = RgbaImage::new(4, 1);
        img.put_pixel(0, 0, Rgba([250, 5, 75, 255])); // Near PICO-8 red
        img.put_pixel(1, 0, Rgba([250, 5, 75, 255]));
        img.put_pixel(2, 0, Rgba([35, 170, 250, 255])); // Near PICO-8 blue
        img.put_pixel(3, 0, Rgba([35, 170, 250, 255]));

        let mut state = PipelineState::new(img);
        let config = QuantizeConfig {
            palette_name: Some("pico-8".to_string()),
            ..Default::default()
        };
        quantize_colors(&mut state, &config).unwrap();

        // All pixels should now be exact PICO-8 colors
        let p0 = *state.image.get_pixel(0, 0);
        let p2 = *state.image.get_pixel(2, 0);
        assert!(palettes::PICO_8
            .colors
            .iter()
            .any(|c| c[0] == p0[0] && c[1] == p0[1] && c[2] == p0[2]));
        assert!(palettes::PICO_8
            .colors
            .iter()
            .any(|c| c[0] == p2[0] && c[1] == p2[1] && c[2] == p2[2]));
    }

    #[test]
    fn test_quantize_auto_extract() {
        // Create image with exactly 2 distinct colors
        let mut img = RgbaImage::new(10, 10);
        for y in 0..5 {
            for x in 0..10 {
                img.put_pixel(x, y, Rgba([255, 0, 0, 255]));
            }
        }
        for y in 5..10 {
            for x in 0..10 {
                img.put_pixel(x, y, Rgba([0, 0, 255, 255]));
            }
        }

        let mut state = PipelineState::new(img);
        let config = QuantizeConfig {
            num_colors: Some(2),
            ..Default::default()
        };
        quantize_colors(&mut state, &config).unwrap();

        // Output should have at most 2 colors
        let mut unique = std::collections::HashSet::new();
        for pixel in state.image.pixels() {
            unique.insert(pixel.0);
        }
        assert!(unique.len() <= 2);
        assert_eq!(state.diagnostics.unique_colors_after, Some(2));
    }

    #[test]
    fn test_medoid_palette_uses_real_colors() {
        // Two clusters of near-identical reds and blues: the extracted
        // palette must consist of colors that exist in the image, not
        // invented averages.
        let mut img = RgbaImage::new(8, 1);
        let colors = [
            [200u8, 10, 10],
            [202, 12, 8],
            [198, 8, 12],
            [201, 11, 9],
            [10, 10, 200],
            [8, 12, 202],
            [12, 8, 198],
            [11, 9, 201],
        ];
        for (i, c) in colors.iter().enumerate() {
            img.put_pixel(i as u32, 0, Rgba([c[0], c[1], c[2], 255]));
        }

        let mut state = PipelineState::new(img);
        let config = QuantizeConfig {
            num_colors: Some(2),
            ..Default::default()
        };
        quantize_colors(&mut state, &config).unwrap();

        for pixel in state.image.pixels() {
            let rgb = [pixel[0], pixel[1], pixel[2]];
            assert!(
                colors.contains(&rgb),
                "quantized color {:?} is not an original image color",
                rgb
            );
        }
    }

    #[test]
    fn test_deterministic_across_runs() {
        let mut img = RgbaImage::new(16, 16);
        let mut seed = 42u32;
        for p in img.pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *p = Rgba([
                (seed >> 8) as u8,
                (seed >> 16) as u8,
                (seed >> 24) as u8,
                255,
            ]);
        }

        let run = |img: &RgbaImage| {
            let mut state = PipelineState::new(img.clone());
            let config = QuantizeConfig {
                num_colors: Some(8),
                ..Default::default()
            };
            quantize_colors(&mut state, &config).unwrap();
            state.image
        };
        assert_eq!(run(&img), run(&img), "same seed must give identical bytes");
    }

    #[test]
    fn test_quantize_skip() {
        let img = RgbaImage::from_pixel(4, 4, Rgba([100, 100, 100, 255]));
        let original = img.clone();
        let mut state = PipelineState::new(img);
        let config = QuantizeConfig {
            skip: true,
            ..Default::default()
        };
        quantize_colors(&mut state, &config).unwrap();
        assert_eq!(state.image, original);
    }
}
