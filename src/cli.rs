use clap::{Parser, Subcommand};
use std::path::PathBuf;

use crate::error::Result;
use crate::pipeline::options::{PaletteSource, PipelineOptions};

#[derive(Parser, Debug)]
#[command(
    name = "pixfix",
    about = "Normalize AI-generated pixel art into clean, grid-aligned game assets",
    version
)]
pub struct Cli {
    /// Increase verbosity (-v, -vv, -vvv)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Suppress all output except errors
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Path to config file (default: .pixfix.toml in cwd)
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Ignore any config file, including one auto-discovered in the cwd
    #[arg(long, global = true, conflicts_with = "config", hide_short_help = true)]
    pub no_config: bool,

    /// Emit one machine-readable JSON result document to stdout; progress
    /// events go to stderr as NDJSON
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Process a single image
    Process(ProcessArgs),
    /// Inspect an image (grid, background, colors) without writing anything
    Analyze(AnalyzeArgs),
    /// Batch process a directory of images
    Batch(BatchArgs),
    /// Process a sprite sheet (split, normalize, reassemble)
    Sheet(SheetArgs),
    /// List available palettes or extract palette from an image
    Palette(PaletteArgs),
    /// Launch interactive TUI editor
    #[cfg(feature = "tui")]
    Tui(TuiArgs),
}

#[derive(Parser, Debug)]
pub struct AnalyzeArgs {
    /// Input image path
    pub input: PathBuf,

    /// Also preview sprite-sheet auto-splitting (reports the sprite count)
    #[arg(long)]
    pub sheet: bool,

    /// Pipeline options (grid overrides etc. are honored)
    #[command(flatten)]
    pub pipeline: PipelineFlags,
}

#[cfg(feature = "tui")]
#[derive(Parser, Debug)]
pub struct TuiArgs {
    /// Input image to load (optional — can open from within TUI)
    pub input: Option<PathBuf>,

    /// Pipeline options (initial settings)
    #[command(flatten)]
    pub pipeline: PipelineFlags,
}

/// Shared pipeline flags used by process, batch, and sheet commands.
///
/// Flags deliberately carry no clap defaults: an unset flag stays `None` so
/// config-file values can fill in, and the hard defaults live in
/// `PipelineOptions::into_config` only.
#[derive(Parser, Debug, Clone)]
#[command(group = clap::ArgGroup::new("palette_source")
    .multiple(false)
    .conflicts_with("no_quantize"))]
pub struct PipelineFlags {
    // --- Grid Detection ---
    /// Override auto-detected grid size in pixels per logical pixel
    /// (fractional values like 10.667 are allowed)
    #[arg(long)]
    pub grid_size: Option<f32>,

    /// Override grid phase offset as "X,Y" (default: auto-detect)
    #[arg(long, value_parser = parse_phase, requires = "grid_size", hide_short_help = true)]
    pub grid_phase: Option<(u32, u32)>,

    /// Skip grid detection entirely (requires --grid-size)
    #[arg(long, requires = "grid_size", hide_short_help = true)]
    pub no_grid_detect: bool,

    /// Maximum grid size candidate to test during detection [default: 32]
    #[arg(long, hide_short_help = true)]
    pub max_grid_candidate: Option<u32>,

    /// Multiply the final grid pitch (auto-detected or --grid-size) by an
    /// integer. Detection finds the grid the generator rendered on; the
    /// intended pixel-art resolution is often 2x or more coarser. Phase is
    /// preserved so blocks stay aligned. No effect when detection declines.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub coarsen: Option<u32>,

    /// Confidence floor (0.0-1.0) below which detection declines to snap
    /// and only reports its best guess [default: 0.35]. Lower it to accept
    /// shakier grids on heavily anti-aliased images; 0 accepts anything.
    #[arg(long, hide_short_help = true)]
    pub min_confidence: Option<f32>,

