pub mod anim;
#[cfg(feature = "cli")]
pub mod batch;
#[cfg(feature = "cli")]
pub mod cli;
pub mod color;
pub mod config;
pub mod error;
pub mod image_util;
pub(crate) mod parallel;
#[cfg(feature = "cli")]
pub mod paths;
pub mod pipeline;
pub mod report;
pub mod spritesheet;

#[cfg(feature = "tui")]
pub mod tui;
