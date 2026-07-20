//! End-to-end CLI integration tests: exit codes, JSON contract, piping,
//! naming, batch semantics, determinism.

mod common;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn cmd() -> Command {
    let mut c = Command::cargo_bin("pixfix").unwrap();
    // Tests must not pick up a developer's cwd config file.
    c.arg("--no-config");
    c
}

#[test]
fn help_and_version() {
    cmd().arg("--help").assert().success();
    cmd().arg("--version").assert().success();
}

#[test]
fn missing_input_exits_3() {
    let dir = TempDir::new().unwrap();
    cmd()
        .args(["process", "/definitely/not/here.png"])
        .arg(dir.path().join("out.png"))
        .assert()
        .failure()
        .code(3);
}

#[test]
fn missing_explicit_config_exits_2() {
    let mut c = Command::cargo_bin("pixfix").unwrap();
    c.args(["process", "x.png", "y.png", "--config", "/nope.toml"])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn conflicting_palette_sources_exit_2() {
    cmd()
        .args([
            "process",
            "x.png",
            "y.png",
            "--palette",
            "pico-8",
            "--colors",
            "8",
        ])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn existing_output_exits_5() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let output = dir.path().join("out.png");
    std::fs::write(&output, b"occupied").unwrap();
    cmd()
        .arg("process")
        .arg(&input)
        .arg(&output)
        .assert()
        .failure()
        .code(5);
    // And the existing file was not clobbered.
    assert_eq!(std::fs::read(&output).unwrap(), b"occupied");
}

#[test]
fn quiet_success_prints_nothing() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    cmd()
        .arg("process")
        .arg(&input)
        .arg(dir.path().join("out.png"))
        .arg("--quiet")
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::is_empty());
}

#[test]
fn process_json_contract() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let assert = cmd()
        .arg("process")
        .arg(&input)
        .arg(dir.path().join("out.png"))
        .args(["--json", "--colors", "6", "--seed", "7"])
        .assert()
        .success();

    let doc: serde_json::Value =
        serde_json::from_slice(&assert.get_output().stdout).expect("stdout is one JSON document");
    let grid = &doc["grid"];
    assert_eq!(grid["pitch_x"], 4.0);
    assert_eq!(grid["source"], "detected");
    assert!(grid["confidence"].as_f64().unwrap() > 0.3);
    assert_eq!(doc["logical_size"], serde_json::json!([8, 8]));
    assert_eq!(doc["palette"], "auto:6");
    assert!(doc["colors_after"].as_u64().unwrap() <= 6);
    assert!(doc["duration_ms"].is_u64());
    // Stable schema: keys exist even when null.
    assert!(doc.get("bg_color").is_some());
    assert!(doc.get("grid_best_guess").is_some());
}

#[test]
fn analyze_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let before = std::fs::read_dir(dir.path()).unwrap().count();
    let assert = cmd()
        .arg("analyze")
        .arg(&input)
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(doc["grid"]["pitch_x"], 4.0);
    assert!(doc["unique_colors"].as_u64().unwrap() >= 2);
    let after = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(before, after, "analyze must not create files");
}

#[test]
fn jpeg_input_produces_png_and_no_partial_file() {
    let dir = TempDir::new().unwrap();
    let img = common::render_at_pitch(8, 4.0, 0.0);
    let jpg = dir.path().join("photo.jpg");
    image::DynamicImage::ImageRgba8(img)
        .to_rgb8()
        .save(&jpg)
        .unwrap();

    cmd()
        .arg("process")
        .arg(&jpg)
        .arg("--quiet")
        .assert()
        .success();

    assert!(
        dir.path().join("photo_normalized.png").exists(),
        "derived output must be .png"
    );
    assert!(
        !dir.path().join("photo_normalized.jpg").exists(),
        "no jpg output may be derived from the input extension"
    );
}

#[test]
fn stdin_stdout_roundtrip() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let bytes = std::fs::read(&input).unwrap();

    let assert = cmd()
        .args(["process", "-", "-", "--quiet"])
        .write_stdin(bytes)
        .assert()
        .success();
    let out = &assert.get_output().stdout;
    let decoded = image::load_from_memory(out).expect("stdout is a decodable image");
    assert_eq!(decoded.width(), 32);
}

#[test]
fn seeded_runs_are_byte_identical() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 12, 4.0);
    let out1 = dir.path().join("a.png");
    let out2 = dir.path().join("b.png");
    for out in [&out1, &out2] {
        cmd()
            .arg("process")
            .arg(&input)
            .arg(out)
            .args(["--colors", "4", "--seed", "42", "--quiet"])
            .assert()
            .success();
    }
    assert_eq!(
        std::fs::read(&out1).unwrap(),
        std::fs::read(&out2).unwrap(),
        "same input + seed must produce identical bytes"
    );
}