    // --- Downscale ---
    /// Downscale mode [default: snap, which preserves dithering]
    #[arg(long, value_enum)]
    pub downscale_mode: Option<crate::pipeline::DownscaleMode>,

    /// Preserve original per-pixel alpha instead of binarizing each block
    /// to fully opaque or fully transparent
    #[arg(long, hide_short_help = true)]
    pub keep_alpha: bool,

    /// For reduced-resolution modes: output the true logical size instead
    /// of the default crisp integer re-upscale
    #[arg(long, hide_short_help = true)]
    pub logical_size: bool,

    // --- Anti-aliasing ---
    /// Enable AA removal with sensitivity 0.0-1.0 (off by default).
    /// Higher = more aggressive. Only useful for cleanly upscaled pixel art.
    #[arg(long)]
    pub aa_threshold: Option<f32>,

    /// Maximum AA removal passes (wide AA ramps need several) [default: 3]
    #[arg(long, requires = "aa_threshold", hide_short_help = true)]
    pub aa_passes: Option<u32>,

    // --- Color Quantization ---
    /// Use a predefined palette (see `palette list` for options)
    #[arg(long, group = "palette_source", value_parser = parse_palette_name)]
    pub palette: Option<String>,

    /// Load a custom palette from a .hex file (one color per line)
    #[arg(long, group = "palette_source")]
    pub palette_file: Option<PathBuf>,

    /// Fetch a palette from Lospec by slug (e.g., "sweetie-16", "endesga-32")
    #[cfg(feature = "lospec")]
    #[arg(long, group = "palette_source")]
    pub lospec: Option<String>,

    /// Auto-extract palette with this many colors
    #[arg(long, group = "palette_source")]
    pub colors: Option<u32>,

    /// Skip color quantization entirely
    #[arg(long)]
    pub no_quantize: bool,

    /// RNG seed for palette extraction (same input + seed = identical output)
    #[arg(long)]
    pub seed: Option<u64>,

    /// Disable dither preservation: no pair detection, no centroid pinning,
    /// no AA dither guard — quantization may flatten dithered shading
    #[arg(long, hide_short_help = true)]
    pub flatten_dither: bool,

    // --- Background Removal ---
    /// Enable background detection and removal
    #[arg(long, overrides_with = "no_remove_bg")]
    pub remove_bg: bool,

    /// Disable background removal (overrides a config file that enables it)
    #[arg(long, overrides_with = "remove_bg", hide_short_help = true)]
    pub no_remove_bg: bool,

    /// Explicit background color as hex (e.g., "FF00FF" or "#FF00FF")
    #[arg(long, value_parser = parse_hex_color_arg)]
    pub bg_color: Option<[u8; 3]>,

    /// Minimum fraction of border pixels for auto-detection (0.0-1.0) [default: 0.4]
    #[arg(long, hide_short_help = true)]
    pub bg_threshold: Option<f32>,

    /// Color tolerance for background matching in OKLAB space [default: 0.05]
    #[arg(long, hide_short_help = true)]
    pub bg_tolerance: Option<f32>,

    /// Remove background with flood-fill from the border (the default)
    #[arg(long, overrides_with = "no_flood_fill", hide_short_help = true)]
    pub flood_fill: bool,

    /// Use global replacement instead of flood-fill (removes interior bg too)
    #[arg(long, overrides_with = "flood_fill", hide_short_help = true)]
    pub no_flood_fill: bool,

    // --- Chroma keying ---
    /// Remove this color everywhere in the image (green-screen style; no
    /// border detection, no flood fill). Repeat for multiple keys.
    #[arg(long, value_parser = parse_hex_color_arg)]
    pub chroma_key: Vec<[u8; 3]>,

    /// OKLAB match tolerance for chroma keys [default: 0.05]
    #[arg(long, requires = "chroma_key", hide_short_help = true)]
    pub chroma_tolerance: Option<f32>,
}

