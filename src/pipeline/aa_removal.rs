use crate::error::Result;
use crate::parallel::*;
use image::Rgba;
use tracing::info;

use crate::color::oklab::{is_between_oklab, oklab_distance, rgba_to_oklab};
use crate::image_util::neighbors::OFFSETS;
use crate::pipeline::PipelineState;

/// Neighbors more transparent than this don't vote — their RGB is blend
/// residue or outright garbage, and letting them in painted dark halos
/// around sprites on transparent backgrounds.
const MIN_NEIGHBOR_ALPHA: u8 = 128;

/// Configuration for anti-aliasing removal.
#[derive(Debug, Clone)]
pub struct AaRemovalConfig {
    /// Sensitivity threshold (0.0-1.0). HIGHER = more aggressive removal.
    /// A pixel is considered AA if it lies on the interpolation line between
    /// two neighbor colors within this tolerance.
    pub threshold: f32,
    /// Maximum passes. 10x AI upscales carry 2-3px AA ramps whose middle
    /// pixels shield each other within a single pass; iterating to a
    /// fixpoint (early-stopped) collapses them.
    pub max_passes: u32,
    /// Never rewrite a pixel whose exact color appears at least twice among
    /// its opaque neighbors: checkerboard dither partners always have >= 2
    /// exact diagonal matches, so ordered dithering survives multi-pass
    /// removal while lone blend pixels (0-1 matches) still collapse.
    pub protect_dither: bool,
    /// Whether to skip AA removal entirely.
    pub skip: bool,
}

impl Default for AaRemovalConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            max_passes: 3,
            protect_dither: true,
            skip: true, // Off by default — AI art has intentional edge detail
        }
    }
}

/// Remove anti-aliasing artifacts from the image.
///
/// For each pixel, examines its 8-connected opaque neighbors. If the
/// pixel's color lies "between" the two most common neighbor colors in
/// OKLAB space (i.e., it's an interpolation artifact), snaps it to the
/// closer neighbor. Runs up to `max_passes` passes, stopping early when a
/// pass changes nothing.
pub fn remove_aa(state: &mut PipelineState, config: &AaRemovalConfig) -> Result<()> {
    if config.skip {
        return Ok(());
    }

    let mut total_changed: u64 = 0;
    let mut passes_run: u32 = 0;

    for _pass in 0..config.max_passes.max(1) {
        let changed = run_pass(state, config);
        passes_run += 1;
        total_changed += changed as u64;
        if changed == 0 {
            break;
        }
    }

    state.diagnostics.aa_pixels_changed = Some(total_changed);
    state.diagnostics.aa_passes_run = passes_run;
    info!(
        removed = total_changed,
        passes = passes_run,
        "AA removal complete"
    );

    Ok(())
}

/// One AA-removal pass. Returns the number of pixels rewritten.
fn run_pass(state: &mut PipelineState, config: &AaRemovalConfig) -> u32 {
    let image = &state.image;
    let width = image.width();
    let height = image.height();

    // Pre-compute OKLAB values for the entire image (avoids repeated conversions)
    let oklab_pixels: Vec<palette::Oklab> = image.pixels().map(|p| rgba_to_oklab(*p)).collect();
    let raw_pixels: Vec<[u8; 4]> = image.pixels().map(|p| p.0).collect();

    // Process rows in parallel, collect results
    let rows: Vec<Vec<Option<Rgba<u8>>>> = (0..height)
        .into_par_iter()
        .map(|y| {
            let mut row_results = Vec::with_capacity(width as usize);
            for x in 0..width {
                let idx = (y * width + x) as usize;
                let pixel = raw_pixels[idx];

                // Skip fully transparent pixels
                if pixel[3] == 0 {
                    row_results.push(None);
                    continue;
                }

                let nb = scan_neighbors(&raw_pixels, width, height, x, y, pixel);

                if nb.n_unique < 2 {
                    row_results.push(None);
                    continue;
                }

                // If the pixel is already one of the dominant colors, skip
                if pixel == nb.c1 || pixel == nb.c2 {
                    row_results.push(None);
                    continue;
                }

                // Dither guard: a checkerboard pixel always has exact color
                // twins among its diagonals — leave it alone.
                if config.protect_dither && nb.self_matches >= 2 {
                    row_results.push(None);
                    continue;
                }

                // Check if the pixel lies between c1 and c2 in OKLAB space,
                // reusing the precomputed conversions via neighbor indices.
                let p_ok = oklab_pixels[idx];
                let c1_ok = oklab_pixels[nb.c1_idx];
                let c2_ok = oklab_pixels[nb.c2_idx];

                if is_between_oklab(p_ok, c1_ok, c2_ok, config.threshold) {
                    // Snap to the closer of c1 or c2
                    let d1 = oklab_distance(p_ok, c1_ok);
                    let d2 = oklab_distance(p_ok, c2_ok);
                    let snapped = if d1 <= d2 { nb.c1 } else { nb.c2 };
                    // Preserve original alpha
                    row_results.push(Some(Rgba([snapped[0], snapped[1], snapped[2], pixel[3]])));
                } else {
                    row_results.push(None);
                }
            }
            row_results
        })
        .collect();

    // Apply results
    let mut output = image.clone();
    let mut removed_count = 0u32;
    for (y, row) in rows.iter().enumerate() {
        for (x, result) in row.iter().enumerate() {
            if let Some(color) = result {
                output.put_pixel(x as u32, y as u32, *color);
                removed_count += 1;
            }
        }
    }

    state.image = output;
    removed_count
}

