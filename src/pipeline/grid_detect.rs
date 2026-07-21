//! Grid detection: estimate the pixel grid's pitch (possibly fractional) and
//! phase from gradient profiles.
//!
//! The image is first reduced to two 1-D profiles — for every adjacent pixel
//! pair, an alpha-aware OKLAB gradient energy is accumulated per column and
//! per row boundary. Every (pitch, phase) candidate is then scored against
//! those profiles in O(len/pitch), which makes an exhaustive fractional
//! search affordable: AI upscales routinely use non-integer pitch (a 48-cell
//! sprite at 512px is 10.667px per cell), which integer-only detection can
//! never find.
//!
//! Scoring: each comb boundary claims a fixed one- or two-index window, and
//! the score is the captured energy fraction minus the covered weight
//! fraction — an energy-concentration measure that is 0 for noise and for
//! vacuous dense combs, so no candidate can win by coverage alone.
//! Harmonics (2x pitch) miss half the true edges and score poorly;
//! sub-pitches (pitch/2) capture the same energy at double the coverage and
//! score lower, with an explicit refined comparison against integer
//! multiples as a safety net.

use crate::error::Result;
use crate::parallel::*;
use palette::Oklab;
use tracing::{debug, info, warn};

use crate::color::oklab::{oklab_distance_sq, rgba_to_oklab};
use crate::pipeline::{Grid, GridDetectConfig, PipelineState};

/// Phase-scan step during the coarse pass (px).
const PHASE_STEP: f64 = 0.5;
/// Phase-scan step during refinement (px).
const PHASE_STEP_FINE: f64 = 0.1;
/// Tie threshold for the harmonic rule: candidates scoring within this factor
/// of the maximum form the tie set, and the largest pitch in it wins.
const TIE_FACTOR: f64 = 1.15;
/// The nearest integer pitch wins over a refined fractional estimate when it
/// scores at least this fraction of the refined score, keeping clean
/// upscales bit-identical.
const INT_SNAP_TOLERANCE: f64 = 0.97;
/// Phase closer to an integer than this rounds to it.
const INT_SNAP_PHASE: f64 = 0.25;

/// Resolve a manual grid override from the config, if any.
///
/// `override_grid` (programmatic, e.g. per sprite-sheet tile) wins over
/// `override_size`/`override_phase`. Phase defaults to (0, 0) here; the
/// detection path auto-detects a better phase when only the size is given.
pub fn override_grid(config: &GridDetectConfig) -> Option<Grid> {
    if let Some(grid) = config.override_grid {
        // Programmatic grids (e.g. per sprite-sheet tile) are exact and
        // never coarsened — the sheet-level grid was already coarsened once.
        return Some(grid);
    }
    config.override_size.map(|size| {
        coarsen(
            Grid::from_size_phase(size, config.override_phase.unwrap_or((0, 0))),
            config.coarsen,
        )
    })
}

/// Multiply a grid's pitch by an integer factor, preserving phase (coarse
/// block boundaries remain a subset of the fine grid's).
fn coarsen(grid: Grid, factor: u32) -> Grid {
    if factor <= 1 {
        return grid;
    }
    let f = factor as f32;
    Grid::new(
        grid.pitch_x * f,
        grid.pitch_y * f,
        grid.phase_x,
        grid.phase_y,
    )
}

