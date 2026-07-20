//! Browser bindings for the pixfix pipeline — powers the "try it" demo on
//! the docs site. One exported function: bytes in, normalized PNG + grid
//! stats out. Everything runs client-side; no image ever leaves the page.

use js_sys::{Object, Reflect, Uint8Array};
use pixfix::image_util::io::{encode_image, OutputFormat};
use pixfix::pipeline::{run_pipeline, PipelineConfig};
use wasm_bindgen::prelude::*;

/// Keeps the demo responsive: pipeline cost grows with pixel count, and a
/// browser tab has no progress bar to hide behind.
const MAX_DIM: u32 = 2048;

/// Normalize an image (PNG/JPEG bytes) with the default snap pipeline.
///
/// - `colors`: quantization palette size; 0 skips quantization, otherwise
///   clamped to at least 2.
/// - `coarsen`: integer pitch multiplier (1 = off), same as `--coarsen`.
///
/// Returns `{ png: Uint8Array, pitchX, pitchY, confidence, logicalW,
/// logicalH, accepted, guessPitch }` where the grid fields are null when
/// detection declined to snap (`accepted: false`; `guessPitch` then carries
/// the best guess, if any).
#[wasm_bindgen]
pub fn normalize(png_bytes: &[u8], colors: u32, coarsen: u32) -> Result<JsValue, JsValue> {
    let image = image::load_from_memory(png_bytes)
        .map_err(|e| JsValue::from_str(&format!("could not decode image: {}", e)))?
        .to_rgba8();

    if image.width() > MAX_DIM || image.height() > MAX_DIM {
        return Err(JsValue::from_str(&format!(
            "image is {}x{} — the demo caps at {}x{} (the CLI has no limit)",
            image.width(),
            image.height(),
            MAX_DIM,
            MAX_DIM
        )));
    }

    let mut config = PipelineConfig::default();
    config.grid.coarsen = coarsen.max(1);
    config.quantize.seed = 0;
    if colors > 0 {
        config.quantize.num_colors = Some(colors.max(2));
    } else {
        config.quantize.skip = true;
    }

    let state = run_pipeline(image, &config).map_err(|e| JsValue::from_str(&e.to_string()))?;

    let png = encode_image(&state.image, OutputFormat::Png)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;

    let d = &state.diagnostics;
    let logical = state
        .grid
        .map(|g| g.logical_size(state.original_width, state.original_height));

    let out = Object::new();
    let set = |key: &str, value: JsValue| {
        // Reflect::set on a fresh plain object cannot fail.
        let _ = Reflect::set(&out, &JsValue::from_str(key), &value);
    };
    set("png", Uint8Array::from(png.as_slice()).into());
    set("pitchX", opt_f32(state.grid.map(|g| g.pitch_x)));
    set("pitchY", opt_f32(state.grid.map(|g| g.pitch_y)));
    set("confidence", opt_f32(d.grid_confidence));
    set("logicalW", opt_u32(logical.map(|(w, _)| w)));
    set("logicalH", opt_u32(logical.map(|(_, h)| h)));
    set("accepted", JsValue::from_bool(state.grid.is_some()));
    set("guessPitch", opt_f32(d.grid_best_guess.map(|g| g.pitch_x)));

    Ok(out.into())
}

fn opt_f32(v: Option<f32>) -> JsValue {
    v.map(|n| JsValue::from_f64(n as f64))
        .unwrap_or(JsValue::NULL)
}

fn opt_u32(v: Option<u32>) -> JsValue {
    v.map(|n| JsValue::from_f64(n as f64))
        .unwrap_or(JsValue::NULL)
}
