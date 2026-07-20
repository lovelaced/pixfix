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
pub use background::{BackgroundConfig, detect_border_color, is_bg_pixel};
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
    if config.background.enabled {
        if let Some(bg) = background::resolve_background(&state.image, &config.background) {
            state.bg_mask = Some(background::build_bg_mask(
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

    // Stage 6: Resize to final output size
    // Snap mode already outputs at original resolution, so only resize if
    // the user explicitly requested different dimensions.
    let out_w = if used_snap_mode {
        config.output_width.unwrap_or(state.image.width())
    } else {
        config.output_width.unwrap_or(state.original_width)
    };
    let out_h = if used_snap_mode {
        config.output_height.unwrap_or(state.image.height())
    } else {
        config.output_height.unwrap_or(state.original_height)
    };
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