/// Detect the pixel grid (pitch and phase) of the image.
pub fn detect_grid(state: &mut PipelineState, config: &GridDetectConfig) -> Result<()> {
    let image = &state.image;
    let width = image.width();
    let height = image.height();

    // Handle overrides
    if let Some(grid) = config.override_grid {
        grid.validate(width, height)?;
        info!(?grid, "Using full grid override");
        state.grid = Some(grid);
        return Ok(());
    }
    if let Some(size) = config.override_size {
        let base = if let Some(phase) = config.override_phase {
            info!(
                grid_size = size,
                phase_x = phase.0,
                phase_y = phase.1,
                "Using override grid size and phase"
            );
            Grid::from_size_phase(size, phase)
        } else {
            // Size overridden but phase not — auto-detect the phase for this
            // pitch from the gradient profiles (works for fractional sizes).
            let (cols, rows) = compute_profiles(image);
            let (phase_x, _) = best_phase_for(&cols, size as f64, PHASE_STEP_FINE);
            let (phase_y, _) = best_phase_for(&rows, size as f64, PHASE_STEP_FINE);
            info!(
                grid_size = size,
                phase_x, phase_y, "Using override grid size with auto-detected phase"
            );
            Grid::new(size, size, phase_x as f32, phase_y as f32)
        };
        let grid = coarsen(base, config.coarsen);
        grid.validate(width, height)?;
        state.grid = Some(grid);
        return Ok(());
    }

    if width < 4 || height < 4 {
        warn!(width, height, "Image too small for grid detection");
        return Ok(());
    }

    let min_dim = width.min(height);
    let max_pitch = config
        .max_candidate
        .map(|m| m as f64)
        .unwrap_or_else(|| ((min_dim / 4) as f64).clamp(16.0, 96.0))
        .min((min_dim / 2) as f64);

    let (cols, rows) = compute_profiles(image);

    // Per-axis fractional scan
    let curve_x = scan_axis(&cols, max_pitch);
    let curve_y = scan_axis(&rows, max_pitch);

    // Diagnostics: thin the score curve to at most ~two entries per pitch
    // unit so UIs can render it.
    state.diagnostics.grid_scores = thin_curve(&curve_x);

    let Some((mut px, mut phx, sx)) = pick_candidate(&cols, &curve_x) else {
        warn!("Grid detection found no candidates (horizontal axis)");
        return Ok(());
    };
    let Some((mut py, mut phy, sy)) = pick_candidate(&rows, &curve_y) else {
        warn!("Grid detection found no candidates (vertical axis)");
        return Ok(());
    };

    // Refine each axis (alternating parabolic pitch/phase refinement).
    (px, phx) = refine_axis(&cols, px, phx);
    (py, phy) = refine_axis(&rows, py, phy);

    // Cross-axis harmonic reconciliation: when one axis sits at an integer
    // multiple of the other, the coarser one has usually locked onto a
    // harmonic of the true pitch (dither and streak patterns make that
    // easy). Re-refine the coarser axis at the finer axis's pitch and adopt
    // it when it scores competitively — agreement between axes is strong
    // evidence. A genuinely anisotropic image keeps its ratio, because the
    // sub-pitch scores poorly there (same energy, double coverage).
    {
        let reconcile = |p_big: &mut f64, ph_big: &mut f64, prof: &AxisProfile, p_small: f64| {
            let m = *p_big / p_small;
            let m_round = m.round();
            if (2.0..=4.0).contains(&m_round) && (m - m_round).abs() < 0.06 * m_round {
                let (cand_p, cand_ph) = refine_axis(prof, p_small, 0.0);
                let cand_s = score_axis(prof, cand_p, cand_ph);
                let cur_s = score_axis(prof, *p_big, *ph_big);
                if cand_s * TIE_FACTOR >= cur_s {
                    debug!(
                        from = *p_big,
                        to = cand_p,
                        "Cross-axis reconciliation: adopting the finer pitch"
                    );
                    *p_big = cand_p;
                    *ph_big = cand_ph;
                }
            }
        };
        if px > py {
            reconcile(&mut px, &mut phx, &cols, py);
        } else if py > px {
            reconcile(&mut py, &mut phy, &rows, px);
        }
    }

    // Square-grid policy: constrain equal when the two pitches agree within
    // tolerance; re-refine each axis's phase at the shared pitch.
    let tol = (0.02 * px.max(py)).max(0.25);
    if (px - py).abs() <= tol && (px - py).abs() > f64::EPSILON {
        let shared = (px * sx + py * sy) / (sx + sy).max(f64::EPSILON);
        px = shared;
        py = shared;
        (phx, _) = best_phase_for(&cols, shared, PHASE_STEP_FINE);
        (phy, _) = best_phase_for(&rows, shared, PHASE_STEP_FINE);
    }

    // Integer snap: clean upscales must come out exact. A nearby integer
    // pitch (with re-scanned integer-rounded phase) is preferred whenever it
    // scores essentially as well as the refined fractional estimate.
    for (p, ph, prof) in [(&mut px, &mut phx, &cols), (&mut py, &mut phy, &rows)] {
        let p_int = p.round();
        if p_int < 2.0 || (*p - p_int).abs() >= 0.5 {
            continue;
        }
        let (int_phase, int_score) = best_phase_for(prof, p_int, PHASE_STEP_FINE);
        let refined_score = score_axis(prof, *p, *ph);
        if int_score >= refined_score * INT_SNAP_TOLERANCE {
            *p = p_int;
            *ph = if (int_phase - int_phase.round()).abs() < INT_SNAP_PHASE {
                int_phase.round().rem_euclid(p_int)
            } else {
                int_phase
            };
        }
    }

    let detected = Grid::new(px as f32, py as f32, phx as f32, phy as f32);
    let grid = coarsen(detected, config.coarsen);
    if grid.validate(width, height).is_err() {
        warn!(
            ?grid,
            "Detected grid failed validation; leaving image untouched"
        );
        return Ok(());
    }

    // Confidence: edge quality at the chosen grid x separation from the best
    // non-harmonic alternative.
    let quality = quality_axis(&cols, px, phx).min(quality_axis(&rows, py, phy));
    let separation = separation_score(&curve_x, px).min(separation_score(&curve_y, py));
    let confidence = (quality * separation).max(0.0).sqrt() as f32;

    debug!(px, py, phx, phy, quality, separation, "Grid candidate");

    // Diagnostics keep the RAW detection; state.grid gets the coarsened one.
    state.diagnostics.grid_best_guess = Some(detected);
    state.diagnostics.grid_confidence = Some(confidence);

    if confidence < config.min_confidence {
        warn!(
            pitch_x = px,
            pitch_y = py,
            confidence,
            "Grid detection confidence below floor; not snapping (pass --grid-size to force)"
        );
        return Ok(());
    }

    info!(
        pitch_x = px,
        pitch_y = py,
        phase_x = phx,
        phase_y = phy,
        confidence,
        "Grid detected"
    );
    state.grid = Some(grid);

    Ok(())
}

