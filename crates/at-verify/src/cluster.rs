//! Centroids and nearest-event matching.

use std::collections::BTreeMap;

use crate::embed::SparseVec;

/// Running mean of member vectors. The mean is kept as a running sum; cosine similarity is
/// scale-free so the normalised sum is the normalised mean.
#[derive(Debug, Clone, Default)]
pub struct Centroid {
    sum: BTreeMap<u32, f32>,
    members: u32,
    unit: SparseVec,
}

impl Centroid {
    /// Centroid of a single vector.
    pub fn from_vec(v: &SparseVec) -> Centroid {
        let mut c = Centroid::default();
        c.add(v);
        c
    }

    /// Add a member vector.
    pub fn add(&mut self, v: &SparseVec) {
        for (i, w) in v.entries() {
            *self.sum.entry(*i).or_insert(0.0) += *w;
        }
        self.members += 1;
        self.unit = SparseVec::from_map(&self.sum);
    }

    /// Number of members added.
    pub fn members(&self) -> u32 {
        self.members
    }

    /// Cosine similarity of `v` to the centroid.
    pub fn similarity(&self, v: &SparseVec) -> f64 {
        self.unit.cosine(v)
    }
}

/// Best candidate by similarity. Candidates must be supplied in a deterministic order; the first
/// of equally good candidates wins. Returns `(key, similarity)` of the best candidate with
/// similarity `>= threshold`.
pub fn best_match<'a, K: Copy>(
    candidates: impl Iterator<Item = (K, &'a Centroid)>,
    v: &SparseVec,
    threshold: f64,
) -> Option<(K, f64)> {
    let mut best: Option<(K, f64)> = None;
    for (k, c) in candidates {
        let s = c.similarity(v);
        if s >= threshold && best.is_none_or(|(_, bs)| s > bs) {
            best = Some((k, s));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(e: &[(u32, f32)]) -> SparseVec {
        SparseVec::from_entries(e.iter().copied())
    }

    #[test]
    fn centroid_similarity_of_members() {
        let a = v(&[(1, 1.0), (2, 1.0)]);
        let b = v(&[(1, 1.0), (3, 1.0)]);
        let c = Centroid::from_vec(&a);
        assert!((c.similarity(&a) - 1.0).abs() < 1e-6);
        let mut c2 = c.clone();
        c2.add(&b);
        assert_eq!(c2.members(), 2);
        assert!(c2.similarity(&b) > c.similarity(&b));
    }

    #[test]
    fn best_match_respects_threshold_and_order() {
        let a = Centroid::from_vec(&v(&[(1, 1.0)]));
        let b = Centroid::from_vec(&v(&[(1, 1.0)]));
        let far = Centroid::from_vec(&v(&[(9, 1.0)]));
        let q = v(&[(1, 1.0)]);
        let cands = [(0u64, &a), (1, &b), (2, &far)];
        assert_eq!(best_match(cands.into_iter(), &q, 0.5).map(|m| m.0), Some(0));
        let cands = [(2u64, &far)];
        assert!(best_match(cands.into_iter(), &q, 0.5).is_none());
    }
}