impl PipelineFlags {
    /// Lower CLI flags into pipeline options.
    ///
    /// Does the palette-file / Lospec I/O up front so bad palettes fail before
    /// any image is loaded.
    pub fn to_options(&self) -> Result<PipelineOptions> {
        // Palette source precedence within the CLI layer:
        // --palette-file > --lospec > --palette > --colors.
        let palette = if let Some(ref path) = self.palette_file {
            let colors = crate::color::palettes::load_hex_file(path)?;
            Some(PaletteSource::Custom {
                colors,
                label: Some(format!("file:{}", path.display())),
            })
        } else if let Some(slug) = self.lospec_slug() {
            #[cfg(feature = "lospec")]
            {
                let pal = crate::color::lospec::fetch_lospec_palette(slug, false)?;
                Some(PaletteSource::Custom {
                    colors: pal.colors,
                    label: Some(format!("lospec:{}", pal.slug)),
                })
            }
            #[cfg(not(feature = "lospec"))]
            {
                let _ = slug;
                None
            }
        } else if let Some(ref name) = self.palette {
            Some(PaletteSource::Named(name.clone()))
        } else {
            self.colors.map(PaletteSource::AutoExtract)
        };

        Ok(PipelineOptions {
            grid_size: self.grid_size,
            grid_phase: self.grid_phase,
            max_grid_candidate: self.max_grid_candidate,
            no_grid_detect: self.no_grid_detect.then_some(true),
            coarsen: self.coarsen,
            min_confidence: self.min_confidence,
            downscale_mode: self.downscale_mode,
            keep_alpha: self.keep_alpha.then_some(true),
            logical_output: self.logical_size.then_some(true),
            aa_threshold: self.aa_threshold,
            aa_skip: self.aa_threshold.map(|_| false),
            aa_passes: self.aa_passes,
            palette,
            no_quantize: self.no_quantize.then_some(true),
            seed: self.seed,
            flatten_dither: self.flatten_dither.then_some(true),
            bg_enabled: self.bg_enabled(),
            bg_color: self.bg_color,
            bg_border_threshold: self.bg_threshold,
            bg_color_tolerance: self.bg_tolerance,
            bg_flood_fill: self.flood_fill_enabled(),
            chroma_keys: (!self.chroma_key.is_empty()).then(|| self.chroma_key.clone()),
            chroma_tolerance: self.chroma_tolerance,
            output_width: None,
            output_height: None,
        })
    }

    /// Tri-state from the --remove-bg / --no-remove-bg pair.
    pub fn bg_enabled(&self) -> Option<bool> {
        if self.remove_bg {
            Some(true)
        } else if self.no_remove_bg {
            Some(false)
        } else {
            None
        }
    }

    /// Tri-state from the --flood-fill / --no-flood-fill pair.
    pub fn flood_fill_enabled(&self) -> Option<bool> {
        if self.flood_fill {
            Some(true)
        } else if self.no_flood_fill {
            Some(false)
        } else {
            None
        }
    }

    #[cfg(feature = "lospec")]
    fn lospec_slug(&self) -> Option<&str> {
        self.lospec.as_deref()
    }

    #[cfg(not(feature = "lospec"))]
    fn lospec_slug(&self) -> Option<&str> {
        None
    }
}

#[derive(Parser, Debug)]
pub struct ProcessArgs {
    /// Input image path
    pub input: PathBuf,

    /// Output image path (default: <input>_normalized.png)
    pub output: Option<PathBuf>,

    // --- Output Size ---
    /// Target output width (default: same as input)
    #[arg(long, hide_short_help = true)]
    pub target_width: Option<u32>,

    /// Target output height (default: same as input)
    #[arg(long, hide_short_help = true)]
    pub target_height: Option<u32>,

    /// Output encoding (also sets the derived output extension)
    #[arg(long, value_enum, default_value_t, hide_short_help = true)]
    pub output_format: crate::image_util::io::OutputFormat,