/// Gradient profile along one axis. `energy[j]`/`weight[j]` describe the
/// transition between position `j-1` and `j` (valid for `1 <= j < len`).
struct AxisProfile {
    energy: Vec<f64>,
    weight: Vec<f64>,
    total_energy: f64,
    total_weight: f64,
    len: u32,
}

/// Reduce the image to per-column and per-row gradient profiles.
///
/// Pair energy is alpha-aware: the color term is gated by the smaller alpha
/// (transparent pixels carry garbage RGB that must not contribute) and an
/// alpha-difference term makes silhouette edges count as evidence. The pair
/// weight is the larger alpha, so fully transparent regions are dead weight.
fn compute_profiles(image: &image::RgbaImage) -> (AxisProfile, AxisProfile) {
    let width = image.width() as usize;
    let height = image.height() as usize;

    let oklab: Vec<Oklab> = image.pixels().map(|p| rgba_to_oklab(*p)).collect();
    let alpha: Vec<f32> = image.pixels().map(|p| p[3] as f32 / 255.0).collect();

    let pair = |i1: usize, i2: usize| -> (f64, f64) {
        let a1 = alpha[i1];
        let a2 = alpha[i2];
        let color = a1.min(a2) * oklab_distance_sq(oklab[i1], oklab[i2]);
        let da = a1 - a2;
        ((color + da * da) as f64, a1.max(a2) as f64)
    };

    // Both profiles accumulated in one parallel pass over rows.
    let (col_acc, row_acc) = (0..height)
        .into_par_iter()
        .fold(
            || {
                (
                    vec![(0.0f64, 0.0f64); width],
                    vec![(0.0f64, 0.0f64); height],
                )
            },
            |(mut cols, mut rows), y| {
                let row = y * width;
                for (x, col) in cols.iter_mut().enumerate().skip(1) {
                    let (pe, pw) = pair(row + x - 1, row + x);
                    col.0 += pe;
                    col.1 += pw;
                }
                if y >= 1 {
                    let prev = (y - 1) * width;
                    for x in 0..width {
                        let (pe, pw) = pair(prev + x, row + x);
                        rows[y].0 += pe;
                        rows[y].1 += pw;
                    }
                }
                (cols, rows)
            },
        )
        .reduce(
            || {
                (
                    vec![(0.0f64, 0.0f64); width],
                    vec![(0.0f64, 0.0f64); height],
                )
            },
            |(mut c1, mut r1), (c2, r2)| {
                for i in 0..c1.len() {
                    c1[i].0 += c2[i].0;
                    c1[i].1 += c2[i].1;
                }
                for i in 0..r1.len() {
                    r1[i].0 += r2[i].0;
                    r1[i].1 += r2[i].1;
                }
                (c1, r1)
            },
        );

    let make = |acc: Vec<(f64, f64)>, len: usize| {
        let energy: Vec<f64> = acc.iter().map(|&(e, _)| e).collect();
        let weight: Vec<f64> = acc.iter().map(|&(_, w)| w).collect();
        AxisProfile {
            total_energy: energy.iter().sum(),
            total_weight: weight.iter().sum(),
            energy,
            weight,
            len: len as u32,
        }
    };

    (make(col_acc, width), make(row_acc, height))
}

