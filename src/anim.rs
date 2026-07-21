//! Animated-GIF support: decode, run the pipeline coherently across frames,
//! re-encode with the original timing.
//!
//! Coherence is the whole point. Running the single-image pipeline per frame
//! would detect a slightly different grid, background, and palette on every
//! frame, and the animation would shimmer. Instead, everything global is
//! decided once and shared: the grid comes from the first frame, the
//! background color is resolved once, and one palette is extracted from a
//! histogram merged across all frames. Only the genuinely per-frame work
//! (AA removal, mask building, block snapping, palette snapping) runs per
//! frame.

use std::io::Cursor;

use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::{AnimationDecoder, Delay, Frame, RgbaImage};
use tracing::info;

use crate::color::palette_match::PaletteMatcher;
use crate::error::{NormalizeError, Result};
use crate::image_util::histogram::ColorHistogram;
use crate::pipeline::background::DetectedBackground;
use crate::pipeline::{
    aa_removal, background, dither, downscale, grid_detect, integer_upscale, quantize, DitherPair,
    DownscaleMode, Grid, PipelineConfig, PipelineDiagnostics, PipelineState,
};

/// A decoded animation: full composited frames plus their timing.
pub struct AnimatedImage {
    /// Composited full-canvas RGBA frames (the decoder resolves GIF
    /// disposal methods; every frame is the complete picture).
    pub frames: Vec<RgbaImage>,
    /// Per-frame delay as (numerator, denominator) milliseconds, exactly as
    /// decoded, so re-encoding preserves the original timing.
    pub delays: Vec<(u32, u32)>,
}

/// The result of the animated pipeline: processed frames, original timing,
/// and the shared grid plus first-frame diagnostics.
pub struct AnimatedState {
    pub frames: Vec<RgbaImage>,
    pub delays: Vec<(u32, u32)>,
    /// Input canvas dimensions (all frames share them).
    pub original_width: u32,
    pub original_height: u32,
    /// The one grid applied to every frame (detected on the first).
    pub grid: Option<Grid>,
    /// First-frame diagnostics, with color counts computed across ALL
    /// frames (merged histograms).
    pub diagnostics: PipelineDiagnostics,
}

/// Whether a byte buffer starts with a GIF signature.
pub fn is_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

fn load_err(source: image::ImageError) -> NormalizeError {
    NormalizeError::ImageLoad {
        path: "<gif>".into(),
        source,
    }
}

fn encode_err(source: image::ImageError) -> NormalizeError {
    NormalizeError::Encode {
        path: "<gif>".into(),
        source,
    }
}

/// Decode a GIF (animated or not) into composited full frames with delays.
pub fn decode_gif(bytes: &[u8]) -> Result<AnimatedImage> {
    let decoder = GifDecoder::new(Cursor::new(bytes)).map_err(load_err)?;
    let raw = decoder.into_frames().collect_frames().map_err(load_err)?;

    let mut frames = Vec::with_capacity(raw.len());
    let mut delays = Vec::with_capacity(raw.len());
    for frame in raw {
        delays.push(frame.delay().numer_denom_ms());
        frames.push(frame.into_buffer());
    }
    if frames.is_empty() {
        return Err(NormalizeError::InvalidInput(
            "GIF contains no frames".to_string(),
        ));
    }
    let (w, h) = (frames[0].width(), frames[0].height());
    if frames.iter().any(|f| f.width() != w || f.height() != h) {
        return Err(NormalizeError::InvalidInput(
            "GIF frames decoded to inconsistent dimensions".to_string(),
        ));
    }
    Ok(AnimatedImage { frames, delays })
}

/// Encode frames as an infinitely looping animated GIF, preserving
/// per-frame delays. Pure in-memory; the caller owns any file I/O.
pub fn encode_gif(frames: &[RgbaImage], delays: &[(u32, u32)]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut encoder = GifEncoder::new(&mut bytes);
        encoder.set_repeat(Repeat::Infinite).map_err(encode_err)?;
        for (i, image) in frames.iter().enumerate() {
            let (num, den) = delays.get(i).copied().unwrap_or((100, 1));
            let frame =
                Frame::from_parts(image.clone(), 0, 0, Delay::from_numer_denom_ms(num, den));
            encoder.encode_frame(frame).map_err(encode_err)?;
        }
    }
    Ok(bytes)
}

