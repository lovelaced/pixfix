//! Real-image regression corpus: genuine Midjourney outputs with known
//! detection behavior. Synthetic tests can't catch perceptual regressions
//! on the inputs this tool actually exists for — these can.
//!
//! Assertions are on detection RESULTS (pitch, confidence, acceptance)
//! within tolerances, not output bytes: profile accumulation reduces
//! floats in parallel, so the last bits can differ across thread
//! schedules even though decisions are stable.

use pixfix::pipeline::{grid_detect, GridDetectConfig, PipelineState};

fn load(name: &str) -> image::RgbaImage {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/corpus")
        .join(name);
    image::open(path).expect("corpus image").to_rgba8()
}

fn detect(img: image::RgbaImage) -> PipelineState {
    let mut state = PipelineState::new(img);
    grid_detect::detect_grid(&mut state, &GridDetectConfig::default()).unwrap();
    state
}

#[test]
fn narrowboat_detects_2px_render_quantum() {
    // 1024x1024 Midjourney render, true grid ~2px. Detection must accept
    // it (confidence over the 0.35 floor) at pitch 2 on both axes.
    let state = detect(load("mj_narrowboat_dusk.png"));
    let grid = state.grid.expect("must be accepted");
    assert!(
        (grid.pitch_x - 2.0).abs() < 0.05,
        "pitch_x {} drifted from the known 2px quantum",
        grid.pitch_x
    );
    assert!(
        (grid.pitch_y - 2.0).abs() < 0.05,
        "pitch_y {}",
        grid.pitch_y
    );
    let confidence = state.diagnostics.grid_confidence.unwrap();
    assert!(
        (0.30..=0.60).contains(&confidence),
        "confidence {} left its known band — detection behavior changed",
        confidence
    );
}

#[test]
fn telescope_declines_but_reconciles_axes() {
    // 1456x816, dense dither + starfield + meteor streaks. Known behavior:
    // detection DECLINES (confidence under the floor — the noise is real),
    // but cross-axis reconciliation must keep the best guess square at
    // ~2.71px; before that fix the x-axis locked its 2nd harmonic (5.41).
    let state = detect(load("mj_telescope_aurora.png"));
    assert!(
        state.grid.is_none(),
        "this image is known-noisy; silently accepting it is a regression"
    );
    let guess = state
        .diagnostics
        .grid_best_guess
        .expect("a best guess is always reported");
    assert!(
        (guess.pitch_x - guess.pitch_y).abs() < 0.1,
        "axes must reconcile to a square guess, got {} x {}",
        guess.pitch_x,
        guess.pitch_y
    );
    assert!(
        (2.4..=3.0).contains(&guess.pitch_x),
        "best guess {} left the known ~2.71px band",
        guess.pitch_x
    );
}