/// Score a (pitch, phase) comb against a profile: energy concentration.
///
/// `captured energy fraction − captured weight (coverage) fraction`. A comb
/// that captures all gradient energy with sparse coverage scores near 1; a
/// comb whose capture is proportional to its coverage (noise, or a vacuous
/// dense comb like pitch 2 covering every index) scores 0. This makes
/// sub-pitches (pitch/2) score strictly lower than the true pitch — they
/// capture the same energy with double the coverage.
fn score_axis(p: &AxisProfile, pitch: f64, phase: f64) -> f64 {
    if p.total_energy <= f64::EPSILON {
        return 0.0;
    }
    // Two window policies, scored under both, best kept: single-index
    // windows discriminate sharp small-pitch grids (a pair window at pitch 2
    // covers every index and is vacuous), pair windows catch soft AA/ringing
    // edges whose energy spreads over two indices. Taking the max keeps the
    // score continuous in pitch — a hard switch at some pitch threshold
    // would let 3.99 always beat 4.0 or vice versa.
    let mut best = f64::MIN;
    for pair_always in [false, true] {
        let (on_e, on_w, n_bounds) = capture(p, pitch, phase, pair_always);
        if n_bounds == 0 {
            continue;
        }
        let s = on_e / p.total_energy - on_w / p.total_weight.max(f64::EPSILON);
        if s > best {
            best = s;
        }
    }
    if best == f64::MIN {
        0.0
    } else {
        best
    }
}

/// Edge quality in [0, 1] at a (pitch, phase): the comb's energy
/// concentration normalized by the best it could possibly be at its
/// coverage — 1 when the comb explains all gradient energy, 0 when its
/// capture is proportional to coverage (nothing grid-like).
///
/// The windows are widened by ±1px when the pitch allows: soft edges from
/// AA or upscaler ringing spread energy over two indices and must not read
/// as unexplained.
fn quality_axis(p: &AxisProfile, pitch: f64, phase: f64) -> f64 {
    let len = p.len as i64;
    let mut on_e = 0.0;
    let mut on_w = 0.0;
    let mut n: u32 = 0;
    let mut last_hi: i64 = 0;
    let widen: i64 = if pitch >= 3.0 { 1 } else { 0 };

    let start = if phase > 0.0 { phase } else { phase + pitch };
    let mut i: i64 = 0;
    loop {
        let b = start + i as f64 * pitch;
        i += 1;
        if b >= len as f64 {
            break;
        }
        if b <= 0.0 {
            continue;
        }
        let lo = ((b.floor() as i64) - widen)
            .clamp(1, len - 1)
            .max(last_hi + 1);
        let hi = ((b.ceil() as i64) + widen).clamp(1, len - 1);
        for j in lo..=hi {
            on_e += p.energy[j as usize];
            on_w += p.weight[j as usize];
        }
        last_hi = hi;
        n += 1;
    }
    if n == 0 || p.total_energy <= f64::EPSILON {
        return 0.0;
    }
    let e_frac = on_e / p.total_energy;
    let w_frac = (on_w / p.total_weight.max(f64::EPSILON)).min(1.0 - 1e-6);
    ((e_frac - w_frac) / (1.0 - w_frac)).clamp(0.0, 1.0)
}

/// Capture the per-boundary gradients: returns (energy, weight, count).
///
/// A boundary near an integer position claims exactly that transition index;
/// a genuinely fractional boundary claims the floor/ceil pair (the physical
/// transition sits at one of the two depending on the generator's rounding
/// convention). Fixed windows keep a slightly-wrong pitch from
/// cherry-picking neighboring edges (which a max-over-band search would),
/// so the estimate carries no upward bias.
fn capture(p: &AxisProfile, pitch: f64, phase: f64, pair_always: bool) -> (f64, f64, u32) {
    let len = p.len as i64;
    let mut on_e = 0.0;
    let mut on_w = 0.0;
    let mut n: u32 = 0;
    let mut last: i64 = 0;

    // Interior boundaries only: b in (0, len). Start from the first > 0.
    let start = if phase > 0.0 { phase } else { phase + pitch };
    let mut i: i64 = 0;
    loop {
        let b = start + i as f64 * pitch;
        i += 1;
        if b >= len as f64 {
            break;
        }
        if b <= 0.0 {
            continue;
        }
        // Window per boundary: the pair {ceil(b)-1, ceil(b)} — for an
        // integer boundary the edge plus the index an AA blend pixel
        // occupies, for a fractional one the floor/ceil rounding-convention
        // pair — or the single nearest index when the boundary is
        // near-integer and the caller asked for tight windows.
        let (lo, hi) = if !pair_always && (b - b.round()).abs() < 0.25 {
            let c = (b.round() as i64).clamp(1, len - 1);
            (c, c)
        } else {
            let hi = (b.ceil() as i64).clamp(1, len - 1);
            ((hi - 1).max(1), hi)
        };
        for j in lo.max(last + 1)..=hi {
            on_e += p.energy[j as usize];
            on_w += p.weight[j as usize];
        }
        last = hi;
        n += 1;
    }
    (on_e, on_w, n)
}