/// Run the normalization pipeline over an animation with shared decisions:
/// one grid (from the first frame), one background color (resolved once on
/// the first frame), one palette (merged histogram across all frames).
/// Stage order and mask semantics mirror [`crate::pipeline::run_pipeline`].
pub fn run_pipeline_animated(
    anim: AnimatedImage,
    config: &PipelineConfig,
) -> Result<AnimatedState> {
    let AnimatedImage { frames, delays } = anim;
    let Some(first) = frames.first() else {
        return Err(NormalizeError::InvalidInput(
            "animated GIF has no frames".to_string(),
        ));
    };
    let (original_width, original_height) = (first.width(), first.height());
    if frames
        .iter()
        .any(|f| f.width() != original_width || f.height() != original_height)
    {
        return Err(NormalizeError::InvalidInput(
            "animated GIF frames have inconsistent dimensions".to_string(),
        ));
    }

    // Stage 1 (once): grid detection on the first frame. The same grid is
    // applied to every frame so blocks can never drift between frames; when
    // detection declines, no frame is snapped — same as the still path.
    let mut probe = PipelineState::new(first.clone());
    if !config.grid.skip {
        grid_detect::detect_grid(&mut probe, &config.grid)?;
    } else if let Some(grid) = grid_detect::override_grid(&config.grid) {
        grid.validate(original_width, original_height)?;
        probe.grid = Some(grid);
    }
    let shared_grid = probe.grid;
    let grid_diag = probe.diagnostics;

    let used_snap_mode = config.downscale.mode == DownscaleMode::Snap;

    // Stages 2-5 per frame. The background COLOR is resolved once, on the
    // first frame post-AA (per-frame re-detection could flicker between
    // colors); the mask is rebuilt per frame from that shared color, and
    // chroma keys mask each frame as normal.
    let mut shared_bg: Option<DetectedBackground> = None;
    let mut states: Vec<PipelineState> = Vec::with_capacity(frames.len());
    for (i, frame) in frames.into_iter().enumerate() {
        let mut state = PipelineState::new(frame);
        state.grid = shared_grid;

        // Stage 2: AA removal.
        if !config.aa.skip {
            aa_removal::remove_aa(&mut state, &config.aa)?;
        }

        // Stage 3: background mask (shared color) + chroma keys, at full
        // resolution. Nothing is cleared yet — masked pixels don't vote in
        // the snap, and the mask is applied afterwards.
        if i == 0 && config.background.enabled {
            shared_bg = background::resolve_background(&state.image, &config.background);
            if shared_bg.is_none() {
                info!("No dominant border color detected, skipping background removal");
            }
        }
        let mut removal_mask: Option<Vec<bool>> = None;
        if let Some(ref bg) = shared_bg {
            removal_mask = Some(background::build_bg_mask(
                &state.image,
                bg,
                &config.background,
            ));
            state.diagnostics.detected_bg = Some([bg.color[0], bg.color[1], bg.color[2]]);
            state.diagnostics.bg_coverage = Some(bg.coverage);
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

        // Stage 4: grid normalization (mask-aware).
        if state.grid.is_some() {
            downscale::majority_vote_downscale(&mut state, &config.downscale)?;
        }

        // Stage 5: apply the background mask.
        if let Some(mask) = state.bg_mask.take() {
            let removed = background::apply_bg_mask(&mut state.image, &mask);
            state.diagnostics.bg_pixels_removed = Some(removed as u64);
        }

        states.push(state);
    }

    // Diagnostics: the first frame's per-frame stats plus the grid
    // detection results from the probe run.
    let mut diagnostics = states[0].diagnostics.clone();
    diagnostics.grid_confidence = grid_diag.grid_confidence;
    diagnostics.grid_scores = grid_diag.grid_scores;
    diagnostics.grid_best_guess = grid_diag.grid_best_guess;

    // Stage 6 (once): dither detection on the first post-snap frame; the
    // pairs pin quantization centroids exactly as in the still path.
    let mut dither_pairs: Vec<DitherPair> = Vec::new();
    if config.dither.enabled && !config.quantize.skip {
        let grid_for_dither = if used_snap_mode { shared_grid } else { None };
        dither_pairs =
            dither::detect_dither_pairs(&states[0].image, grid_for_dither.as_ref(), &config.dither);
        if !dither_pairs.is_empty() {
            info!(pairs = dither_pairs.len(), "Detected dither pairs");
        }
        diagnostics.dither_pairs = dither_pairs
            .iter()
            .map(|p| (p.a_rgb, p.b_rgb, p.alternating))
            .collect();
    }

    // Stage 7 (once): shared quantization. ONE histogram merged across all
    // post-snap frames feeds palette extraction, and ONE matcher snaps
    // every frame, so colors cannot flicker between per-frame palettes.
    let mut frames: Vec<RgbaImage> = states.into_iter().map(|s| s.image).collect();
    if !config.quantize.skip {
        let merged = merged_histogram(&frames);
        let unique_before = merged.unique_colors();
        if let Some((palette_oklab, palette_rgba)) =
            quantize::resolve_palette(&merged, &config.quantize, &dither_pairs)?
        {
            let mut matcher = PaletteMatcher::from_parts(palette_oklab, palette_rgba);
            quantize::warn_collapsed_dither_pairs(&mut matcher, &dither_pairs);
            for frame in &mut frames {
                matcher.snap_image(frame);
            }
            let unique_after = merged_histogram(&frames).unique_colors();
            diagnostics.unique_colors_before = Some(unique_before as u32);
            diagnostics.unique_colors_after = Some(unique_after as u32);
            info!(colors = unique_after, "Quantization complete (shared)");
        }
    }

    // Stage 8: output sizing, identical per frame (integer re-upscale for
    // reduced modes, then explicit target dimensions).
    let frames = frames
        .into_iter()
        .map(|f| finalize_output_size(f, shared_grid, used_snap_mode, config))
        .collect();

    Ok(AnimatedState {
        frames,
        delays,
        original_width,
        original_height,
        grid: shared_grid,
        diagnostics,
    })
}

/// Merged color histogram across all frames (counts summed).
fn merged_histogram(frames: &[RgbaImage]) -> ColorHistogram {
    ColorHistogram::from_pixels(frames.iter().flat_map(|f| f.pixels().map(|p| p.0)))
}

/// Mirror of `run_pipeline` stage 8 for one frame: reduced modes get the
/// crisp integer re-upscale unless `logical_output`; explicit output
/// dimensions always win as a final Nearest resize.
fn finalize_output_size(
    mut image: RgbaImage,
    grid: Option<Grid>,
    used_snap_mode: bool,
    config: &PipelineConfig,
) -> RgbaImage {
    if !used_snap_mode && !config.downscale.logical_output {
        if let Some(grid) = grid {
            let (fx, fy) = grid.upscale_factors();
            if fx > 1 || fy > 1 {
                image = integer_upscale(&image, fx, fy);
            }
        }
    }
    let out_w = config.output_width.unwrap_or(image.width());
    let out_h = config.output_height.unwrap_or(image.height());
    if image.width() != out_w || image.height() != out_h {
        image = image::imageops::resize(&image, out_w, out_h, image::imageops::FilterType::Nearest);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::QuantizeConfig;
    use image::Rgba;

    const BASE: [Rgba<u8>; 4] = [
        Rgba([255, 0, 0, 255]),
        Rgba([0, 255, 0, 255]),
        Rgba([0, 0, 255, 255]),
        Rgba([255, 255, 0, 255]),
    ];
    const SQUARE: Rgba<u8> = Rgba([30, 30, 30, 255]);

    /// One 8x8-cell frame at pitch 4: deterministic per-cell colors plus a
    /// 2x2-cell dark square whose position moves with the frame index.
    fn synthetic_frame(index: u32) -> RgbaImage {
        let (cells, pitch) = (8u32, 4u32);
        let size = cells * pitch;
        let mut img = RgbaImage::new(size, size);
        for y in 0..size {
            for x in 0..size {
                let (cx, cy) = ((x / pitch) as usize, (y / pitch) as usize);
                img.put_pixel(x, y, BASE[(cy * 31 + cx * 17 + cy * cx * 7) % BASE.len()]);
            }
        }
        let sq_cx = 1 + index; // moving square at cells (sq_cx..sq_cx+2, 2..4)
        for y in (2 * pitch)..(4 * pitch) {
            for x in (sq_cx * pitch)..((sq_cx + 2) * pitch) {
                img.put_pixel(x, y, SQUARE);
            }
        }
        img
    }

    fn synthetic_anim() -> AnimatedImage {
        AnimatedImage {
            frames: (0..3).map(synthetic_frame).collect(),
            delays: vec![(100, 1), (200, 1), (50, 1)],
        }
    }

    #[test]
    fn test_animation_shares_grid_and_palette() {
        let config = PipelineConfig {
            quantize: QuantizeConfig {
                num_colors: Some(4),
                seed: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = run_pipeline_animated(synthetic_anim(), &config).unwrap();

        assert_eq!(state.frames.len(), 3, "frame count preserved");
        assert_eq!(state.delays, vec![(100, 1), (200, 1), (50, 1)]);

        let grid = state.grid.expect("grid detected once on the first frame");
        assert!(
            (grid.pitch_x - 4.0).abs() < 0.05,
            "expected pitch ~4, got {}",
            grid.pitch_x
        );

        // The shared palette must hold across the whole animation: the
        // UNION of unique colors over all frames fits the budget. Five
        // input colors quantized per frame could keep different survivors
        // per frame and blow past it.
        let mut union = std::collections::HashSet::new();
        for frame in &state.frames {
            for p in frame.pixels() {
                union.insert(p.0);
            }
        }
        assert!(
            union.len() <= 4,
            "union of colors across frames must fit the budget, got {}",
            union.len()
        );
    }

    #[test]
    fn test_no_snap_when_detection_declines() {
        // Uniform frames give detection nothing; no frame may be snapped
        // and the input must pass through unscathed.
        let frames: Vec<RgbaImage> = (0..2)
            .map(|_| RgbaImage::from_pixel(16, 16, Rgba([128, 128, 128, 255])))
            .collect();
        let anim = AnimatedImage {
            frames: frames.clone(),
            delays: vec![(100, 1), (100, 1)],
        };
        let config = PipelineConfig {
            quantize: QuantizeConfig {
                skip: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = run_pipeline_animated(anim, &config).unwrap();
        assert!(state.grid.is_none());
        assert_eq!(state.frames, frames);
    }

    #[test]
    fn test_delays_and_pixels_survive_encode_decode_roundtrip() {
        let anim = synthetic_anim();
        let bytes = encode_gif(&anim.frames, &anim.delays).unwrap();
        assert!(is_gif(&bytes));

        let decoded = decode_gif(&bytes).unwrap();
        assert_eq!(decoded.frames.len(), 3);
        for (i, (orig, dec)) in anim.delays.iter().zip(&decoded.delays).enumerate() {
            assert_eq!(
                orig.0 as u64 * dec.1 as u64,
                dec.0 as u64 * orig.1 as u64,
                "frame {} delay must survive the roundtrip ({:?} vs {:?})",
                i,
                orig,
                dec
            );
        }
        // Fully opaque frames with few colors encode with an exact palette,
        // so decoding must reproduce the composited full frames verbatim.
        for (i, (orig, dec)) in anim.frames.iter().zip(&decoded.frames).enumerate() {
            assert_eq!(orig, dec, "frame {} pixels must roundtrip exactly", i);
        }
    }

    #[test]
    fn test_encode_is_deterministic() {
        let anim = synthetic_anim();
        let a = encode_gif(&anim.frames, &anim.delays).unwrap();
        let b = encode_gif(&anim.frames, &anim.delays).unwrap();
        assert_eq!(a, b, "same frames must encode to identical bytes");
    }

    #[test]
    fn test_empty_animation_rejected() {
        let anim = AnimatedImage {
            frames: Vec::new(),
            delays: Vec::new(),
        };
        assert!(matches!(
            run_pipeline_animated(anim, &PipelineConfig::default()),
            Err(NormalizeError::InvalidInput(_))
        ));
    }
}
