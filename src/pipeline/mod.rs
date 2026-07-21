pub mod aa_removal;
pub mod background;
pub mod dither;
pub mod downscale;
pub mod grid;
pub mod grid_detect;
pub mod options;
pub mod quantize;

use crate::error::Result;
use image::RgbaImage;
use tracing::info;

pub use aa_removal::AaRemovalConfig;
pub use background::{detect_border_color, is_bg_pixel, BackgroundConfig};
pub use dither::{DitherConfig, DitherPair};
pub use downscale::{DownscaleConfig, DownscaleMode};
pub use grid::Grid;
pub use options::{resolve_pipeline_config, PaletteSource, PipelineOptions};
pub use quantize::QuantizeConfig;

/// Blocks whose winning vote share falls below this are worth flagging to
/// the user — they usually indicate a misdetected pitch or phase.
pub const LOW_VOTE_SHARE: f32 = 0.6;

/// Per-block winning-vote shares from grid normalization.
#[derive(Debug, Clone)]
pub struct BlockShareMask {
    pub blocks_w: u32,
    pub blocks_h: u32,
    /// Row-major winner share per block, in [0, 1].
    pub shares: Vec<f32>,
}

impl BlockShareMask {
    /// Coordinates of blocks under the [`LOW_VOTE_SHARE`] threshold.
    pub fn low_confidence_blocks(&self) -> Vec<(u32, u32)> {
        self.shares
            .iter()
            .enumerate()
            .filter(|(_, &s)| s < LOW_VOTE_SHARE)
            .map(|(i, _)| (i as u32 % self.blocks_w, i as u32 / self.blocks_w))
            .collect()
    }
}

/// Render a diagnostic overlay: the source image dimmed, with each block
/// tinted red in proportion to how contested its color vote was (share
/// 1.0 = untouched, share at/below 0.5 = strongest tint). Makes a wrong
/// pitch or phase visible at a glance.
pub fn render_share_overlay(source: &RgbaImage, grid: &Grid, shares: &BlockShareMask) -> RgbaImage {
    let mut out = source.clone();
    // Dim the base so the heat reads clearly.
    for p in out.pixels_mut() {
        p[0] = (p[0] as u16 * 55 / 100) as u8;
        p[1] = (p[1] as u16 * 55 / 100) as u8;
        p[2] = (p[2] as u16 * 55 / 100) as u8;
    }
    let edges_x = grid.edges_x(source.width());
    let edges_y = grid.edges_y(source.height());
    let bw = (edges_x.len() - 1).min(shares.blocks_w as usize);
    let bh = (edges_y.len() - 1).min(shares.blocks_h as usize);
    for by in 0..bh {
        for bx in 0..bw {
            let share = shares.shares[by * shares.blocks_w as usize + bx];
            // 0 at share >= 1.0, 1 at share <= 0.5.
            let heat = ((1.0 - share) * 2.0).clamp(0.0, 1.0);
            if heat <= 0.0 {
                continue;
            }
            for y in edges_y[by]..edges_y[by + 1] {
                for x in edges_x[bx]..edges_x[bx + 1] {
                    let p = out.get_pixel_mut(x, y);
                    let a = heat * 0.85;
                    p[0] = (p[0] as f32 * (1.0 - a) + 243.0 * a) as u8;
                    p[1] = (p[1] as f32 * (1.0 - a) + 139.0 * a) as u8;
                    p[2] = (p[2] as f32 * (1.0 - a) + 168.0 * a) as u8;
                }
            }
        }
    }
    out
}

