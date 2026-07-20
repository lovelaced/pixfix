//! Typed errors for the normalize-pixelart library, plus the CLI exit-code
//! policy derived from them.

use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, NormalizeError>;

#[derive(Debug, Error)]
pub enum NormalizeError {
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to load image {path}: {source}")]
    ImageLoad {
        path: PathBuf,
        #[source]
        source: image::ImageError,
    },

    #[error("failed to encode image {path}: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: image::ImageError,
    },

    #[error("invalid grid size {0}: must be >= 2")]
    InvalidGridSize(f32),

    #[error(
        "invalid grid phase ({x}, {y}): must be within the image and smaller than the grid size"
    )]
    InvalidPhase { x: u32, y: u32 },

    #[error("grid detection failed: {0}")]
    GridDetection(String),

    #[error("image too small ({width}x{height}) for grid size {grid_size}")]
    ImageTooSmall {
        width: u32,
        height: u32,
        grid_size: f32,
    },

    #[error("palette error: {0}")]
    Palette(String),

    #[error("Lospec error: {0}")]
    Lospec(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("output already exists: {0} (use --overwrite to replace)")]
    OutputExists(PathBuf),

    #[error("invalid input: {0}")]
    InvalidInput(String),
}

/// CLI exit-code policy (documented in the README):
/// 2 = usage or config error (clap itself also exits 2), 3 = input I/O,
/// 4 = processing/detection/encoding, 5 = output already exists,
/// 6 = partial batch failure (returned directly by main, not via an error).
pub mod exit {
    pub const USAGE: u8 = 2;
    pub const INPUT_IO: u8 = 3;
    pub const PROCESSING: u8 = 4;
    pub const OUTPUT_EXISTS: u8 = 5;
    pub const PARTIAL_FAILURE: u8 = 6;
}

/// Map an error to the exit code the CLI should terminate with.
pub fn exit_code(err: &NormalizeError) -> u8 {
    use NormalizeError::*;
    match err {
        Io { .. } | ImageLoad { .. } => exit::INPUT_IO,
        OutputExists(_) => exit::OUTPUT_EXISTS,
        Config(_) | InvalidInput(_) => exit::USAGE,
        Encode { .. }
        | InvalidGridSize(_)
        | InvalidPhase { .. }
        | GridDetection(_)
        | ImageTooSmall { .. }
        | Palette(_)
        | Lospec(_) => exit::PROCESSING,
    }
}
