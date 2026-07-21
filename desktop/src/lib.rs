use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, RgbaImage};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};

use pixfix::batch::{run_batch, BatchEvent, BatchOptions, ResolvedInputs};
use pixfix::color::lospec;
use pixfix::color::palettes::{self, ALL_PALETTES};
use pixfix::config::parse_hex_color;
use pixfix::image_util::histogram::ColorHistogram;
use pixfix::image_util::io;
use pixfix::pipeline::{
    resolve_pipeline_config, run_pipeline, DownscaleMode, PaletteSource, PipelineConfig,
    PipelineDiagnostics, PipelineOptions,
};
use pixfix::report::FileStatus;

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AppState {
    original: Option<RgbaImage>,
    processed: Option<RgbaImage>,
    config: PipelineConfig,
    diagnostics: Option<PipelineDiagnostics>,
    unique_colors: usize,
    sheet_tiles: Option<Vec<(u32, u32, RgbaImage)>>,
    /// Monotonic run counter. Pipeline results are stored only if no newer
    /// run started while this one was executing, so a slow older run can't
    /// overwrite a newer result during slider scrubbing.
    generation: u64,
}

// ---------------------------------------------------------------------------
// Serializable types for JS communication
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageInfo {
    width: u32,
    height: u32,
    grid_size: Option<f32>,
    grid_pitch_y: Option<f32>,
    grid_confidence: Option<f32>,
    unique_colors: usize,
    low_confidence_blocks: Option<u32>,
    grid_scores: Vec<(f32, f32)>,
    histogram: Vec<ColorEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessConfig {
    grid_size: Option<f32>,
    grid_phase_x: Option<u32>,
    grid_phase_y: Option<u32>,
    max_grid_candidate: Option<u32>,
    no_grid_detect: bool,
    downscale_mode: String,
    aa_threshold: Option<f32>,
    palette_name: Option<String>,
    auto_colors: Option<u32>,
    custom_palette: Option<Vec<String>>,
    remove_bg: bool,
    bg_color: Option<String>,
    border_threshold: Option<f32>,
    no_quantize: bool,
    bg_tolerance: f32,
    flood_fill: bool,
    #[serde(default)]
    chroma_key: Option<String>,
    #[serde(default)]
    coarsen: Option<u32>,
    #[serde(default)]
    min_confidence: Option<f32>,
    output_scale: Option<u32>,
    output_width: Option<u32>,
    output_height: Option<u32>,
}

impl ProcessConfig {
    /// Lower into the library's [`PipelineOptions`]. The original image
    /// dimensions are needed to turn `output_scale` into absolute output
    /// dimensions.
    fn to_options(
        &self,
        original_width: u32,
        original_height: u32,
    ) -> Result<PipelineOptions, String> {
        let downscale_mode = self.downscale_mode.parse::<DownscaleMode>()?;

        // Precedence: custom palette > named palette > auto-extract.
        let palette = if let Some(ref lines) = self.custom_palette {
            let colors =
                palettes::parse_hex_palette(&lines.join("\n")).map_err(|e| e.to_string())?;
            if colors.is_empty() {
                None
            } else {
                Some(PaletteSource::Custom {
                    colors,
                    label: None,
                })
            }
        } else if let Some(ref name) = self.palette_name {
            Some(PaletteSource::Named(name.clone()))
        } else {
            self.auto_colors.map(PaletteSource::AutoExtract)
        };

        let bg_color = match self.bg_color {
            Some(ref hex) => {
                Some(parse_hex_color(hex).map_err(|e| format!("background color: {}", e))?)
            }
            None => None,
        };

        let chroma_keys_parsed = match self.chroma_key {
            Some(ref hex) if !hex.trim().is_empty() => Some(vec![
                parse_hex_color(hex).map_err(|e| format!("chroma key: {}", e))?
            ]),
            _ => None,
        };

        // Explicit dimensions take priority over scale.
        let (output_width, output_height) =
            if self.output_width.is_some() || self.output_height.is_some() {
                (self.output_width, self.output_height)
            } else {
                match self.output_scale {
                    Some(scale) if scale > 1 => {
                        (Some(original_width * scale), Some(original_height * scale))
                    }
                    _ => (None, None),
                }
            };

        Ok(PipelineOptions {
            grid_size: self.grid_size,
            grid_phase: match (self.grid_phase_x, self.grid_phase_y) {
                (Some(x), Some(y)) => Some((x, y)),
                _ => None,
            },
            max_grid_candidate: self.max_grid_candidate,
            no_grid_detect: self.no_grid_detect.then_some(true),
            coarsen: self.coarsen.filter(|&c| c >= 1),
            min_confidence: self.min_confidence,
            downscale_mode: Some(downscale_mode),
            keep_alpha: None,
            logical_output: None,
            aa_threshold: self.aa_threshold,
            aa_skip: self.aa_threshold.map(|_| false),
            aa_passes: None,
            palette,
            no_quantize: self.no_quantize.then_some(true),
            seed: None,
            flatten_dither: None,
            bg_enabled: Some(self.remove_bg),
            bg_color,
            bg_border_threshold: self.border_threshold,
            bg_color_tolerance: Some(self.bg_tolerance),
            bg_flood_fill: Some(self.flood_fill),
            chroma_keys: chroma_keys_parsed,
            chroma_tolerance: None,
            output_width,
            output_height,
        })
    }

    /// Resolve into a concrete config through the library's single assembly
    /// path (pixfix has no config-file layer).
    fn to_config(
        &self,
        original_width: u32,
        original_height: u32,
    ) -> Result<PipelineConfig, String> {
        let options = self.to_options(original_width, original_height)?;
        resolve_pipeline_config(options, PipelineOptions::default()).map_err(|e| e.to_string())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LospecResult {
    name: String,
    slug: String,
    num_colors: usize,
    colors: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessResult {
    width: u32,
    height: u32,
    grid_size: Option<f32>,
    grid_pitch_y: Option<f32>,
    grid_confidence: Option<f32>,
    unique_colors: usize,
    low_confidence_blocks: Option<u32>,
    grid_scores: Vec<(f32, f32)>,
    histogram: Vec<ColorEntry>,
}

#[derive(Serialize, Clone)]
struct ColorEntry {
    hex: String,
    r: u8,
    g: u8,
    b: u8,
    percent: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaletteInfo {
    name: String,
    slug: String,
    num_colors: usize,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn build_histogram_entries(img: &RgbaImage, top_n: usize) -> (Vec<ColorEntry>, usize) {
    let hist = ColorHistogram::from_image(img);
    let total = hist.total_pixels() as f64;
    let unique = hist.unique_colors();
    let entries = hist
        .top_n(top_n)
        .into_iter()
        .map(|(rgba, count)| {
            let [r, g, b, _] = rgba.0;
            ColorEntry {
                hex: format!("#{:02X}{:02X}{:02X}", r, g, b),
                r,
                g,
                b,
                percent: (count as f64 / total) * 100.0,
            }
        })
        .collect();
    (entries, unique)
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

fn build_gif_bytes(
    tiles: &[(u32, u32, RgbaImage)],
    mode: &str,
    row: Option<u32>,
    fps: u32,
) -> Result<Vec<u8>, String> {
    if fps == 0 || fps > 100 {
        return Err("FPS must be between 1 and 100".to_string());
    }

    // Select frames based on mode
    let frame_images: Vec<&RgbaImage> = match mode {
        "row" => {
            let target_row = row.ok_or("Row number required for row mode")?;
            let mut row_tiles: Vec<_> = tiles.iter().filter(|(_, r, _)| *r == target_row).collect();
            if row_tiles.is_empty() {
                return Err(format!("No tiles found in row {}", target_row));
            }
            row_tiles.sort_by_key(|(c, _, _)| *c);
            row_tiles.into_iter().map(|(_, _, img)| img).collect()
        }
        "all" => {
            let mut sorted: Vec<_> = tiles.iter().collect();
            sorted.sort_by_key(|(c, r, _)| (*r, *c));
            sorted.into_iter().map(|(_, _, img)| img).collect()
        }
        _ => return Err(format!("Unknown GIF mode: {}", mode)),
    };

    if frame_images.is_empty() {
        return Err("No frames to encode".to_string());
    }

    // GIF delay: fps → milliseconds per frame
    let delay_ms = 1000u32 / fps;
    let delay = Delay::from_numer_denom_ms(delay_ms, 1);

    let frames: Vec<Frame> = frame_images
        .into_iter()
        .map(|img| Frame::from_parts(img.clone(), 0, 0, delay))
        .collect();

    let mut buf = Cursor::new(Vec::new());
    {
        let mut encoder = GifEncoder::new(&mut buf);
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| e.to_string())?;
        encoder.encode_frames(frames).map_err(|e| e.to_string())?;
    }

    Ok(buf.into_inner())
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
async fn open_image(path: String, state: State<'_, Mutex<AppState>>) -> Result<ImageInfo, String> {
    let img = io::load_image(std::path::Path::new(&path)).map_err(|e| e.to_string())?;

    // Run pipeline with default config
    let pipeline_input = img.clone();
    let pipeline_state = tauri::async_runtime::spawn_blocking(move || {
        run_pipeline(pipeline_input, &PipelineConfig::default())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let processed = pipeline_state.image;
    let (histogram, unique_colors) = build_histogram_entries(&processed, 20);

    let info = ImageInfo {
        width: img.width(),
        height: img.height(),
        grid_size: pipeline_state.grid.map(|g| g.pitch_x),
        grid_pitch_y: pipeline_state.grid.map(|g| g.pitch_y),
        grid_confidence: pipeline_state.diagnostics.grid_confidence,
        unique_colors,
        low_confidence_blocks: pipeline_state
            .diagnostics
            .block_vote_shares
            .as_ref()
            .map(|m| m.low_confidence_blocks().len() as u32),
        grid_scores: pipeline_state.diagnostics.grid_scores.clone(),
        histogram,
    };

    let mut st = state.lock();
    // A new image invalidates any in-flight process run.
    st.generation += 1;
    st.original = Some(img);
    st.processed = Some(processed);
    st.config = PipelineConfig::default();
    st.diagnostics = Some(pipeline_state.diagnostics);
    st.unique_colors = unique_colors;

    Ok(info)
}

#[tauri::command]
async fn process(
    pc: ProcessConfig,
    state: State<'_, Mutex<AppState>>,
) -> Result<ProcessResult, String> {
    let (original, my_gen) = {
        let mut st = state.lock();
        let original = st.original.clone().ok_or("No image loaded")?;
        st.generation += 1;
        (original, st.generation)
    };

    let config = pc.to_config(original.width(), original.height())?;
    let run_config = config.clone();
    let pipeline_state =
        tauri::async_runtime::spawn_blocking(move || run_pipeline(original, &run_config))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;

    let processed = pipeline_state.image;
    let (histogram, unique_colors) = build_histogram_entries(&processed, 20);

    let result = ProcessResult {
        width: processed.width(),
        height: processed.height(),
        grid_size: pipeline_state.grid.map(|g| g.pitch_x),
        grid_pitch_y: pipeline_state.grid.map(|g| g.pitch_y),
        grid_confidence: pipeline_state.diagnostics.grid_confidence,
        unique_colors,
        low_confidence_blocks: pipeline_state
            .diagnostics
            .block_vote_shares
            .as_ref()
            .map(|m| m.low_confidence_blocks().len() as u32),
        grid_scores: pipeline_state.diagnostics.grid_scores.clone(),
        histogram,
    };

    // Store results only if no newer run started while this one executed.
    let mut st = state.lock();
    if st.generation == my_gen {
        st.processed = Some(processed);
        st.config = config;
        st.diagnostics = Some(pipeline_state.diagnostics);
        st.unique_colors = unique_colors;
    }

    Ok(result)
}

#[tauri::command]
async fn get_image(
    which: String,
    state: State<'_, Mutex<AppState>>,
) -> Result<tauri::ipc::Response, String> {
    let st = state.lock();
    let img = match which.as_str() {
        "original" => st.original.as_ref().ok_or("No image loaded")?,
        "processed" => st.processed.as_ref().ok_or("No processed image")?,
        _ => return Err(format!("Unknown image type: {}", which)),
    };
    Ok(tauri::ipc::Response::new(encode_png(img)?))
}

#[tauri::command]
async fn save_image(path: String, state: State<'_, Mutex<AppState>>) -> Result<(), String> {
    let st = state.lock();
    let img = st.processed.as_ref().ok_or("No processed image to save")?;
    io::save_image(img, &PathBuf::from(&path)).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_palettes() -> Vec<PaletteInfo> {
    ALL_PALETTES
        .iter()
        .map(|p| PaletteInfo {
            name: p.name.to_string(),
            slug: p.slug.to_string(),
            num_colors: p.colors.len(),
        })
        .collect()
}

#[tauri::command]
async fn fetch_lospec(slug: String) -> Result<LospecResult, String> {
    let palette = lospec::fetch_lospec_palette(&slug, false).map_err(|e| e.to_string())?;
    Ok(LospecResult {
        name: palette.name,
        slug: palette.slug,
        num_colors: palette.colors.len(),
        colors: palette
            .colors
            .iter()
            .map(|[r, g, b]| format!("#{:02X}{:02X}{:02X}", r, g, b))
            .collect(),
    })
}

#[tauri::command]
fn get_palette_colors(slug: String) -> Result<Vec<String>, String> {
    let pal = ALL_PALETTES
        .iter()
        .find(|p| p.slug == slug)
        .ok_or_else(|| format!("Unknown palette: {}", slug))?;
    Ok(pal
        .colors
        .iter()
        .map(|[r, g, b]| format!("#{:02X}{:02X}{:02X}", r, g, b))
        .collect())
}

#[tauri::command]
fn load_palette_file(path: String) -> Result<Vec<String>, String> {
    let colors = palettes::load_hex_file(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
    if colors.is_empty() {
        return Err("No valid hex colors found in file".to_string());
    }
    Ok(colors
        .iter()
        .map(|[r, g, b]| format!("#{:02X}{:02X}{:02X}", r, g, b))
        .collect())
}

// ---------------------------------------------------------------------------
// Batch processing
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct BatchProgress {
    current: u32,
    total: u32,
    filename: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchSummary {
    succeeded: u32,
    failed: Vec<BatchFailure>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchFailure {
    path: String,
    error: String,
}

#[tauri::command]
async fn batch_process(
    input_paths: Vec<String>,
    output_dir: String,
    pc: ProcessConfig,
    overwrite: bool,
    app: tauri::AppHandle,
) -> Result<BatchSummary, String> {
    if input_paths.is_empty() {
        return Err("No input files".to_string());
    }
    // A scale multiplier depends on each image's own dimensions, but batch
    // shares one config across all files.
    if pc.output_scale.is_some_and(|s| s > 1)
        && pc.output_width.is_none()
        && pc.output_height.is_none()
    {
        return Err(
            "Batch can't apply a scale multiplier; set an explicit output width and height instead"
                .to_string(),
        );
    }

    let out_dir = PathBuf::from(&output_dir);
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Failed to create output directory: {}", e))?;

    // Scale was rejected above, so the dimensions passed here are never used.
    let config = pc.to_config(0, 0)?;

    let inputs = ResolvedInputs {
        // Only used with preserve_dirs, which batch in pixfix doesn't set.
        base: PathBuf::new(),
        files: input_paths.iter().map(PathBuf::from).collect(),
    };
    let opts = BatchOptions {
        overwrite,
        ..BatchOptions::default()
    };

    let total = input_paths.len() as u32;
    let result = tauri::async_runtime::spawn_blocking(move || {
        let done = AtomicU32::new(0);
        run_batch(&inputs, &out_dir, &config, &opts, |event| {
            let filename = match &event {
                BatchEvent::FileDone { input, .. }
                | BatchEvent::FileSkipped { input, .. }
                | BatchEvent::FileFailed { input, .. } => {
                    input.file_name().map(|n| n.to_string_lossy().into_owned())
                }
                _ => None,
            };
            if let Some(filename) = filename {
                let current = done.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = app.emit(
                    "batch-progress",
                    BatchProgress {
                        current,
                        total,
                        filename,
                    },
                );
            }
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    let failed = result
        .files
        .iter()
        .filter(|f| f.status != FileStatus::Ok)
        .map(|f| BatchFailure {
            path: f.input.display().to_string(),
            error: f
                .error
                .clone()
                .unwrap_or_else(|| "unknown error".to_string()),
        })
        .collect();

    Ok(BatchSummary {
        succeeded: result.succeeded() as u32,
        failed,
    })
}

// ---------------------------------------------------------------------------
// Sprite sheet processing
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SheetPreviewResult {
    tile_count: u32,
    tile_width: u32,
    tile_height: u32,
    cols: u32,
    rows: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SheetProcessResult {
    tile_count: u32,
    tile_width: u32,
    tile_height: u32,
    cols: u32,
    rows: u32,
    output_width: u32,
    output_height: u32,
}

fn auto_split_config(
    separator_threshold: Option<f32>,
    min_sprite_size: Option<u32>,
    pad: Option<u32>,
) -> pixfix::spritesheet::AutoSplitConfig {
    pixfix::spritesheet::AutoSplitConfig {
        // None: let the library detect transparency or the border color
        // instead of assuming a white background.
        bg_color: None,
        tolerance: 0.10,
        separator_threshold: separator_threshold.unwrap_or(0.90),
        min_sprite_size: min_sprite_size.unwrap_or(8),
        pad: pad.unwrap_or(0),
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn sheet_preview(
    mode: String,
    tile_width: Option<u32>,
    tile_height: Option<u32>,
    spacing: Option<u32>,
    margin: Option<u32>,
    separator_threshold: Option<f32>,
    min_sprite_size: Option<u32>,
    pad: Option<u32>,
    state: State<'_, Mutex<AppState>>,
) -> Result<SheetPreviewResult, String> {
    let original = state.lock().original.clone().ok_or("No image loaded")?;

    tauri::async_runtime::spawn_blocking(move || {
        use pixfix::spritesheet;

        match mode.as_str() {
            "fixed" => {
                let tw = tile_width.ok_or("tile_width required for fixed mode")?;
                let th = tile_height.ok_or("tile_height required for fixed mode")?;
                let sp = spacing.unwrap_or(0);
                let mg = margin.unwrap_or(0);
                let tiles = spritesheet::split_sheet(&original, tw, th, sp, mg);
                let cols = if tiles.is_empty() {
                    0
                } else {
                    tiles.iter().map(|t| t.col).max().unwrap() + 1
                };
                let rows = if tiles.is_empty() {
                    0
                } else {
                    tiles.iter().map(|t| t.row).max().unwrap() + 1
                };
                Ok(SheetPreviewResult {
                    tile_count: tiles.len() as u32,
                    tile_width: tw,
                    tile_height: th,
                    cols,
                    rows,
                })
            }
            "auto" => {
                let auto_config = auto_split_config(separator_threshold, min_sprite_size, pad);
                let (tiles, tw, th) = spritesheet::auto_split_sheet(&original, &auto_config)
                    .map_err(|e| e.to_string())?;
                let cols = if tiles.is_empty() {
                    0
                } else {
                    tiles.iter().map(|t| t.col).max().unwrap() + 1
                };
                let rows = if tiles.is_empty() {
                    0
                } else {
                    tiles.iter().map(|t| t.row).max().unwrap() + 1
                };
                Ok(SheetPreviewResult {
                    tile_count: tiles.len() as u32,
                    tile_width: tw,
                    tile_height: th,
                    cols,
                    rows,
                })
            }
            _ => Err(format!("Unknown sheet mode: {}", mode)),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn sheet_process(
    mode: String,
    tile_width: Option<u32>,
    tile_height: Option<u32>,
    spacing: Option<u32>,
    margin: Option<u32>,
    separator_threshold: Option<f32>,
    min_sprite_size: Option<u32>,
    pad: Option<u32>,
    no_normalize: Option<bool>,
    pc: ProcessConfig,
    state: State<'_, Mutex<AppState>>,
) -> Result<SheetProcessResult, String> {
    let original = state.lock().original.clone().ok_or("No image loaded")?;

    let skip_pipeline = no_normalize.unwrap_or(false);
    let config = pc.to_config(original.width(), original.height())?;

    let (result, tiles, actual_tw, actual_th) = tauri::async_runtime::spawn_blocking(move || {
        use pixfix::spritesheet;

        match mode.as_str() {
            "fixed" => {
                let tw = tile_width.ok_or("tile_width required for fixed mode")?;
                let th = tile_height.ok_or("tile_height required for fixed mode")?;
                let sp = spacing.unwrap_or(0);
                let mg = margin.unwrap_or(0);

                if skip_pipeline {
                    let tiles = spritesheet::split_sheet(&original, tw, th, sp, mg);
                    let sheet = spritesheet::assemble_sheet(&tiles, tw, th, sp, mg);
                    Ok((sheet, tiles, tw, th))
                } else {
                    spritesheet::process_sheet(&original, tw, th, sp, mg, &config)
                        .map_err(|e| e.to_string())
                }
            }
            "auto" => {
                let auto_config = auto_split_config(separator_threshold, min_sprite_size, pad);
                let pipeline_ref = if skip_pipeline { None } else { Some(&config) };
                spritesheet::process_sheet_auto(&original, &auto_config, pipeline_ref)
                    .map_err(|e| e.to_string())
            }
            _ => Err(format!("Unknown sheet mode: {}", mode)),
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let out_w = result.width();
    let out_h = result.height();
    let cols = if tiles.is_empty() {
        0
    } else {
        tiles.iter().map(|t| t.col).max().unwrap() + 1
    };
    let rows = if tiles.is_empty() {
        0
    } else {
        tiles.iter().map(|t| t.row).max().unwrap() + 1
    };
    let tile_count = tiles.len() as u32;

    let sheet_tiles: Vec<(u32, u32, RgbaImage)> =
        tiles.into_iter().map(|t| (t.col, t.row, t.image)).collect();

    let mut st = state.lock();
    // Sheet results supersede any in-flight single-image process run.
    st.generation += 1;
    st.processed = Some(result);
    st.sheet_tiles = Some(sheet_tiles);

    Ok(SheetProcessResult {
        tile_count,
        tile_width: actual_tw,
        tile_height: actual_th,
        cols,
        rows,
        output_width: out_w,
        output_height: out_h,
    })
}

#[tauri::command]
async fn sheet_save_tiles(
    output_dir: String,
    state: State<'_, Mutex<AppState>>,
) -> Result<u32, String> {
    let st = state.lock();
    let tiles = st.sheet_tiles.as_ref().ok_or("No sheet tiles available")?;

    let out_dir = PathBuf::from(&output_dir);
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Failed to create output directory: {}", e))?;

    let mut count = 0u32;
    for (col, row, img) in tiles {
        let path = out_dir.join(format!("tile_{}_{}.png", row, col));
        io::save_image(img, &path).map_err(|e| format!("Failed to save tile: {}", e))?;
        count += 1;
    }
    Ok(count)
}

#[tauri::command]
async fn sheet_generate_gif(
    mode: String,
    row: Option<u32>,
    fps: u32,
    state: State<'_, Mutex<AppState>>,
) -> Result<tauri::ipc::Response, String> {
    let st = state.lock();
    let tiles = st
        .sheet_tiles
        .as_ref()
        .ok_or("No sheet tiles available. Process a sheet first.")?;

    let gif_bytes = build_gif_bytes(tiles, &mode, row, fps)?;
    Ok(tauri::ipc::Response::new(gif_bytes))
}

#[tauri::command]
async fn sheet_export_gif(
    path: String,
    mode: String,
    row: Option<u32>,
    fps: u32,
    state: State<'_, Mutex<AppState>>,
) -> Result<(), String> {
    let st = state.lock();
    let tiles = st
        .sheet_tiles
        .as_ref()
        .ok_or("No sheet tiles available. Process a sheet first.")?;

    let gif_bytes = build_gif_bytes(tiles, &mode, row, fps)?;
    std::fs::write(&path, &gif_bytes).map_err(|e| format!("Failed to write GIF: {}", e))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// App setup
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Mutex::new(AppState::default()))
        .invoke_handler(tauri::generate_handler![
            open_image,
            process,
            get_image,
            save_image,
            list_palettes,
            fetch_lospec,
            get_palette_colors,
            load_palette_file,
            batch_process,
            sheet_preview,
            sheet_process,
            sheet_save_tiles,
            sheet_generate_gif,
            sheet_export_gif,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
