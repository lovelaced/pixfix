//! The detected (or overridden) pixel grid: fractional pitch and phase.
//!
//! AI upscales frequently render a sprite at a non-integer pitch (a 48-cell
//! sprite at 512px is 10.667px per logical pixel), so pitch and phase are
//! carried as `f32` per axis. All pixel-coordinate math goes through
//! [`Grid::edges_x`]/[`Grid::edges_y`], which produce clamped, monotone block
//! boundaries — margins and trailing remainders become ordinary clipped
//! partial blocks, and no caller ever subtracts a phase from a width again.

use crate::error::{NormalizeError, Result};

/// A pixel grid: block `i` on an axis spans
/// `[round(phase + i*pitch), round(phase + (i+1)*pitch))`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    /// Pixels per logical pixel, horizontally. Always >= 2.
    pub pitch_x: f32,
    /// Pixels per logical pixel, vertically. Always >= 2.
    pub pitch_y: f32,
    /// Canonical phase in `(-pitch_x, 0.0]`: block 0 starts at or before
    /// x = 0, so a left margin is just a clipped partial block.
    pub phase_x: f32,
    /// Canonical phase in `(-pitch_y, 0.0]`.
    pub phase_y: f32,
}

/// Fold a phase into the canonical range `(-pitch, 0.0]`.
fn canonical_phase(phase: f32, pitch: f32) -> f32 {
    let m = phase % pitch;
    if m > 0.0 {
        m - pitch
    } else {
        m
    }
}

impl Grid {
    /// Build a grid from a fractional pitch and an integer phase offset.
    pub fn new(pitch_x: f32, pitch_y: f32, phase_x: f32, phase_y: f32) -> Self {
        Self {
            pitch_x,
            pitch_y,
            phase_x: canonical_phase(phase_x, pitch_x),
            phase_y: canonical_phase(phase_y, pitch_y),
        }
    }

    /// Build a square-pitch grid from an integer size and phase (the manual
    /// override and legacy-detection path).
    pub fn from_integer(size: u32, phase: (u32, u32)) -> Self {
        Self::new(size as f32, size as f32, phase.0 as f32, phase.1 as f32)
    }

    /// Build a square-pitch grid from a possibly fractional size.
    pub fn from_size_phase(size: f32, phase: (u32, u32)) -> Self {
        Self::new(size, size, phase.0 as f32, phase.1 as f32)
    }

    /// Validate pitch against the image dimensions.
    pub fn validate(&self, width: u32, height: u32) -> Result<()> {
        for &(pitch, dim) in &[(self.pitch_x, width), (self.pitch_y, height)] {
            if !pitch.is_finite() || pitch < 2.0 {
                return Err(NormalizeError::InvalidGridSize(pitch));
            }
            if pitch > dim as f32 {
                return Err(NormalizeError::ImageTooSmall {
                    width,
                    height,
                    grid_size: pitch,
                });
            }
        }
        Ok(())
    }

    /// Phase folded into `[0, pitch)` for display and reporting.
    pub fn display_phase(&self) -> (f32, f32) {
        let fold = |phase: f32, pitch: f32| {
            let p = phase % pitch;
            if p < 0.0 {
                p + pitch
            } else {
                p
            }
        };
        (
            fold(self.phase_x, self.pitch_x),
            fold(self.phase_y, self.pitch_y),
        )
    }

    /// Block boundaries along x: a monotone Vec starting at 0 and ending at
    /// `width`, one entry per edge (so `len() - 1` blocks). Empty spans from
    /// clamping are dropped.
    pub fn edges_x(&self, width: u32) -> Vec<u32> {
        edges(self.phase_x, self.pitch_x, width)
    }

    /// Block boundaries along y. See [`Grid::edges_x`].
    pub fn edges_y(&self, height: u32) -> Vec<u32> {
        edges(self.phase_y, self.pitch_y, height)
    }

    /// Logical dimensions of the image under this grid.
    pub fn logical_size(&self, width: u32, height: u32) -> (u32, u32) {
        (
            (self.edges_x(width).len() - 1) as u32,
            (self.edges_y(height).len() - 1) as u32,
        )
    }

    /// Integer upscale factors for re-upscaling a logical image: rounded
    /// pitch per axis.
    pub fn upscale_factors(&self) -> (u32, u32) {
        (
            (self.pitch_x.round() as u32).max(1),
            (self.pitch_y.round() as u32).max(1),
        )
    }

    /// Rebase the grid to a coordinate system whose origin sits at
    /// `(dx, dy)` in the current one (e.g. a sprite-sheet tile at that
    /// offset): `phase' = phase - d`, re-canonicalized.
    pub fn rebase(&self, dx: i32, dy: i32) -> Grid {
        Grid::new(
            self.pitch_x,
            self.pitch_y,
            self.phase_x - dx as f32,
            self.phase_y - dy as f32,
        )
    }

