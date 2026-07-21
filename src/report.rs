//! Human/JSON output routing and the machine-readable report types.
//!
//! Contract for agents: with `--json`, exactly one JSON document goes to
//! stdout; progress and logs go to stderr (NDJSON progress events in json
//! mode). Fields are always present — no `skip_serializing_if` — so the
//! schema is stable and nulls are explicit.

use serde::Serialize;

use crate::pipeline::{Grid, PipelineState, LOW_VOTE_SHARE};

/// Where human-facing chatter goes, and whether it goes at all.
enum Mode {
    Human { quiet: bool },
    Json,
}

/// Routes all CLI output. Every user-visible line the binary prints flows
/// through here so --quiet and --json actually mean what they say.
pub struct Reporter {
    mode: Mode,
}

impl Reporter {
    pub fn new(json: bool, quiet: bool) -> Self {
        Self {
            mode: if json {
                Mode::Json
            } else {
                Mode::Human { quiet }
            },
        }
    }

    pub fn is_json(&self) -> bool {
        matches!(self.mode, Mode::Json)
    }

    pub fn is_quiet(&self) -> bool {
        matches!(self.mode, Mode::Human { quiet: true })
    }

    /// Human-facing status line (stderr). Suppressed by --quiet and --json.
    pub fn info(&self, msg: impl std::fmt::Display) {
        if let Mode::Human { quiet: false } = self.mode {
            eprintln!("{}", msg);
        }
    }

    /// Error line (stderr). Never suppressed.
    pub fn error(&self, err: impl std::fmt::Display) {
        match self.mode {
            Mode::Json => {
                let doc = serde_json::json!({ "error": err.to_string() });
                eprintln!("{}", doc);
            }
            Mode::Human { .. } => eprintln!("Error: {}", err),
        }
    }

    /// Emit the single result document to stdout (json mode only).
    pub fn emit<T: Serialize>(&self, report: &T) {
        if self.is_json() {
            match serde_json::to_string_pretty(report) {
                Ok(s) => println!("{}", s),
                Err(e) => eprintln!("{}", serde_json::json!({ "error": e.to_string() })),
            }
        }
    }

    /// Emit an NDJSON progress event to stderr (json mode only).
    pub fn progress(&self, event: &ProgressEvent) {
        if self.is_json() {
            if let Ok(s) = serde_json::to_string(event) {
                eprintln!("{}", s);
            }
        }
    }
}

