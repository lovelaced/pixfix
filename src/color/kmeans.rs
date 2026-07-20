//! Weighted, seeded k-means clustering in OKLAB space.
//!
//! Points are unique colors weighted by their pixel counts — clustering the
//! histogram instead of raw pixels is exact, orders of magnitude faster on
//! post-snap images (a few hundred uniques), and keeps rare-but-structural
//! colors (1px outlines) from being dropped by subsampling. All randomness
//! comes from a caller-provided seed via ChaCha8, so identical inputs
//! produce identical palettes on every run and platform.

use palette::Oklab;
use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use crate::color::oklab::oklab_distance_sq;

/// Configuration for a weighted k-means run.
#[derive(Debug, Clone)]
pub struct KmeansConfig {
    /// Total number of centroids, INCLUDING pinned ones.
    pub k: usize,
    /// Maximum Lloyd's iterations.
    pub max_iterations: usize,
    /// RNG seed; the only source of randomness.
    pub seed: u64,
}

/// Result of a weighted k-means run.
#[derive(Debug, Clone)]
pub struct KmeansResult {
    /// Centroids; pinned ones occupy indices `0..pinned.len()` unchanged.
    pub centroids: Vec<Oklab>,
    /// Per input point: index into `centroids`.
    pub assignments: Vec<usize>,
}

/// Weighted k-means++ / Lloyd's over unique colors.
///
/// - Init: k-means++ with a running min-distance array (O(n·k)), sampling
///   probability proportional to `weight · min_dist²`.
/// - `pinned` centroids participate in assignment and in the init distance
///   field but are never moved by the update step (dither-pair colors).
/// - Empty clusters are reseeded at the point with the largest weighted
///   distance to its centroid, so `k` requested colors means `k` effective
///   colors whenever the input has that many distinct points.
pub fn kmeans_weighted(
    points: &[Oklab],
    weights: &[u32],
    pinned: &[Oklab],
    config: &KmeansConfig,
) -> KmeansResult {
    assert_eq!(points.len(), weights.len());
    if points.is_empty() || config.k == 0 {
        return KmeansResult {
            centroids: pinned.to_vec(),
            assignments: Vec::new(),
        };
    }

    let k = config
        .k
        .clamp(pinned.len().min(config.k), points.len().max(pinned.len()));
    let n_pinned = pinned.len().min(k);
    let mut rng = ChaCha8Rng::seed_from_u64(config.seed);

    // ---- k-means++ init with running min-distance array ----
    let mut centroids: Vec<Oklab> = pinned[..n_pinned].to_vec();
    let mut min_dist: Vec<f32> = if centroids.is_empty() {
        vec![f32::MAX; points.len()]
    } else {
        points
            .iter()
            .map(|p| {
                centroids
                    .iter()
                    .map(|c| oklab_distance_sq(*p, *c))
                    .fold(f32::MAX, f32::min)
            })
            .collect()
    };

    if centroids.is_empty() {
        // First centroid: the heaviest point (deterministic, and a sensible
        // anchor for pixel art where the dominant color matters most).
        let first = weights
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(&a.0)))
            .map(|(i, _)| i)
            .unwrap();
        centroids.push(points[first]);
        for (i, p) in points.iter().enumerate() {
            min_dist[i] = oklab_distance_sq(*p, points[first]);
        }
    }

    while centroids.len() < k {
        let total: f64 = points
            .iter()
            .enumerate()
            .map(|(i, _)| weights[i] as f64 * min_dist[i] as f64)
            .sum();
        if total <= 0.0 {
            break; // All points coincide with existing centroids
        }
        let threshold = rng.random::<f64>() * total;
        let mut cumulative = 0.0f64;
        let mut chosen = points.len() - 1;
        for i in 0..points.len() {
            cumulative += weights[i] as f64 * min_dist[i] as f64;
            if cumulative >= threshold {
                chosen = i;
                break;
            }
        }
        let c = points[chosen];
        centroids.push(c);
        for (i, p) in points.iter().enumerate() {
            let d = oklab_distance_sq(*p, c);
            if d < min_dist[i] {
                min_dist[i] = d;
            }
        }
    }
    let k = centroids.len();

    // ---- Lloyd's iterations ----
    let mut assignments = vec![0usize; points.len()];
    for _iter in 0..config.max_iterations {
        // Assignment
        let mut changed = false;
        for (i, p) in points.iter().enumerate() {
            let nearest = nearest_centroid(*p, &centroids);
            if nearest != assignments[i] {
                assignments[i] = nearest;
                changed = true;
            }
        }

        // Update (free centroids only)
        let mut sums = vec![(0.0f64, 0.0f64, 0.0f64, 0.0f64); k];
        for (i, p) in points.iter().enumerate() {
            let c = assignments[i];
            let w = weights[i] as f64;
            sums[c].0 += p.l as f64 * w;
            sums[c].1 += p.a as f64 * w;
            sums[c].2 += p.b as f64 * w;
            sums[c].3 += w;
        }

        let mut reseeded = false;
        for c in n_pinned..k {
            if sums[c].3 > 0.0 {
                let w = sums[c].3;
                centroids[c] = Oklab::new(
                    (sums[c].0 / w) as f32,
                    (sums[c].1 / w) as f32,
                    (sums[c].2 / w) as f32,
                );
            } else {
                // Empty cluster: reseed at the point farthest (weighted)
                // from its current centroid.
                let far = points
                    .iter()
                    .enumerate()
                    .max_by(|(i, p), (j, q)| {
                        let di = weights[*i] as f64
                            * oklab_distance_sq(**p, centroids[assignments[*i]]) as f64;
                        let dj = weights[*j] as f64
                            * oklab_distance_sq(**q, centroids[assignments[*j]]) as f64;
                        di.total_cmp(&dj).then(j.cmp(i))
                    })
                    .map(|(i, _)| i)
                    .unwrap();
                centroids[c] = points[far];
                reseeded = true;
            }
        }

        if !changed && !reseeded {
            break; // Converged
        }
    }

    KmeansResult {
        centroids,
        assignments,
    }
}