    /// True when pitch and phase are exact integers (clean upscales).
    pub fn is_integer(&self) -> bool {
        self.pitch_x.fract() == 0.0
            && self.pitch_y.fract() == 0.0
            && self.phase_x.fract() == 0.0
            && self.phase_y.fract() == 0.0
    }
}

/// Compute clamped block edges along one axis.
fn edges(phase: f32, pitch: f32, len: u32) -> Vec<u32> {
    debug_assert!(pitch >= 1.0);
    let mut result = vec![0u32];
    if len == 0 {
        return result;
    }
    // f64 so long axes with fractional pitch don't accumulate rounding error.
    let phase = phase as f64;
    let pitch = pitch as f64;
    let mut i: u64 = 1;
    loop {
        let e = (phase + i as f64 * pitch).round();
        i += 1;
        if e <= 0.0 {
            continue;
        }
        let e = (e as u64).min(len as u64) as u32;
        if e > *result.last().unwrap() {
            result.push(e);
        }
        if e >= len {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_grid_edges() {
        let g = Grid::from_integer(4, (0, 0));
        assert_eq!(g.edges_x(8), vec![0, 4, 8]);
        assert_eq!(g.logical_size(8, 8), (2, 2));
        assert!(g.is_integer());
    }

    #[test]
    fn phase_creates_partial_blocks() {
        // 9px axis, pitch 4, phase 1: margin block [0,1), then [1,5), [5,9).
        let g = Grid::from_integer(4, (1, 1));
        assert_eq!(g.edges_x(9), vec![0, 1, 5, 9]);
        assert_eq!(g.logical_size(9, 9), (3, 3));
        assert_eq!(g.display_phase(), (1.0, 1.0));
    }

    #[test]
    fn trailing_partial_block_is_kept() {
        // 10px axis, pitch 4, phase 0: [0,4), [4,8), [8,10).
        let g = Grid::from_integer(4, (0, 0));
        assert_eq!(g.edges_x(10), vec![0, 4, 8, 10]);
    }

    #[test]
    fn fractional_pitch_edges() {
        // 48 cells over 512px: pitch 10.666…
        let g = Grid::new(512.0 / 48.0, 512.0 / 48.0, 0.0, 0.0);
        let edges = g.edges_x(512);
        assert_eq!(edges.len() - 1, 48);
        assert_eq!(*edges.last().unwrap(), 512);
        // Blocks alternate 11/10 px wide, never drifting more than 1px.
        for w in edges.windows(2) {
            let span = w[1] - w[0];
            assert!((10..=11).contains(&span), "span {} out of range", span);
        }
    }

    #[test]
    fn rebase_shifts_phase() {
        let g = Grid::from_integer(4, (0, 0));
        let t = g.rebase(6, 6);
        // Origin at 6: old boundary at 8 is 2 in tile coords.
        assert_eq!(t.edges_x(8), vec![0, 2, 6, 8]);
        assert_eq!(t.display_phase(), (2.0, 2.0));
    }

    #[test]
    fn rebase_roundtrip_phase() {
        let g = Grid::new(10.667, 10.667, -3.2, -3.2);
        let t = g.rebase(21, 0);
        // Rebase keeps boundaries aligned: boundary positions in tile space +
        // 21 must land on (rounded) original boundaries.
        let orig: Vec<u32> = g.edges_x(200);
        let tile_edges = t.edges_x(100);
        // Interior edges only: first and last are clamps to the tile borders.
        for e in &tile_edges[1..tile_edges.len() - 1] {
            let back = e + 21;
            assert!(
                orig.iter().any(|&o| (o as i64 - back as i64).abs() <= 1),
                "edge {} (orig {}) misaligned",
                e,
                back
            );
        }
    }

    #[test]
    fn validate_rejects_bad_pitch() {
        assert!(Grid::new(1.0, 4.0, 0.0, 0.0).validate(64, 64).is_err());
        assert!(Grid::new(4.0, 4.0, 0.0, 0.0).validate(64, 64).is_ok());
        assert!(Grid::new(128.0, 128.0, 0.0, 0.0).validate(64, 64).is_err());
    }

    #[test]
    fn canonical_phase_range() {
        let g = Grid::new(4.0, 4.0, 7.0, -9.0);
        assert!(g.phase_x <= 0.0 && g.phase_x > -4.0);
        assert!(g.phase_y <= 0.0 && g.phase_y > -4.0);
        assert_eq!(g.display_phase(), (3.0, 3.0));
    }
}
