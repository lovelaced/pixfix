//! Single source of truth for assembling a [`PipelineConfig`] from any
//! front end (CLI flags, config file, pixfix, TUI).
//!
//! Every front end lowers into [`PipelineOptions`] (all-`Option` plain data,
//! `None` = "not specified"), layers are merged with [`PipelineOptions::overlay`]
//! (higher precedence first), and [`PipelineOptions::into_config`] applies the
//! hard defaults and validation exactly once. Precedence is CLI > config file
//! > defaults.

use crate::error::{NormalizeError, Result};
use crate::pipeline::{
    AaRemovalConfig, BackgroundConfig, DownscaleConfig, DownscaleMode, GridDetectConfig,
    PipelineConfig, QuantizeConfig,
};

/// Which palette the quantize stage should use.
///
/// Modeled as one enum so a CLI `--colors 16` cleanly overrides a config-file
/// `palette = "pico-8"` — a field-wise merge would keep both and mis-prioritize.
#[derive(Debug, Clone, PartialEq)]
pub enum PaletteSource {
    /// A built-in palette by slug (e.g. "pico-8").
    Named(String),
    /// An explicit color list (from a .hex file or Lospec fetch).
    Custom {
        colors: Vec<[u8; 3]>,
        /// Provenance for reporting, e.g. "file:pal.hex" or "lospec:sweetie-16".
        label: Option<String>,
    },
    /// Auto-extract this many colors via k-means.
    AutoExtract(u32),
}

impl PaletteSource {
    /// Short human/JSON label for reports.
    pub fn label(&self) -> String {
        match self {
            PaletteSource::Named(name) => name.clone(),
            PaletteSource::Custom { label, colors } => label
                .clone()
                .unwrap_or_else(|| format!("custom:{}", colors.len())),
            PaletteSource::AutoExtract(n) => format!("auto:{}", n),
        }
    }
}

/// All-`Option` pipeline settings. `None` means "not specified at this layer".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PipelineOptions {
    // Grid detection
    pub grid_size: Option<f32>,
    pub grid_phase: Option<(u32, u32)>,
    pub max_grid_candidate: Option<u32>,
    pub no_grid_detect: Option<bool>,
    pub coarsen: Option<u32>,
    pub min_confidence: Option<f32>,
    // Downscale
    pub downscale_mode: Option<DownscaleMode>,
    pub keep_alpha: Option<bool>,
    pub logical_output: Option<bool>,
    // Anti-aliasing
    pub aa_threshold: Option<f32>,
    pub aa_skip: Option<bool>,
    pub aa_passes: Option<u32>,
    // Quantization
    pub palette: Option<PaletteSource>,
    pub no_quantize: Option<bool>,
    pub seed: Option<u64>,
    // Dithering
    pub flatten_dither: Option<bool>,
    // Background removal
    pub bg_enabled: Option<bool>,
    pub bg_color: Option<[u8; 3]>,
    pub bg_border_threshold: Option<f32>,
    pub bg_color_tolerance: Option<f32>,
    pub bg_flood_fill: Option<bool>,
    pub chroma_keys: Option<Vec<[u8; 3]>>,
    pub chroma_tolerance: Option<f32>,
    // Output size
    pub output_width: Option<u32>,
    pub output_height: Option<u32>,
}

