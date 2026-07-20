use crate::error::Result;
use image::{Rgba, RgbaImage};
use std::collections::HashMap;
use tracing::info;

use crate::pipeline::PipelineState;

/// Downscale strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum DownscaleMode {
    /// Snap: clean up each block IN-PLACE without reducing resolution.
    /// For each block, finds the dominant color and snaps every pixel to it.
    /// Preserves dithering, gradients, and lighting patterns while aligning
    /// to the grid. Best for AI art.
    #[default]
    Snap,
    /// Center-weighted: pixels near the block center have more influence.
    /// Reduces to logical pixel resolution (1 color per block).
    CenterWeighted,
    /// Pure majority vote: the single most common color wins.
    /// Reduces to logical pixel resolution (1 color per block).
    MajorityVote,
    /// Use the center pixel directly. Fastest.
    /// Reduces to logical pixel resolution (1 color per block).
    CenterPixel,
}

impl std::fmt::Display for DownscaleMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownscaleMode::Snap => write!(f, "snap"),
            DownscaleMode::CenterWeighted => write!(f, "center-weighted"),
            DownscaleMode::MajorityVote => write!(f, "majority-vote"),
            DownscaleMode::CenterPixel => write!(f, "center-pixel"),
        }
    }
}

impl std::str::FromStr for DownscaleMode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "snap" | "s" => Ok(DownscaleMode::Snap),
            "center-weighted" | "center_weighted" | "cw" => Ok(DownscaleMode::CenterWeighted),
            "majority-vote" | "majority_vote" | "mv" => Ok(DownscaleMode::MajorityVote),
            "center-pixel" | "center_pixel" | "cp" => Ok(DownscaleMode::CenterPixel),
            _ => Err(format!(
                "Unknown downscale mode '{}'. Options: snap, center-weighted, majority-vote, center-pixel",
                s
            )),
        }
    }
}

/// A block's pixel span: `[x0, x1) × [y0, y1)`.
#[derive(Debug, Clone, Copy)]
struct Span {
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
}

/// Normalize the image to the detected grid.
///
/// In `Snap` mode: works at original resolution — for each block, finds the
/// dominant color and snaps every pixel to it.
///
/// In other modes: reduces to logical pixel resolution (1 color per block).
/// The pipeline orchestrator handles any subsequent resizing.
///
/// Blocks come from [`Grid::edges_x`]/[`Grid::edges_y`], so margins and
/// trailing remainders are processed as clipped partial blocks rather than
/// skipped.
pub fn majority_vote_downscale(state: &mut PipelineState, mode: DownscaleMode) -> Result<()> {
    let grid = state
        .grid
        .expect("majority_vote_downscale requires a detected or overridden grid");
    let image = &state.image;
    let width = image.width();
    let height = image.height();

    let edges_x = grid.edges_x(width);
    let edges_y = grid.edges_y(height);
    let blocks_w = (edges_x.len() - 1) as u32;
    let blocks_h = (edges_y.len() - 1) as u32;

    if mode == DownscaleMode::Snap {
        info!(
            width,
            height,
            blocks_w,
            blocks_h,
            pitch_x = grid.pitch_x,
            pitch_y = grid.pitch_y,
            mode = %mode,
            "Snapping pixels to grid (preserving resolution)"
        );
        state.image = snap_blocks(image, &edges_x, &edges_y);
        return Ok(());
    }

    info!(
        from_w = width,
        from_h = height,
        to_w = blocks_w,
        to_h = blocks_h,
        pitch_x = grid.pitch_x,
        pitch_y = grid.pitch_y,
        mode = %mode,
        "Downscaling to logical pixels"
    );

    let mut output = RgbaImage::new(blocks_w, blocks_h);

    for oy in 0..blocks_h {
        for ox in 0..blocks_w {
            let span = Span {
                x0: edges_x[ox as usize],
                x1: edges_x[ox as usize + 1],
                y0: edges_y[oy as usize],
                y1: edges_y[oy as usize + 1],
            };

            let color = match mode {
                DownscaleMode::CenterWeighted => block_center_weighted(image, span),
                DownscaleMode::MajorityVote => block_mode_color(image, span),
                DownscaleMode::CenterPixel => block_center_pixel(image, span),
                DownscaleMode::Snap => unreachable!(),
            };
            output.put_pixel(ox, oy, color);
        }
    }

    state.image = output;
    Ok(())
}

