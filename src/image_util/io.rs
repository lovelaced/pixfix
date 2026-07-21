use std::path::Path;

use image::RgbaImage;

use crate::error::{NormalizeError, Result};

/// Output encodings the pipeline can produce (all support RGBA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Png,
    Webp,
    Bmp,
    Gif,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Png => "png",
            OutputFormat::Webp => "webp",
            OutputFormat::Bmp => "bmp",
            OutputFormat::Gif => "gif",
        }
    }

    pub fn image_format(self) -> image::ImageFormat {
        match self {
            OutputFormat::Png => image::ImageFormat::Png,
            OutputFormat::Webp => image::ImageFormat::WebP,
            OutputFormat::Bmp => image::ImageFormat::Bmp,
            OutputFormat::Gif => image::ImageFormat::Gif,
        }
    }
}

/// Load an image from disk, converting to RGBA8.
pub fn load_image(path: &Path) -> Result<RgbaImage> {
    let img = image::open(path).map_err(|source| NormalizeError::ImageLoad {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(img.to_rgba8())
}

/// Read raw bytes from stdin (the `-` input convention).
#[cfg(feature = "cli")]
pub fn read_stdin_bytes() -> Result<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|source| NormalizeError::Io {
            path: "<stdin>".into(),
            source,
        })?;
    Ok(bytes)
}

/// Load an image from stdin (the `-` input convention).
#[cfg(feature = "cli")]
pub fn load_image_stdin() -> Result<RgbaImage> {
    let bytes = read_stdin_bytes()?;
    let img = image::load_from_memory(&bytes).map_err(|source| NormalizeError::ImageLoad {
        path: "<stdin>".into(),
        source,
    })?;
    Ok(img.to_rgba8())
}

/// Encode an image to bytes in the given format.
pub fn encode_image(image: &RgbaImage, format: OutputFormat) -> Result<Vec<u8>> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, format.image_format())
        .map_err(|source| NormalizeError::Encode {
            path: format!("<{}>", format.extension()).into(),
            source,
        })?;
    Ok(bytes.into_inner())
}

/// Save an image atomically: encode to a temp file in the destination
/// directory, then rename into place. An encode failure never leaves a
/// partial or zero-byte file behind.
#[cfg(feature = "cli")]
pub fn save_image_atomic(image: &RgbaImage, path: &Path, format: OutputFormat) -> Result<()> {
    let bytes = encode_image(image, format).map_err(|e| match e {
        NormalizeError::Encode { source, .. } => NormalizeError::Encode {
            path: path.to_path_buf(),
            source,
        },
        other => other,
    })?;
    save_bytes_atomic(&bytes, path)
}

/// Write already-encoded bytes atomically (temp file + rename), same
/// no-partial-file guarantee as [`save_image_atomic`]. Used for animated
/// GIF output, where encoding happens up front.
#[cfg(feature = "cli")]
pub fn save_bytes_atomic(bytes: &[u8], path: &Path) -> Result<()> {
    use std::io::Write;

    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let mut tmp =
        tempfile::NamedTempFile::new_in(dir.unwrap_or(Path::new("."))).map_err(|source| {
            NormalizeError::Io {
                path: path.to_path_buf(),
                source,
            }
        })?;
    tmp.write_all(bytes).map_err(|source| NormalizeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    tmp.persist(path).map_err(|e| NormalizeError::Io {
        path: path.to_path_buf(),
        source: e.error,
    })?;
    Ok(())
}

/// Save an image to disk (format from the extension). Prefer
/// [`save_image_atomic`] for pipeline outputs.
pub fn save_image(image: &RgbaImage, path: &Path) -> Result<()> {
    image.save(path).map_err(|source| NormalizeError::Encode {
        path: path.to_path_buf(),
        source,
    })
}

/// Write an encoded image to stdout (the `-` output convention).
#[cfg(feature = "cli")]
pub fn write_image_stdout(image: &RgbaImage, format: OutputFormat) -> Result<()> {
    let bytes = encode_image(image, format)?;
    write_bytes_stdout(&bytes)
}

/// Write already-encoded bytes to stdout (the `-` output convention).
#[cfg(feature = "cli")]
pub fn write_bytes_stdout(bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    std::io::stdout()
        .write_all(bytes)
        .map_err(|source| NormalizeError::Io {
            path: "<stdout>".into(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[cfg(feature = "cli")]
    #[test]
    fn test_atomic_save_leaves_no_partial_on_success() {
        let img = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 255]));
        let dir = std::env::temp_dir().join("np_io_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.png");
        save_image_atomic(&img, &path, OutputFormat::Png).unwrap();
        let reloaded = load_image(&path).unwrap();
        assert_eq!(reloaded, img);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encode_roundtrip_all_formats() {
        let img = RgbaImage::from_pixel(3, 2, Rgba([10, 200, 30, 255]));
        for format in [
            OutputFormat::Png,
            OutputFormat::Webp,
            OutputFormat::Bmp,
            OutputFormat::Gif,
        ] {
            let bytes = encode_image(&img, format).unwrap();
            let back = image::load_from_memory(&bytes).unwrap().to_rgba8();
            assert_eq!(back, img, "roundtrip failed for {:?}", format);
        }
    }
}
