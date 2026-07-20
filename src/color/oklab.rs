use image::Rgba;
use palette::{IntoColor, Oklab, Srgb};

/// Convert an RGBA pixel to Oklab color space (ignoring alpha).
pub fn rgba_to_oklab(pixel: Rgba<u8>) -> Oklab {
    let srgb = Srgb::new(
        pixel[0] as f32 / 255.0,
        pixel[1] as f32 / 255.0,
        pixel[2] as f32 / 255.0,
    );
    srgb.into_color()
}

/// Squared Euclidean distance in Oklab space.
/// Faster than full distance (avoids sqrt) and preserves ordering.
pub fn oklab_distance_sq(a: Oklab, b: Oklab) -> f32 {
    let dl = a.l - b.l;
    let da = a.a - b.a;
    let db = a.b - b.b;
    dl * dl + da * da + db * db
}

/// Euclidean distance in Oklab space.
pub fn oklab_distance(a: Oklab, b: Oklab) -> f32 {
    oklab_distance_sq(a, b).sqrt()
}

/// hyAB distance: `|ΔL| + sqrt(Δa² + Δb²)`.
///
/// For large color differences (the sparse-palette snapping regime) the
/// city-block lightness term tracks perception better than plain Euclidean,
/// which lets chroma distance swamp a big lightness error — the classic
/// failure is dark saturated blue snapping to black instead of navy.
/// Parameter-free, unlike an L-weighted Euclidean.
pub fn oklab_hyab(a: Oklab, b: Oklab) -> f32 {
    let dl = (a.l - b.l).abs();
    let da = a.a - b.a;
    let db = a.b - b.b;
    dl + (da * da + db * db).sqrt()
}

/// Check if a color lies between two others in OKLAB space (an
/// interpolation artifact such as an AA blend or a background fringe).
///
/// Uses the triangle inequality: if dist(c1, p) + dist(p, c2) ≈ dist(c1, c2),
/// then p is roughly on the line segment between c1 and c2. `threshold` is
/// the sensitivity in [0, 1]; higher admits more deviation.
pub fn is_between_oklab(p: Oklab, c1: Oklab, c2: Oklab, threshold: f32) -> bool {
    let d_c1_c2 = oklab_distance(c1, c2);

    // Colors must be sufficiently different for interpolation to be meaningful
    if d_c1_c2 < 0.02 {
        return false;
    }

    let d_c1_p = oklab_distance(c1, p);
    let d_p_c2 = oklab_distance(p, c2);

    // Triangle inequality deviation
    let deviation = (d_c1_p + d_p_c2) / d_c1_c2 - 1.0;

    // Must not be too close to either endpoint
    let ratio = d_c1_p / d_c1_c2;
    let away_from_endpoints = ratio > 0.1 && ratio < 0.9;

    let max_deviation = threshold * 0.3;
    deviation < max_deviation && away_from_endpoints
}

/// Compute the mean Oklab color from a slice of Oklab values.
pub fn oklab_mean(colors: &[Oklab]) -> Oklab {
    if colors.is_empty() {
        return Oklab::new(0.0, 0.0, 0.0);
    }
    let n = colors.len() as f32;
    let mut l = 0.0f32;
    let mut a = 0.0f32;
    let mut b = 0.0f32;
    for c in colors {
        l += c.l;
        a += c.a;
        b += c.b;
    }
    Oklab::new(l / n, a / n, b / n)
}

/// Compute the variance of Oklab colors around a given mean.
/// Returns the average squared distance from the mean.
pub fn oklab_variance(colors: &[Oklab], mean: Oklab) -> f32 {
    if colors.is_empty() {
        return 0.0;
    }
    let total: f32 = colors.iter().map(|c| oklab_distance_sq(*c, mean)).sum();
    total / colors.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rgba_to_oklab_black() {
        let black = rgba_to_oklab(Rgba([0, 0, 0, 255]));
        assert!(black.l.abs() < 0.01);
    }

    #[test]
    fn test_rgba_to_oklab_white() {
        let white = rgba_to_oklab(Rgba([255, 255, 255, 255]));
        assert!((white.l - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_distance_same_color() {
        let c = rgba_to_oklab(Rgba([128, 64, 200, 255]));
        assert!(oklab_distance(c, c) < 1e-6);
    }

    #[test]
    fn test_distance_symmetry() {
        let a = rgba_to_oklab(Rgba([255, 0, 0, 255]));
        let b = rgba_to_oklab(Rgba([0, 0, 255, 255]));
        assert!((oklab_distance(a, b) - oklab_distance(b, a)).abs() < 1e-6);
    }

    #[test]
    fn test_mean_single() {
        let c = Oklab::new(0.5, 0.1, -0.2);
        let mean = oklab_mean(&[c]);
        assert!((mean.l - c.l).abs() < 1e-6);
        assert!((mean.a - c.a).abs() < 1e-6);
        assert!((mean.b - c.b).abs() < 1e-6);
    }

    #[test]
    fn test_variance_uniform() {
        let c = Oklab::new(0.5, 0.1, -0.2);
        let colors = vec![c; 10];
        let mean = oklab_mean(&colors);
        assert!(oklab_variance(&colors, mean) < 1e-6);
    }

    #[test]
    fn test_hyab_symmetry_and_zero() {
        let a = rgba_to_oklab(Rgba([200, 30, 40, 255]));
        let b = rgba_to_oklab(Rgba([20, 60, 220, 255]));
        assert!(oklab_hyab(a, a) < 1e-6);
        assert!((oklab_hyab(a, b) - oklab_hyab(b, a)).abs() < 1e-6);
    }

    #[test]
    fn test_hyab_equals_dl_when_chroma_matches() {
        let a = Oklab::new(0.3, 0.1, -0.05);
        let b = Oklab::new(0.8, 0.1, -0.05);
        assert!((oklab_hyab(a, b) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_is_between_exact_midpoint() {
        let red = rgba_to_oklab(Rgba([255, 0, 0, 255]));
        let blue = rgba_to_oklab(Rgba([0, 0, 255, 255]));
        let blend = rgba_to_oklab(Rgba([127, 0, 127, 255]));
        assert!(is_between_oklab(blend, red, blue, 0.5));
    }

    #[test]
    fn test_is_not_between_same_color() {
        let red = rgba_to_oklab(Rgba([255, 0, 0, 255]));
        assert!(!is_between_oklab(red, red, red, 0.5));
    }

    #[test]
    fn test_is_not_between_endpoint() {
        let red = rgba_to_oklab(Rgba([255, 0, 0, 255]));
        let blue = rgba_to_oklab(Rgba([0, 0, 255, 255]));
        assert!(!is_between_oklab(red, red, blue, 0.5));
    }
}