    /// Also write a diagnostic overlay PNG: the source dimmed, blocks
    /// tinted red by how contested their color vote was — a wrong pitch or
    /// phase lights up instantly
    #[arg(long, hide_short_help = true)]
    pub debug_overlay: Option<PathBuf>,

    /// Overwrite output file if it exists
    #[arg(long, overrides_with = "no_overwrite")]
    pub overwrite: bool,

    /// Never overwrite outputs (overrides a config file that enables it)
    #[arg(long, overrides_with = "overwrite", hide_short_help = true)]
    pub no_overwrite: bool,

    /// Pipeline options
    #[command(flatten)]
    pub pipeline: PipelineFlags,
}

impl ProcessArgs {
    /// Tri-state from the --overwrite / --no-overwrite pair.
    pub fn overwrite_opt(&self) -> Option<bool> {
        overwrite_tristate(self.overwrite, self.no_overwrite)
    }

    /// Compute the output path. Defaults to `<input>_normalized.<format>` —
    /// the OUTPUT format's extension, never the input's.
    pub fn output_path(&self) -> PathBuf {
        if let Some(ref out) = self.output {
            out.clone()
        } else {
            crate::paths::derive_output_path(
                &self.input,
                None,
                &crate::paths::OutputNaming {
                    suffix: "_normalized",
                    extension: self.output_format.extension(),
                },
            )
        }
    }
}

#[derive(Parser, Debug)]
pub struct BatchArgs {
    /// Input glob pattern or directory (e.g., "sprites/*.png", "./input/")
    pub input: String,

    /// Output directory (created if needed)
    pub output: PathBuf,

    /// Overwrite output files if they exist
    #[arg(long, overrides_with = "no_overwrite")]
    pub overwrite: bool,

    /// Never overwrite outputs (overrides a config file that enables it)
    #[arg(long, overrides_with = "overwrite", hide_short_help = true)]
    pub no_overwrite: bool,

    /// Suffix appended to output stems (pass '' for none) [default: _normalized]
    #[arg(long)]
    pub suffix: Option<String>,

    /// Recreate the inputs' relative directory structure under the output
    /// directory (avoids name collisions with recursive globs)
    #[arg(long)]
    pub preserve_dirs: bool,

    /// Output encoding (also sets the output extension)
    #[arg(long, value_enum, default_value_t)]
    pub output_format: crate::image_util::io::OutputFormat,

    /// Pipeline options
    #[command(flatten)]
    pub pipeline: PipelineFlags,
}

impl BatchArgs {
    /// Tri-state from the --overwrite / --no-overwrite pair.
    pub fn overwrite_opt(&self) -> Option<bool> {
        overwrite_tristate(self.overwrite, self.no_overwrite)
    }
}

#[derive(Parser, Debug)]
pub struct SheetArgs {
    /// Input sprite sheet image
    pub input: PathBuf,

    /// Output sprite sheet (default: <input>_normalized.png)
    pub output: Option<PathBuf>,

    /// Tile width in pixels (omit for auto-split mode)
    #[arg(long)]
    pub tile_width: Option<u32>,

    /// Tile height in pixels (omit for auto-split mode)
    #[arg(long)]
    pub tile_height: Option<u32>,

    /// Spacing between tiles in pixels (default: 0)
    #[arg(long, default_value = "0")]
    pub spacing: u32,

    /// Margin around the sheet in pixels (default: 0)
    #[arg(long, default_value = "0")]
    pub margin: u32,

    /// Overwrite output file if it exists
    #[arg(long, overrides_with = "no_overwrite")]
    pub overwrite: bool,

    /// Never overwrite outputs (overrides a config file that enables it)
    #[arg(long, overrides_with = "overwrite", hide_short_help = true)]
    pub no_overwrite: bool,

    // --- Auto-split options ---
    /// Fraction of background pixels to classify a row/column as a separator (0.0-1.0, default: 0.90)
    #[arg(long)]
    pub separator_threshold: Option<f32>,