/// Result of one neighborhood scan.
struct NeighborScan {
    /// Most common opaque neighbor color and a pixel index bearing it.
    c1: [u8; 4],
    c1_idx: usize,
    /// Second most common, likewise.
    c2: [u8; 4],
    c2_idx: usize,
    /// Number of unique opaque neighbor colors.
    n_unique: usize,
    /// How many opaque neighbors exactly match the center pixel's color.
    self_matches: u32,
}

/// Find the top two most frequent opaque neighbor colors (no heap
/// allocation), plus the center pixel's exact-match count for the dither
/// guard — all in a single scan.
fn scan_neighbors(
    pixels: &[[u8; 4]],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    center: [u8; 4],
) -> NeighborScan {
    // At most 8 neighbors; use fixed-size stack buffers
    let mut colors: [([u8; 4], u8, usize); 8] = [([0; 4], 0, 0); 8];
    let mut n_unique = 0usize;
    let mut self_matches = 0u32;

    let ix = x as i32;
    let iy = y as i32;
    let w = width as i32;
    let h = height as i32;

    for &(dx, dy) in &OFFSETS {
        let nx = ix + dx;
        let ny = iy + dy;
        if nx >= 0 && nx < w && ny >= 0 && ny < h {
            let idx = (ny as u32 * width + nx as u32) as usize;
            let pixel = pixels[idx];
            // Transparent-ish neighbors carry blend residue or garbage RGB;
            // they must not become snap targets.
            if pixel[3] < MIN_NEIGHBOR_ALPHA {
                continue;
            }
            if pixel == center {
                self_matches += 1;
            }
            // Linear search in our small fixed buffer
            let mut found = false;
            for entry in colors.iter_mut().take(n_unique) {
                if entry.0 == pixel {
                    entry.1 += 1;
                    found = true;
                    break;
                }
            }
            if !found && n_unique < 8 {
                colors[n_unique] = (pixel, 1, idx);
                n_unique += 1;
            }
        }
    }

    if n_unique < 2 {
        return NeighborScan {
            c1: colors[0].0,
            c1_idx: colors[0].2,
            c2: [0; 4],
            c2_idx: 0,
            n_unique,
            self_matches,
        };
    }

    // Find top two by count (partial sort, no allocation)
    let mut first_idx = 0;
    for i in 1..n_unique {
        if colors[i].1 > colors[first_idx].1 {
            first_idx = i;
        }
    }

    let mut second_idx = if first_idx == 0 { 1 } else { 0 };
    for i in 0..n_unique {
        if i != first_idx && colors[i].1 > colors[second_idx].1 {
            second_idx = i;
        }
    }

    NeighborScan {
        c1: colors[first_idx].0,
        c1_idx: colors[first_idx].2,
        c2: colors[second_idx].0,
        c2_idx: colors[second_idx].2,
        n_unique,
        self_matches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_util::neighbors::neighbor_colors;
    use crate::pipeline::PipelineState;
    use image::RgbaImage;

    fn config() -> AaRemovalConfig {
        AaRemovalConfig {
            threshold: 0.5,
            skip: false,
            ..Default::default()
        }
    }

    #[test]
    fn test_aa_removal_snaps_blend_pixels() {
        // 5x3 image: red left, blue right, blend pixel at the boundary
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let blend = Rgba([127, 0, 127, 255]);

        let mut img = RgbaImage::new(5, 3);
        for y in 0..3 {
            for x in 0..3 {
                img.put_pixel(x, y, red);
            }
        }
        for y in 0..3 {
            img.put_pixel(3, y, blue);
            img.put_pixel(4, y, blue);
        }
        img.put_pixel(2, 1, blend);

        let mut state = PipelineState::new(img);
        remove_aa(&mut state, &config()).unwrap();

        let result = *state.image.get_pixel(2, 1);
        assert!(
            result == red || result == blue,
            "Expected red or blue, got {:?}",
            result
        );
        assert_eq!(state.diagnostics.aa_pixels_changed, Some(1));
    }

    #[test]
    fn test_transparent_neighbors_never_become_targets() {
        // A sprite edge against transparent background: the transparent
        // pixels' (0,0,0,0) RGB must not be chosen as a snap target — that
        // painted dark halos.
        let red = Rgba([255, 0, 0, 255]);
        let pink = Rgba([255, 128, 128, 255]); // sprite-edge blend
        let clear = Rgba([0, 0, 0, 0]);

        let mut img = RgbaImage::new(3, 3);
        for y in 0..3 {
            img.put_pixel(0, y, red);
            img.put_pixel(1, y, pink);
            img.put_pixel(2, y, clear);
        }

        let mut state = PipelineState::new(img);
        remove_aa(&mut state, &config()).unwrap();

        // Whatever happened, no pixel may have become black.
        for p in state.image.pixels() {
            if p[3] > 0 {
                assert_ne!(
                    [p[0], p[1], p[2]],
                    [0, 0, 0],
                    "transparent RGB leaked as a snap target"
                );
            }
        }
    }

    #[test]
    fn test_multi_pass_collapses_wide_ramp() {
        // 2px AA ramp: red | b1 | b2 | blue. The two middle pixels shield
        // each other in a single pass; three passes must collapse both.
        let red = Rgba([255, 0, 0, 255]);
        let b1 = Rgba([191, 0, 63, 255]);
        let b2 = Rgba([63, 0, 191, 255]);
        let blue = Rgba([0, 0, 255, 255]);

        let mut img = RgbaImage::new(6, 3);
        for y in 0..3 {
            img.put_pixel(0, y, red);
            img.put_pixel(1, y, red);
            img.put_pixel(2, y, b1);
            img.put_pixel(3, y, b2);
            img.put_pixel(4, y, blue);
            img.put_pixel(5, y, blue);
        }

        let mut state = PipelineState::new(img);
        remove_aa(&mut state, &config()).unwrap();

        for y in 0..3 {
            for x in 0..6 {
                let p = *state.image.get_pixel(x, y);
                assert!(
                    p == red || p == blue,
                    "ramp residue at ({}, {}): {:?}",
                    x,
                    y,
                    p
                );
            }
        }
        assert!(state.diagnostics.aa_passes_run >= 2);
    }

    #[test]
    fn test_dither_guard_preserves_checkerboard() {
        // A checkerboard of two colors that happen to lie on each other's
        // interpolation line must survive with the guard on and erode with
        // it off.
        let a = Rgba([100, 100, 100, 255]);
        let b = Rgba([160, 160, 160, 255]);
        let make = || {
            let mut img = RgbaImage::new(8, 8);
            for y in 0..8 {
                for x in 0..8 {
                    img.put_pixel(x, y, if (x + y) % 2 == 0 { a } else { b });
                }
            }
            img
        };

        // Guard on: nothing changes.
        let mut state = PipelineState::new(make());
        remove_aa(&mut state, &config()).unwrap();
        assert_eq!(state.diagnostics.aa_pixels_changed, Some(0));

        // Note: a pure two-color checkerboard is also protected by the
        // pixel==c1||c2 shortcut; the guard matters when a third color is
        // around. Add a gradient stripe through the middle.
        let mut img = make();
        for y in 0..8 {
            img.put_pixel(4, y, Rgba([130, 130, 130, 255]));
        }
        let mut state = PipelineState::new(img.clone());
        remove_aa(&mut state, &config()).unwrap();
        // The checkerboard region away from the stripe is intact.
        for y in 0..8 {
            for x in 0..3 {
                assert_eq!(
                    *state.image.get_pixel(x, y),
                    *img.get_pixel(x, y),
                    "checkerboard eroded at ({}, {})",
                    x,
                    y
                );
            }
        }
    }

    #[test]
    fn test_higher_threshold_removes_at_least_as_much() {
        let mut img = RgbaImage::new(8, 8);
        let mut seed = 99u32;
        for p in img.pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (seed >> 24) as u8;
            *p = Rgba([v, v / 2, 255 - v, 255]);
        }

        let removed_at = |t: f32| {
            let mut state = PipelineState::new(img.clone());
            let cfg = AaRemovalConfig {
                threshold: t,
                max_passes: 1,
                protect_dither: false,
                skip: false,
            };
            remove_aa(&mut state, &cfg).unwrap();
            state.diagnostics.aa_pixels_changed.unwrap()
        };
        assert!(
            removed_at(0.9) >= removed_at(0.2),
            "higher threshold must be at least as aggressive"
        );
    }

    #[test]
    fn test_scan_neighbors_matches_reference() {
        // Verify the optimized version agrees with the reference helper.
        let mut img = RgbaImage::from_pixel(3, 3, Rgba([255, 0, 0, 255]));
        img.put_pixel(0, 0, Rgba([0, 0, 255, 255]));
        img.put_pixel(1, 0, Rgba([0, 0, 255, 255]));

        let raw: Vec<[u8; 4]> = img.pixels().map(|p| p.0).collect();
        let nb = scan_neighbors(&raw, 3, 3, 1, 1, raw[4]);

        let neighbors = neighbor_colors(&img, 1, 1);
        assert_eq!(nb.n_unique, neighbors.len());
        assert_eq!(nb.c1, neighbors[0].0 .0);
        assert_eq!(nb.c2, neighbors[1].0 .0);
    }
}
