use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use tracing::info;

use pixfix::cli::{Cli, Commands, PaletteAction, PipelineFlags, ProcessArgs};
use pixfix::color::palettes;
use pixfix::config::{load_config, ConfigFile, ConfigSource};
use pixfix::error::{exit, exit_code, NormalizeError, Result};
use pixfix::image_util::io::{
    load_image, read_stdin_bytes, save_bytes_atomic, save_image_atomic, write_bytes_stdout,
    write_image_stdout, OutputFormat,
};
use pixfix::paths::check_writable;
use pixfix::pipeline::{resolve_pipeline_config, run_pipeline, PipelineConfig, PipelineState};
use pixfix::report::{
    hex, AnalyzeReport, BatchFileReport, BatchReport, BatchSummaryReport, CoarsenCandidate,
    FileStatus, GridReport, ProcessReport, Reporter, SheetReport,
};

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Set up tracing based on verbosity
    let level = if cli.quiet {
        "error"
    } else {
        match cli.verbose {
            0 => "warn",
            1 => "info",
            2 => "debug",
            _ => "trace",
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level)),
        )
        .with_writer(std::io::stderr)
        .init();

    let reporter = Reporter::new(cli.json, cli.quiet);
    match dispatch(cli, &reporter) {
        Ok(code) => code,
        Err(e) => {
            reporter.error(&e);
            ExitCode::from(exit_code(&e))
        }
    }
}

