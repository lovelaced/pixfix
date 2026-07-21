//! Auto-split: detect sprites in AI-generated sheets with uneven spacing.

use image::{Rgba, RgbaImage};
use tracing::info;

use super::Tile;
use crate::color::oklab::{oklab_distance, rgba_to_oklab};
use crate::error::{NormalizeError, Result};
use crate::image_util::flood::flood_fill_from_border;
use crate::pipeline::detect_border_color;

/// Configuration for auto-split mode.
#[derive(Debug, Clone)]
pub struct AutoSplitConfig {
    /// Explicit background color (RGB). If None, auto-detect.
    pub bg_color: Option<[u8; 3]>,
    /// OKLAB tolerance for background matching.
    pub tolerance: f32,
    /// Fraction of bg pixels to classify a row/col as separator (0.0–1.0).
    pub separator_threshold: f32,
    /// Minimum sprite dimension (filters noise).
    pub min_sprite_size: u32,
    /// Padding around each sprite in output.
    pub pad: u32,
}

impl Default for AutoSplitConfig {
    fn default() -> Self {
        Self {
            bg_color: None,
            tolerance: 0.05,
            separator_threshold: 0.90,
            min_sprite_size: 8,
            pad: 0,
        }
    }
}

/// Detected background for auto-split.
#[derive(Debug, Clone)]
pub enum AutoSplitBg {
    /// Image uses transparency as background.
    Transparent,
    /// Image has a solid background color.
    Color {
        rgba: Rgba<u8>,
        oklab: palette::Oklab,
    },
}

/// A bounding box within an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Check if a pixel is background for auto-split purposes.
fn is_autosplit_bg(pixel: Rgba<u8>, bg: &AutoSplitBg, tolerance: f32) -> bool {
    match bg {
        AutoSplitBg::Transparent => pixel[3] < 128,
        AutoSplitBg::Color { oklab: bg_ok, .. } => {
            if pixel[3] < 128 {
                return true;
            }
            let pix_ok = rgba_to_oklab(pixel);
            oklab_distance(pix_ok, *bg_ok) <= tolerance
        }
    }
}

/// Detect whether the sheet uses transparency or a solid background color.
pub fn detect_autosplit_background(image: &RgbaImage, config: &AutoSplitConfig) -> AutoSplitBg {
    // If explicit color, use it
    if let Some(rgb) = config.bg_color {
        let rgba = Rgba([rgb[0], rgb[1], rgb[2], 255]);
        return AutoSplitBg::Color {
            rgba,
            oklab: rgba_to_oklab(rgba),
        };
    }

    // Check if the image has significant transparency
    let total = (image.width() * image.height()) as f32;
    let transparent_count = image.pixels().filter(|p| p[3] < 128).count() as f32;
    if transparent_count / total > 0.05 {
        return AutoSplitBg::Transparent;
    }

    // Try to detect border color
    if let Some(color) = detect_border_color(image, 0.3) {
        return AutoSplitBg::Color {
            rgba: color,
            oklab: rgba_to_oklab(color),
        };
    }

    // Fallback: assume white background
    let white = Rgba([255, 255, 255, 255]);
    AutoSplitBg::Color {
        rgba: white,
        oklab: rgba_to_oklab(white),
    }
}

/// Classify each row as separator (true) or content (false).
pub fn classify_separator_rows(
    image: &RgbaImage,
    bg: &AutoSplitBg,
    tolerance: f32,
    threshold: f32,
) -> Vec<bool> {
    let width = image.width();
    (0..image.height())
        .map(|y| {
            let bg_count = (0..width)
                .filter(|&x| is_autosplit_bg(*image.get_pixel(x, y), bg, tolerance))
                .count();
            (bg_count as f32 / width as f32) >= threshold
        })
        .collect()
}

/// Classify each column as separator (true) or content (false).
pub fn classify_separator_cols(
    image: &RgbaImage,
    bg: &AutoSplitBg,
    tolerance: f32,
    threshold: f32,
) -> Vec<bool> {
    let height = image.height();
    (0..image.width())
        .map(|x| {
            let bg_count = (0..height)
                .filter(|&y| is_autosplit_bg(*image.get_pixel(x, y), bg, tolerance))
                .count();
            (bg_count as f32 / height as f32) >= threshold
        })
        .collect()
}

