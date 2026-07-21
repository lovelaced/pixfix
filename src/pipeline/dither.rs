//! Detection of ordered dithering (checkerboard and row/column
//! alternation) between pairs of block colors.
//!
//! Dithering is how pixel art fakes gradients and texture; AI generators
//! use it heavily and it usually looks better preserved. Detected pairs are
//! pinned as fixed k-means centroids so quantization cannot merge the two
//! partner colors and flatten the pattern. Preservation is deliberately not
//! at-all-costs: sparse specks can't reach the alternation floor, so noise
//! still collapses.

use image::RgbaImage;
use palette::Oklab;

use crate::color::oklab::{oklab_distance, rgba_to_oklab};
use crate::pipeline::Grid;

/// Configuration for dither-pair detection.
#[derive(Debug, Clone)]
pub struct DitherConfig {
    /// Whether detection (and centroid pinning) runs at all.
    pub enabled: bool,
    /// OKLAB tolerance for grouping near-identical block colors before
    /// counting alternation (absorbs residual per-block variance).
    pub merge_tolerance: f32,
    /// Absolute floor: a pair needs at least this many alternating blocks.
    /// Stray pixels can never reach it.
    pub min_alternating: u32,
    /// The alternating blocks must also make up at least this fraction of
    /// the pair's total footprint — two merely-adjacent solid regions don't
    /// qualify, a real checkerboard trivially does.
    pub min_alternating_frac: f32,
    /// Keep at most this many pairs (strongest first).
    pub max_pairs: usize,
}

impl Default for DitherConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            merge_tolerance: 0.03,
            min_alternating: 8,
            min_alternating_frac: 0.5,
            max_pairs: 4,
        }
    }
}

/// A detected dither pair.
#[derive(Debug, Clone)]
pub struct DitherPair {
    pub a_rgb: [u8; 3],
    pub b_rgb: [u8; 3],
    pub a_oklab: Oklab,
    pub b_oklab: Oklab,
    /// Blocks participating in an alternating pattern between the two.
    pub alternating: u32,
    /// Total blocks carrying either color.
    pub total: u32,
}