/// Configuration for the grid detection stage.
#[derive(Debug, Clone)]
pub struct GridDetectConfig {
    /// If set, skip auto-detection and use this grid size (may be fractional,
    /// e.g. 10.667 for a 48-cell sprite rendered at 512px).
    pub override_size: Option<f32>,
    /// If set, skip auto-detection and use this grid phase offset.
    pub override_phase: Option<(u32, u32)>,
    /// Full programmatic grid override (used per-tile by sprite sheets);
    /// takes priority over `override_size`/`override_phase`.
    pub override_grid: Option<Grid>,
    /// Maximum candidate pitch to test. `None` scales with the image:
    /// min(W,H)/4 clamped to [16, 96].
    pub max_candidate: Option<u32>,
    /// Confidence floor below which detection declines to snap (the best
    /// guess is still reported in diagnostics).
    pub min_confidence: f32,
    /// Multiply the final pitch (detected or from `override_size`) by this
    /// integer: the detector finds the RENDER quantum (the grid the
    /// generator physically painted on), while the intended ARTISTIC
    /// resolution often sits at a multiple of it. Phase is preserved, so
    /// coarse blocks stay aligned with the fine grid. 1 = off. Programmatic
    /// `override_grid` values are used exactly as given.
    pub coarsen: u32,
    /// Whether to skip grid detection entirely.
    pub skip: bool,
}

impl Default for GridDetectConfig {
    fn default() -> Self {
        Self {
            override_size: None,
            override_phase: None,
            override_grid: None,
            max_candidate: None,
            min_confidence: 0.35,
            coarsen: 1,
            skip: false,
        }
    }
}

/// Full pipeline configuration.
#[derive(Debug, Clone, Default)]
pub struct PipelineConfig {
    pub grid: GridDetectConfig,
    pub aa: AaRemovalConfig,
    pub quantize: QuantizeConfig,
    pub background: BackgroundConfig,
    pub downscale: DownscaleConfig,
    pub dither: DitherConfig,
    /// Explicit output width. If None, preserves input width.
    pub output_width: Option<u32>,
    /// Explicit output height. If None, preserves input height.
    pub output_height: Option<u32>,
}

/// Diagnostic information collected during pipeline execution.
#[derive(Debug, Clone, Default)]
pub struct PipelineDiagnostics {
    /// Grid detection confidence (0.0 = no confidence, 1.0 = perfect grid).
    pub grid_confidence: Option<f32>,
    /// Edge alignment score per candidate pitch (for debugging/UI).
    pub grid_scores: Vec<(f32, f32)>,
    /// Best grid guess, populated even when confidence fell below the floor
    /// and the pipeline declined to snap.
    pub grid_best_guess: Option<Grid>,
    /// Unique colors before and after quantization.
    pub unique_colors_before: Option<u32>,
    pub unique_colors_after: Option<u32>,
    /// Pixels rewritten by AA removal, and passes actually run.
    pub aa_pixels_changed: Option<u64>,
    pub aa_passes_run: u32,
    /// Per-block winning-vote shares from grid normalization.
    pub block_vote_shares: Option<BlockShareMask>,
    /// Detected background color, border coverage, and pixels removed.
    pub detected_bg: Option<[u8; 3]>,
    pub bg_coverage: Option<f32>,
    pub bg_pixels_removed: Option<u64>,
    /// Detected dither pairs: (color a, color b, alternating block count).
    pub dither_pairs: Vec<([u8; 3], [u8; 3], u32)>,
}

/// State carried through the pipeline stages.
pub struct PipelineState {
    /// The working image, mutated by each stage.
    pub image: RgbaImage,
    /// Original input dimensions (for preserving size).
    pub original_width: u32,
    pub original_height: u32,
    /// Detected (or overridden) pixel grid.
    pub grid: Option<Grid>,
    /// Background mask (true = background), always sized to the CURRENT
    /// `image` resolution. Built before grid normalization, applied after.
    pub bg_mask: Option<Vec<bool>>,
    /// Dither pairs detected post-normalization; pinned during
    /// quantization so the pattern survives.
    pub dither_pairs: Vec<DitherPair>,
    /// Diagnostic info for reporting / TUI display.
    pub diagnostics: PipelineDiagnostics,
}

impl PipelineState {
    pub fn new(image: RgbaImage) -> Self {
        let w = image.width();
        let h = image.height();
        Self {
            image,
            original_width: w,
            original_height: h,
            grid: None,
            bg_mask: None,
            dither_pairs: Vec::new(),
            diagnostics: PipelineDiagnostics::default(),
        }
    }
}

