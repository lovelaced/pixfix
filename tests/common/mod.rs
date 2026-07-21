//! Shared helpers for CLI integration tests: synthetic image generation.

use image::{Rgba, RgbaImage};
use std::path::{Path, PathBuf};

pub const PALETTE: [Rgba<u8>; 6] = [
    Rgba([255, 0, 0, 255]),
    Rgba([0, 255, 0, 255]),
    Rgba([0, 0, 255, 255]),
    Rgba([255, 255, 0, 255]),
    Rgba([30, 30, 30, 255]),
    Rgba([220, 220, 220, 255]),
];

/// Render a `cells x cells` logical sprite at an arbitrary (possibly
/// fractional) pitch. Deterministic pseudo-random cell colors.
pub fn render_at_pitch(cells: u32, pitch: f64, phase: f64) -> RgbaImage {
    let size = (cells as f64 * pitch + phase).ceil() as u32;
    let mut img = RgbaImage::from_pixel(size, size, Rgba([128, 128, 128, 255]));
    for y in 0..size {
        for x in 0..size {
            if (x as f64) < phase || (y as f64) < phase {
                continue;
            }
            let cx = ((x as f64 - phase) / pitch).floor() as usize;
            let cy = ((y as f64 - phase) / pitch).floor() as usize;
            let color = PALETTE[(cy * 31 + cx * 17 + cy * cx * 7) % PALETTE.len()];
            img.put_pixel(x, y, color);
        }
    }
    img
}

/// Write a synthetic test image into `dir` and return its path.
pub fn write_test_image(dir: &Path, name: &str, cells: u32, pitch: f64) -> PathBuf {
    let path = dir.join(name);
    render_at_pitch(cells, pitch, 0.0).save(&path).unwrap();
    path
}
