//! Fixed-grid sprite sheet split and reassembly.

use image::{GenericImageView, Rgba, RgbaImage};
use tracing::info;

use super::Tile;

/// Split a sprite sheet into individual tiles on a regular grid.
///
/// - `tile_w`, `tile_h`: dimensions of each tile
/// - `spacing`: gap between tiles (in pixels)
/// - `margin`: border around the entire sheet (in pixels)
pub fn split_sheet(
    image: &RgbaImage,
    tile_w: u32,
    tile_h: u32,
    spacing: u32,
    margin: u32,
) -> Vec<Tile> {
    let (img_w, img_h) = image.dimensions();
    let mut tiles = Vec::new();

    let mut y = margin;
    let mut row = 0;
    while y + tile_h <= img_h {
        let mut x = margin;
        let mut col = 0;
        while x + tile_w <= img_w {
            let tile_img = image.view(x, y, tile_w, tile_h).to_image();
            tiles.push(Tile {
                col,
                row,
                origin_x: x as i32,
                origin_y: y as i32,
                image: tile_img,
            });
            x += tile_w + spacing;
            col += 1;
        }
        y += tile_h + spacing;
        row += 1;
    }

    info!(
        tiles = tiles.len(),
        cols = if tiles.is_empty() {
            0
        } else {
            tiles.last().unwrap().col + 1
        },
        rows = row,
        tile_w,
        tile_h,
        "Split sprite sheet into tiles"
    );

    tiles
}

/// Reassemble tiles into a sprite sheet.
///
/// Tiles are placed on a regular grid based on their (col, row) indices.
/// The output background is fully transparent.
pub fn assemble_sheet(
    tiles: &[Tile],
    tile_w: u32,
    tile_h: u32,
    spacing: u32,
    margin: u32,
) -> RgbaImage {
    if tiles.is_empty() {
        return RgbaImage::new(0, 0);
    }

    let max_col = tiles.iter().map(|t| t.col).max().unwrap_or(0);
    let max_row = tiles.iter().map(|t| t.row).max().unwrap_or(0);

    let cols = max_col + 1;
    let rows = max_row + 1;

    let out_w = margin * 2 + cols * tile_w + (cols.saturating_sub(1)) * spacing;
    let out_h = margin * 2 + rows * tile_h + (rows.saturating_sub(1)) * spacing;

    let mut output = RgbaImage::from_pixel(out_w, out_h, Rgba([0, 0, 0, 0]));

    for tile in tiles {
        let x = margin + tile.col * (tile_w + spacing);
        let y = margin + tile.row * (tile_h + spacing);

        // Copy tile pixels into the output
        for ty in 0..tile.image.height().min(tile_h) {
            for tx in 0..tile.image.width().min(tile_w) {
                let px = x + tx;
                let py = y + ty;
                if px < out_w && py < out_h {
                    output.put_pixel(px, py, *tile.image.get_pixel(tx, ty));
                }
            }
        }
    }

    info!(
        width = out_w,
        height = out_h,
        cols,
        rows,
        "Assembled sprite sheet"
    );

    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn make_test_sheet() -> RgbaImage {
        // 2x2 grid of 4x4 tiles, no spacing, no margin = 8x8 image
        let red = Rgba([255, 0, 0, 255]);
        let green = Rgba([0, 255, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let yellow = Rgba([255, 255, 0, 255]);

        let mut img = RgbaImage::new(8, 8);
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
            for x in 4..8 {
                img.put_pixel(x, y, green);
            }
        }
        for y in 4..8 {
            for x in 0..4 {
                img.put_pixel(x, y, blue);
            }
            for x in 4..8 {
                img.put_pixel(x, y, yellow);
            }
        }
        img
    }

    #[test]
    fn test_split_sheet_basic() {
        let sheet = make_test_sheet();
        let tiles = split_sheet(&sheet, 4, 4, 0, 0);
        assert_eq!(tiles.len(), 4);
        assert_eq!(tiles[0].col, 0);
        assert_eq!(tiles[0].row, 0);
        assert_eq!(tiles[1].col, 1);
        assert_eq!(tiles[1].row, 0);
        assert_eq!(tiles[2].col, 0);
        assert_eq!(tiles[2].row, 1);
        assert_eq!(tiles[3].col, 1);
        assert_eq!(tiles[3].row, 1);

        // Check tile colors
        assert_eq!(*tiles[0].image.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(*tiles[1].image.get_pixel(0, 0), Rgba([0, 255, 0, 255]));
        assert_eq!(*tiles[2].image.get_pixel(0, 0), Rgba([0, 0, 255, 255]));
        assert_eq!(*tiles[3].image.get_pixel(0, 0), Rgba([255, 255, 0, 255]));
    }

    #[test]
    fn test_split_and_reassemble_roundtrip() {
        let sheet = make_test_sheet();
        let tiles = split_sheet(&sheet, 4, 4, 0, 0);
        let reassembled = assemble_sheet(&tiles, 4, 4, 0, 0);

        assert_eq!(reassembled.dimensions(), sheet.dimensions());
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(
                    reassembled.get_pixel(x, y),
                    sheet.get_pixel(x, y),
                    "Pixel mismatch at ({}, {})",
                    x,
                    y
                );
            }
        }
    }

    #[test]
    fn test_split_with_spacing() {
        // 2x2 grid of 4x4 tiles with 2px spacing = 10x10 image
        let mut img = RgbaImage::from_pixel(10, 10, Rgba([128, 128, 128, 255]));
        let red = Rgba([255, 0, 0, 255]);
        for y in 0..4 {
            for x in 0..4 {
                img.put_pixel(x, y, red);
            }
        }

        let tiles = split_sheet(&img, 4, 4, 2, 0);
        assert_eq!(tiles.len(), 4);
        assert_eq!(*tiles[0].image.get_pixel(0, 0), red);
    }

    #[test]
    fn test_split_with_margin() {
        // 1 tile of 4x4 with 2px margin = 8x8 image
        let mut img = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 255]));
        let red = Rgba([255, 0, 0, 255]);
        for y in 2..6 {
            for x in 2..6 {
                img.put_pixel(x, y, red);
            }
        }

        let tiles = split_sheet(&img, 4, 4, 0, 2);
        assert_eq!(tiles.len(), 1);
        assert_eq!(*tiles[0].image.get_pixel(0, 0), red);
    }
}