/// Run the full normalization pipeline on a single image.
pub fn run_pipeline(image: RgbaImage, config: &PipelineConfig) -> Result<PipelineState> {
    let mut state = PipelineState::new(image);

    // Stage 1: Grid detection. Overrides apply even when detection is
    // skipped — --no-grid-detect --grid-size N must still snap to the grid.
    if !config.grid.skip {
        grid_detect::detect_grid(&mut state, &config.grid)?;
    } else if let Some(grid) = grid_detect::override_grid(&config.grid) {
        grid.validate(state.image.width(), state.image.height())?;
        state.grid = Some(grid);
    }

    // Stage 2: Anti-aliasing removal (before downscale for best results)
    if !config.aa.skip {
        aa_removal::remove_aa(&mut state, &config.aa)?;
    }

    // Stage 3: Background detection + mask, at full resolution where the AA
    // fringe is genuinely 1px wide. Nothing is cleared yet — the mask rides
    // through grid normalization (masked pixels don't vote) and is applied
    // afterwards, so fringes can't get baked into solid halo blocks.
    // Chroma keys build their own global mask and combine with it.
    let mut removal_mask: Option<Vec<bool>> = None;
    if config.background.enabled {
        if let Some(bg) = background::resolve_background(&state.image, &config.background) {
            removal_mask = Some(background::build_bg_mask(
                &state.image,
                &bg,
                &config.background,
            ));
            state.diagnostics.detected_bg = Some([bg.color[0], bg.color[1], bg.color[2]]);
            state.diagnostics.bg_coverage = Some(bg.coverage);
        } else {
            info!("No dominant border color detected, skipping background removal");
        }
    }
    if !config.background.chroma_keys.is_empty() {
        let chroma = background::build_chroma_mask(
            &state.image,
            &config.background.chroma_keys,
            config.background.chroma_tolerance,
            config.background.defringe,
        );
        removal_mask = Some(match removal_mask {
            Some(mut m) => {
                for (a, b) in m.iter_mut().zip(chroma) {
                    *a |= b;
                }
                m
            }
            None => chroma,
        });
    }
    state.bg_mask = removal_mask;

    // Stage 4: Grid normalization (mask-aware)
    let used_snap_mode = config.downscale.mode == DownscaleMode::Snap;
    if state.grid.is_some() {
        downscale::majority_vote_downscale(&mut state, &config.downscale)?;
    }

    // Stage 5: Apply the background mask
    if let Some(mask) = state.bg_mask.take() {
        let removed = background::apply_bg_mask(&mut state.image, &mask);
        state.diagnostics.bg_pixels_removed = Some(removed as u64);
        info!(removed, "Background removal complete");
    }

    // Stage 6: Dither detection on the logical block grid — the pairs feed
    // quantization as pinned centroids so the pattern can't be flattened.
    if config.dither.enabled && !config.quantize.skip {
        let grid_for_dither = if used_snap_mode { state.grid } else { None };
        state.dither_pairs =
            dither::detect_dither_pairs(&state.image, grid_for_dither.as_ref(), &config.dither);
        if !state.dither_pairs.is_empty() {
            info!(pairs = state.dither_pairs.len(), "Detected dither pairs");
        }
        state.diagnostics.dither_pairs = state
            .dither_pairs
            .iter()
            .map(|p| (p.a_rgb, p.b_rgb, p.alternating))
            .collect();
    }

    // Stage 7: Color quantization (after background removal so background
    // colors never consume palette slots)
    if !config.quantize.skip {
        quantize::quantize_colors(&mut state, &config.quantize)?;
    }

    // Stage 8: Output sizing.
    //
    // Snap mode is already at original resolution. Reduced-resolution modes
    // hold the logical image here; the default is a crisp integer re-upscale
    // by the rounded pitch (a 48-cell sprite detected at 10.667px comes out
    // 528px, not Nearest-stretched back to 512 with uneven logical pixels —
    // recreating that misalignment is exactly what this tool exists to
    // remove). `logical_output` keeps the logical resolution instead.
    if !used_snap_mode && !config.downscale.logical_output {
        if let Some(grid) = state.grid {
            let (fx, fy) = grid.upscale_factors();
            if fx > 1 || fy > 1 {
                info!(fx, fy, "Integer re-upscale of logical image");
                state.image = integer_upscale(&state.image, fx, fy);
            }
        }
    }

    // Explicitly requested dimensions always win, as a final Nearest resize.
    let out_w = config.output_width.unwrap_or(state.image.width());
    let out_h = config.output_height.unwrap_or(state.image.height());
    let (cur_w, cur_h) = (state.image.width(), state.image.height());
    if cur_w != out_w || cur_h != out_h {
        info!(
            from_w = cur_w,
            from_h = cur_h,
            to_w = out_w,
            to_h = out_h,
            "Resizing to output dimensions"
        );
        state.image = image::imageops::resize(
            &state.image,
            out_w,
            out_h,
            image::imageops::FilterType::Nearest,
        );
    }

    Ok(state)
}