/// Quadratic center-falloff weight for a pixel at `(x, y)` within a span.
fn center_weight(span: Span, x: u32, y: u32) -> f32 {
    let cx = (span.x0 + span.x1) as f32 / 2.0;
    let cy = (span.y0 + span.y1) as f32 / 2.0;
    let half_w = (span.x1 - span.x0) as f32 / 2.0;
    let half_h = (span.y1 - span.y0) as f32 / 2.0;
    let max_dist = (half_w * half_w + half_h * half_h).sqrt().max(f32::EPSILON);
    let dist = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
    (1.0 - (dist / max_dist).clamp(0.0, 1.0)).powi(2)
}

/// Snap mode: enforce a clean grid at original resolution.
///
/// For each block, find the dominant color (center-weighted majority vote)
/// and paint every pixel in that block that single color. This produces a
/// perfectly grid-aligned image with no mixels or stray pixels.
///
/// Dithering between blocks is naturally preserved — adjacent blocks can have
/// different dominant colors, so checkerboard/gradient patterns across blocks
/// remain intact.
fn snap_blocks(image: &RgbaImage, edges_x: &[u32], edges_y: &[u32]) -> RgbaImage {
    let mut output = image.clone();

    for wy in edges_y.windows(2) {
        for wx in edges_x.windows(2) {
            let span = Span {
                x0: wx[0],
                x1: wx[1],
                y0: wy[0],
                y1: wy[1],
            };

            // Find dominant color with center-weighted voting
            let mut weighted_freq: Vec<([u8; 4], f32)> = Vec::new();
            for py in span.y0..span.y1 {
                for px in span.x0..span.x1 {
                    let pixel = image.get_pixel(px, py).0;
                    let weight = center_weight(span, px, py);
                    if let Some(entry) = weighted_freq.iter_mut().find(|(c, _)| *c == pixel) {
                        entry.1 += weight;
                    } else {
                        weighted_freq.push((pixel, weight));
                    }
                }
            }

            let dominant = match weighted_freq.iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
                Some(entry) => entry.0,
                None => continue,
            };

            // Paint every pixel in the block with the dominant color
            for py in span.y0..span.y1 {
                for px in span.x0..span.x1 {
                    let alpha = image.get_pixel(px, py)[3];
                    output.put_pixel(px, py, Rgba([dominant[0], dominant[1], dominant[2], alpha]));
                }
            }
        }
    }

    output
}

/// Center-weighted color selection.
///
/// Each pixel in the block votes for its color, but pixels closer to the
/// center get higher weight. This preserves the AI's intended color
/// (typically cleanest at center) while being robust against edge noise.
fn block_center_weighted(image: &RgbaImage, span: Span) -> Rgba<u8> {
    let mut weighted_freq: HashMap<[u8; 4], f32> = HashMap::new();

    for py in span.y0..span.y1 {
        for px in span.x0..span.x1 {
            let pixel = image.get_pixel(px, py).0;
            *weighted_freq.entry(pixel).or_insert(0.0) += center_weight(span, px, py);
        }
    }

    if weighted_freq.is_empty() {
        return Rgba([0, 0, 0, 0]);
    }

    weighted_freq
        .into_iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(color, _)| Rgba(color))
        .unwrap_or(Rgba([0, 0, 0, 0]))
}

/// Pick the center pixel of the block directly.
fn block_center_pixel(image: &RgbaImage, span: Span) -> Rgba<u8> {
    let cx = (span.x0 + span.x1) / 2;
    let cy = (span.y0 + span.y1) / 2;
    if cx < image.width() && cy < image.height() {
        *image.get_pixel(cx, cy)
    } else {
        Rgba([0, 0, 0, 0])
    }
}