/// Per cluster, the index of the member minimizing the weighted sum of
/// squared distances to the other members (tie-break: heavier point, then
/// lower index). `None` for clusters with no members.
pub fn weighted_medoids(
    points: &[Oklab],
    weights: &[u32],
    assignments: &[usize],
    k: usize,
) -> Vec<Option<usize>> {
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (i, &c) in assignments.iter().enumerate() {
        if c < k {
            members[c].push(i);
        }
    }

    members
        .iter()
        .map(|cluster| {
            if cluster.is_empty() {
                return None;
            }
            cluster
                .iter()
                .map(|&i| {
                    let cost: f64 = cluster
                        .iter()
                        .map(|&j| {
                            weights[j] as f64 * oklab_distance_sq(points[i], points[j]) as f64
                        })
                        .sum();
                    (i, cost)
                })
                .min_by(|a, b| {
                    a.1.total_cmp(&b.1)
                        .then(weights[b.0].cmp(&weights[a.0]))
                        .then(a.0.cmp(&b.0))
                })
                .map(|(i, _)| i)
        })
        .collect()
}

/// Find the index of the nearest centroid to a given color.
pub fn nearest_centroid(color: Oklab, centroids: &[Oklab]) -> usize {
    centroids
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            oklab_distance_sq(color, **a).total_cmp(&oklab_distance_sq(color, **b))
        })
        .map(|(i, _)| i)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(k: usize) -> KmeansConfig {
        KmeansConfig {
            k,
            max_iterations: 50,
            seed: 0,
        }
    }

    #[test]
    fn test_kmeans_two_clusters() {
        let points = vec![Oklab::new(0.3, 0.0, 0.0), Oklab::new(0.7, 0.0, 0.0)];
        let weights = vec![50, 50];
        let result = kmeans_weighted(&points, &weights, &[], &config(2));
        assert_eq!(result.centroids.len(), 2);

        let mut ls: Vec<f32> = result.centroids.iter().map(|c| c.l).collect();
        ls.sort_by(f32::total_cmp);
        assert!((ls[0] - 0.3).abs() < 0.05);
        assert!((ls[1] - 0.7).abs() < 0.05);
    }

    #[test]
    fn test_same_seed_identical_output() {
        let points: Vec<Oklab> = (0..200)
            .map(|i| Oklab::new(i as f32 / 200.0, (i % 7) as f32 * 0.01, 0.0))
            .collect();
        let weights: Vec<u32> = (0..200).map(|i| 1 + (i % 13)).collect();
        let a = kmeans_weighted(&points, &weights, &[], &config(8));
        let b = kmeans_weighted(&points, &weights, &[], &config(8));
        assert_eq!(a.centroids, b.centroids);
        assert_eq!(a.assignments, b.assignments);
    }

    #[test]
    fn test_weighted_mean_exact() {
        // k=1: centroid must be the weighted mean.
        let points = vec![Oklab::new(0.0, 0.0, 0.0), Oklab::new(1.0, 0.0, 0.0)];
        let weights = vec![999, 1];
        let result = kmeans_weighted(&points, &weights, &[], &config(1));
        assert!((result.centroids[0].l - 0.001).abs() < 1e-4);
    }

    #[test]
    fn test_rare_structural_color_survives() {
        // 500 pixels of one color, 3 pixels of a far-away outline color:
        // with k=2 the outline must claim its own centroid (the defect the
        // old 10k random subsample could not guarantee).
        let points = vec![Oklab::new(0.8, 0.05, 0.05), Oklab::new(0.05, 0.0, 0.0)];
        let weights = vec![500, 3];
        let result = kmeans_weighted(&points, &weights, &[], &config(2));
        let has_outline = result
            .centroids
            .iter()
            .any(|c| oklab_distance_sq(*c, points[1]) < 1e-4);
        assert!(has_outline, "outline color lost: {:?}", result.centroids);
    }

    #[test]
    fn test_empty_cluster_reseeded() {
        // Three distinct points, k=3: every centroid must land on a distinct
        // point even though two points are heavy and one is far away.
        let points = vec![
            Oklab::new(0.2, 0.0, 0.0),
            Oklab::new(0.21, 0.0, 0.0),
            Oklab::new(0.9, 0.2, 0.1),
        ];
        let weights = vec![1000, 900, 1];
        let result = kmeans_weighted(&points, &weights, &[], &config(3));
        let mut sorted: Vec<f32> = result.centroids.iter().map(|c| c.l).collect();
        sorted.sort_by(f32::total_cmp);
        sorted.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        assert_eq!(sorted.len(), 3, "expected 3 distinct centroids");
    }

    #[test]
    fn test_pinned_centroids_never_move() {
        let pin_a = Oklab::new(0.1, 0.02, 0.02);
        let pin_b = Oklab::new(0.9, -0.02, 0.03);
        let points: Vec<Oklab> = (0..50)
            .map(|i| Oklab::new(0.3 + (i as f32) * 0.005, 0.0, 0.0))
            .collect();
        let weights = vec![1u32; 50];
        let result = kmeans_weighted(&points, &weights, &[pin_a, pin_b], &config(4));
        assert_eq!(result.centroids[0], pin_a);
        assert_eq!(result.centroids[1], pin_b);
        assert_eq!(result.centroids.len(), 4);
    }

    #[test]
    fn test_weighted_medoids_returns_member_indices() {
        let points = vec![
            Oklab::new(0.1, 0.0, 0.0),
            Oklab::new(0.15, 0.0, 0.0),
            Oklab::new(0.8, 0.0, 0.0),
        ];
        let weights = vec![10, 1, 5];
        let result = kmeans_weighted(&points, &weights, &[], &config(2));
        let medoids = weighted_medoids(&points, &weights, &result.assignments, 2);
        for (c, m) in medoids.iter().enumerate() {
            let idx = m.expect("cluster has members");
            assert_eq!(result.assignments[idx], c);
        }
    }

    #[test]
    fn test_nearest_centroid() {
        let centroids = vec![Oklab::new(0.2, 0.0, 0.0), Oklab::new(0.8, 0.0, 0.0)];
        assert_eq!(nearest_centroid(Oklab::new(0.25, 0.0, 0.0), &centroids), 0);
        assert_eq!(nearest_centroid(Oklab::new(0.75, 0.0, 0.0), &centroids), 1);
    }
}