impl PipelineOptions {
    /// Layer `self` (higher precedence) over `lower`, field by field.
    pub fn overlay(self, lower: PipelineOptions) -> PipelineOptions {
        PipelineOptions {
            grid_size: self.grid_size.or(lower.grid_size),
            grid_phase: self.grid_phase.or(lower.grid_phase),
            max_grid_candidate: self.max_grid_candidate.or(lower.max_grid_candidate),
            no_grid_detect: self.no_grid_detect.or(lower.no_grid_detect),
            coarsen: self.coarsen.or(lower.coarsen),
            min_confidence: self.min_confidence.or(lower.min_confidence),
            downscale_mode: self.downscale_mode.or(lower.downscale_mode),
            keep_alpha: self.keep_alpha.or(lower.keep_alpha),
            logical_output: self.logical_output.or(lower.logical_output),
            aa_threshold: self.aa_threshold.or(lower.aa_threshold),
            aa_skip: self.aa_skip.or(lower.aa_skip),
            aa_passes: self.aa_passes.or(lower.aa_passes),
            palette: self.palette.or(lower.palette),
            no_quantize: self.no_quantize.or(lower.no_quantize),
            seed: self.seed.or(lower.seed),
            flatten_dither: self.flatten_dither.or(lower.flatten_dither),
            bg_enabled: self.bg_enabled.or(lower.bg_enabled),
            bg_color: self.bg_color.or(lower.bg_color),
            bg_border_threshold: self.bg_border_threshold.or(lower.bg_border_threshold),
            bg_color_tolerance: self.bg_color_tolerance.or(lower.bg_color_tolerance),
            bg_flood_fill: self.bg_flood_fill.or(lower.bg_flood_fill),
            chroma_keys: self.chroma_keys.or(lower.chroma_keys),
            chroma_tolerance: self.chroma_tolerance.or(lower.chroma_tolerance),
            output_width: self.output_width.or(lower.output_width),
            output_height: self.output_height.or(lower.output_height),
        }
    }

    /// Apply hard defaults, validate, and produce the concrete config.
    ///
    /// All pipeline defaults live here and nowhere else.
    pub fn into_config(self) -> Result<PipelineConfig> {
        if let Some(size) = self.grid_size {
            if !size.is_finite() || size < 2.0 {
                return Err(NormalizeError::InvalidGridSize(size));
            }
            if let Some((px, py)) = self.grid_phase {
                if px as f32 >= size || py as f32 >= size {
                    return Err(NormalizeError::InvalidPhase { x: px, y: py });
                }
            }
        } else if self.grid_phase.is_some() {
            return Err(NormalizeError::Config(
                "--grid-phase requires --grid-size".to_string(),
            ));
        }

        if let Some(c) = self.coarsen {
            if c < 1 {
                return Err(NormalizeError::Config(
                    "--coarsen must be at least 1".to_string(),
                ));
            }
        }

        if let Some(m) = self.min_confidence {
            if !(0.0..=1.0).contains(&m) {
                return Err(NormalizeError::Config(format!(
                    "--min-confidence must be between 0.0 and 1.0, got {}",
                    m
                )));
            }
        }

        let skip_detect = self.no_grid_detect.unwrap_or(false);
        if skip_detect && self.grid_size.is_none() {
            return Err(NormalizeError::Config(
                "--no-grid-detect requires --grid-size".to_string(),
            ));
        }

        if let Some(t) = self.aa_threshold {
            if !(0.0..=1.0).contains(&t) {
                return Err(NormalizeError::Config(format!(
                    "AA threshold must be between 0.0 and 1.0, got {}",
                    t
                )));
            }
        }

        if let Some(PaletteSource::AutoExtract(n)) = self.palette {
            if n < 2 {
                return Err(NormalizeError::Palette(format!(
                    "number of colors must be >= 2, got {}",
                    n
                )));
            }
        }

        let (num_colors, palette_name, custom_palette) = match self.palette {
            Some(PaletteSource::Named(name)) => (None, Some(name), None),
            Some(PaletteSource::Custom { colors, .. }) => (None, None, Some(colors)),
            Some(PaletteSource::AutoExtract(n)) => (Some(n), None, None),
            None => (None, None, None),
        };

        let flatten_dither = self.flatten_dither.unwrap_or(false);
        Ok(PipelineConfig {
            grid: GridDetectConfig {
                override_size: self.grid_size,
                override_phase: self.grid_phase,
                override_grid: None,
                max_candidate: self.max_grid_candidate,
                min_confidence: self.min_confidence.unwrap_or(0.35),
                coarsen: self.coarsen.unwrap_or(1),
                skip: skip_detect,
            },
            aa: AaRemovalConfig {
                threshold: self.aa_threshold.unwrap_or(0.5),
                max_passes: self.aa_passes.unwrap_or(3),
                protect_dither: !flatten_dither,
                // AA is opt-in: enabled only when a threshold was specified
                // somewhere, unless explicitly skipped.
                skip: self.aa_skip.unwrap_or(self.aa_threshold.is_none()),
            },
            quantize: QuantizeConfig {
                num_colors,
                palette_name,
                custom_palette,
                seed: self.seed.unwrap_or(0),
                skip: self.no_quantize.unwrap_or(false),
                ..Default::default()
            },
            dither: crate::pipeline::DitherConfig {
                enabled: !flatten_dither,
                ..Default::default()
            },
            background: BackgroundConfig {
                enabled: self.bg_enabled.unwrap_or(false),
                bg_color: self.bg_color,
                border_threshold: self.bg_border_threshold.unwrap_or(0.4),
                color_tolerance: self.bg_color_tolerance.unwrap_or(0.05),
                flood_fill: self.bg_flood_fill.unwrap_or(true),
                defringe: true,
                chroma_keys: self.chroma_keys.unwrap_or_default(),
                chroma_tolerance: self.chroma_tolerance.unwrap_or(0.05),
            },
            downscale: DownscaleConfig {
                mode: self.downscale_mode.unwrap_or_default(),
                keep_alpha: self.keep_alpha.unwrap_or(false),
                logical_output: self.logical_output.unwrap_or(false),
            },
            output_width: self.output_width,
            output_height: self.output_height,
        })
    }
}