/// Best phase in [0, pitch) for a given pitch, scanned at `step`.
fn best_phase_for(p: &AxisProfile, pitch: f64, step: f64) -> (f64, f64) {
    let mut best = (0.0, f64::MIN);
    let mut phase = 0.0;
    while phase < pitch {
        let s = score_axis(p, pitch, phase);
        if s > best.1 {
            best = (phase, s);
        }
        phase += step;
    }
    best
}

/// Scan all pitches in [2, max_pitch] with an adaptive step; returns
/// (pitch, best_phase, score) per sample.
fn scan_axis(p: &AxisProfile, max_pitch: f64) -> Vec<(f64, f64, f64)> {
    let len = p.len as f64;
    let mut pitches = Vec::new();
    let mut pitch = 2.0;
    while pitch <= max_pitch {
        pitches.push(pitch);
        // Bound comb drift across the axis to <= 0.5px.
        pitch += (pitch * pitch / (2.0 * len)).clamp(0.01, 0.5);
    }

    pitches
        .into_par_iter()
        .map(|pitch| {
            let (phase, score) = best_phase_for(p, pitch, PHASE_STEP);
            (pitch, phase, score)
        })
        .collect()
}

/// Harmonic rule: take the best-scoring sample, then prefer an integer
/// multiple of its pitch when the multiple — after refinement — scores
/// within TIE_FACTOR. A sub-pitch (pitch/2) scores comparably to the true
/// pitch because every one of its boundaries is consistent with the finer
/// comb, so among the harmonic family the largest competitive pitch is the
/// true one.
fn pick_candidate(p: &AxisProfile, curve: &[(f64, f64, f64)]) -> Option<(f64, f64, f64)> {
    let &(bp, bph, bs) = curve
        .iter()
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .filter(|&&(_, _, s)| s > 0.0)?;

    let max_pitch = curve.last().map(|&(pt, _, _)| pt).unwrap_or(bp);
    let mut winner = (bp, bph, bs);
    for m in [2.0, 3.0, 4.0] {
        let target = bp * m;
        if target > max_pitch {
            break;
        }
        // Seed from the best sample near the multiple, then refine.
        let Some(&(sp, sph, _)) = curve
            .iter()
            .filter(|&&(pt, _, _)| (pt / target - 1.0).abs() < 0.06)
            .max_by(|a, b| a.2.total_cmp(&b.2))
        else {
            continue;
        };
        let (rp, rph) = refine_axis(p, sp, sph);
        let rs = score_axis(p, rp, rph);
        if rs * TIE_FACTOR >= bs {
            winner = (rp, rph, rs);
        }
    }
    Some(winner)
}

/// Best score among pitches outside the winner's harmonic family, as a
/// separation measure in [0, 1].
fn separation_score(curve: &[(f64, f64, f64)], winner_pitch: f64) -> f64 {
    let is_harmonic = |p: f64| {
        let r = if p > winner_pitch {
            p / winner_pitch
        } else {
            winner_pitch / p
        };
        (r - r.round()).abs() < 0.08 * r.round().max(1.0)
    };
    let winner_score = curve
        .iter()
        .filter(|&&(p, _, _)| (p - winner_pitch).abs() < 0.5)
        .map(|&(_, _, s)| s)
        .fold(0.0f64, f64::max)
        .max(f64::EPSILON);
    let best_other = curve
        .iter()
        .filter(|&&(p, _, _)| !is_harmonic(p))
        .map(|&(_, _, s)| s)
        .fold(0.0f64, f64::max);
    if best_other <= 0.0 {
        return 1.0;
    }
    (1.0 - best_other / winner_score).clamp(0.0, 1.0)
}