/// Exact pixel-repeat upscale by integer factors per axis.
pub(crate) fn integer_upscale(image: &RgbaImage, fx: u32, fy: u32) -> RgbaImage {
    let (w, h) = (image.width(), image.height());
    let mut out = RgbaImage::new(w * fx, h * fy);
    for y in 0..h {
        for x in 0..w {
            let p = *image.get_pixel(x, y);
            for dy in 0..fy {
                for dx in 0..fx {
                    out.put_pixel(x * fx + dx, y * fy + dy, p);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn quadrant_image(pitch: u32) -> RgbaImage {
        let size = pitch * 2;
        let mut img = RgbaImage::new(size, size);
        for y in 0..size {
            for x in 0..size {
                let c = match (x < pitch, y < pitch) {
                    (true, true) => Rgba([255, 0, 0, 255]),
                    (false, true) => Rgba([0, 255, 0, 255]),
                    (true, false) => Rgba([0, 0, 255, 255]),
                    (false, false) => Rgba([255, 255, 0, 255]),
                };
                img.put_pixel(x, y, c);
            }
        }
        img
    }

    fn base_config(mode: DownscaleMode) -> PipelineConfig {
        PipelineConfig {
            grid: GridDetectConfig {
                override_size: Some(6.0),
                override_phase: Some((0, 0)),
                ..Default::default()
            },
            downscale: DownscaleConfig {
                mode,
                ..Default::default()
            },
            quantize: QuantizeConfig {
                skip: true,
                ..Default::default()
            },
            aa: AaRemovalConfig {
                skip: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn test_reduced_mode_defaults_to_integer_reupscale() {
        let state =
            run_pipeline(quadrant_image(6), &base_config(DownscaleMode::MajorityVote)).unwrap();
        // 2x2 logical at pitch 6 -> 12x12 exact re-upscale, uniform blocks.
        assert_eq!((state.image.width(), state.image.height()), (12, 12));
        assert_eq!(*state.image.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*state.image.get_pixel(5, 5), Rgba([255, 0, 0, 255]));
        assert_eq!(*state.image.get_pixel(6, 0), Rgba([0, 255, 0, 255]));
    }

    #[test]
    fn test_logical_output_keeps_logical_size() {
        let mut config = base_config(DownscaleMode::MajorityVote);
        config.downscale.logical_output = true;
        let state = run_pipeline(quadrant_image(6), &config).unwrap();
        assert_eq!((state.image.width(), state.image.height()), (2, 2));
    }

    #[test]
    fn test_snap_keeps_original_dims() {
        let state = run_pipeline(quadrant_image(6), &base_config(DownscaleMode::Snap)).unwrap();
        assert_eq!((state.image.width(), state.image.height()), (12, 12));
    }

    #[test]
    fn test_explicit_dims_win() {
        let mut config = base_config(DownscaleMode::MajorityVote);
        config.output_width = Some(24);
        config.output_height = Some(24);
        let state = run_pipeline(quadrant_image(6), &config).unwrap();
        assert_eq!((state.image.width(), state.image.height()), (24, 24));
    }
}
