use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::info;

use normalize_pixelart::cli::{Cli, Commands, PaletteAction, PipelineFlags, ProcessArgs};
use normalize_pixelart::color::palettes;
use normalize_pixelart::config::{load_config, ConfigFile, ConfigSource};
use normalize_pixelart::image_util::io::{load_image, save_image};
use normalize_pixelart::pipeline::{resolve_pipeline_config, run_pipeline, PipelineConfig};

fn main() -> Result<()> {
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

    // Load config file
    let (config_file, config_source) = load_config(cli.config.as_deref(), cli.no_config)?;
    match &config_source {
        ConfigSource::Explicit(p) => info!(path = %p.display(), "Using config file"),
        ConfigSource::Discovered(p) => info!(path = %p.display(), "Using discovered config file"),
        ConfigSource::None => {}
    }

    match cli.command {
        Commands::Process(args) => run_process(args, &config_file),
        Commands::Batch(args) => run_batch_command(args, &config_file),
        Commands::Sheet(args) => run_sheet_command(args, &config_file),
        Commands::Palette(args) => match args.action {
            PaletteAction::List => run_palette_list(),
            PaletteAction::Extract(extract_args) => run_palette_extract(extract_args),
            #[cfg(feature = "lospec")]
            PaletteAction::Fetch(fetch_args) => run_palette_fetch(fetch_args),
        },
        #[cfg(feature = "tui")]
        Commands::Tui(args) => {
            let config = build_config(&args.pipeline, &config_file)?;
            normalize_pixelart::tui::run_tui(args.input, config)
        }
    }
}

/// Assemble the pipeline config: CLI flags over config file over defaults.
fn build_config(flags: &PipelineFlags, config_file: &ConfigFile) -> Result<PipelineConfig> {
    let cli_options = flags.to_options()?;
    let file_options = config_file.to_options()?;
    Ok(resolve_pipeline_config(cli_options, file_options)?)
}

fn run_process(args: ProcessArgs, config_file: &ConfigFile) -> Result<()> {
    let output_path = args.output_path();

    // Check if output already exists
    let overwrite = args
        .overwrite_opt()
        .or(config_file.output.overwrite)
        .unwrap_or(false);
    if output_path.exists() && !overwrite {
        bail!(
            "Output file already exists: {}. Use --overwrite to replace.",
            output_path.display()
        );
    }

    // Build the config before touching the image so flag/config errors
    // surface immediately.
    let mut config = build_config(&args.pipeline, config_file)?;
    config.output_width = args.target_width;
    config.output_height = args.target_height;

    // Load the input image
    info!(path = %args.input.display(), "Loading image");
    let image = load_image(&args.input)?;
    let (w, h) = (image.width(), image.height());
    eprintln!("Loaded {}x{} image: {}", w, h, args.input.display());

    // Run the pipeline
    let state = run_pipeline(image, &config).context("Pipeline execution failed")?;

    // Report results
    if let Some(grid) = state.grid {
        let (phase_x, phase_y) = grid.display_phase();
        let confidence = state
            .diagnostics
            .grid_confidence
            .map(|c| format!("{:.0}%", c * 100.0))
            .unwrap_or_else(|| "N/A".to_string());
        let (logical_w, logical_h) = grid.logical_size(state.original_width, state.original_height);
        let pitch = |p: f32| {
            if p.fract() == 0.0 {
                format!("{}", p as u32)
            } else {
                format!("{:.3}", p)
            }
        };
        eprintln!(
            "Grid: {}x{} pixels, phase: ({}, {}), confidence: {}, logical: {}x{}",
            pitch(grid.pitch_x),
            pitch(grid.pitch_y),
            pitch(phase_x),
            pitch(phase_y),
            confidence,
            logical_w,
            logical_h
        );
    } else if let Some(guess) = state.diagnostics.grid_best_guess {
        eprintln!(
            "Grid detection low confidence (best guess: {:.3}px, {:.0}%) — pass --grid-size to force",
            guess.pitch_x,
            state.diagnostics.grid_confidence.unwrap_or(0.0) * 100.0
        );
    }

    if let Some(ref shares) = state.diagnostics.block_vote_shares {
        let low = shares.low_confidence_blocks();
        if !low.is_empty() {
            eprintln!(
                "{} of {} blocks had contested votes (winner share < {:.0}%) — check pitch/phase if the output looks off",
                low.len(),
                shares.shares.len(),
                normalize_pixelart::pipeline::LOW_VOTE_SHARE * 100.0
            );
        }
    }

    let (ow, oh) = (state.image.width(), state.image.height());
    eprintln!("Output: {}x{}", ow, oh);

    // Save
    save_image(&state.image, &output_path)?;
    eprintln!("Saved: {}", output_path.display());

    Ok(())
}

fn run_batch_command(
    args: normalize_pixelart::cli::BatchArgs,
    config_file: &ConfigFile,
) -> Result<()> {
    let config = build_config(&args.pipeline, config_file)?;

    // Resolve input files via glob
    let inputs = normalize_pixelart::batch::resolve_inputs(&args.input)?;
    if inputs.is_empty() {
        bail!("No input files matched pattern: {}", args.input);
    }

    eprintln!("Found {} input files", inputs.len());

    // Create output directory
    std::fs::create_dir_all(&args.output)
        .with_context(|| format!("Failed to create output directory: {}", args.output.display()))?;

    let overwrite = args
        .overwrite_opt()
        .or(config_file.output.overwrite)
        .unwrap_or(false);
    let result = normalize_pixelart::batch::run_batch(&inputs, &args.output, &config, overwrite)?;

    eprintln!(
        "\nBatch complete: {} succeeded, {} failed",
        result.succeeded,
        result.failed.len()
    );
    for (path, err) in &result.failed {
        eprintln!("  FAILED {}: {}", path.display(), err);
    }

    if !result.failed.is_empty() {
        bail!("{} images failed to process", result.failed.len());
    }

    Ok(())
}