#[test]
fn batch_collision_rejected_and_preserve_dirs_resolves() {
    let dir = TempDir::new().unwrap();
    for sub in ["a", "b"] {
        std::fs::create_dir_all(dir.path().join("in").join(sub)).unwrap();
        common::write_test_image(&dir.path().join("in").join(sub), "x.png", 8, 4.0);
    }
    let out = dir.path().join("out");
    let pattern = format!("{}/in/**/*.png", dir.path().display());

    cmd()
        .args(["batch", &pattern])
        .arg(&out)
        .arg("--quiet")
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("collision"));

    cmd()
        .args(["batch", &pattern])
        .arg(&out)
        .args(["--preserve-dirs", "--quiet"])
        .assert()
        .success();
    assert!(out.join("a/x_normalized.png").exists());
    assert!(out.join("b/x_normalized.png").exists());
}

#[test]
fn batch_partial_failure_exits_6_with_itemized_report() {
    let dir = TempDir::new().unwrap();
    let ind = dir.path().join("in");
    std::fs::create_dir_all(&ind).unwrap();
    common::write_test_image(&ind, "good.png", 8, 4.0);
    std::fs::write(ind.join("bad.PNG"), b"not an image").unwrap();

    let assert = cmd()
        .arg("batch")
        .arg(&ind)
        .arg(dir.path().join("out"))
        .arg("--json")
        .assert()
        .failure()
        .code(6);

    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(
        doc["summary"]["total"], 2,
        "case-insensitive .PNG must be picked up"
    );
    assert_eq!(doc["summary"]["succeeded"], 1);
    assert_eq!(doc["summary"]["failed"], 1);
    let files = doc["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "every file must be itemized");
    assert!(files.iter().any(|f| f["status"] == "ok"));
    assert!(files
        .iter()
        .any(|f| f["status"] == "failed" && f["error"].is_string()));
}

#[test]
fn fractional_pitch_detected_end_to_end() {
    let dir = TempDir::new().unwrap();
    let pitch = 128.0 / 12.0;
    let path = dir.path().join("frac.png");
    common::render_at_pitch(12, pitch, 0.0).save(&path).unwrap();

    let assert = cmd()
        .arg("analyze")
        .arg(&path)
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    let detected = doc["grid"]["pitch_x"].as_f64().expect("grid detected");
    assert!(
        (detected - pitch).abs() < 0.05,
        "expected pitch ~{:.3}, got {:.3}",
        pitch,
        detected
    );
}

#[test]
fn debug_overlay_written_alongside_output() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let overlay = dir.path().join("overlay.png");
    cmd()
        .arg("process")
        .arg(&input)
        .arg(dir.path().join("out.png"))
        .arg("--debug-overlay")
        .arg(&overlay)
        .arg("--quiet")
        .assert()
        .success();
    let img = image::open(&overlay).expect("overlay is a valid image");
    assert_eq!(img.width(), 32, "overlay is at source resolution");
}

#[test]
fn analyze_reports_coarsen_candidates() {
    // A clean pixel-perfect image: the render quantum IS the art, so rates
    // must be published for 1x/2x/4x and no coarsening suggested.
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 16, 4.0);
    let assert = cmd()
        .arg("analyze")
        .arg(&input)
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    let cands = doc["coarsen_candidates"].as_array().unwrap();
    assert_eq!(cands.len(), 3);
    assert_eq!(cands[0]["factor"], 1);
    assert!(cands[0]["contested_rate"].as_f64().unwrap() < 0.05);
    assert!(
        cands[1]["contested_rate"].as_f64().unwrap() > 0.3,
        "over-coarsening a true pixel image must contest heavily"
    );
    assert!(doc["suggested_coarsen"].is_null());
}

#[test]
fn min_confidence_floor_is_adjustable() {
    // Noise scores ~0 confidence; a floor of 0 must accept its best guess.
    let dir = TempDir::new().unwrap();
    let mut img = image::RgbaImage::new(64, 64);
    let mut seed = 0xBADC0DEu32;
    for p in img.pixels_mut() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *p = image::Rgba([
            (seed >> 8) as u8,
            (seed >> 16) as u8,
            (seed >> 24) as u8,
            255,
        ]);
    }
    let path = dir.path().join("noise.png");
    img.save(&path).unwrap();

    let strict = cmd()
        .arg("analyze")
        .arg(&path)
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&strict.get_output().stdout).unwrap();
    assert!(doc["grid"].is_null(), "default floor declines noise");

    let loose = cmd()
        .arg("analyze")
        .arg(&path)
        .args(["--min-confidence", "0", "--json"])
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&loose.get_output().stdout).unwrap();
    assert!(doc["grid"].is_object(), "floor 0 accepts anything");
}

#[test]
fn coarsen_multiplies_detected_pitch() {
    let dir = TempDir::new().unwrap();
    let input = common::write_test_image(dir.path(), "in.png", 8, 4.0);
    let assert = cmd()
        .arg("analyze")
        .arg(&input)
        .args(["--coarsen", "2", "--json"])
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(doc["grid"]["pitch_x"], 8.0, "detected 4 x coarsen 2");
    assert_eq!(doc["logical_size"], serde_json::json!([4, 4]));
}