/// Detect alternating two-color patterns on the logical block grid.
///
/// `grid` is the pixel grid when the image is still at original resolution
/// (snap mode); pass `None` for an image already at logical resolution
/// (reduced modes), where every pixel is a block.
pub fn detect_dither_pairs(
    image: &RgbaImage,
    grid: Option<&Grid>,
    config: &DitherConfig,
) -> Vec<DitherPair> {
    if !config.enabled {
        return Vec::new();
    }

    // One sample per block (blocks are solid post-snap; the center pixel is
    // representative). None = transparent block, which never participates.
    let (blocks_w, blocks_h, samples) = sample_blocks(image, grid);
    if blocks_w < 2 || blocks_h < 2 {
        return Vec::new();
    }

    // Group block colors within merge_tolerance, deterministically
    // (heaviest first).
    let mut counts: std::collections::HashMap<[u8; 3], u32> = std::collections::HashMap::new();
    for rgb in samples.iter().flatten() {
        *counts.entry(*rgb).or_insert(0) += 1;
    }
    let mut entries: Vec<([u8; 3], u32)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    struct Group {
        rep_rgb: [u8; 3],
        oklab: Oklab,
        weight: u32,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut color_group: std::collections::HashMap<[u8; 3], usize> =
        std::collections::HashMap::new();
    for (rgb, count) in entries {
        let ok = rgba_to_oklab(image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
        let gid = groups
            .iter()
            .position(|g| oklab_distance(g.oklab, ok) <= config.merge_tolerance);
        match gid {
            Some(g) => {
                // Weighted centroid update; representative stays the
                // heaviest member (insertion order is weight-sorted).
                let total = groups[g].weight + count;
                let w_old = groups[g].weight as f32 / total as f32;
                let w_new = count as f32 / total as f32;
                groups[g].oklab = Oklab::new(
                    groups[g].oklab.l * w_old + ok.l * w_new,
                    groups[g].oklab.a * w_old + ok.a * w_new,
                    groups[g].oklab.b * w_old + ok.b * w_new,
                );
                groups[g].weight = total;
                color_group.insert(rgb, g);
            }
            None => {
                groups.push(Group {
                    rep_rgb: rgb,
                    oklab: ok,
                    weight: count,
                });
                color_group.insert(rgb, groups.len() - 1);
            }
        }
    }

    // Per-block group ids.
    let gid_at = |bx: i64, by: i64| -> Option<usize> {
        if bx < 0 || by < 0 || bx >= blocks_w as i64 || by >= blocks_h as i64 {
            return None;
        }
        samples[(by as u32 * blocks_w + bx as u32) as usize]
            .as_ref()
            .and_then(|rgb| color_group.get(rgb).copied())
    };

    // Count alternation per adjacent group pair.
    let mut alt: std::collections::HashMap<(usize, usize), u32> = std::collections::HashMap::new();
    for by in 0..blocks_h as i64 {
        for bx in 0..blocks_w as i64 {
            let Some(a) = gid_at(bx, by) else { continue };
            let left = gid_at(bx - 1, by);
            let right = gid_at(bx + 1, by);
            let up = gid_at(bx, by - 1);
            let down = gid_at(bx, by + 1);

            // The candidate partner: the most common different group among
            // the 4-neighbors.
            let mut partner_counts: [(usize, u32); 4] = [(usize::MAX, 0); 4];
            let mut n_partners = 0;
            for g in [left, right, up, down].into_iter().flatten() {
                if g == a {
                    continue;
                }
                let mut found = false;
                for entry in partner_counts.iter_mut().take(n_partners) {
                    if entry.0 == g {
                        entry.1 += 1;
                        found = true;
                        break;
                    }
                }
                if !found {
                    partner_counts[n_partners] = (g, 1);
                    n_partners += 1;
                }
            }
            let Some(&(b, _)) = partner_counts[..n_partners].iter().max_by_key(|&&(_, n)| n) else {
                continue;
            };

            let in_b = |g: Option<usize>| g == Some(b);
            let in_a = |g: Option<usize>| g == Some(a);
            let v = in_b(up) as u32 + in_b(down) as u32;
            let h = in_b(left) as u32 + in_b(right) as u32;

            // Checkerboard: at least 3 of 4 neighbors are the partner.
            // Row alternation: both vertical partners, both horizontal same.
            // Column alternation: the transpose.
            let alternates = v + h >= 3
                || (v == 2 && in_a(left) && in_a(right))
                || (h == 2 && in_a(up) && in_a(down));

            if alternates {
                let key = (a.min(b), a.max(b));
                *alt.entry(key).or_insert(0) += 1;
            }
        }
    }

    // Qualify and rank.
    let mut pairs: Vec<DitherPair> = alt
        .into_iter()
        .filter_map(|((a, b), count)| {
            let footprint = groups[a].weight + groups[b].weight;
            let floor = config
                .min_alternating
                .max((config.min_alternating_frac * footprint as f32) as u32);
            if count < floor {
                return None;
            }
            Some(DitherPair {
                a_rgb: groups[a].rep_rgb,
                b_rgb: groups[b].rep_rgb,
                a_oklab: groups[a].oklab,
                b_oklab: groups[b].oklab,
                alternating: count,
                total: footprint,
            })
        })
        .collect();
    pairs.sort_by(|a, b| {
        b.alternating
            .cmp(&a.alternating)
            .then(a.a_rgb.cmp(&b.a_rgb))
    });
    pairs.truncate(config.max_pairs);
    pairs
}

/// Sample one representative pixel per block. Returns (blocks_w, blocks_h,
/// row-major samples; None = transparent block).
fn sample_blocks(image: &RgbaImage, grid: Option<&Grid>) -> (u32, u32, Vec<Option<[u8; 3]>>) {
    match grid {
        Some(grid) => {
            let edges_x = grid.edges_x(image.width());
            let edges_y = grid.edges_y(image.height());
            let bw = (edges_x.len() - 1) as u32;
            let bh = (edges_y.len() - 1) as u32;
            let mut samples = Vec::with_capacity((bw * bh) as usize);
            for by in 0..bh as usize {
                for bx in 0..bw as usize {
                    let cx = (edges_x[bx] + edges_x[bx + 1]) / 2;
                    let cy = (edges_y[by] + edges_y[by + 1]) / 2;
                    let p = image.get_pixel(cx, cy);
                    samples.push((p[3] >= 128).then(|| [p[0], p[1], p[2]]));
                }
            }
            (bw, bh, samples)
        }
        None => {
            let samples = image
                .pixels()
                .map(|p| (p[3] >= 128).then(|| [p[0], p[1], p[2]]))
                .collect();
            (image.width(), image.height(), samples)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const A: [u8; 3] = [100, 100, 100];
    const B: [u8; 3] = [160, 160, 160];

    fn img_from(f: impl Fn(u32, u32) -> [u8; 3], w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let c = f(x, y);
                img.put_pixel(x, y, Rgba([c[0], c[1], c[2], 255]));
            }
        }
        img
    }

    fn detect(img: &RgbaImage) -> Vec<DitherPair> {
        detect_dither_pairs(img, None, &DitherConfig::default())
    }

    #[test]
    fn test_checkerboard_detected() {
        let img = img_from(|x, y| if (x + y) % 2 == 0 { A } else { B }, 8, 8);
        let pairs = detect(&img);
        assert_eq!(pairs.len(), 1, "one pair expected");
        let p = &pairs[0];
        let mut got = [p.a_rgb, p.b_rgb];
        got.sort();
        assert_eq!(got, [A, B]);
    }

    #[test]
    fn test_checkerboard_with_noise_merges() {
        // Per-block ±2 RGB noise must still group into one pair.
        let img = img_from(
            |x, y| {
                let base = if (x + y) % 2 == 0 { A } else { B };
                let n = ((x * 3 + y * 7) % 3) as u8;
                [base[0] + n, base[1] + n, base[2] + n]
            },
            8,
            8,
        );
        let pairs = detect(&img);
        assert_eq!(
            pairs.len(),
            1,
            "noisy checkerboard should merge into one pair"
        );
    }

    #[test]
    fn test_row_alternation_detected() {
        let img = img_from(|_, y| if y % 2 == 0 { A } else { B }, 8, 8);
        assert_eq!(detect(&img).len(), 1);
    }

    #[test]
    fn test_column_alternation_detected() {
        let img = img_from(|x, _| if x % 2 == 0 { A } else { B }, 8, 8);
        assert_eq!(detect(&img).len(), 1);
    }

    #[test]
    fn test_solid_halves_not_a_pair() {
        // Two solid regions sharing a border: only the seam alternates,
        // far below half the footprint.
        let img = img_from(|x, _| if x < 8 { A } else { B }, 16, 16);
        assert!(detect(&img).is_empty(), "solid regions are not dither");
    }

    #[test]
    fn test_sparse_specks_rejected() {
        // A few isolated B pixels on an A field: below the absolute floor.
        let img = img_from(
            |x, y| {
                if (x, y) == (2, 2) || (x, y) == (9, 5) || (x, y) == (5, 12) {
                    B
                } else {
                    A
                }
            },
            16,
            16,
        );
        assert!(detect(&img).is_empty(), "specks are noise, not dither");
    }

    #[test]
    fn test_snap_grid_sampling() {
        // 4px blocks forming a checkerboard at original resolution.
        let img = img_from(
            |x, y| {
                if ((x / 4) + (y / 4)) % 2 == 0 {
                    A
                } else {
                    B
                }
            },
            32,
            32,
        );
        let grid = Grid::from_integer(4, (0, 0));
        let pairs = detect_dither_pairs(&img, Some(&grid), &DitherConfig::default());
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn test_disabled_returns_nothing() {
        let img = img_from(|x, y| if (x + y) % 2 == 0 { A } else { B }, 8, 8);
        let config = DitherConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(detect_dither_pairs(&img, None, &config).is_empty());
    }
}