/// Alternate pitch refinement (shrinking-step local search) with fine phase
/// re-scan. The score surface is a staircase near the peak, so a fixed-step
/// parabola is unstable; halving the step each round converges instead.
fn refine_axis(p: &AxisProfile, mut pitch: f64, mut phase: f64) -> (f64, f64) {
    let len = p.len as f64;
    let mut dp = (pitch * pitch / (2.0 * len)).clamp(0.01, 0.5);
    for _ in 0..5 {
        // Evaluate the three-point neighborhood at the current step; move to
        // the best, or stay and shrink.
        let s = |pt: f64| {
            if pt < 2.0 {
                f64::MIN
            } else {
                best_phase_for(p, pt, PHASE_STEP_FINE).1
            }
        };
        let (s0, s1, s2) = (s(pitch - dp), s(pitch), s(pitch + dp));
        if s0 > s1 && s0 >= s2 {
            pitch -= dp;
        } else if s2 > s1 && s2 > s0 {
            pitch += dp;
        } else {
            // Local max: parabolic sub-step estimate, then shrink.
            let denom = s0 - 2.0 * s1 + s2;
            if denom.abs() > f64::EPSILON {
                let offset = 0.5 * (s0 - s2) / denom;
                if offset.abs() <= 1.0 {
                    pitch += offset * dp;
                }
            }
            dp *= 0.5;
        }
        pitch = pitch.max(2.0);
    }

    // Fine phase re-scan around the final pitch.
    let mut best = (phase, score_axis(p, pitch, phase));
    let mut ph = 0.0;
    while ph < pitch {
        let sc = score_axis(p, pitch, ph);
        if sc > best.1 {
            best = (ph, sc);
        }
        ph += PHASE_STEP_FINE;
    }
    phase = best.0;
    (pitch, phase)
}