/// Group consecutive non-separator indices into bands (start, length).
/// Bands smaller than `min_size` are discarded.
pub fn extract_bands(separators: &[bool], min_size: u32) -> Vec<(u32, u32)> {
    let mut bands = Vec::new();
    let mut i = 0u32;
    while (i as usize) < separators.len() {
        if !separators[i as usize] {
            let start = i;
            while (i as usize) < separators.len() && !separators[i as usize] {
                i += 1;
            }
            let len = i - start;
            if len >= min_size {
                bands.push((start, len));
            }
        } else {
            i += 1;
        }
    }
    bands
}

/// Find the tight bounding box of non-background pixels within a region.
/// Returns None if the region is entirely background.
pub fn tight_bbox(
    image: &RgbaImage,
    region: BBox,
    bg: &AutoSplitBg,
    tolerance: f32,
) -> Option<BBox> {
    let mut min_x = region.x + region.w;
    let mut min_y = region.y + region.h;
    let mut max_x = region.x;
    let mut max_y = region.y;
    let mut found = false;

    for y in region.y..region.y + region.h {
        for x in region.x..region.x + region.w {
            if !is_autosplit_bg(*image.get_pixel(x, y), bg, tolerance) {
                found = true;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if !found {
        return None;
    }

    Some(BBox {
        x: min_x,
        y: min_y,
        w: max_x - min_x + 1,
        h: max_y - min_y + 1,
    })
}

/// Extract cells from row/col band intersections, trim each to tight bbox.
/// Returns (tiles, uniform_tile_w, uniform_tile_h) with padding applied.
///
/// Sprites in the same row are stabilized: their positions relative to their
/// cell regions are preserved so animation frames don't jitter. Sprites are
/// bottom-aligned (feet stay planted) and horizontally anchored to their cell
/// center.
fn extract_cells(
    image: &RgbaImage,
    row_bands: &[(u32, u32)],
    col_bands: &[(u32, u32)],
    bg: &AutoSplitBg,
    tolerance: f32,
    min_size: u32,
    pad: u32,
) -> (Vec<Tile>, u32, u32) {
    // Collect bboxes along with their cell regions for relative positioning
    struct CellInfo {
        col: u32,
        row: u32,
        bbox: BBox,
        cell: BBox,
    }

    let mut cells: Vec<CellInfo> = Vec::new();

    for (ri, &(ry, rh)) in row_bands.iter().enumerate() {
        for (ci, &(cx, cw)) in col_bands.iter().enumerate() {
            let cell = BBox {
                x: cx,
                y: ry,
                w: cw,
                h: rh,
            };
            if let Some(bbox) = tight_bbox(image, cell, bg, tolerance) {
                if bbox.w >= min_size && bbox.h >= min_size {
                    cells.push(CellInfo {
                        col: ci as u32,
                        row: ri as u32,
                        bbox,
                        cell,
                    });
                }
            }
        }
    }

    if cells.is_empty() {
        return (Vec::new(), 0, 0);
    }

    // Per-row stabilization: compute relative bbox positions within each cell,
    // then find the union envelope per row. This ensures all frames in an
    // animation row share the same coordinate system.
    //
    // Relative positioning:
    //   rel_left   = bbox.x - cell_center_x   (signed offset from cell center)
    //   rel_bottom = cell_bottom - bbox_bottom  (distance from cell bottom)
    //
    // The union envelope for a row is the widest extent of these relative
    // positions across all frames.
    use std::collections::HashMap;
    struct RowEnvelope {
        /// Leftmost relative offset from cell center (negative = left of center)
        min_rel_left: i32,
        /// Rightmost relative offset from cell center
        max_rel_right: i32,
        /// Maximum height across all frames
        max_h: u32,
    }

    let mut row_envelopes: HashMap<u32, RowEnvelope> = HashMap::new();

    for c in &cells {
        let cell_cx = c.cell.x as i32 + c.cell.w as i32 / 2;
        let rel_left = c.bbox.x as i32 - cell_cx;
        let rel_right = (c.bbox.x + c.bbox.w) as i32 - cell_cx;

        let env = row_envelopes.entry(c.row).or_insert(RowEnvelope {
            min_rel_left: rel_left,
            max_rel_right: rel_right,
            max_h: c.bbox.h,
        });
        env.min_rel_left = env.min_rel_left.min(rel_left);
        env.max_rel_right = env.max_rel_right.max(rel_right);
        env.max_h = env.max_h.max(c.bbox.h);
    }

    // Global tile size: max envelope across all rows
    let env_max_w = row_envelopes
        .values()
        .map(|e| (e.max_rel_right - e.min_rel_left) as u32)
        .max()
        .unwrap();
    let env_max_h = row_envelopes.values().map(|e| e.max_h).max().unwrap();
    let tile_w = env_max_w + pad * 2;
    let tile_h = env_max_h + pad * 2;

    let tiles: Vec<Tile> = cells
        .into_iter()
        .map(|c| {
            let env = &row_envelopes[&c.row];

            // Create a transparent tile of uniform size
            let mut tile_img = RgbaImage::from_pixel(tile_w, tile_h, Rgba([0, 0, 0, 0]));

            // Position the sprite using its relative offset from cell center,
            // anchored to the row's envelope. Bottom-aligned within the tile.
            let cell_cx = c.cell.x as i32 + c.cell.w as i32 / 2;
            let rel_left = c.bbox.x as i32 - cell_cx;
            let offset_x = pad as i32 + (rel_left - env.min_rel_left);
            let offset_y = pad as i32 + (env_max_h as i32 - c.bbox.h as i32);

            // Copy all pixels from the bounding box into the tile
            let ox = offset_x.max(0) as u32;
            let oy = offset_y.max(0) as u32;
            for sy in 0..c.bbox.h {
                for sx in 0..c.bbox.w {
                    let pixel = *image.get_pixel(c.bbox.x + sx, c.bbox.y + sy);
                    tile_img.put_pixel(ox + sx, oy + sy, pixel);
                }
            }

            // Flood-fill from the edges of the tile to remove only background
            // pixels that are connected to the border. This preserves white
            // pixels inside the sprite (e.g., eyes, highlights).
            let mask = flood_fill_from_border(tile_w, tile_h, |x, y| {
                is_autosplit_bg(*tile_img.get_pixel(x, y), bg, tolerance)
            });
            for y in 0..tile_h {
                for x in 0..tile_w {
                    if mask[(y * tile_w + x) as usize] {
                        tile_img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                    }
                }
            }

            Tile {
                col: c.col,
                row: c.row,
                origin_x: c.bbox.x as i32 - ox as i32,
                origin_y: c.bbox.y as i32 - oy as i32,
                image: tile_img,
            }
        })
        .collect();

    (tiles, tile_w, tile_h)
}

/// Auto-detect sprites in a messy AI-generated sheet and extract them.
///
/// Returns (tiles, tile_w, tile_h) where all tiles are uniformly sized.
pub fn auto_split_sheet(
    image: &RgbaImage,
    config: &AutoSplitConfig,
) -> Result<(Vec<Tile>, u32, u32)> {
    let bg = detect_autosplit_background(image, config);
    info!(?bg, "Auto-split background detection");

    let sep_rows =
        classify_separator_rows(image, &bg, config.tolerance, config.separator_threshold);
    let sep_cols =
        classify_separator_cols(image, &bg, config.tolerance, config.separator_threshold);

    let row_bands = extract_bands(&sep_rows, config.min_sprite_size);
    let col_bands = extract_bands(&sep_cols, config.min_sprite_size);

    info!(
        row_bands = row_bands.len(),
        col_bands = col_bands.len(),
        "Detected sprite grid"
    );

    if row_bands.is_empty() || col_bands.is_empty() {
        return Err(NormalizeError::InvalidInput(format!(
            "no sprite regions detected in {}x{} image (found {} row bands, {} col bands). \
             Try adjusting --separator-threshold or --min-sprite-size.",
            image.width(),
            image.height(),
            row_bands.len(),
            col_bands.len(),
        )));
    }

    let (tiles, tile_w, tile_h) = extract_cells(
        image,
        &row_bands,
        &col_bands,
        &bg,
        config.tolerance,
        config.min_sprite_size,
        config.pad,
    );

    if tiles.is_empty() {
        return Err(NormalizeError::InvalidInput(format!(
            "all detected cells were empty or below minimum size ({}px). \
             Try reducing --min-sprite-size.",
            config.min_sprite_size
        )));
    }

    info!(sprites = tiles.len(), tile_w, tile_h, "Auto-split complete");

    Ok((tiles, tile_w, tile_h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn test_classify_separator_rows() {
        let white = Rgba([255, 255, 255, 255]);
        let red = Rgba([255, 0, 0, 255]);
        // 10x6 image: rows 0,1 = red, row 2 = white, rows 3,4 = red, row 5 = white
        let mut img = RgbaImage::from_pixel(10, 6, white);
        for x in 0..10 {
            for y in 0..2 {
                img.put_pixel(x, y, red);
            }
            for y in 3..5 {
                img.put_pixel(x, y, red);
            }
        }

        let bg = AutoSplitBg::Color {
            rgba: white,
            oklab: crate::color::oklab::rgba_to_oklab(white),
        };
        let seps = classify_separator_rows(&img, &bg, 0.05, 0.90);
        assert_eq!(seps, vec![false, false, true, false, false, true]);
    }

    #[test]
    fn test_extract_bands() {
        let seps = vec![true, false, false, false, true, false, true, false, false];
        let bands = extract_bands(&seps, 2);
        // Band at [1..4) length 3, band at [5..6) length 1 (too small), band at [7..9) length 2
        assert_eq!(bands, vec![(1, 3), (7, 2)]);
    }

    #[test]
    fn test_extract_bands_filters_small() {
        let seps = vec![true, false, true, false, false, false, true];
        let bands = extract_bands(&seps, 2);
        // Band at [1..2) length 1 (filtered), band at [3..6) length 3
        assert_eq!(bands, vec![(3, 3)]);
    }

    #[test]
    fn test_tight_bbox() {
        let white = Rgba([255, 255, 255, 255]);
        let red = Rgba([255, 0, 0, 255]);
        // 10x10 white image with a 3x2 red block at (3,4)
        let mut img = RgbaImage::from_pixel(10, 10, white);
        for y in 4..6 {
            for x in 3..6 {
                img.put_pixel(x, y, red);
            }
        }

        let bg = AutoSplitBg::Color {
            rgba: white,
            oklab: crate::color::oklab::rgba_to_oklab(white),
        };
        let region = BBox {
            x: 0,
            y: 0,
            w: 10,
            h: 10,
        };
        let bbox = tight_bbox(&img, region, &bg, 0.05).unwrap();
        assert_eq!(
            bbox,
            BBox {
                x: 3,
                y: 4,
                w: 3,
                h: 2
            }
        );
    }

    #[test]
    fn test_tight_bbox_empty_region() {
        let white = Rgba([255, 255, 255, 255]);
        let img = RgbaImage::from_pixel(10, 10, white);

        let bg = AutoSplitBg::Color {
            rgba: white,
            oklab: crate::color::oklab::rgba_to_oklab(white),
        };
        let region = BBox {
            x: 0,
            y: 0,
            w: 10,
            h: 10,
        };
        assert!(tight_bbox(&img, region, &bg, 0.05).is_none());
    }

    #[test]
    fn test_auto_split_2x2() {
        // Build a 2x2 grid of colored 4x4 sprites with 2px white separators:
        // Layout (10x10):
        //   cols: [0..4] sprite, [4..6] sep, [6..10] sprite
        //   rows: [0..4] sprite, [4..6] sep, [6..10] sprite
        let white = Rgba([255, 255, 255, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let yellow = Rgba([255, 255, 0, 255]);

        let mut img = RgbaImage::from_pixel(10, 10, white);
        // Top-left: red
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
        }
        // Top-right: green
        for y in 0..4 {
            for x in 6..10 {
                img.put_pixel(x, y, green);
            }
        }
        // Bottom-left: blue
        for y in 6..10 {
            for x in 0..4 {
                img.put_pixel(x, y, blue);
            }
        }
        // Bottom-right: yellow
        for y in 6..10 {
            for x in 6..10 {
                img.put_pixel(x, y, yellow);
            }
        }

        let config = AutoSplitConfig {
            bg_color: Some([255, 255, 255]),
            tolerance: 0.05,
            separator_threshold: 0.90,
            min_sprite_size: 2,
            pad: 0,
        };

        let (tiles, tw, th) = auto_split_sheet(&img, &config).unwrap();
        assert_eq!(tiles.len(), 4);
        assert_eq!(tw, 4);
        assert_eq!(th, 4);

        // Verify tile positions
        let find_tile = |col, row| tiles.iter().find(|t| t.col == col && t.row == row).unwrap();
        assert_eq!(*find_tile(0, 0).image.get_pixel(0, 0), red);
        assert_eq!(*find_tile(1, 0).image.get_pixel(0, 0), green);
        assert_eq!(*find_tile(0, 1).image.get_pixel(0, 0), blue);
        assert_eq!(*find_tile(1, 1).image.get_pixel(0, 0), yellow);
    }

    #[test]
    fn test_auto_split_uneven_sizes() {
        // Two sprites of different sizes with white separator:
        // Left: 3x5 red at (0,0), Right: 5x3 green at (5,0)
        // Total: 10x5, col separator at x=3,4
        let white = Rgba([255, 255, 255, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);

        let mut img = RgbaImage::from_pixel(10, 5, white);
        for y in 0..5 {
            for x in 0..3 {
                img.put_pixel(x, y, red);
            }
        }
        for y in 1..4 {
            for x in 5..10 {
                img.put_pixel(x, y, green);
            }
        }

        let config = AutoSplitConfig {
            bg_color: Some([255, 255, 255]),
            tolerance: 0.05,
            separator_threshold: 0.90,
            min_sprite_size: 2,
            pad: 0,
        };

        let (tiles, tw, th) = auto_split_sheet(&img, &config).unwrap();
        assert_eq!(tiles.len(), 2);
        // Uniform size = max of (3,5) x max of (5,3) = 5x5
        assert_eq!(tw, 5);
        assert_eq!(th, 5);
    }

    #[test]
    fn test_auto_split_transparent_bg() {
        // 2 sprites on transparent background
        let transparent = Rgba([0, 0, 0, 0]);
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);

        let mut img = RgbaImage::from_pixel(10, 4, transparent);
        // Left sprite
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
        }
        // Right sprite
        for y in 0..4 {
            for x in 6..10 {
                img.put_pixel(x, y, blue);
            }
        }

        let config = AutoSplitConfig {
            bg_color: None,
            tolerance: 0.05,
            separator_threshold: 0.90,
            min_sprite_size: 2,
            pad: 0,
        };

        let (tiles, tw, th) = auto_split_sheet(&img, &config).unwrap();
        assert_eq!(tiles.len(), 2);
        assert_eq!(tw, 4);
        assert_eq!(th, 4);
    }

    #[test]
    fn test_auto_split_empty_cells() {
        // 2x2 grid but one cell is empty
        let white = Rgba([255, 255, 255, 255]);
        let red = Rgba([255, 0, 0, 255]);

        let mut img = RgbaImage::from_pixel(10, 10, white);
        // Only fill top-left and bottom-right
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
        }
        for y in 6..10 {
            for x in 6..10 {
                img.put_pixel(x, y, red);
            }
        }

        let config = AutoSplitConfig {
            bg_color: Some([255, 255, 255]),
            tolerance: 0.05,
            separator_threshold: 0.90,
            min_sprite_size: 2,
            pad: 0,
        };

        let (tiles, _, _) = auto_split_sheet(&img, &config).unwrap();
        // Only 2 tiles, the empty cells are filtered
        assert_eq!(tiles.len(), 2);
        assert!(tiles.iter().any(|t| t.col == 0 && t.row == 0));
        assert!(tiles.iter().any(|t| t.col == 1 && t.row == 1));
    }
}
