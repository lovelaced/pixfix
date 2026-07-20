use image::RgbaImage;
use std::path::Path;

use crate::error::{NormalizeError, Result};

/// Load an image from disk, converting to RGBA8.
pub fn load_image(path: &Path) -> Result<RgbaImage> {
    let img = image::open(path).map_err(|source| NormalizeError::ImageLoad {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(img.to_rgba8())
}

/// Save an RGBA image to disk. Format is inferred from the extension.
pub fn save_image(image: &RgbaImage, path: &Path) -> Result<()> {
    image.save(path).map_err(|source| NormalizeError::Encode {
        path: path.to_path_buf(),
        source,
    })
}