/// Find the most common color in a block, with center-proximity tie-breaking.
fn block_mode_color(image: &RgbaImage, span: Span) -> Rgba<u8> {
    let mut freq: HashMap<[u8; 4], u32> = HashMap::new();

    for py in span.y0..span.y1 {
        for px in span.x0..span.x1 {
            *freq.entry(image.get_pixel(px, py).0).or_insert(0) += 1;
        }
    }

    if freq.is_empty() {
        return Rgba([0, 0, 0, 0]);
    }

    let max_count = *freq.values().max().unwrap();

    // Collect all colors tied for the maximum
    let tied: Vec<[u8; 4]> = freq
        .iter()
        .filter(|(_, &count)| count == max_count)
        .map(|(&color, _)| color)
        .collect();

    if tied.len() == 1 {
        return Rgba(tied[0]);
    }

    // Tie-break: prefer the color of the pixel closest to block center
    let center_x = (span.x0 + span.x1) / 2;
    let center_y = (span.y0 + span.y1) / 2;
    if center_x < image.width() && center_y < image.height() {
        let center_pixel = image.get_pixel(center_x, center_y).0;
        if tied.contains(&center_pixel) {
            return Rgba(center_pixel);
        }
    }

    // Fallback: just take the first tied color
    Rgba(tied[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Grid, PipelineState};

    fn state_with_grid(img: RgbaImage, size: u32, phase: (u32, u32)) -> PipelineState {
        let mut state = PipelineState::new(img);
        state.grid = Some(Grid::from_integer(size, phase));
        state
    }

    #[test]
    fn test_majority_vote_uniform_blocks() {
        // 8x8 image with 4 quadrants of solid color, grid size 4
        let mut img = RgbaImage::new(8, 8);
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let yellow = Rgba([255, 255, 0, 255]);

        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
        }
        for y in 0..4 {
            for x in 4..8 {
                img.put_pixel(x, y, green);
            }
        }
        for y in 4..8 {
            for x in 0..4 {
                img.put_pixel(x, y, blue);
            }
        }
        for y in 4..8 {
            for x in 4..8 {
                img.put_pixel(x, y, yellow);
            }
        }

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::MajorityVote).unwrap();

        assert_eq!(state.image.width(), 2);
        assert_eq!(state.image.height(), 2);
        assert_eq!(*state.image.get_pixel(0, 0), red);
        assert_eq!(*state.image.get_pixel(1, 0), green);
        assert_eq!(*state.image.get_pixel(0, 1), blue);
        assert_eq!(*state.image.get_pixel(1, 1), yellow);
    }

    #[test]
    fn test_majority_vote_noisy_block() {
        // 4x4 image: 12 red pixels, 4 blue pixels. Grid size 4 → 1x1 output.
        let mut img = RgbaImage::new(4, 4);
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);

        for pixel in img.pixels_mut() {
            *pixel = red;
        }
        // Introduce some blue noise
        img.put_pixel(0, 0, blue);
        img.put_pixel(1, 0, blue);
        img.put_pixel(0, 1, blue);
        img.put_pixel(3, 3, blue);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::MajorityVote).unwrap();

        assert_eq!(state.image.width(), 1);
        assert_eq!(state.image.height(), 1);
        // Red is the majority (12 vs 4)
        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_majority_vote_with_phase_keeps_margins_as_partial_blocks() {
        // 9x9 image: 1px border of gray, then 2x2 grid of 4x4 colored blocks.
        // With phase (1,1), the margins are partial blocks now, so the
        // logical output is 3x3 with a gray frame — nothing is dropped.
        let mut img = RgbaImage::new(9, 9);
        let gray = Rgba([128, 128, 128, 255]);
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let yellow = Rgba([255, 255, 0, 255]);

        for pixel in img.pixels_mut() {
            *pixel = gray;
        }
        for y in 1..5 {
            for x in 1..5 {
                img.put_pixel(x, y, red);
            }
        }
        for y in 1..5 {
            for x in 5..9 {
                img.put_pixel(x, y, green);
            }
        }
        for y in 5..9 {
            for x in 1..5 {
                img.put_pixel(x, y, blue);
            }
        }
        for y in 5..9 {
            for x in 5..9 {
                img.put_pixel(x, y, yellow);
            }
        }

        let mut state = state_with_grid(img, 4, (1, 1));
        majority_vote_downscale(&mut state, DownscaleMode::MajorityVote).unwrap();

        assert_eq!(state.image.width(), 3);
        assert_eq!(state.image.height(), 3);
        // Margin blocks are gray
        assert_eq!(*state.image.get_pixel(0, 0), gray);
        assert_eq!(*state.image.get_pixel(1, 0), gray);
        assert_eq!(*state.image.get_pixel(0, 1), gray);
        // Content blocks are intact
        assert_eq!(*state.image.get_pixel(1, 1), red);
        assert_eq!(*state.image.get_pixel(2, 1), green);
        assert_eq!(*state.image.get_pixel(1, 2), blue);
        assert_eq!(*state.image.get_pixel(2, 2), yellow);
    }

    #[test]
    fn test_center_weighted_prefers_center() {
        // 4x4 block: mostly blue at edges, red at center
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(4, 4);

        // Fill with blue
        for pixel in img.pixels_mut() {
            *pixel = blue;
        }
        // Center 2x2 is red
        img.put_pixel(1, 1, red);
        img.put_pixel(2, 1, red);
        img.put_pixel(1, 2, red);
        img.put_pixel(2, 2, red);

        let mut state = state_with_grid(img, 4, (0, 0));
        // Center-weighted should prefer red (center pixels have higher weight)
        majority_vote_downscale(&mut state, DownscaleMode::CenterWeighted).unwrap();
        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_center_pixel_mode() {
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(4, 4);

        // Fill with blue, center pixel is red
        for pixel in img.pixels_mut() {
            *pixel = blue;
        }
        img.put_pixel(2, 2, red);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::CenterPixel).unwrap();
        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_snap_uniform_block() {
        // Single 4x4 block: mostly red with some noise → should become all red
        let red = Rgba([255, 0, 0, 255]);
        let noise = Rgba([128, 0, 128, 255]);

        let mut img = RgbaImage::from_pixel(4, 4, red);
        img.put_pixel(0, 0, noise);
        img.put_pixel(3, 3, noise);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::Snap).unwrap();

        assert_eq!(state.image.width(), 4);
        assert_eq!(state.image.height(), 4);

        // Every pixel should be the dominant color (red)
        for pixel in state.image.pixels() {
            assert_eq!(*pixel, red, "All pixels in block should be dominant color");
        }
    }

    #[test]
    fn test_snap_dithering_across_blocks() {
        // 8x4 image: two 4x4 blocks — left=red, right=blue
        // This simulates dithering across blocks (alternating block colors)
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let noise = Rgba([128, 0, 128, 255]);

        let mut img = RgbaImage::new(8, 4);
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
            for x in 4..8 {
                img.put_pixel(x, y, blue);
            }
        }
        // Add noise at the boundary
        img.put_pixel(3, 1, noise);
        img.put_pixel(4, 1, noise);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::Snap).unwrap();

        // Both colors should survive (in different blocks)
        let left = *state.image.get_pixel(0, 0);
        let right = *state.image.get_pixel(4, 0);
        assert_eq!(left, red);
        assert_eq!(right, blue);

        // Noise pixels should be cleaned up to their block's dominant color
        assert_eq!(*state.image.get_pixel(3, 1), red);
        assert_eq!(*state.image.get_pixel(4, 1), blue);
    }

    #[test]
    fn test_snap_preserves_resolution() {
        // Solid block — snap shouldn't change dimensions
        let red = Rgba([255, 0, 0, 255]);
        let img = RgbaImage::from_pixel(8, 8, red);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(&mut state, DownscaleMode::Snap).unwrap();

        assert_eq!(state.image.width(), 8);
        assert_eq!(state.image.height(), 8);
    }

    #[test]
    fn test_snap_processes_margins() {
        // 10x4 image, pitch 4, phase 1: margin column [0,1) plus trailing
        // remainder [9,10) must both be snapped, not left raw.
        let red = Rgba([255, 0, 0, 255]);
        let noise = Rgba([10, 20, 30, 255]);
        let mut img = RgbaImage::from_pixel(10, 4, red);
        // Noise in the margin and remainder columns
        img.put_pixel(0, 1, noise);
        img.put_pixel(9, 2, noise);
        // Make margins majority-red so the vote resolves to red
        // (single-pixel-wide spans: the noise pixel is outvoted by red above/below)

        let mut state = state_with_grid(img, 4, (1, 0));
        majority_vote_downscale(&mut state, DownscaleMode::Snap).unwrap();

        // Margin and remainder pixels were re-voted (now uniform red)
        assert_eq!(*state.image.get_pixel(0, 1), red);
        assert_eq!(*state.image.get_pixel(9, 2), red);
    }

    #[test]
    fn test_fractional_pitch_snap() {
        // 32px wide, 3 logical cells at pitch 10.667: blocks are 11/10/11 px.
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(32, 4);
        for y in 0..4 {
            for x in 0..32 {
                // Alternate colors per fractional block
                let block = ((x as f32) / (32.0 / 3.0)) as u32;
                img.put_pixel(x, y, if block.is_multiple_of(2) { red } else { blue });
            }
        }

        let mut state = PipelineState::new(img);
        state.grid = Some(Grid::new(32.0 / 3.0, 4.0, 0.0, 0.0));
        majority_vote_downscale(&mut state, DownscaleMode::Snap).unwrap();

        // Resolution preserved, blocks uniform
        assert_eq!(state.image.width(), 32);
        assert_eq!(*state.image.get_pixel(0, 0), red);
        assert_eq!(*state.image.get_pixel(15, 0), blue);
        assert_eq!(*state.image.get_pixel(31, 0), red);
    }
}
