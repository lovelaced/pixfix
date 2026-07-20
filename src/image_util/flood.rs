//! Border-seeded flood fill, shared by background removal and sprite-sheet
//! auto-splitting.

use std::collections::VecDeque;

/// 4-connected flood fill seeded from every border pixel where `is_fill`
/// holds, expanding through `is_fill` pixels. Returns a row-major mask
/// (true = reached).
pub fn flood_fill_from_border(
    width: u32,
    height: u32,
    is_fill: impl Fn(u32, u32) -> bool,
) -> Vec<bool> {
    let mut mask = vec![false; (width * height) as usize];
    if width == 0 || height == 0 {
        return mask;
    }

    let mut queue = VecDeque::new();
    let seed = |x: u32, y: u32, mask: &mut Vec<bool>, queue: &mut VecDeque<(u32, u32)>| {
        let idx = (y * width + x) as usize;
        if !mask[idx] && is_fill(x, y) {
            mask[idx] = true;
            queue.push_back((x, y));
        }
    };

    for x in 0..width {
        seed(x, 0, &mut mask, &mut queue);
        seed(x, height - 1, &mut mask, &mut queue);
    }
    for y in 1..height.saturating_sub(1) {
        seed(0, y, &mut mask, &mut queue);
        seed(width - 1, y, &mut mask, &mut queue);
    }

    while let Some((x, y)) = queue.pop_front() {
        let neighbors = [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ];
        for (nx, ny) in neighbors {
            if nx < width && ny < height {
                let idx = (ny * width + nx) as usize;
                if !mask[idx] && is_fill(nx, ny) {
                    mask[idx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }

    mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fill_stops_at_walls() {
        // 5x5: border fillable, center 3x3 walled except its middle, which
        // must stay unreached (enclosed).
        let wall = [
            (1u32, 1u32),
            (2, 1),
            (3, 1),
            (1, 2),
            (3, 2),
            (1, 3),
            (2, 3),
            (3, 3),
        ];
        let mask = flood_fill_from_border(5, 5, |x, y| !wall.contains(&(x, y)));
        assert!(mask[0]);
        assert!(!mask[(2 * 5 + 2) as usize], "enclosed center must not fill");
    }

    #[test]
    fn test_fill_reaches_connected_interior() {
        let mask = flood_fill_from_border(4, 4, |_, _| true);
        assert!(mask.iter().all(|&b| b));
    }
}