/// Thin a score curve to at most ~2 samples per pitch unit (max per bucket)
/// for display purposes.
fn thin_curve(curve: &[(f64, f64, f64)]) -> Vec<(f32, f32)> {
    let mut buckets: std::collections::BTreeMap<i64, (f64, f64)> =
        std::collections::BTreeMap::new();
    for &(pitch, _, score) in curve {
        let key = (pitch * 2.0).round() as i64;
        let entry = buckets.entry(key).or_insert((pitch, score));
        if score > entry.1 {
            *entry = (pitch, score);
        }
    }
    buckets
        .values()
        .map(|&(p, s)| (p as f32, s as f32))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    /// Render an n x n logical sprite at an arbitrary (possibly fractional)
    /// pitch using the round-edge convention.
    fn render_at_pitch(cells: u32, pitch: f64, phase: f64, colors: &[Rgba<u8>]) -> RgbaImage {
        let size = (cells as f64 * pitch + phase).ceil() as u32;
        let mut img = RgbaImage::from_pixel(size, size, Rgba([128, 128, 128, 255]));
        for y in 0..size {
            for x in 0..size {
                if (x as f64) < phase || (y as f64) < phase {
                    continue;
                }
                let cx = ((x as f64 - phase) / pitch).floor() as usize;
                let cy = ((y as f64 - phase) / pitch).floor() as usize;
                let color = colors[(cy * 31 + cx * 17 + cy * cx * 7) % colors.len()];
                img.put_pixel(x, y, color);
            }
        }
        img
    }

    fn palette() -> Vec<Rgba<u8>> {
        vec![
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 0, 255]),
            Rgba([30, 30, 30, 255]),
            Rgba([220, 220, 220, 255]),
        ]
    }

    fn detect(img: RgbaImage) -> PipelineState {
        let mut state = PipelineState::new(img);
        detect_grid(&mut state, &GridDetectConfig::default()).unwrap();
        state
    }

    #[test]
    fn test_detect_grid_scale_4() {
        let img = render_at_pitch(8, 4.0, 0.0, &palette());
        let state = detect(img);
        let grid = state.grid.expect("should detect");
        assert_eq!(grid.pitch_x, 4.0, "pitch_x");
        assert_eq!(grid.pitch_y, 4.0, "pitch_y");
        assert_eq!(grid.display_phase(), (0.0, 0.0));
    }

    #[test]
    fn test_detect_grid_scale_2() {
        let img = render_at_pitch(16, 2.0, 0.0, &palette());
        let state = detect(img);
        assert_eq!(state.grid.expect("should detect").pitch_x, 2.0);
    }

    #[test]
    fn test_detect_grid_scale_8() {
        let img = render_at_pitch(6, 8.0, 0.0, &palette());
        let state = detect(img);
        assert_eq!(state.grid.expect("should detect").pitch_x, 8.0);
    }

    #[test]
    fn test_detect_fractional_pitch() {
        // 12 cells at pitch 10.667 → 128px. Integer-only detection could
        // never find this.
        let pitch = 128.0 / 12.0;
        let img = render_at_pitch(12, pitch, 0.0, &palette());
        let state = detect(img);
        let grid = state.grid.expect("should detect fractional pitch");
        assert!(
            (grid.pitch_x as f64 - pitch).abs() < 0.05,
            "pitch_x {} != {}",
            grid.pitch_x,
            pitch
        );
    }

    #[test]
    fn test_detect_with_large_margin() {
        // 13px margin exceeds the old 8/12px phase-scan caps.
        let img = render_at_pitch(8, 6.0, 13.0, &palette());
        let state = detect(img);
        let grid = state.grid.expect("should detect");
        assert_eq!(grid.pitch_x, 6.0);
        assert_eq!(grid.display_phase().0, 1.0); // 13 mod 6
    }

    #[test]
    fn test_harmonic_ripple_prefers_true_pitch() {
        // Clean 4x upscale plus a 2px alternating brightness ripple: the
        // ripple gives pitch 2 a strong comb, but the true pitch is 4.
        let mut img = render_at_pitch(12, 4.0, 0.0, &palette());
        for y in 0..img.height() {
            for x in 0..img.width() {
                if x % 2 == 0 {
                    let p = img.get_pixel_mut(x, y);
                    p[0] = p[0].saturating_add(6);
                    p[1] = p[1].saturating_add(6);
                    p[2] = p[2].saturating_add(6);
                }
            }
        }
        let state = detect(img);
        let grid = state.grid.expect("should detect");
        assert_eq!(grid.pitch_x, 4.0, "must not lock onto the 2px ripple");
    }

    #[test]
    fn test_transparent_rgb_garbage_ignored() {
        // The RGB channels of fully transparent pixels are undefined data and
        // must not affect detection: two images identical except for the
        // hidden RGB in their transparent frame must detect identically.
        let base = render_at_pitch(8, 5.0, 0.0, &palette());
        let (w, h) = (base.width(), base.height());
        let mut clean = base.clone();
        let mut dirty = base;
        for y in 0..h {
            for x in 0..w {
                if x < 3 || y < 3 || x >= w - 3 || y >= h - 3 {
                    clean.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                    let noise = ((x * 7919 + y * 104729) % 256) as u8;
                    dirty.put_pixel(
                        x,
                        y,
                        Rgba([noise, noise.wrapping_mul(3), noise.wrapping_add(91), 0]),
                    );
                }
            }
        }
        let s1 = detect(clean);
        let s2 = detect(dirty);
        let g1 = s1.diagnostics.grid_best_guess.expect("clean has a guess");
        let g2 = s2.diagnostics.grid_best_guess.expect("dirty has a guess");
        assert_eq!(g1.pitch_x, g2.pitch_x, "hidden RGB changed the estimate");
        assert_eq!(g1.phase_x, g2.phase_x);
        assert_eq!(
            s1.diagnostics.grid_confidence,
            s2.diagnostics.grid_confidence
        );
    }

    #[test]
    fn test_detect_grid_with_aa_noise() {
        // Blend colors at cell boundaries (simple AA simulation).
        let mut img = render_at_pitch(8, 4.0, 0.0, &palette());
        let w = img.width();
        let h = img.height();
        for y in 0..h {
            for bx in (4..w).step_by(4) {
                let left = *img.get_pixel(bx - 2, y);
                let right = *img.get_pixel(bx, y);
                let blend = Rgba([
                    ((left[0] as u16 + right[0] as u16) / 2) as u8,
                    ((left[1] as u16 + right[1] as u16) / 2) as u8,
                    ((left[2] as u16 + right[2] as u16) / 2) as u8,
                    255,
                ]);
                img.put_pixel(bx - 1, y, blend);
            }
        }
        let state = detect(img);
        assert_eq!(state.grid.expect("should detect").pitch_x, 4.0);
    }

    #[test]
    fn test_override_grid_size() {
        let img = render_at_pitch(8, 4.0, 0.0, &palette());
        let config = GridDetectConfig {
            override_size: Some(6.0),
            override_phase: Some((1, 2)),
            ..Default::default()
        };
        let mut state = PipelineState::new(img);
        detect_grid(&mut state, &config).unwrap();
        assert_eq!(state.grid, Some(Grid::from_integer(6, (1, 2))));
    }

    #[test]
    fn test_override_applies_when_detection_skipped() {
        let config = GridDetectConfig {
            override_size: Some(6.0),
            override_phase: Some((1, 2)),
            skip: true,
            ..Default::default()
        };
        assert_eq!(override_grid(&config), Some(Grid::from_integer(6, (1, 2))));
    }

    #[test]
    fn test_cross_axis_harmonic_reconciliation() {
        // True pitch 3 on both axes, but ~90% of horizontal cell PAIRS share
        // a color, so the 6px harmonic scores within the tie factor on x and
        // the prefer-larger rule locks onto it (the telescope failure mode).
        // The y-axis stays uncorrelated and finds 3; reconciliation must
        // pull x back down to agree.
        let cells = 24u32;
        let pitch = 3u32;
        let size = cells * pitch;
        let mut img = RgbaImage::new(size, size);
        let pal = palette();
        let mut seed = 7u32;
        let mut cell_colors = vec![Rgba([0, 0, 0, 255]); (cells * cells) as usize];
        for cy in 0..cells as usize {
            for cx in 0..cells as usize {
                let base = pal[((cx / 2) * 17 + cy * 31 + (cx / 2) * cy * 7) % pal.len()];
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let broken = (seed % 100) >= 90;
                cell_colors[cy * cells as usize + cx] = if broken {
                    pal[(cx * 13 + cy * 5 + 3) % pal.len()]
                } else {
                    base
                };
            }
        }
        for y in 0..size {
            for x in 0..size {
                let idx = (y / pitch) as usize * cells as usize + (x / pitch) as usize;
                img.put_pixel(x, y, cell_colors[idx]);
            }
        }

        let state = detect(img);
        let grid = state
            .grid
            .or(state.diagnostics.grid_best_guess)
            .expect("some guess");
        assert!(
            (grid.pitch_x - 3.0).abs() < 0.1,
            "x must reconcile to the true pitch, got {}",
            grid.pitch_x
        );
        assert!((grid.pitch_y - 3.0).abs() < 0.1);
    }

    #[test]
    fn test_coarsen_multiplies_detected_pitch_keeps_phase() {
        let img = render_at_pitch(8, 4.0, 13.0, &palette());
        let config = GridDetectConfig {
            coarsen: 2,
            ..Default::default()
        };
        let mut state = PipelineState::new(img);
        detect_grid(&mut state, &config).unwrap();
        let grid = state.grid.expect("should detect");
        assert_eq!(grid.pitch_x, 8.0, "detected 4.0 coarsened by 2");
        // Phase preserved: 13 mod 4 = 1 on the fine grid, and the coarse
        // boundaries stay a subset of the fine ones.
        assert_eq!(grid.display_phase().0, (13.0f32 - 8.0).rem_euclid(8.0));
        // Diagnostics keep the raw detection.
        assert_eq!(state.diagnostics.grid_best_guess.unwrap().pitch_x, 4.0);
    }

    #[test]
    fn test_coarsen_applies_to_override_size_not_override_grid() {
        let sized = GridDetectConfig {
            override_size: Some(3.0),
            override_phase: Some((0, 0)),
            coarsen: 2,
            ..Default::default()
        };
        assert_eq!(override_grid(&sized).unwrap().pitch_x, 6.0);

        let programmatic = GridDetectConfig {
            override_grid: Some(Grid::from_integer(3, (0, 0))),
            coarsen: 2,
            ..Default::default()
        };
        assert_eq!(
            override_grid(&programmatic).unwrap().pitch_x,
            3.0,
            "programmatic grids are exact and never coarsened"
        );
    }

    #[test]
    fn test_low_confidence_declines_to_snap() {
        // Uniform noise has no grid; detection must not invent one.
        let mut img = RgbaImage::new(64, 64);
        let mut seed = 0x12345678u32;
        for p in img.pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *p = Rgba([
                (seed >> 8) as u8,
                (seed >> 16) as u8,
                (seed >> 24) as u8,
                255,
            ]);
        }
        let state = detect(img);
        assert!(
            state.grid.is_none(),
            "noise must stay unsnapped (confidence {:?})",
            state.diagnostics.grid_confidence
        );
        // But a best guess is still reported.
        assert!(state.diagnostics.grid_best_guess.is_some());
    }
}
