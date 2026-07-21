use crate::error::Result;
use image::{Rgba, RgbaImage};
use tracing::info;

use crate::color::oklab::{oklab_distance, rgba_to_oklab};
use crate::pipeline::{BlockShareMask, PipelineState};

/// Pixels below this alpha never vote on a block's color — their RGB is
/// blend residue or undefined data.
const ALPHA_VOTE_MIN: u8 = 8;

/// Colors within this OKLAB distance are agglomerated into one vote
/// cluster (about one just-noticeable difference). AI upscales carry
/// per-pixel chroma noise that fragments exact-value votes; without
/// clustering, five identical fringe pixels can outvote a hundred
/// nearly-identical block pixels.
const MERGE_EPS: f32 = 0.02;

/// Downscale strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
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

/// Configuration for the grid-normalization stage.
#[derive(Debug, Clone)]
pub struct DownscaleConfig {
    pub mode: DownscaleMode,
    /// Preserve original per-pixel alpha instead of binarizing each block
    /// to fully opaque / fully transparent.
    pub keep_alpha: bool,
    /// Non-snap modes: emit the logical-resolution image directly instead
    /// of the default crisp integer re-upscale.
    pub logical_output: bool,
}

impl Default for DownscaleConfig {
    fn default() -> Self {
        Self {
            mode: DownscaleMode::Snap,
            keep_alpha: false,
            logical_output: false,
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

/// The outcome of voting on one block.
struct BlockVote {
    /// Winning color (weighted medoid — an actual input pixel color), or
    /// None when no pixel was eligible to vote.
    color: Option<[u8; 3]>,
    /// Weighted share of alpha coverage in [0, 1].
    opaque_share: f32,
    /// The winning cluster's share of the color vote, in [0, 1]; 1.0 for
    /// blocks with no vote (nothing to be uncertain about).
    color_share: f32,
}

/// Weighting scheme for block votes.
#[derive(Clone, Copy, PartialEq)]
enum WeightKind {
    /// Quadratic falloff from the span center (snap, center-weighted).
    Center,
    /// Every pixel counts the same (majority-vote).
    Uniform,
}

/// Normalize the image to the detected grid.
///
/// In `Snap` mode: works at original resolution — for each block, finds the
/// dominant color and snaps every pixel to it. In other modes: reduces to
/// logical pixel resolution (1 color per block); the pipeline orchestrator
/// handles subsequent resizing.
///
/// Blocks come from [`Grid::edges_x`]/[`Grid::edges_y`], so margins and
/// trailing remainders are processed as clipped partial blocks. Alpha is
/// binarized per block by default (fully opaque or fully transparent by
/// weighted vote); `keep_alpha` preserves the original per-pixel alpha.
/// Per-block winning-vote shares are recorded in
/// `diagnostics.block_vote_shares` so low-confidence blocks are visible.
pub fn majority_vote_downscale(state: &mut PipelineState, config: &DownscaleConfig) -> Result<()> {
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

    let mask = state.bg_mask.as_deref();

    info!(
        width,
        height,
        blocks_w,
        blocks_h,
        pitch_x = grid.pitch_x,
        pitch_y = grid.pitch_y,
        mode = %config.mode,
        "Normalizing to grid"
    );

    let mut shares = vec![1.0f32; (blocks_w * blocks_h) as usize];
    let mut output = if config.mode == DownscaleMode::Snap {
        image.clone()
    } else {
        RgbaImage::new(blocks_w, blocks_h)
    };

    for by in 0..blocks_h {
        for bx in 0..blocks_w {
            let span = Span {
                x0: edges_x[bx as usize],
                x1: edges_x[bx as usize + 1],
                y0: edges_y[by as usize],
                y1: edges_y[by as usize + 1],
            };

            let vote = match config.mode {
                DownscaleMode::Snap | DownscaleMode::CenterWeighted => {
                    vote_block(image, span, WeightKind::Center, mask, width)
                }
                DownscaleMode::MajorityVote => {
                    vote_block(image, span, WeightKind::Uniform, mask, width)
                }
                DownscaleMode::CenterPixel => center_pixel_vote(image, span, mask, width),
            };

            shares[(by * blocks_w + bx) as usize] = if vote.opaque_share < 0.5 {
                vote.opaque_share.max(1.0 - vote.opaque_share)
            } else {
                vote.color_share
            };

            match config.mode {
                DownscaleMode::Snap => {
                    paint_snap_block(&mut output, image, span, &vote, config.keep_alpha)
                }
                _ => {
                    let pixel = logical_pixel(&vote, config.keep_alpha);
                    output.put_pixel(bx, by, pixel);
                }
            }
        }
    }

    // Keep any background mask consistent with the output resolution: a
    // block becomes all-masked iff most of its weight was masked.
    if let Some(mask_vec) = state.bg_mask.take() {
        state.bg_mask = Some(reblockify_mask(
            &mask_vec,
            width,
            &edges_x,
            &edges_y,
            config.mode == DownscaleMode::Snap,
        ));
    }

    state.diagnostics.block_vote_shares = Some(BlockShareMask {
        blocks_w,
        blocks_h,
        shares,
    });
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

/// Vote on a block's color and coverage.
///
/// Color votes are bucketed by exact RGB, then greedily agglomerated in
/// OKLAB (within [`MERGE_EPS`]) so near-duplicate noise pools its weight.
/// The winner is the heaviest cluster; the emitted color is its weighted
/// medoid — always an actual input color, never an invented average.
/// Background-masked pixels and near-transparent pixels don't vote.
fn vote_block(
    image: &RgbaImage,
    span: Span,
    kind: WeightKind,
    mask: Option<&[bool]>,
    img_width: u32,
) -> BlockVote {
    // Exact-RGB buckets: (rgb, weight, oklab).
    let mut buckets: Vec<([u8; 3], f32, palette::Oklab)> = Vec::new();
    let mut alpha_weight = 0.0f32;
    let mut total_weight = 0.0f32;

    for py in span.y0..span.y1 {
        for px in span.x0..span.x1 {
            if let Some(m) = mask {
                if m[(py * img_width + px) as usize] {
                    continue; // background pixels don't vote
                }
            }
            let pixel = image.get_pixel(px, py);
            let w = match kind {
                WeightKind::Center => center_weight(span, px, py),
                WeightKind::Uniform => 1.0,
            };
            let a = pixel[3] as f32 / 255.0;
            total_weight += w;
            alpha_weight += w * a;

            if pixel[3] < ALPHA_VOTE_MIN {
                continue;
            }
            let rgb = [pixel[0], pixel[1], pixel[2]];
            let cw = w * a;
            if let Some(entry) = buckets.iter_mut().find(|(c, _, _)| *c == rgb) {
                entry.1 += cw;
            } else {
                buckets.push((rgb, cw, rgba_to_oklab(*pixel)));
            }
        }
    }

    if total_weight <= 0.0 || buckets.is_empty() {
        return BlockVote {
            color: None,
            opaque_share: if total_weight <= 0.0 {
                0.0
            } else {
                alpha_weight / total_weight
            },
            color_share: 1.0,
        };
    }

    let opaque_share = alpha_weight / total_weight;

    // Greedy OKLAB agglomeration over weight-sorted buckets.
    buckets.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    struct Cluster {
        weight: f32,
        centroid: palette::Oklab,
        members: Vec<usize>,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for (i, &(_, w, ok)) in buckets.iter().enumerate() {
        match clusters
            .iter_mut()
            .find(|c| oklab_distance(c.centroid, ok) < MERGE_EPS)
        {
            Some(c) => {
                // Weighted centroid update
                let total = c.weight + w;
                c.centroid = palette::Oklab::new(
                    (c.centroid.l * c.weight + ok.l * w) / total,
                    (c.centroid.a * c.weight + ok.a * w) / total,
                    (c.centroid.b * c.weight + ok.b * w) / total,
                );
                c.weight = total;
                c.members.push(i);
            }
            None => clusters.push(Cluster {
                weight: w,
                centroid: ok,
                members: vec![i],
            }),
        }
    }

    let total_vote: f32 = clusters.iter().map(|c| c.weight).sum();
    let winner = clusters
        .iter()
        .max_by(|a, b| a.weight.total_cmp(&b.weight))
        .unwrap();

    // Weighted medoid of the winner: the member color minimizing the
    // weighted distance to the others.
    let medoid = winner
        .members
        .iter()
        .map(|&i| {
            let cost: f32 = winner
                .members
                .iter()
                .map(|&j| buckets[j].1 * oklab_distance(buckets[i].2, buckets[j].2))
                .sum();
            (i, cost)
        })
        .min_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then(buckets[b.0].1.total_cmp(&buckets[a.0].1))
                .then(a.0.cmp(&b.0))
        })
        .map(|(i, _)| buckets[i].0)
        .unwrap();

    BlockVote {
        color: Some(medoid),
        opaque_share,
        color_share: winner.weight / total_vote.max(f32::EPSILON),
    }
}

/// CenterPixel mode: sample the block's (fractional) center directly,
/// falling back to a full vote when the center is masked or transparent.
fn center_pixel_vote(
    image: &RgbaImage,
    span: Span,
    mask: Option<&[bool]>,
    img_width: u32,
) -> BlockVote {
    let cx = (span.x0 + span.x1) / 2;
    let cy = (span.y0 + span.y1) / 2;
    let masked = mask
        .map(|m| m[(cy * img_width + cx) as usize])
        .unwrap_or(false);
    let pixel = *image.get_pixel(cx, cy);
    if masked || pixel[3] < ALPHA_VOTE_MIN {
        return vote_block(image, span, WeightKind::Center, mask, img_width);
    }
    BlockVote {
        color: Some([pixel[0], pixel[1], pixel[2]]),
        opaque_share: pixel[3] as f32 / 255.0,
        color_share: 1.0,
    }
}

/// Paint a snapped block into the output at original resolution.
fn paint_snap_block(
    output: &mut RgbaImage,
    original: &RgbaImage,
    span: Span,
    vote: &BlockVote,
    keep_alpha: bool,
) {
    if keep_alpha {
        // Color from the vote, per-pixel alpha preserved. Blocks with no
        // eligible votes stay untouched.
        if let Some(rgb) = vote.color {
            for py in span.y0..span.y1 {
                for px in span.x0..span.x1 {
                    let alpha = original.get_pixel(px, py)[3];
                    output.put_pixel(px, py, Rgba([rgb[0], rgb[1], rgb[2], alpha]));
                }
            }
        }
        return;
    }

    // Binarized: the whole block is either the winning color at full
    // opacity or fully transparent.
    let pixel = match (vote.opaque_share >= 0.5, vote.color) {
        (true, Some(rgb)) => Rgba([rgb[0], rgb[1], rgb[2], 255]),
        _ => Rgba([0, 0, 0, 0]),
    };
    for py in span.y0..span.y1 {
        for px in span.x0..span.x1 {
            output.put_pixel(px, py, pixel);
        }
    }
}

/// Produce the single logical pixel for a block in reduced-resolution modes.
fn logical_pixel(vote: &BlockVote, keep_alpha: bool) -> Rgba<u8> {
    let alpha = if keep_alpha {
        // Weighted mean alpha (per-pixel alpha has no meaning at reduced
        // resolution).
        (vote.opaque_share * 255.0).round() as u8
    } else if vote.opaque_share >= 0.5 {
        255
    } else {
        0
    };
    match vote.color {
        Some(rgb) if alpha > 0 => Rgba([rgb[0], rgb[1], rgb[2], alpha]),
        _ => Rgba([0, 0, 0, 0]),
    }
}

/// Re-blockify a background mask after grid normalization: a block is
/// all-masked iff more than half its pixels were masked.
fn reblockify_mask(
    mask: &[bool],
    img_width: u32,
    edges_x: &[u32],
    edges_y: &[u32],
    full_resolution: bool,
) -> Vec<bool> {
    let blocks_w = edges_x.len() - 1;
    let blocks_h = edges_y.len() - 1;
    let mut block_masked = vec![false; blocks_w * blocks_h];

    for by in 0..blocks_h {
        for bx in 0..blocks_w {
            let (x0, x1) = (edges_x[bx], edges_x[bx + 1]);
            let (y0, y1) = (edges_y[by], edges_y[by + 1]);
            let mut masked = 0u32;
            let mut total = 0u32;
            for py in y0..y1 {
                for px in x0..x1 {
                    total += 1;
                    if mask[(py * img_width + px) as usize] {
                        masked += 1;
                    }
                }
            }
            block_masked[by * blocks_w + bx] = total > 0 && masked * 2 > total;
        }
    }

    if !full_resolution {
        return block_masked;
    }

    // Snap mode keeps original resolution: expand back to pixels.
    let width = *edges_x.last().unwrap() as usize;
    let height = *edges_y.last().unwrap() as usize;
    let mut out = vec![false; width * height];
    for by in 0..blocks_h {
        for bx in 0..blocks_w {
            if block_masked[by * blocks_w + bx] {
                for py in edges_y[by]..edges_y[by + 1] {
                    for px in edges_x[bx]..edges_x[bx + 1] {
                        out[py as usize * width + px as usize] = true;
                    }
                }
            }
        }
    }
    out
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

    fn run(state: &mut PipelineState, mode: DownscaleMode) {
        majority_vote_downscale(
            state,
            &DownscaleConfig {
                mode,
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn test_majority_vote_uniform_blocks() {
        let mut img = RgbaImage::new(8, 8);
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let yellow = Rgba([255, 255, 0, 255]);

        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
            for x in 4..8 {
                img.put_pixel(x, y, green);
            }
        }
        for y in 4..8 {
            for x in 0..4 {
                img.put_pixel(x, y, blue);
            }
            for x in 4..8 {
                img.put_pixel(x, y, yellow);
            }
        }

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::MajorityVote);

        assert_eq!(state.image.width(), 2);
        assert_eq!(state.image.height(), 2);
        assert_eq!(*state.image.get_pixel(0, 0), red);
        assert_eq!(*state.image.get_pixel(1, 0), green);
        assert_eq!(*state.image.get_pixel(0, 1), blue);
        assert_eq!(*state.image.get_pixel(1, 1), yellow);
    }

    #[test]
    fn test_majority_vote_noisy_block() {
        let mut img = RgbaImage::new(4, 4);
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);

        for pixel in img.pixels_mut() {
            *pixel = red;
        }
        img.put_pixel(0, 0, blue);
        img.put_pixel(1, 0, blue);
        img.put_pixel(0, 1, blue);
        img.put_pixel(3, 3, blue);

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::MajorityVote);

        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_agglomerated_vote_beats_exact_key() {
        // 5 near-identical reds (each a unique exact value) vs 4 identical
        // blues: exact-key voting picks blue, OKLAB agglomeration must pool
        // the reds and pick a red — and the output must be one of the
        // actual red pixel values.
        let reds = [
            [200u8, 10, 10],
            [201, 11, 10],
            [199, 10, 11],
            [200, 12, 9],
            [201, 9, 11],
        ];
        let blue = [10u8, 10, 200];
        let mut img = RgbaImage::new(3, 3);
        // 3x3 block: 5 reds, 4 blues
        let mut i = 0;
        for y in 0..3 {
            for x in 0..3 {
                let c = if (x + y) % 2 == 0 {
                    let c = reds[i % 5];
                    i += 1;
                    c
                } else {
                    blue
                };
                img.put_pixel(x, y, Rgba([c[0], c[1], c[2], 255]));
            }
        }

        let mut state = state_with_grid(img, 3, (0, 0));
        run(&mut state, DownscaleMode::MajorityVote);

        let out = *state.image.get_pixel(0, 0);
        assert!(
            reds.contains(&[out[0], out[1], out[2]]),
            "expected an actual red, got {:?}",
            out
        );
    }

    #[test]
    fn test_transparent_pixels_do_not_vote_color() {
        // Block: 60% transparent (RGB garbage zeros), 40% red. The old code
        // voted (0,0,0,0) dominant and painted black; now the block must
        // binarize to... 40% opaque -> fully transparent.
        let red = Rgba([255, 0, 0, 255]);
        let clear = Rgba([0, 0, 0, 0]);
        let mut img = RgbaImage::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                // 10 clear, 6 red
                img.put_pixel(
                    x,
                    y,
                    if y < 2 || (y == 2 && x < 2) {
                        clear
                    } else {
                        red
                    },
                );
            }
        }
        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::Snap);
        for p in state.image.pixels() {
            assert_eq!(p[3], 0, "under-half coverage must binarize transparent");
        }

        // And the inverse: 60% red -> fully opaque red, no black fringe.
        let mut img = RgbaImage::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(
                    x,
                    y,
                    if y < 2 || (y == 2 && x < 2) {
                        red
                    } else {
                        clear
                    },
                );
            }
        }
        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::Snap);
        for p in state.image.pixels() {
            assert_eq!(*p, red, "over-half coverage must binarize to solid color");
        }
    }

    #[test]
    fn test_keep_alpha_preserves_per_pixel_alpha() {
        let red = Rgba([255, 0, 0, 255]);
        let semi = Rgba([255, 0, 0, 100]);
        let mut img = RgbaImage::from_pixel(4, 4, red);
        img.put_pixel(1, 1, semi);

        let mut state = state_with_grid(img, 4, (0, 0));
        majority_vote_downscale(
            &mut state,
            &DownscaleConfig {
                mode: DownscaleMode::Snap,
                keep_alpha: true,
                logical_output: false,
            },
        )
        .unwrap();

        assert_eq!(state.image.get_pixel(1, 1)[3], 100);
        assert_eq!(state.image.get_pixel(0, 0)[3], 255);
    }

    #[test]
    fn test_center_weighted_prefers_center() {
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(4, 4);
        for pixel in img.pixels_mut() {
            *pixel = blue;
        }
        img.put_pixel(1, 1, red);
        img.put_pixel(2, 1, red);
        img.put_pixel(1, 2, red);
        img.put_pixel(2, 2, red);

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::CenterWeighted);
        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_center_pixel_mode() {
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(4, 4);
        for pixel in img.pixels_mut() {
            *pixel = blue;
        }
        img.put_pixel(2, 2, red);

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::CenterPixel);
        assert_eq!(*state.image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_snap_dithering_across_blocks() {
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
        img.put_pixel(3, 1, noise);
        img.put_pixel(4, 1, noise);

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::Snap);

        assert_eq!(*state.image.get_pixel(0, 0), red);
        assert_eq!(*state.image.get_pixel(4, 0), blue);
        assert_eq!(*state.image.get_pixel(3, 1), red);
        assert_eq!(*state.image.get_pixel(4, 1), blue);
    }

    #[test]
    fn test_snap_preserves_resolution_and_processes_margins() {
        let red = Rgba([255, 0, 0, 255]);
        let noise = Rgba([10, 20, 30, 255]);
        let mut img = RgbaImage::from_pixel(10, 4, red);
        img.put_pixel(0, 1, noise);
        img.put_pixel(9, 2, noise);

        let mut state = state_with_grid(img, 4, (1, 0));
        run(&mut state, DownscaleMode::Snap);

        assert_eq!(state.image.width(), 10);
        assert_eq!(*state.image.get_pixel(0, 1), red);
        assert_eq!(*state.image.get_pixel(9, 2), red);
    }

    #[test]
    fn test_block_share_mask_flags_uncertain_blocks() {
        // Left block uniform red (share 1.0); right block 50/50 red/blue
        // (share ~0.5, below the LOW_VOTE_SHARE threshold).
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(8, 4);
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
            for x in 4..8 {
                img.put_pixel(x, y, if (x + y) % 2 == 0 { red } else { blue });
            }
        }

        let mut state = state_with_grid(img, 4, (0, 0));
        run(&mut state, DownscaleMode::Snap);

        let mask = state.diagnostics.block_vote_shares.as_ref().unwrap();
        assert_eq!((mask.blocks_w, mask.blocks_h), (2, 1));
        assert!(
            mask.shares[0] > 0.9,
            "uniform block share {}",
            mask.shares[0]
        );
        assert!(
            mask.shares[1] < crate::pipeline::LOW_VOTE_SHARE,
            "contested block share {}",
            mask.shares[1]
        );
    }

    #[test]
    fn test_masked_pixels_excluded_from_vote() {
        // A block where the masked majority is blue and the unmasked
        // minority is red: with the mask applied, red must win.
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(4, 4);
        let mut mask = vec![false; 16];
        for y in 0..4u32 {
            for x in 0..4u32 {
                if y < 3 {
                    img.put_pixel(x, y, blue);
                    mask[(y * 4 + x) as usize] = true;
                } else {
                    img.put_pixel(x, y, red);
                }
            }
        }

        let mut state = state_with_grid(img, 4, (0, 0));
        state.bg_mask = Some(mask);
        run(&mut state, DownscaleMode::Snap);

        // The block's unmasked pixels are all red and cover 25% of the
        // block... but coverage is computed over unmasked weight only, so
        // the block is fully opaque red.
        assert_eq!(*state.image.get_pixel(0, 3), red);
        // Mask was re-blockified: majority masked -> whole block masked.
        let m = state.bg_mask.as_ref().unwrap();
        assert!(m.iter().all(|&b| b), "block should be fully masked");
    }

    #[test]
    fn test_fractional_pitch_snap() {
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let mut img = RgbaImage::new(32, 4);
        for y in 0..4 {
            for x in 0..32 {
                let block = ((x as f32) / (32.0 / 3.0)) as u32;
                img.put_pixel(x, y, if block.is_multiple_of(2) { red } else { blue });
            }
        }

        let mut state = PipelineState::new(img);
        state.grid = Some(Grid::new(32.0 / 3.0, 4.0, 0.0, 0.0));
        run(&mut state, DownscaleMode::Snap);

        assert_eq!(state.image.width(), 32);
        assert_eq!(*state.image.get_pixel(0, 0), red);
        assert_eq!(*state.image.get_pixel(15, 0), blue);
        assert_eq!(*state.image.get_pixel(31, 0), red);
    }
}