/// The detected (or overridden) grid, as reported.
#[derive(Debug, Serialize)]
pub struct GridReport {
    pub pitch_x: f32,
    pub pitch_y: f32,
    pub phase: [f32; 2],
    pub confidence: Option<f32>,
    pub source: GridSource,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GridSource {
    Detected,
    Override,
}

impl GridReport {
    pub fn from_grid(grid: &Grid, confidence: Option<f32>, overridden: bool) -> Self {
        let (px, py) = grid.display_phase();
        Self {
            pitch_x: grid.pitch_x,
            pitch_y: grid.pitch_y,
            phase: [px, py],
            confidence,
            source: if overridden {
                GridSource::Override
            } else {
                GridSource::Detected
            },
        }
    }
}

/// Result document for `process` (and the base of `sheet`).
#[derive(Debug, Serialize)]
pub struct ProcessReport {
    pub input: String,
    pub output: String,
    pub grid: Option<GridReport>,
    /// Best guess when detection declined to snap (grid is null then).
    pub grid_best_guess: Option<GridReport>,
    pub logical_size: Option<[u32; 2]>,
    pub output_size: [u32; 2],
    /// Frame count: 1 for still images, the animation's frame count for
    /// animated GIF inputs.
    pub frames: u32,
    pub palette: Option<String>,
    pub colors_before: Option<u32>,
    pub colors_after: Option<u32>,
    pub aa_pixels_changed: Option<u64>,
    pub aa_passes: u32,
    pub bg_removed: bool,
    pub bg_color: Option<String>,
    pub bg_pixels_removed: Option<u64>,
    pub dither_pairs: Vec<DitherPairReport>,
    pub low_confidence_blocks: u32,
    pub total_blocks: u32,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct DitherPairReport {
    pub color_a: String,
    pub color_b: String,
    pub alternating_blocks: u32,
}

impl ProcessReport {
    /// Assemble the report from pipeline state.
    pub fn from_state(
        state: &PipelineState,
        input: String,
        output: String,
        palette: Option<String>,
        overridden_grid: bool,
        duration_ms: u64,
    ) -> Self {
        let d = &state.diagnostics;
        let mut warnings = Vec::new();

        let grid = state
            .grid
            .map(|g| GridReport::from_grid(&g, d.grid_confidence, overridden_grid));
        let grid_best_guess = if state.grid.is_none() {
            d.grid_best_guess.map(|g| {
                warnings.push(
                    "grid detection confidence below floor; image was not snapped (pass --grid-size to force)"
                        .to_string(),
                );
                GridReport::from_grid(&g, d.grid_confidence, false)
            })
        } else {
            None
        };

        let logical_size = state.grid.map(|g| {
            let (w, h) = g.logical_size(state.original_width, state.original_height);
            [w, h]
        });

        let (low, total) = d
            .block_vote_shares
            .as_ref()
            .map(|m| {
                (
                    m.low_confidence_blocks().len() as u32,
                    m.shares.len() as u32,
                )
            })
            .unwrap_or((0, 0));
        if total > 0 && low > 0 {
            warnings.push(format!(
                "{} of {} blocks had contested votes (winner share < {:.0}%)",
                low,
                total,
                LOW_VOTE_SHARE * 100.0
            ));
        }

        Self {
            input,
            output,
            grid,
            grid_best_guess,
            logical_size,
            output_size: [state.image.width(), state.image.height()],
            frames: 1,
            palette,
            colors_before: d.unique_colors_before,
            colors_after: d.unique_colors_after,
            aa_pixels_changed: d.aa_pixels_changed,
            aa_passes: d.aa_passes_run,
            bg_removed: d.bg_pixels_removed.is_some(),
            bg_color: d.detected_bg.map(hex),
            bg_pixels_removed: d.bg_pixels_removed,
            dither_pairs: d
                .dither_pairs
                .iter()
                .map(|&(a, b, n)| DitherPairReport {
                    color_a: hex(a),
                    color_b: hex(b),
                    alternating_blocks: n,
                })
                .collect(),
            low_confidence_blocks: low,
            total_blocks: total,
            warnings,
            duration_ms,
        }
    }
}

/// Result document for `sheet`.
#[derive(Debug, Serialize)]
pub struct SheetReport {
    #[serde(flatten)]
    pub process: ProcessReport,
    pub sprites: u32,
    pub tile_size: [u32; 2],
    pub sprites_dir: Option<String>,
}

/// Result document for `batch`.
#[derive(Debug, Serialize)]
pub struct BatchReport {
    pub summary: BatchSummaryReport,
    pub files: Vec<BatchFileReport>,
}

#[derive(Debug, Serialize)]
pub struct BatchSummaryReport {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
}

#[derive(Debug, Serialize)]
pub struct BatchFileReport {
    pub input: String,
    pub output: Option<String>,
    pub status: FileStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Ok,
    Failed,
    Skipped,
}

/// Result document for `analyze` — inspection without writes.
#[derive(Debug, Serialize)]
pub struct AnalyzeReport {
    pub input: String,
    pub size: [u32; 2],
    /// Frame count: 1 for still images, the animation's frame count for
    /// animated GIF inputs (which are analyzed on their first frame).
    pub frames: u32,
    pub grid: Option<GridReport>,
    pub grid_best_guess: Option<GridReport>,
    pub logical_size: Option<[u32; 2]>,
    pub unique_colors: u32,
    pub detected_bg: Option<String>,
    pub bg_border_coverage: Option<f32>,
    pub sheet_sprites: Option<u32>,
    /// Contested-block rates when snapping at 1x/2x/4x of the detected
    /// pitch. The detected pitch is the RENDER quantum; a low rate at a
    /// multiple means the content also reads cleanly at that coarser
    /// artistic resolution.
    pub coarsen_candidates: Vec<CoarsenCandidate>,
    /// Largest factor whose contested rate stays within 15 percentage
    /// points of the 1x baseline (and below 50% absolute). Null when only
    /// 1x qualifies — the render quantum IS the art. The choice between
    /// qualifying factors is taste; the rates are all published above.
    pub suggested_coarsen: Option<u32>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct CoarsenCandidate {
    pub factor: u32,
    pub pitch_x: f32,
    pub logical_size: [u32; 2],
    pub contested_rate: f32,
}

/// NDJSON per-file progress on stderr (json mode).
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProgressEvent {
    BatchStarted {
        total: usize,
    },
    FileDone {
        index: usize,
        total: usize,
        input: String,
        output: Option<String>,
        status: FileStatus,
        error: Option<String>,
    },
}

/// "#RRGGBB" for report fields.
pub fn hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}
