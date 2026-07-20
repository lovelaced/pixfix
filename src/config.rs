use serde::Deserialize;
use std::path::Path;

use crate::error::{NormalizeError, Result};

/// TOML configuration file structure.
/// All fields are optional — CLI args override anything set here.
#[derive(Debug, Deserialize, Default)]
pub struct ConfigFile {
    #[serde(default)]
    pub grid: GridConfig,
    #[serde(default)]
    pub aa: AaConfig,
    #[serde(default)]
    pub quantize: QuantizeFileConfig,
    #[serde(default)]
    pub background: BackgroundFileConfig,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(default)]
    pub sheet: SheetConfig,
}

#[derive(Debug, Deserialize, Default)]
pub struct GridConfig {
    pub size: Option<f32>,
    pub phase_x: Option<u32>,
    pub phase_y: Option<u32>,
    pub max_candidate: Option<u32>,
    pub coarsen: Option<u32>,
    pub min_confidence: Option<f32>,
    pub skip: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AaConfig {
    pub threshold: Option<f32>,
    pub skip: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct QuantizeFileConfig {
    pub colors: Option<u32>,
    pub palette: Option<String>,
    pub skip: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct BackgroundFileConfig {
    pub enabled: Option<bool>,
    pub color: Option<String>,
    pub border_threshold: Option<f32>,
    pub color_tolerance: Option<f32>,
    pub flood_fill: Option<bool>,
    pub chroma_keys: Option<Vec<String>>,
    pub chroma_tolerance: Option<f32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OutputConfig {
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SheetConfig {
    pub separator_threshold: Option<f32>,
    pub min_sprite_size: Option<u32>,
    pub pad: Option<u32>,
}

/// Default config file name.
pub const CONFIG_FILE_NAME: &str = ".pixfix.toml";

/// Where the loaded config came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// Explicitly passed via --config.
    Explicit(std::path::PathBuf),
    /// Auto-discovered in the current directory.
    Discovered(std::path::PathBuf),
    /// No config file in play.
    None,
}

/// Load a config file.
///
/// An explicitly passed path that does not exist is an error; cwd
/// auto-discovery is silent when absent. `no_config` skips discovery entirely.
pub fn load_config(explicit: Option<&Path>, no_config: bool) -> Result<(ConfigFile, ConfigSource)> {
    if no_config {
        return Ok((ConfigFile::default(), ConfigSource::None));
    }

    let (path, source) = if let Some(p) = explicit {
        if !p.exists() {
            return Err(NormalizeError::Config(format!(
                "config file not found: {}",
                p.display()
            )));
        }
        (p.to_path_buf(), ConfigSource::Explicit(p.to_path_buf()))
    } else {
        let cwd_config = Path::new(CONFIG_FILE_NAME).to_path_buf();
        if !cwd_config.exists() {
            return Ok((ConfigFile::default(), ConfigSource::None));
        }
        (cwd_config.clone(), ConfigSource::Discovered(cwd_config))
    };

    let content = std::fs::read_to_string(&path).map_err(|e| {
        NormalizeError::Config(format!(
            "failed to read config file {}: {}",
            path.display(),
            e
        ))
    })?;

    let config: ConfigFile = toml::from_str(&content).map_err(|e| {
        NormalizeError::Config(format!(
            "failed to parse config file {}: {}",
            path.display(),
            e
        ))
    })?;

    Ok((config, source))
}

/// Parse a hex color string like "#FF0000" or "FF0000" into [r, g, b].
pub fn parse_hex_color(s: &str) -> std::result::Result<[u8; 3], String> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return Err(format!("Invalid hex color '{}': must be 6 hex digits", s));
    }
    let r = u8::from_str_radix(&s[0..2], 16)
        .map_err(|e| format!("Invalid hex color '{}': {}", s, e))?;
    let g = u8::from_str_radix(&s[2..4], 16)
        .map_err(|e| format!("Invalid hex color '{}': {}", s, e))?;
    let b = u8::from_str_radix(&s[4..6], 16)
        .map_err(|e| format!("Invalid hex color '{}': {}", s, e))?;
    Ok([r, g, b])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hex_color() {
        assert_eq!(parse_hex_color("#FF0000"), Ok([255, 0, 0]));
        assert_eq!(parse_hex_color("00FF00"), Ok([0, 255, 0]));
        assert_eq!(parse_hex_color("#1a2b3c"), Ok([0x1a, 0x2b, 0x3c]));
    }

    #[test]
    fn test_parse_hex_color_invalid() {
        assert!(parse_hex_color("FFF").is_err());
        assert!(parse_hex_color("GGGGGG").is_err());
    }

    #[test]
    fn test_parse_config_toml() {
        let toml_str = r#"
[grid]
max_candidate = 16

[aa]
threshold = 0.3

[quantize]
colors = 16
palette = "pico-8"

[background]
enabled = true
border_threshold = 0.5
"#;
        let config: ConfigFile = toml::from_str(toml_str).unwrap();
        assert_eq!(config.grid.max_candidate, Some(16));
        assert_eq!(config.aa.threshold, Some(0.3));
        assert_eq!(config.quantize.colors, Some(16));
        assert_eq!(config.quantize.palette, Some("pico-8".to_string()));
        assert_eq!(config.background.enabled, Some(true));
    }

    #[test]
    fn test_empty_config() {
        let config: ConfigFile = toml::from_str("").unwrap();
        assert!(config.grid.size.is_none());
        assert!(config.aa.threshold.is_none());
    }

    #[test]
    fn test_load_missing_explicit_file_errors() {
        // An explicitly passed --config path that doesn't exist must error,
        // not silently fall back to defaults.
        assert!(load_config(Some(Path::new("/nonexistent/config.toml")), false).is_err());
    }

    #[test]
    fn test_no_config_skips_discovery() {
        let (config, source) = load_config(None, true).unwrap();
        assert!(config.grid.size.is_none());
        assert_eq!(source, ConfigSource::None);
    }
}