    /// Minimum sprite dimension in pixels; smaller regions are filtered as noise (default: 8)
    #[arg(long)]
    pub min_sprite_size: Option<u32>,

    /// Padding around each sprite in the output sheet (default: 0)
    #[arg(long)]
    pub pad: Option<u32>,

    /// Also save individual sprite files to this directory
    #[arg(long)]
    pub output_dir: Option<PathBuf>,

    /// Skip the normalization pipeline (just split and reassemble)
    #[arg(long)]
    pub no_normalize: bool,

    /// Pipeline options
    #[command(flatten)]
    pub pipeline: PipelineFlags,
}

impl SheetArgs {
    /// Tri-state from the --overwrite / --no-overwrite pair.
    pub fn overwrite_opt(&self) -> Option<bool> {
        overwrite_tristate(self.overwrite, self.no_overwrite)
    }

    /// Compute the output path. Defaults to `<input>_normalized.png` —
    /// always .png, never the input's extension.
    pub fn output_path(&self) -> PathBuf {
        if let Some(ref out) = self.output {
            out.clone()
        } else {
            crate::paths::derive_output_path(&self.input, None, &Default::default())
        }
    }
}

#[derive(Parser, Debug)]
pub struct PaletteArgs {
    #[command(subcommand)]
    pub action: PaletteAction,
}

#[derive(Subcommand, Debug)]
pub enum PaletteAction {
    /// List all built-in palettes
    List,
    /// Extract a palette from an image using k-means
    Extract(PaletteExtractArgs),
    /// Fetch a palette from Lospec (lospec.com) by slug
    #[cfg(feature = "lospec")]
    Fetch(PaletteFetchArgs),
}

#[cfg(feature = "lospec")]
#[derive(Parser, Debug)]
pub struct PaletteFetchArgs {
    /// Palette slug on Lospec (e.g., "pico-8", "sweetie-16", "endesga-32")
    pub slug: String,

    /// Save palette as .hex file
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Overwrite the output file if it exists
    #[arg(long)]
    pub overwrite: bool,

    /// Bypass the local cache and re-fetch from Lospec
    #[arg(long)]
    pub refresh: bool,
}

#[derive(Parser, Debug)]
pub struct PaletteExtractArgs {
    /// Input image path
    pub input: PathBuf,

    /// Number of colors to extract (default: 16)
    #[arg(long, default_value = "16")]
    pub colors: u32,

    /// Save palette as .hex file
    #[arg(long, short)]
    pub output: Option<PathBuf>,

    /// Overwrite the output file if it exists
    #[arg(long)]
    pub overwrite: bool,
}

fn overwrite_tristate(yes: bool, no: bool) -> Option<bool> {
    if yes {
        Some(true)
    } else if no {
        Some(false)
    } else {
        None
    }
}

/// Validate a built-in palette name at parse time.
fn parse_palette_name(s: &str) -> std::result::Result<String, String> {
    let slug = s.to_lowercase();
    if crate::color::palettes::ALL_PALETTES
        .iter()
        .any(|p| p.slug == slug)
    {
        Ok(slug)
    } else {
        let available: Vec<&str> = crate::color::palettes::ALL_PALETTES
            .iter()
            .map(|p| p.slug)
            .collect();
        Err(format!(
            "unknown palette '{}'. Available: {}",
            s,
            available.join(", ")
        ))
    }
}

/// Validate a hex color at parse time.
fn parse_hex_color_arg(s: &str) -> std::result::Result<[u8; 3], String> {
    crate::config::parse_hex_color(s)
}

fn parse_phase(s: &str) -> std::result::Result<(u32, u32), String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 2 {
        return Err("Phase must be in format 'X,Y' (e.g., '1,2')".to_string());
    }
    let x = parts[0]
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("Invalid X value: {}", e))?;
    let y = parts[1]
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("Invalid Y value: {}", e))?;
    Ok((x, y))
}
