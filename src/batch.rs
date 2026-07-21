//! Batch processing: normalize multiple images in parallel.
//!
//! The library does no terminal I/O here — callers supply a progress sink
//! (the CLI wires indicatif, pixfix wires app events), and every file's
//! outcome is itemized in the result so front ends can report precisely.

use std::path::{Path, PathBuf};

use crate::error::{NormalizeError, Result};
use crate::image_util::io::{load_image, save_image_atomic, OutputFormat};
use crate::parallel::*;
use crate::paths::{derive_output_path, OutputNaming};
use crate::pipeline::{run_pipeline, PipelineConfig};
use crate::report::FileStatus;

/// Image extensions batch processing picks up (matched case-insensitively).
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp"];

/// Progress event delivered to the caller's sink (possibly from worker
/// threads, in arbitrary order).
#[derive(Debug, Clone)]
pub enum BatchEvent {
    Started {
        total: usize,
    },
    FileDone {
        index: usize,
        input: PathBuf,
        output: PathBuf,
    },
    FileSkipped {
        index: usize,
        input: PathBuf,
        reason: String,
    },
    FileFailed {
        index: usize,
        input: PathBuf,
        error: String,
    },
    Finished {
        succeeded: usize,
        failed: usize,
        skipped: usize,
    },
}

/// Batch behavior knobs.
#[derive(Debug, Clone)]
pub struct BatchOptions {
    pub overwrite: bool,
    /// Suffix appended to output stems (default "_normalized"; empty allowed).
    pub suffix: String,
    /// Recreate the inputs' relative directory structure under the output
    /// directory instead of flattening to file stems.
    pub preserve_dirs: bool,
    pub format: OutputFormat,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            overwrite: false,
            suffix: "_normalized".to_string(),
            preserve_dirs: false,
            format: OutputFormat::Png,
        }
    }
}

/// One file's outcome.
#[derive(Debug, Clone)]
pub struct BatchFileOutcome {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub status: FileStatus,
    pub error: Option<String>,
}

/// Result of a batch run. Outcomes preserve input order.
#[derive(Debug)]
pub struct BatchResult {
    pub files: Vec<BatchFileOutcome>,
}

impl BatchResult {
    pub fn succeeded(&self) -> usize {
        self.count(FileStatus::Ok)
    }
    pub fn failed(&self) -> usize {
        self.count(FileStatus::Failed)
    }
    pub fn skipped(&self) -> usize {
        self.count(FileStatus::Skipped)
    }
    fn count(&self, status: FileStatus) -> usize {
        self.files.iter().filter(|f| f.status == status).count()
    }
}

/// Resolved batch inputs plus the base directory relative paths are
/// computed against for `preserve_dirs`.
#[derive(Debug)]
pub struct ResolvedInputs {
    pub base: PathBuf,
    pub files: Vec<PathBuf>,
}

/// Resolve a glob pattern or directory path into a sorted list of image
/// files. Extensions match case-insensitively (`.PNG` works).
pub fn resolve_inputs(pattern: &str) -> Result<ResolvedInputs> {
    let path = Path::new(pattern);

    // Directory: every image file directly inside it.
    if path.is_dir() {
        let mut files = Vec::new();
        let entries = std::fs::read_dir(path).map_err(|source| NormalizeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| NormalizeError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let p = entry.path();
            if p.is_file() && has_image_extension(&p) {
                files.push(p);
            }
        }
        files.sort();
        return Ok(ResolvedInputs {
            base: path.to_path_buf(),
            files,
        });
    }

    // Otherwise treat as a glob pattern.
    let mut files: Vec<PathBuf> = glob::glob(pattern)
        .map_err(|e| NormalizeError::InvalidInput(format!("bad glob pattern: {}", e)))?
        .filter_map(|e| e.ok())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    Ok(ResolvedInputs {
        base: glob_base(pattern),
        files,
    })
}

fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            IMAGE_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// The non-glob directory prefix of a pattern ("sprites/**/*.png" ->
/// "sprites"), used as the base for relative output paths.
fn glob_base(pattern: &str) -> PathBuf {
    let mut base = PathBuf::new();
    for component in Path::new(pattern).iter() {
        let s = component.to_string_lossy();
        if s.contains(['*', '?', '[', '{']) {
            break;
        }
        base.push(component);
    }
    // The last non-glob component may be the filename itself; only keep
    // directories.
    if base.as_os_str().is_empty() {
        PathBuf::from(".")
    } else if base.is_dir() {
        base
    } else {
        base.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// Plan every output path up front and reject colliding ones — flattening
/// `a/x.png` and `b/x.png` into one directory used to race two rayon
/// workers onto the same file.
pub fn plan_batch_outputs(
    inputs: &ResolvedInputs,
    output_dir: &Path,
    opts: &BatchOptions,
) -> Result<Vec<PathBuf>> {
    let naming = OutputNaming {
        suffix: &opts.suffix,
        extension: opts.format.extension(),
    };
    let outputs: Vec<PathBuf> = inputs
        .files
        .iter()
        .map(|input| {
            if opts.preserve_dirs {
                let rel_dir = input
                    .parent()
                    .and_then(|p| p.strip_prefix(&inputs.base).ok())
                    .unwrap_or(Path::new(""));
                derive_output_path(input, Some(&output_dir.join(rel_dir)), &naming)
            } else {
                derive_output_path(input, Some(output_dir), &naming)
            }
        })
        .collect();

    let mut seen: std::collections::HashMap<String, &Path> = std::collections::HashMap::new();
    for (input, output) in inputs.files.iter().zip(&outputs) {
        let key = output.to_string_lossy().to_lowercase();
        if let Some(prev) = seen.insert(key, input) {
            return Err(NormalizeError::InvalidInput(format!(
                "output collision: {} and {} both map to {} — use --preserve-dirs or a \
                 different --suffix",
                prev.display(),
                input.display(),
                output.display()
            )));
        }
    }

    Ok(outputs)
}

/// Process multiple images in parallel with a shared pipeline config.
///
/// `progress` receives events from worker threads; outcomes come back in
/// input order regardless. One bad file never aborts the run.
pub fn run_batch<F>(
    inputs: &ResolvedInputs,
    output_dir: &Path,
    config: &PipelineConfig,
    opts: &BatchOptions,
    progress: F,
) -> Result<BatchResult>
where
    F: Fn(BatchEvent) + Sync,
{
    let outputs = plan_batch_outputs(inputs, output_dir, opts)?;

    // Create any per-output directories up front (cheap, avoids races).
    if opts.preserve_dirs {
        for out in &outputs {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|source| NormalizeError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
        }
    }

    progress(BatchEvent::Started {
        total: inputs.files.len(),
    });

    let files: Vec<BatchFileOutcome> = inputs
        .files
        .par_iter()
        .zip(outputs.par_iter())
        .enumerate()
        .map(|(index, (input, output))| {
            if output.exists() && !opts.overwrite {
                let reason = "output already exists (use --overwrite)".to_string();
                progress(BatchEvent::FileSkipped {
                    index,
                    input: input.clone(),
                    reason: reason.clone(),
                });
                return BatchFileOutcome {
                    input: input.clone(),
                    output: Some(output.clone()),
                    status: FileStatus::Skipped,
                    error: Some(reason),
                };
            }

            let result = (|| -> Result<()> {
                let image = load_image(input)?;
                let state = run_pipeline(image, config)?;
                save_image_atomic(&state.image, output, opts.format)
            })();

            match result {
                Ok(()) => {
                    progress(BatchEvent::FileDone {
                        index,
                        input: input.clone(),
                        output: output.clone(),
                    });
                    BatchFileOutcome {
                        input: input.clone(),
                        output: Some(output.clone()),
                        status: FileStatus::Ok,
                        error: None,
                    }
                }
                Err(e) => {
                    progress(BatchEvent::FileFailed {
                        index,
                        input: input.clone(),
                        error: e.to_string(),
                    });
                    BatchFileOutcome {
                        input: input.clone(),
                        output: None,
                        status: FileStatus::Failed,
                        error: Some(e.to_string()),
                    }
                }
            }
        })
        .collect();

    let result = BatchResult { files };
    progress(BatchEvent::Finished {
        succeeded: result.succeeded(),
        failed: result.failed(),
        skipped: result.skipped(),
    });

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(paths: &[&str]) -> ResolvedInputs {
        ResolvedInputs {
            base: PathBuf::from("in"),
            files: paths.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn test_collision_detected() {
        let ins = inputs(&["in/a/x.png", "in/b/x.png"]);
        let err = plan_batch_outputs(&ins, Path::new("out"), &BatchOptions::default());
        assert!(matches!(err, Err(NormalizeError::InvalidInput(_))));
    }

    #[test]
    fn test_preserve_dirs_resolves_collision() {
        let ins = inputs(&["in/a/x.png", "in/b/x.png"]);
        let opts = BatchOptions {
            preserve_dirs: true,
            ..Default::default()
        };
        let outs = plan_batch_outputs(&ins, Path::new("out"), &opts).unwrap();
        assert_eq!(outs[0], PathBuf::from("out/a/x_normalized.png"));
        assert_eq!(outs[1], PathBuf::from("out/b/x_normalized.png"));
    }

    #[test]
    fn test_custom_suffix_and_format() {
        let ins = inputs(&["in/cat.jpg"]);
        let opts = BatchOptions {
            suffix: String::new(),
            format: OutputFormat::Webp,
            ..Default::default()
        };
        let outs = plan_batch_outputs(&ins, Path::new("out"), &opts).unwrap();
        assert_eq!(outs[0], PathBuf::from("out/cat.webp"));
    }

    #[test]
    fn test_case_insensitive_extension() {
        assert!(has_image_extension(Path::new("x.PNG")));
        assert!(has_image_extension(Path::new("x.WebP")));
        assert!(!has_image_extension(Path::new("x.txt")));
    }
}