#[test]
fn coarsen_zero_rejected() {
    cmd()
        .args(["process", "x.png", "y.png", "--coarsen", "0"])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn chroma_key_removes_color_everywhere() {
    let dir = TempDir::new().unwrap();
    // Sprite with an interior magenta region that border flood-fill could
    // never reach.
    let mut img = common::render_at_pitch(8, 4.0, 0.0);
    for y in 12..20 {
        for x in 12..20 {
            img.put_pixel(x, y, image::Rgba([255, 0, 255, 255]));
        }
    }
    let input = dir.path().join("in.png");
    img.save(&input).unwrap();
    let output = dir.path().join("out.png");

    cmd()
        .arg("process")
        .arg(&input)
        .arg(&output)
        .args(["--chroma-key", "FF00FF", "--no-quantize", "--quiet"])
        .assert()
        .success();

    let out = image::open(&output).unwrap().to_rgba8();
    assert_eq!(
        out.get_pixel(15, 15)[3],
        0,
        "keyed interior must be transparent"
    );
    assert_ne!(out.get_pixel(2, 2)[3], 0, "unkeyed pixels stay opaque");
}

#[test]
fn chroma_tolerance_requires_chroma_key() {
    cmd()
        .args(["process", "x.png", "y.png", "--chroma-tolerance", "0.1"])
        .assert()
        .failure()
        .code(2);
}

/// Write a 3-frame animated gif: the shared synthetic sprite with a
/// 2-cell red square moving one cell per frame.
fn write_animated_gif(dir: &std::path::Path) -> std::path::PathBuf {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame};

    let path = dir.join("anim.gif");
    let file = std::fs::File::create(&path).unwrap();
    let mut encoder = GifEncoder::new(file);
    encoder.set_repeat(Repeat::Infinite).unwrap();
    for i in 0..3u32 {
        let mut img = common::render_at_pitch(8, 4.0, 0.0);
        let x0 = 4 + i * 4;
        for y in 8..16 {
            for x in x0..(x0 + 8) {
                img.put_pixel(x, y, image::Rgba([250, 40, 40, 255]));
            }
        }
        let frame = Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(100, 1));
        encoder.encode_frame(frame).unwrap();
    }
    path
}

fn decode_gif_frames(path: &std::path::Path) -> Vec<image::Frame> {
    use image::AnimationDecoder;
    let bytes = std::fs::read(path).unwrap();
    image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
        .unwrap()
        .into_frames()
        .collect_frames()
        .unwrap()
}

#[test]
fn animated_gif_output_is_animated_and_deterministic() {
    let dir = TempDir::new().unwrap();
    let input = write_animated_gif(dir.path());
    let out1 = dir.path().join("a.gif");
    let out2 = dir.path().join("b.gif");
    for out in [&out1, &out2] {
        cmd()
            .arg("process")
            .arg(&input)
            .arg(out)
            .args(["--colors", "8", "--seed", "3", "--quiet"])
            .assert()
            .success();
    }
    assert_eq!(
        std::fs::read(&out1).unwrap(),
        std::fs::read(&out2).unwrap(),
        "same animated input + seed must produce identical bytes"
    );
    let frames = decode_gif_frames(&out1);
    assert_eq!(frames.len(), 3, "frame count must be preserved");
}

#[test]
fn animated_gif_rejects_non_gif_output_format() {
    let dir = TempDir::new().unwrap();
    let input = write_animated_gif(dir.path());
    cmd()
        .arg("process")
        .arg(&input)
        .arg(dir.path().join("out.webp"))
        .args(["--output-format", "webp"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("animated GIF"));
}

#[test]
fn animated_gif_json_reports_frames_and_derives_gif_name() {
    let dir = TempDir::new().unwrap();
    let input = write_animated_gif(dir.path());
    let assert = cmd()
        .arg("process")
        .arg(&input)
        .args(["--json", "--colors", "8", "--seed", "3"])
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(doc["frames"], 3);
    assert!(
        doc["output"].as_str().unwrap().ends_with("_normalized.gif"),
        "derived output for an animated input must be .gif, got {}",
        doc["output"]
    );
    assert!(dir.path().join("anim_normalized.gif").exists());

    // Stills carry the same always-present field with value 1.
    let still = common::write_test_image(dir.path(), "still.png", 8, 4.0);
    let assert = cmd()
        .arg("process")
        .arg(&still)
        .arg(dir.path().join("still_out.png"))
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(doc["frames"], 1);
}

#[test]
fn low_confidence_noise_does_not_snap() {
    let dir = TempDir::new().unwrap();
    let mut img = image::RgbaImage::new(64, 64);
    let mut seed = 0xC0FFEEu32;
    for p in img.pixels_mut() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *p = image::Rgba([
            (seed >> 8) as u8,
            (seed >> 16) as u8,
            (seed >> 24) as u8,
            255,
        ]);
    }
    let path = dir.path().join("noise.png");
    img.save(&path).unwrap();

    let assert = cmd()
        .arg("analyze")
        .arg(&path)
        .arg("--json")
        .assert()
        .success();
    let doc: serde_json::Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert!(doc["grid"].is_null(), "noise must not get a grid");
    assert!(
        doc["grid_best_guess"].is_object(),
        "but a best guess is reported"
    );
}