fn run_sheet_command(
    args: normalize_pixelart::cli::SheetArgs,
    config_file: &ConfigFile,
) -> Result<()> {
    let output_path = args.output_path();

    let overwrite = args
        .overwrite_opt()
        .or(config_file.output.overwrite)
        .unwrap_or(false);
    if output_path.exists() && !overwrite {
        bail!(
            "Output file already exists: {}. Use --overwrite to replace.",
            output_path.display()
        );
    }

    // Config assembly first so flag/config errors surface before image I/O.
    let file_options = config_file.to_options()?;
    let pipeline_config = if args.no_normalize {
        None
    } else {
        Some(build_config(&args.pipeline, config_file)?)
    };

    info!(path = %args.input.display(), "Loading sprite sheet");
    let image = load_image(&args.input)?;
    let (w, h) = (image.width(), image.height());
    eprintln!("Loaded {}x{} sprite sheet: {}", w, h, args.input.display());

    match (args.tile_width, args.tile_height) {
        (Some(tw), Some(th)) => {
            // Original fixed-grid mode
            let config = pipeline_config
                .ok_or_else(|| anyhow::anyhow!("--no-normalize is not supported in fixed-grid mode"))?;

            let (result, _tiles, _tw, _th) = normalize_pixelart::spritesheet::process_sheet(
                &image,
                tw,
                th,
                args.spacing,
                args.margin,
                &config,
            )
            .context("Sprite sheet processing failed")?;

            let (ow, oh) = (result.width(), result.height());
            eprintln!("Output: {}x{}", ow, oh);

            save_image(&result, &output_path)?;
            eprintln!("Saved: {}", output_path.display());
        }
        (None, None) => {
            // Auto-split mode
            use normalize_pixelart::spritesheet::{process_sheet_auto, AutoSplitConfig};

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

            let (sheet, tiles, tile_w, tile_h) =
                process_sheet_auto(&image, &auto_config, pipeline_config.as_ref())
                    .context("Auto-split sprite sheet processing failed")?;

            let (ow, oh) = (sheet.width(), sheet.height());
            eprintln!(
                "Output: {}x{} ({} sprites, {}x{} each)",
                ow,
                oh,
                tiles.len(),
                tile_w,
                tile_h
            );

            save_image(&sheet, &output_path)?;
            eprintln!("Saved: {}", output_path.display());

            // Optionally save individual sprite files
            if let Some(ref dir) = args.output_dir {
                std::fs::create_dir_all(dir).with_context(|| {
                    format!("Failed to create output directory: {}", dir.display())
                })?;
                for tile in &tiles {
                    let filename = format!("sprite_{:02}_{:02}.png", tile.row, tile.col);
                    let path = dir.join(&filename);
                    save_image(&tile.image, &path)?;
                }
                eprintln!("Saved {} individual sprites to {}", tiles.len(), dir.display());
            }
        }
        _ => {
            bail!(
                "Either both --tile-width and --tile-height must be specified (fixed grid mode), \
                 or neither (auto-split mode)."
            );
        }
    }

    Ok(())
}

fn run_palette_list() -> Result<()> {
    eprintln!("Built-in palettes:\n");
    for pal in palettes::ALL_PALETTES {
        println!(
            "  {:<16} {:>3} colors  (--palette {})",
            pal.name,
            pal.colors.len(),
            pal.slug
        );
    }
    Ok(())
}

#[cfg(feature = "lospec")]
fn run_palette_fetch(args: normalize_pixelart::cli::PaletteFetchArgs) -> Result<()> {
    use normalize_pixelart::color::lospec;

    eprintln!("Fetching palette '{}' from Lospec...", args.slug);
    let pal = lospec::fetch_lospec_palette(&args.slug)?;

    eprintln!("{} ({} colors)\n", pal.name, pal.colors.len());
    for color in &pal.colors {
        println!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2]);
    }

    if let Some(ref output) = args.output {
        let content = lospec::palette_to_hex_string(&pal);
        std::fs::write(output, content)
            .with_context(|| format!("Failed to write palette file: {}", output.display()))?;
        eprintln!("\nSaved palette to {}", output.display());
    }

    Ok(())
}

fn run_palette_extract(args: normalize_pixelart::cli::PaletteExtractArgs) -> Result<()> {
    use normalize_pixelart::color::kmeans::{kmeans_weighted, weighted_medoids, KmeansConfig};
    use normalize_pixelart::color::oklab::rgba_to_oklab;
    use normalize_pixelart::image_util::histogram::ColorHistogram;

    let image = load_image(&args.input)?;
    eprintln!(
        "Extracting {} colors from {}...",
        args.colors,
        args.input.display()
    );

    // Weighted k-means over unique opaque colors (exact — no subsampling).
    let entries = ColorHistogram::from_image(&image).opaque_rgb_counts();
    if entries.is_empty() {
        bail!("Image has no opaque pixels");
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
    let medoids = weighted_medoids(&points, &weights, &result.assignments, result.centroids.len());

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
    for hex in &hex_lines {
        println!("#{}", hex);
    }

    if let Some(ref output) = args.output {
        let content = hex_lines.join("\n") + "\n";
        std::fs::write(output, content)
            .with_context(|| format!("Failed to write palette file: {}", output.display()))?;
        eprintln!("Saved palette to {}", output.display());
    }

    Ok(())
}