/// Convenience wrapper: CLI layer over config-file layer over defaults.
pub fn resolve_pipeline_config(
    cli: PipelineOptions,
    file: PipelineOptions,
) -> Result<PipelineConfig> {
    cli.overlay(file).into_config()
}

impl crate::config::ConfigFile {
    /// Lower the config file into pipeline options.
    pub fn to_options(&self) -> Result<PipelineOptions> {
        let grid_phase = match (self.grid.phase_x, self.grid.phase_y) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => {
                return Err(NormalizeError::Config(
                    "config file must set both grid.phase_x and grid.phase_y or neither"
                        .to_string(),
                ))
            }
        };

        let bg_color = match self.background.color {
            Some(ref hex) => Some(crate::config::parse_hex_color(hex).map_err(|e| {
                NormalizeError::Config(format!("config file background.color: {}", e))
            })?),
            None => None,
        };

        let palette = self
            .quantize
            .palette
            .clone()
            .map(PaletteSource::Named)
            .or(self.quantize.colors.map(PaletteSource::AutoExtract));

        let chroma_keys_parsed = match self.background.chroma_keys {
            Some(ref keys) => {
                let mut parsed = Vec::with_capacity(keys.len());
                for hex in keys {
                    parsed.push(crate::config::parse_hex_color(hex).map_err(|e| {
                        NormalizeError::Config(format!("config file background.chroma_keys: {}", e))
                    })?);
                }
                Some(parsed)
            }
            None => None,
        };

