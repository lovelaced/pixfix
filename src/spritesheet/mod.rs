//! Sprite sheet processing: split, normalize, and reassemble.
//!
//! Two unrelated systems live here as submodules:
//! - [`fixed`]: fixed-grid split/assemble for well-formed sheets with known
//!   tile size, spacing, and margin.
//! - [`autosplit`]: sprite detection for messy AI-generated sheets with
//!   uneven spacing.

mod autosplit;
mod fixed;

pub use autosplit::*;
pub use fixed::*;

use image::RgbaImage;
use tracing::info;

use crate::error::{NormalizeError, Result};
use crate::parallel::*;
use crate::pipeline::{grid_detect, run_pipeline, Grid, PipelineConfig, PipelineState};

/// A tile extracted from a sprite sheet.
pub struct Tile {
    /// Column index in the grid.
    pub col: u32,
    /// Row index in the grid.
    pub row: u32,
    /// Sheet coordinates of this tile's top-left pixel — needed to rebase
    /// the sheet-level grid phase into tile-local coordinates.
    pub origin_x: i32,
    pub origin_y: i32,
    /// The tile image.
    pub image: RgbaImage,
}

/// Build a tile-safe pipeline config plus the sheet-level grid.
///
/// - Detects the grid once on the full sheet for consistency across tiles;
///   each tile then gets the grid REBASED to its own origin, so margins and
///   spacing that aren't a multiple of the pitch no longer shift every
///   tile's phase.
/// - Clears output dimensions (those apply to the sheet, not tiles).
fn make_tile_config(image: &RgbaImage, config: &PipelineConfig) -> (PipelineConfig, Option<Grid>) {
    let mut tc = config.clone();

    let sheet_grid = if tc.grid.override_grid.is_some() {
        tc.grid.override_grid
    } else if !tc.grid.skip || tc.grid.override_size.is_some() {
        let mut temp = PipelineState::new(image.clone());
        match grid_detect::detect_grid(&mut temp, &tc.grid) {
            Ok(()) => temp.grid,
            Err(_) => None,
        }
    } else {
        None
    };

    // Tiles must not re-detect; they get an explicit per-tile override (or
    // no grid processing at all when sheet detection declined).
    tc.grid.skip = true;
    tc.grid.override_size = None;
    tc.grid.override_phase = None;
    tc.grid.override_grid = None;

    // Output dimensions are sheet-level; individual tiles should stay at their
    // post-pipeline resolution so reassembly works correctly.
    tc.output_width = None;
    tc.output_height = None;

    (tc, sheet_grid)
}

/// Per-tile pipeline config: the sheet grid rebased into tile coordinates.
fn config_for_tile(base: &PipelineConfig, sheet_grid: Option<Grid>, tile: &Tile) -> PipelineConfig {
    let mut tc = base.clone();
    tc.grid.override_grid = sheet_grid.map(|g| g.rebase(tile.origin_x, tile.origin_y));
    tc
}

/// Split a sprite sheet → normalize each tile → reassemble.
///
/// Grid detection runs once on the full sheet for consistency, then each tile
/// is processed through the pipeline in parallel with the same grid settings.
///
/// Returns `(assembled_sheet, processed_tiles, actual_tile_w, actual_tile_h)`.
pub fn process_sheet(
    image: &RgbaImage,
    tile_w: u32,
    tile_h: u32,
    spacing: u32,
    margin: u32,
    config: &PipelineConfig,
) -> Result<(RgbaImage, Vec<Tile>, u32, u32)> {
    let tiles = split_sheet(image, tile_w, tile_h, spacing, margin);

    if tiles.is_empty() {
        return Err(NormalizeError::InvalidInput(format!(
            "no tiles found in {}x{} image with tile size {}x{}, spacing {}, margin {}",
            image.width(),
            image.height(),
            tile_w,
            tile_h,
            spacing,
            margin
        )));
    }

    let (tile_config, sheet_grid) = make_tile_config(image, config);

    info!(
        tiles = tiles.len(),
        tile_w,
        tile_h,
        grid = ?sheet_grid,
        "Processing tiles"
    );

    // Process each tile through the pipeline in parallel
    let processed: Result<Vec<Tile>> = tiles
        .into_par_iter()
        .map(|tile| {
            let tc = config_for_tile(&tile_config, sheet_grid, &tile);
            let state = run_pipeline(tile.image, &tc)?;
            Ok(Tile {
                col: tile.col,
                row: tile.row,
                origin_x: tile.origin_x,
                origin_y: tile.origin_y,
                image: state.image,
            })
        })
        .collect();

    let processed = processed?;

    // Use the max processed tile dimensions for reassembly (rebased phases
    // can shift block counts by one between tiles).
    let actual_tw = processed
        .iter()
        .map(|t| t.image.width())
        .max()
        .unwrap_or(tile_w);
    let actual_th = processed
        .iter()
        .map(|t| t.image.height())
        .max()
        .unwrap_or(tile_h);

    let sheet = assemble_sheet(&processed, actual_tw, actual_th, spacing, margin);
    Ok((sheet, processed, actual_tw, actual_th))
}

/// Auto-split a sheet, optionally normalize each tile, and reassemble.
///
/// Grid detection runs once on the full sheet for consistency when a pipeline
/// config is provided.
pub fn process_sheet_auto(
    image: &RgbaImage,
    auto_config: &AutoSplitConfig,
    pipeline_config: Option<&PipelineConfig>,
) -> Result<(RgbaImage, Vec<Tile>, u32, u32)> {
    let (tiles, tile_w, tile_h) = auto_split_sheet(image, auto_config)?;

    info!(
        sprites = tiles.len(),
        tile_w, tile_h, "Auto-detected sprites (uniform tile size)"
    );

    let (processed, out_tw, out_th) = if let Some(config) = pipeline_config {
        let (tile_config, sheet_grid) = make_tile_config(image, config);
        let result: Result<Vec<Tile>> = tiles
            .into_par_iter()
            .map(|tile| {
                let tc = config_for_tile(&tile_config, sheet_grid, &tile);
                let state = run_pipeline(tile.image, &tc)?;
                Ok(Tile {
                    col: tile.col,
                    row: tile.row,
                    origin_x: tile.origin_x,
                    origin_y: tile.origin_y,
                    image: state.image,
                })
            })
            .collect();
        let processed = result?;
        let actual_tw = processed.first().map(|t| t.image.width()).unwrap_or(tile_w);
        let actual_th = processed
            .first()
            .map(|t| t.image.height())
            .unwrap_or(tile_h);
        (processed, actual_tw, actual_th)
    } else {
        (tiles, tile_w, tile_h)
    };

    let sheet = assemble_sheet(&processed, out_tw, out_th, 0, 0);
    Ok((sheet, processed, out_tw, out_th))
}