fn dispatch(cli: Cli, reporter: &Reporter) -> Result<ExitCode> {
    // Load config file
    let (config_file, config_source) = load_config(cli.config.as_deref(), cli.no_config)?;
    match &config_source {
        ConfigSource::Explicit(p) => info!(path = %p.display(), "Using config file"),
        ConfigSource::Discovered(p) => info!(path = %p.display(), "Using discovered config file"),
        ConfigSource::None => {}
    }

    match cli.command {
        Commands::Process(args) => run_process(args, &config_file, reporter),
        Commands::Analyze(args) => run_analyze(args, &config_file, reporter),
        Commands::Batch(args) => run_batch_command(args, &config_file, reporter),
        Commands::Sheet(args) => run_sheet_command(args, &config_file, reporter),
        Commands::Palette(args) => match args.action {
            PaletteAction::List => run_palette_list(reporter),
            PaletteAction::Extract(extract_args) => run_palette_extract(extract_args, reporter),
            #[cfg(feature = "lospec")]
            PaletteAction::Fetch(fetch_args) => run_palette_fetch(fetch_args, reporter),
        },
        #[cfg(feature = "tui")]
        Commands::Tui(args) => {
            let (config, _, _) = build_config(&args.pipeline, &config_file)?;
            pixfix::tui::run_tui(args.input, config)
                .map_err(|e| NormalizeError::InvalidInput(format!("TUI error: {}", e)))?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Assemble the pipeline config (CLI over config file over defaults).
/// Also returns the palette label for reporting and whether the grid came
/// from a manual override.
fn build_config(
    flags: &PipelineFlags,
    config_file: &ConfigFile,
) -> Result<(PipelineConfig, Option<String>, bool)> {
    let cli_options = flags.to_options()?;
    let file_options = config_file.to_options()?;
    let palette_label = cli_options
        .palette
        .as_ref()
        .or(file_options.palette.as_ref())
        .map(|p| p.label());
    let grid_overridden = cli_options.grid_size.or(file_options.grid_size).is_some();
    let config = resolve_pipeline_config(cli_options, file_options)?;
    Ok((config, palette_label, grid_overridden))
}

/// Shared human-facing pipeline result lines.
fn report_pipeline_human(reporter: &Reporter, report: &ProcessReport) {
    if let Some(ref grid) = report.grid {
        let pitch = |p: f32| {
            if p.fract() == 0.0 {
                format!("{}", p as u32)
            } else {
                format!("{:.3}", p)
            }
        };
        let confidence = grid
            .confidence
            .map(|c| format!("{:.0}%", c * 100.0))
            .unwrap_or_else(|| "N/A".to_string());
        let logical = report
            .logical_size
            .map(|[w, h]| format!("{}x{}", w, h))
            .unwrap_or_else(|| "?".to_string());
        reporter.info(format_args!(
            "Grid: {}x{} pixels, phase: ({}, {}), confidence: {}, logical: {}",
            pitch(grid.pitch_x),
            pitch(grid.pitch_y),
            pitch(grid.phase[0]),
            pitch(grid.phase[1]),
            confidence,
            logical
        ));
    } else if let Some(ref guess) = report.grid_best_guess {
        reporter.info(format_args!(
            "Grid detection low confidence (best guess: {:.3}px, {:.0}%) — pass --grid-size to force",
            guess.pitch_x,
            guess.confidence.unwrap_or(0.0) * 100.0
        ));
    }

    for w in &report.warnings {
        if !w.starts_with("grid detection confidence") {
            reporter.info(w);
        }
    }
    reporter.info(format_args!(
        "Output: {}x{}",
        report.output_size[0], report.output_size[1]
    ));
}

fn resolved_overwrite(explicit: Option<bool>, config_file: &ConfigFile) -> bool {
    explicit.or(config_file.output.overwrite).unwrap_or(false)
}

fn run_process(
    args: ProcessArgs,
    config_file: &ConfigFile,
    reporter: &Reporter,
) -> Result<ExitCode> {
    let stdin_input = args.input.as_os_str() == "-";
    let stdout_output = args
        .output
        .as_ref()
        .map(|o| o.as_os_str() == "-")
        .unwrap_or(false);
    if stdout_output && reporter.is_json() {
        return Err(NormalizeError::InvalidInput(
            "--json needs stdout for the report; it cannot be combined with '-' output".to_string(),
        ));
    }
    if stdin_input && args.output.is_none() {
        return Err(NormalizeError::InvalidInput(
            "stdin input needs an explicit output path (or '-')".to_string(),
        ));
    }

    let overwrite = resolved_overwrite(args.overwrite_opt(), config_file);

    // Build the config before touching the image so flag/config errors
    // surface immediately.
    let (mut config, palette_label, grid_overridden) = build_config(&args.pipeline, config_file)?;
    config.output_width = args.target_width;
    config.output_height = args.target_height;

    // Animation probe: raw bytes are only read for stdin (needed anyway)
    // and .gif paths; every other input keeps the plain load path. A GIF
    // with more than one frame takes the animated pipeline.
    let raw_bytes: Option<Vec<u8>> = if stdin_input {
        Some(read_stdin_bytes()?)
    } else if has_gif_extension(&args.input) {
        Some(
            std::fs::read(&args.input).map_err(|source| NormalizeError::Io {
                path: args.input.clone(),
                source,
            })?,
        )
    } else {
        None
    };
    let input_label: std::path::PathBuf = if stdin_input {
        "<stdin>".into()
    } else {
        args.input.clone()
    };
    if let Some(bytes) = raw_bytes.as_deref() {
        if pixfix::anim::is_gif(bytes) {
            let anim = pixfix::anim::decode_gif(bytes).map_err(|e| match e {
                NormalizeError::ImageLoad { source, .. } => NormalizeError::ImageLoad {
                    path: input_label.clone(),
                    source,
                },
                other => other,
            })?;
            if anim.frames.len() > 1 {
                return run_process_animated(
                    &args,
                    anim,
                    &config,
                    palette_label,
                    grid_overridden,
                    overwrite,
                    stdout_output,
                    reporter,
                );
            }
        }
    }

    let output_path = args.output_path();
    if !stdout_output {
        check_writable(&output_path, overwrite)?;
    }

    info!(path = %args.input.display(), "Loading image");
    let image = match raw_bytes {
        Some(bytes) => image::load_from_memory(&bytes)
            .map_err(|source| NormalizeError::ImageLoad {
                path: input_label,
                source,
            })?
            .to_rgba8(),
        None => load_image(&args.input)?,
    };
    reporter.info(format_args!(
        "Loaded {}x{} image: {}",
        image.width(),
        image.height(),
        args.input.display()
    ));

    let overlay_source = args.debug_overlay.as_ref().map(|_| image.clone());

    let started = Instant::now();
    let state = run_pipeline(image, &config)?;
    let duration_ms = started.elapsed().as_millis() as u64;

    if let (Some(path), Some(source)) = (&args.debug_overlay, overlay_source) {
        match (&state.grid, &state.diagnostics.block_vote_shares) {
            (Some(grid), Some(shares)) => {
                check_writable(path, overwrite)?;
                let overlay = pixfix::pipeline::render_share_overlay(&source, grid, shares);
                save_image_atomic(&overlay, path, OutputFormat::Png)?;
                reporter.info(format_args!("Debug overlay: {}", path.display()));
            }
            _ => reporter.info("Debug overlay skipped: no grid was applied"),
        }
    }

    if stdout_output {
        write_image_stdout(&state.image, args.output_format)?;
    } else {
        save_image_atomic(&state.image, &output_path, args.output_format)?;
    }

    let report = ProcessReport::from_state(
        &state,
        args.input.display().to_string(),
        output_path.display().to_string(),
        palette_label,
        grid_overridden,
        duration_ms,
    );
    report_pipeline_human(reporter, &report);
    reporter.info(format_args!("Saved: {}", output_path.display()));
    reporter.emit(&report);

    Ok(ExitCode::SUCCESS)
}

fn has_gif_extension(path: &std::path::Path) -> bool {
    path.extension()
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// The animated `process` path: one grid, one background color, and one
/// palette shared across all frames; per-frame timing preserved; output is
/// always an animated GIF.
#[allow(clippy::too_many_arguments)]
fn run_process_animated(
    args: &ProcessArgs,
    anim: pixfix::anim::AnimatedImage,
    config: &PipelineConfig,
    palette_label: Option<String>,
    grid_overridden: bool,
    overwrite: bool,
    stdout_output: bool,
    reporter: &Reporter,
) -> Result<ExitCode> {
    // Animated output is always a GIF: the png default is upgraded, an
    // explicit gif is honored, anything else is an error.
    match args.output_format {
        OutputFormat::Png | OutputFormat::Gif => {}
        other => {
            return Err(NormalizeError::InvalidInput(format!(
                "input is an animated GIF, so the output is always an animated GIF; \
                 --output-format {} is not supported here (drop the flag or pass gif)",
                other.extension()
            )));
        }
    }

    let output_path = match args.output {
        Some(ref out) => out.clone(),
        None => pixfix::paths::derive_output_path(
            &args.input,
            None,
            &pixfix::paths::OutputNaming {
                suffix: "_normalized",
                extension: "gif",
            },
        ),
    };
    if !stdout_output {
        check_writable(&output_path, overwrite)?;
    }

    let frame_count = anim.frames.len() as u32;
    reporter.info(format_args!(
        "Loaded {}x{} animated GIF ({} frames): {}",
        anim.frames[0].width(),
        anim.frames[0].height(),
        frame_count,
        args.input.display()
    ));

    let overlay_source = args.debug_overlay.as_ref().map(|_| anim.frames[0].clone());

    let started = Instant::now();
    let state = pixfix::anim::run_pipeline_animated(anim, config)?;
    let duration_ms = started.elapsed().as_millis() as u64;

    // Debug overlay renders from the first frame.
    if let (Some(path), Some(source)) = (&args.debug_overlay, overlay_source) {
        match (&state.grid, &state.diagnostics.block_vote_shares) {
            (Some(grid), Some(shares)) => {
                check_writable(path, overwrite)?;
                let overlay = pixfix::pipeline::render_share_overlay(&source, grid, shares);
                save_image_atomic(&overlay, path, OutputFormat::Png)?;
                reporter.info(format_args!("Debug overlay: {}", path.display()));
            }
            _ => reporter.info("Debug overlay skipped: no grid was applied"),
        }
    }

    let bytes = pixfix::anim::encode_gif(&state.frames, &state.delays)?;
    if stdout_output {
        write_bytes_stdout(&bytes)?;
    } else {
        save_bytes_atomic(&bytes, &output_path)?;
    }

    // Reuse the still-image report from a first-frame view of the result;
    // only the frame count is animation-specific.
    let first_frame = state.frames.first().expect("animated state has frames");
    let report_state = PipelineState {
        image: first_frame.clone(),
        original_width: state.original_width,
        original_height: state.original_height,
        grid: state.grid,
        bg_mask: None,
        dither_pairs: Vec::new(),
        diagnostics: state.diagnostics.clone(),
    };
    let mut report = ProcessReport::from_state(
        &report_state,
        args.input.display().to_string(),
        output_path.display().to_string(),
        palette_label,
        grid_overridden,
        duration_ms,
    );
    report.frames = frame_count;
    report_pipeline_human(reporter, &report);
    reporter.info(format_args!("Saved: {}", output_path.display()));
    reporter.emit(&report);

    Ok(ExitCode::SUCCESS)
}

fn run_analyze(
    args: pixfix::cli::AnalyzeArgs,
    config_file: &ConfigFile,
    reporter: &Reporter,
) -> Result<ExitCode> {
    use pixfix::image_util::histogram::ColorHistogram;
    use pixfix::pipeline::{background, grid_detect, PipelineState};

    let (config, _, grid_overridden) = build_config(&args.pipeline, config_file)?;

    // Animated GIFs are analyzed on their first frame; the frame count is
    // reported alongside.
    let mut frames = 1u32;
    let image = if has_gif_extension(&args.input) {
        let bytes = std::fs::read(&args.input).map_err(|source| NormalizeError::Io {
            path: args.input.clone(),
            source,
        })?;
        if pixfix::anim::is_gif(&bytes) {
            let anim = pixfix::anim::decode_gif(&bytes).map_err(|e| match e {
                NormalizeError::ImageLoad { source, .. } => NormalizeError::ImageLoad {
                    path: args.input.clone(),
                    source,
                },
                other => other,
            })?;
            frames = anim.frames.len() as u32;
            anim.frames
                .into_iter()
                .next()
                .expect("decoder rejects empty GIFs")
        } else {
            load_image(&args.input)?
        }
    } else {
        load_image(&args.input)?
    };
    let (w, h) = (image.width(), image.height());

    // Grid detection on a scratch state — nothing is written anywhere.
    let mut state = PipelineState::new(image);
    if !config.grid.skip {
        grid_detect::detect_grid(&mut state, &config.grid)?;
    } else if let Some(grid) = grid_detect::override_grid(&config.grid) {
        grid.validate(w, h)?;
        state.grid = Some(grid);
    }

    // Background detection always runs for analyze (it's inspection).
    let bg = background::resolve_background(&state.image, &config.background);
    let unique_colors = ColorHistogram::from_image(&state.image).unique_colors() as u32;

    let sheet_sprites = if args.sheet {
        let auto_config = pixfix::spritesheet::AutoSplitConfig {
            bg_color: config.background.bg_color,
            tolerance: config.background.color_tolerance,
            ..Default::default()
        };
        pixfix::spritesheet::auto_split_sheet(&state.image, &auto_config)
            .ok()
            .map(|(tiles, _, _)| tiles.len() as u32)
    } else {
        None
    };

    // Artistic-resolution probe: the detected pitch is the render quantum;
    // snap at 1x/2x/4x and compare contested-block rates. A coarser factor
    // whose rate stays near the baseline reads cleanly as the art's true
    // resolution.
    let mut coarsen_candidates = Vec::new();
    let mut suggested_coarsen = None;
    if let Some(base_grid) = state.grid {
        use pixfix::pipeline::{downscale, DownscaleConfig, Grid};
        let mut baseline_rate = None;
        for factor in [1u32, 2, 4] {
            let f = factor as f32;
            let grid = Grid::new(
                base_grid.pitch_x * f,
                base_grid.pitch_y * f,
                base_grid.phase_x,
                base_grid.phase_y,
            );
            if grid.validate(w, h).is_err() {
                break;
            }
            let mut probe = pixfix::pipeline::PipelineState::new(state.image.clone());
            probe.grid = Some(grid);
            if downscale::majority_vote_downscale(&mut probe, &DownscaleConfig::default()).is_err()
            {
                break;
            }
            let rate = probe
                .diagnostics
                .block_vote_shares
                .as_ref()
                .map(|m| m.low_confidence_blocks().len() as f32 / m.shares.len().max(1) as f32)
                .unwrap_or(0.0);
            let (lw, lh) = grid.logical_size(w, h);
            coarsen_candidates.push(CoarsenCandidate {
                factor,
                pitch_x: grid.pitch_x,
                logical_size: [lw, lh],
                contested_rate: rate,
            });
            let base = *baseline_rate.get_or_insert(rate);
            if factor > 1 && rate - base <= 0.15 && rate <= 0.5 {
                suggested_coarsen = Some(factor);
            }
        }
    }

    let d = &state.diagnostics;
    let mut warnings = Vec::new();
    let grid = state
        .grid
        .map(|g| GridReport::from_grid(&g, d.grid_confidence, grid_overridden));
    let grid_best_guess = if state.grid.is_none() {
        d.grid_best_guess.map(|g| {
            warnings.push(
                "grid detection confidence below floor (pass --grid-size to force)".to_string(),
            );
            GridReport::from_grid(&g, d.grid_confidence, false)
        })
    } else {
        None
    };

    let report = AnalyzeReport {
        input: args.input.display().to_string(),
        size: [w, h],
        frames,
        logical_size: state.grid.map(|g| {
            let (lw, lh) = g.logical_size(w, h);
            [lw, lh]
        }),
        grid,
        grid_best_guess,
        unique_colors,
        detected_bg: bg.map(|b| hex([b.color[0], b.color[1], b.color[2]])),
        bg_border_coverage: bg.map(|b| b.coverage),
        sheet_sprites,
        coarsen_candidates,
        suggested_coarsen,
        warnings,
    };

    // Human output
    reporter.info(format_args!(
        "Image: {}x{} ({})",
        w,
        h,
        args.input.display()
    ));
    if report.frames > 1 {
        reporter.info(format_args!(
            "Frames: {} (animated GIF; first frame analyzed)",
            report.frames
        ));
    }
    if let Some(ref g) = report.grid {
        reporter.info(format_args!(
            "Grid: {:.3}x{:.3} px, phase ({:.1}, {:.1}), confidence {:.0}%",
            g.pitch_x,
            g.pitch_y,
            g.phase[0],
            g.phase[1],
            g.confidence.unwrap_or(0.0) * 100.0
        ));
        if let Some([lw, lh]) = report.logical_size {
            reporter.info(format_args!("Logical size: {}x{}", lw, lh));
        }
    } else if let Some(ref g) = report.grid_best_guess {
        reporter.info(format_args!(
            "Grid: none accepted (best guess {:.3}px at {:.0}% confidence)",
            g.pitch_x,
            g.confidence.unwrap_or(0.0) * 100.0
        ));
    } else {
        reporter.info("Grid: none detected");
    }
    reporter.info(format_args!("Unique colors: {}", report.unique_colors));
    match (&report.detected_bg, report.bg_border_coverage) {
        (Some(bg), Some(cov)) => reporter.info(format_args!(
            "Background: {} ({:.0}% of border)",
            bg,
            cov * 100.0
        )),
        _ => reporter.info("Background: none detected"),
    }
    if let Some(n) = report.sheet_sprites {
        reporter.info(format_args!("Sheet auto-split: {} sprites", n));
    }
    if let Some(f) = report.suggested_coarsen {
        let rates: Vec<String> = report
            .coarsen_candidates
            .iter()
            .map(|c| format!("{}x: {:.0}%", c.factor, c.contested_rate * 100.0))
            .collect();
        reporter.info(format_args!(
            "Detected pitch is the render quantum; content also reads cleanly coarser (contested blocks at {}). Consider --coarsen {}",
            rates.join(", "),
            f
        ));
    }

    reporter.emit(&report);
    Ok(ExitCode::SUCCESS)
}

fn run_batch_command(
    args: pixfix::cli::BatchArgs,
    config_file: &ConfigFile,
    reporter: &Reporter,
) -> Result<ExitCode> {
    use pixfix::batch::{BatchEvent, BatchOptions};
    use pixfix::report::ProgressEvent;

    let (config, _, _) = build_config(&args.pipeline, config_file)?;

    // Resolve input files via glob
    let inputs = pixfix::batch::resolve_inputs(&args.input)?;
    let total = inputs.files.len();
    if total == 0 {
        return Err(NormalizeError::InvalidInput(format!(
            "no input files matched pattern: {}",
            args.input
        )));
    }

    reporter.info(format_args!("Found {} input files", total));

    std::fs::create_dir_all(&args.output).map_err(|source| NormalizeError::Io {
        path: args.output.clone(),
        source,
    })?;

    let opts = BatchOptions {
        overwrite: resolved_overwrite(args.overwrite_opt(), config_file),
        suffix: args
            .suffix
            .clone()
            .unwrap_or_else(|| "_normalized".to_string()),
        preserve_dirs: args.preserve_dirs,
        format: args.output_format,
    };

    // Progress: indicatif bar for humans (hidden when quiet/json), NDJSON
    // events for agents.
    let bar = if reporter.is_json() || reporter.is_quiet() {
        indicatif::ProgressBar::hidden()
    } else {
        let bar = indicatif::ProgressBar::new(total as u64);
        if let Ok(style) = indicatif::ProgressStyle::default_bar()
            .template("[{elapsed_precise}] {bar:40.cyan/blue} {pos}/{len} {msg}")
        {
            bar.set_style(style.progress_chars("##-"));
        }
        bar
    };

    let progress = |event: BatchEvent| match &event {
        BatchEvent::Started { .. } => {
            reporter.progress(&ProgressEvent::BatchStarted { total });
        }
        BatchEvent::FileDone {
            index,
            input,
            output,
        } => {
            bar.inc(1);
            bar.set_message(
                input
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            );
            reporter.progress(&ProgressEvent::FileDone {
                index: *index,
                total,
                input: input.display().to_string(),
                output: Some(output.display().to_string()),
                status: FileStatus::Ok,
                error: None,
            });
        }
        BatchEvent::FileSkipped {
            index,
            input,
            reason,
        } => {
            bar.inc(1);
            reporter.progress(&ProgressEvent::FileDone {
                index: *index,
                total,
                input: input.display().to_string(),
                output: None,
                status: FileStatus::Skipped,
                error: Some(reason.clone()),
            });
        }
        BatchEvent::FileFailed {
            index,
            input,
            error,
        } => {
            bar.inc(1);
            reporter.progress(&ProgressEvent::FileDone {
                index: *index,
                total,
                input: input.display().to_string(),
                output: None,
                status: FileStatus::Failed,
                error: Some(error.clone()),
            });
        }
        BatchEvent::Finished { .. } => bar.finish_and_clear(),
    };

    let result = pixfix::batch::run_batch(&inputs, &args.output, &config, &opts, progress)?;

    reporter.info(format_args!(
        "Batch complete: {} succeeded, {} failed, {} skipped",
        result.succeeded(),
        result.failed(),
        result.skipped()
    ));
    for outcome in &result.files {
        if outcome.status == FileStatus::Failed {
            reporter.info(format_args!(
                "  FAILED {}: {}",
                outcome.input.display(),
                outcome.error.as_deref().unwrap_or("unknown error")
            ));
        }
    }

    let report = BatchReport {
        summary: BatchSummaryReport {
            total,
            succeeded: result.succeeded(),
            failed: result.failed(),
            skipped: result.skipped(),
        },
        files: result
            .files
            .iter()
            .map(|o| BatchFileReport {
                input: o.input.display().to_string(),
                output: o.output.as_ref().map(|p| p.display().to_string()),
                status: o.status,
                error: o.error.clone(),
            })
            .collect(),
    };
    reporter.emit(&report);

    if result.failed() > 0 {
        return Ok(ExitCode::from(exit::PARTIAL_FAILURE));
    }
    Ok(ExitCode::SUCCESS)
}

fn run_sheet_command(
    args: pixfix::cli::SheetArgs,
    config_file: &ConfigFile,
    reporter: &Reporter,
) -> Result<ExitCode> {
    let output_path = args.output_path();

    let overwrite = resolved_overwrite(args.overwrite_opt(), config_file);
    check_writable(&output_path, overwrite)?;

    // Config assembly first so flag/config errors surface before image I/O.
    let file_options = config_file.to_options()?;
    let (built, palette_label, grid_overridden) = build_config(&args.pipeline, config_file)?;
    let pipeline_config = if args.no_normalize { None } else { Some(built) };

    info!(path = %args.input.display(), "Loading sprite sheet");
    let image = load_image(&args.input)?;
    reporter.info(format_args!(
        "Loaded {}x{} sprite sheet: {}",
        image.width(),
        image.height(),
        args.input.display()
    ));

    let started = Instant::now();
    let (sheet, tiles, tile_w, tile_h) = match (args.tile_width, args.tile_height) {
        (Some(tw), Some(th)) => {
            let config = pipeline_config.ok_or_else(|| {
                NormalizeError::InvalidInput(
                    "--no-normalize is not supported in fixed-grid mode".to_string(),
                )
            })?;
            pixfix::spritesheet::process_sheet(&image, tw, th, args.spacing, args.margin, &config)?
        }
        (None, None) => {
            use pixfix::spritesheet::{process_sheet_auto, AutoSplitConfig};

            let bg_color = args.pipeline.bg_color.or(file_options.bg_color);
            let tolerance = args
                .pipeline
                .bg_tolerance
                .or(file_options.bg_color_tolerance)
                .unwrap_or(0.05);

            let auto_config = AutoSplitConfig {
                bg_color,
                tolerance,
                separator_threshold: args
                    .separator_threshold
                    .or(config_file.sheet.separator_threshold)
                    .unwrap_or(0.90),
                min_sprite_size: args
                    .min_sprite_size
                    .or(config_file.sheet.min_sprite_size)
                    .unwrap_or(8),
                pad: args.pad.or(config_file.sheet.pad).unwrap_or(0),
            };

            process_sheet_auto(&image, &auto_config, pipeline_config.as_ref())?
        }
        _ => {
            return Err(NormalizeError::InvalidInput(
                "either both --tile-width and --tile-height must be specified (fixed grid \
                 mode), or neither (auto-split mode)"
                    .to_string(),
            ));
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    reporter.info(format_args!(
        "Output: {}x{} ({} sprites, {}x{} each)",
        sheet.width(),
        sheet.height(),
        tiles.len(),
        tile_w,
        tile_h
    ));

    save_image_atomic(&sheet, &output_path, OutputFormat::Png)?;
    reporter.info(format_args!("Saved: {}", output_path.display()));

    // Optionally save individual sprite files (same overwrite policy as
    // every other output).
    let mut sprites_dir = None;
    if let Some(ref dir) = args.output_dir {
        std::fs::create_dir_all(dir).map_err(|source| NormalizeError::Io {
            path: dir.clone(),
            source,
        })?;
        for tile in &tiles {
            let filename = format!("sprite_{:02}_{:02}.png", tile.row, tile.col);
            let path = dir.join(&filename);
            check_writable(&path, overwrite)?;
            save_image_atomic(&tile.image, &path, OutputFormat::Png)?;
        }
        reporter.info(format_args!(
            "Saved {} individual sprites to {}",
            tiles.len(),
            dir.display()
        ));
        sprites_dir = Some(dir.display().to_string());
    }

    let report = SheetReport {
        process: ProcessReport {
            input: args.input.display().to_string(),
            output: output_path.display().to_string(),
            grid: None,
            grid_best_guess: None,
            logical_size: None,
            output_size: [sheet.width(), sheet.height()],
            frames: 1,
            palette: palette_label,
            colors_before: None,
            colors_after: None,
            aa_pixels_changed: None,
            aa_passes: 0,
            bg_removed: false,
            bg_color: None,
            bg_pixels_removed: None,
            dither_pairs: Vec::new(),
            low_confidence_blocks: 0,
            total_blocks: 0,
            warnings: if grid_overridden {
                Vec::new()
            } else {
                vec!["per-tile pipeline details are not aggregated for sheets".to_string()]
            },
            duration_ms,
        },
        sprites: tiles.len() as u32,
        tile_size: [tile_w, tile_h],
        sprites_dir,
    };
    reporter.emit(&report);

    Ok(ExitCode::SUCCESS)
}

fn run_palette_list(reporter: &Reporter) -> Result<ExitCode> {
    reporter.info("Built-in palettes:\n");
    if reporter.is_json() {
        let doc: Vec<serde_json::Value> = palettes::ALL_PALETTES
            .iter()
            .map(|p| {
                serde_json::json!({
                    "slug": p.slug,
                    "name": p.name,
                    "colors": p.colors.len(),
                })
            })
            .collect();
        reporter.emit(&doc);
    } else {
        for pal in palettes::ALL_PALETTES {
            println!(
                "  {:<16} {:>3} colors  (--palette {})",
                pal.name,
                pal.colors.len(),
                pal.slug
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(feature = "lospec")]
fn run_palette_fetch(args: pixfix::cli::PaletteFetchArgs, reporter: &Reporter) -> Result<ExitCode> {
    use pixfix::color::lospec;

    reporter.info(format_args!(
        "Fetching palette '{}' from Lospec...",
        args.slug
    ));
    let pal = lospec::fetch_lospec_palette(&args.slug, args.refresh)?;

    reporter.info(format_args!("{} ({} colors)", pal.name, pal.colors.len()));
    if reporter.is_json() {
        let doc = serde_json::json!({
            "name": pal.name,
            "slug": pal.slug,
            "colors": pal.colors.iter().map(|c| hex(*c)).collect::<Vec<_>>(),
        });
        reporter.emit(&doc);
    } else {
        for color in &pal.colors {
            println!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2]);
        }
    }

    if let Some(ref output) = args.output {
        check_writable(output, args.overwrite)?;
        let content = lospec::palette_to_hex_string(&pal);
        std::fs::write(output, content).map_err(|source| NormalizeError::Io {
            path: output.clone(),
            source,
        })?;
        reporter.info(format_args!("Saved palette to {}", output.display()));
    }

    Ok(ExitCode::SUCCESS)
}

fn run_palette_extract(
    args: pixfix::cli::PaletteExtractArgs,
    reporter: &Reporter,
) -> Result<ExitCode> {
    use pixfix::color::kmeans::{kmeans_weighted, weighted_medoids, KmeansConfig};
    use pixfix::color::oklab::rgba_to_oklab;
    use pixfix::image_util::histogram::ColorHistogram;

    let image = load_image(&args.input)?;
    reporter.info(format_args!(
        "Extracting {} colors from {}...",
        args.colors,
        args.input.display()
    ));

    // Weighted k-means over unique opaque colors (exact — no subsampling).
    let entries = ColorHistogram::from_image(&image).opaque_rgb_counts();
    if entries.is_empty() {
        return Err(NormalizeError::Palette(
            "image has no opaque pixels".to_string(),
        ));
    }
    let points: Vec<palette::Oklab> = entries
        .iter()
        .map(|&(rgb, _)| rgba_to_oklab(image::Rgba([rgb[0], rgb[1], rgb[2], 255])))
        .collect();
    let weights: Vec<u32> = entries.iter().map(|&(_, count)| count).collect();

    let result = kmeans_weighted(
        &points,
        &weights,
        &[],
        &KmeansConfig {
            k: args.colors as usize,
            max_iterations: 50,
            seed: 0,
        },
    );
    let medoids = weighted_medoids(
        &points,
        &weights,
        &result.assignments,
        result.centroids.len(),
    );

    // Emit each cluster's medoid — a real image color — in sorted order so
    // repeated runs produce identical files.
    let mut hex_lines: Vec<String> = medoids
        .into_iter()
        .flatten()
        .map(|m| {
            let rgb = entries[m].0;
            format!("{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
        })
        .collect();
    hex_lines.sort();

    if reporter.is_json() {
        let doc = serde_json::json!({
            "input": args.input.display().to_string(),
            "colors": hex_lines.iter().map(|h| format!("#{}", h)).collect::<Vec<_>>(),
        });
        reporter.emit(&doc);
    } else {
        for hex_line in &hex_lines {
            println!("#{}", hex_line);
        }
    }

    if let Some(ref output) = args.output {
        check_writable(output, args.overwrite)?;
        let content = hex_lines.join("\n") + "\n";
        std::fs::write(output, content).map_err(|source| NormalizeError::Io {
            path: output.clone(),
            source,
        })?;
        reporter.info(format_args!("Saved palette to {}", output.display()));
    }

    Ok(ExitCode::SUCCESS)
}