        Ok(PipelineOptions {
            grid_size: self.grid.size,
            grid_phase,
            max_grid_candidate: self.grid.max_candidate,
            no_grid_detect: self.grid.skip,
            coarsen: self.grid.coarsen,
            min_confidence: self.grid.min_confidence,
            downscale_mode: None,
            keep_alpha: None,
            logical_output: None,
            aa_threshold: self.aa.threshold,
            // A threshold in the file implies AA on (unless the file also says skip).
            aa_skip: self.aa.skip.or(self.aa.threshold.map(|_| false)),
            aa_passes: None,
            palette,
            no_quantize: self.quantize.skip,
            seed: None,
            flatten_dither: None,
            bg_enabled: self.background.enabled,
            bg_color,
            bg_border_threshold: self.background.border_threshold,
            bg_color_tolerance: self.background.color_tolerance,
            bg_flood_fill: self.background.flood_fill,
            chroma_keys: chroma_keys_parsed,
            chroma_tolerance: self.background.chroma_tolerance,
            output_width: None,
            output_height: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_options(toml_str: &str) -> PipelineOptions {
        let file: crate::config::ConfigFile = toml::from_str(toml_str).unwrap();
        file.to_options().unwrap()
    }

    #[test]
    fn cli_beats_file_for_max_candidate() {
        // Regression: the old build_pipeline_config let the config file win.
        let cli = PipelineOptions {
            max_grid_candidate: Some(16),
            ..Default::default()
        };
        let file = file_options("[grid]\nmax_candidate = 64\n");
        let config = resolve_pipeline_config(cli, file).unwrap();
        assert_eq!(config.grid.max_candidate, Some(16));
    }

    #[test]
    fn file_beats_default() {
        let file = file_options("[grid]\nmax_candidate = 64\n");
        let config = resolve_pipeline_config(PipelineOptions::default(), file).unwrap();
        assert_eq!(config.grid.max_candidate, Some(64));
    }

    #[test]
    fn defaults_applied_when_unset() {
        let config = PipelineOptions::default().into_config().unwrap();
        assert_eq!(config.grid.max_candidate, None);
        assert!(config.aa.skip);
        assert!(!config.background.enabled);
        assert!(config.background.flood_fill);
        assert_eq!(config.downscale.mode, DownscaleMode::Snap);
    }

    #[test]
    fn cli_colors_beats_file_palette() {
        let cli = PipelineOptions {
            palette: Some(PaletteSource::AutoExtract(16)),
            ..Default::default()
        };
        let file = file_options("[quantize]\npalette = \"pico-8\"\n");
        let config = resolve_pipeline_config(cli, file).unwrap();
        assert_eq!(config.quantize.num_colors, Some(16));
        assert_eq!(config.quantize.palette_name, None);
    }

    #[test]
    fn cli_bool_false_beats_file_true() {
        // --no-remove-bg must be able to override a config file's enabled=true.
        let cli = PipelineOptions {
            bg_enabled: Some(false),
            ..Default::default()
        };
        let file = file_options("[background]\nenabled = true\n");
        let config = resolve_pipeline_config(cli, file).unwrap();
        assert!(!config.background.enabled);
    }

    #[test]
    fn file_phase_requires_both_axes() {
        let file: crate::config::ConfigFile = toml::from_str("[grid]\nphase_x = 2\n").unwrap();
        assert!(file.to_options().is_err());
    }

    #[test]
    fn file_phase_is_wired() {
        // Regression: grid.phase_x/phase_y used to be parsed but never read.
        let file = file_options("[grid]\nsize = 8\nphase_x = 2\nphase_y = 3\n");
        let config = resolve_pipeline_config(PipelineOptions::default(), file).unwrap();
        assert_eq!(config.grid.override_size, Some(8.0));
        assert_eq!(config.grid.override_phase, Some((2, 3)));
    }

    #[test]
    fn aa_threshold_enables_aa() {
        let cli = PipelineOptions {
            aa_threshold: Some(0.3),
            aa_skip: Some(false),
            ..Default::default()
        };
        let config = cli.into_config().unwrap();
        assert!(!config.aa.skip);
        assert!((config.aa.threshold - 0.3).abs() < f32::EPSILON);
    }

    #[test]
    fn file_aa_threshold_enables_aa() {
        let file = file_options("[aa]\nthreshold = 0.4\n");
        let config = resolve_pipeline_config(PipelineOptions::default(), file).unwrap();
        assert!(!config.aa.skip);
    }

    #[test]
    fn validation_rejects_bad_grid() {
        let bad_size = PipelineOptions {
            grid_size: Some(0.0),
            ..Default::default()
        };
        assert!(matches!(
            bad_size.into_config(),
            Err(NormalizeError::InvalidGridSize(s)) if s == 0.0
        ));

        let bad_phase = PipelineOptions {
            grid_size: Some(4.0),
            grid_phase: Some((4, 0)),
            ..Default::default()
        };
        assert!(matches!(
            bad_phase.into_config(),
            Err(NormalizeError::InvalidPhase { .. })
        ));

        let skip_without_size = PipelineOptions {
            no_grid_detect: Some(true),
            ..Default::default()
        };
        assert!(skip_without_size.into_config().is_err());
    }

    #[test]
    fn validation_rejects_bad_aa_threshold() {
        let opts = PipelineOptions {
            aa_threshold: Some(1.5),
            ..Default::default()
        };
        assert!(opts.into_config().is_err());
    }
}
