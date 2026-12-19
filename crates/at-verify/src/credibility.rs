//! Source credibility learning (Beta-Bernoulli) and noisy-OR combination.

use std::collections::BTreeMap;

/// Beta(alpha, beta) belief about a source's accuracy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Beta {
    /// Pseudo-count of accurate reports.
    pub alpha: f64,
    /// Pseudo-count of inaccurate reports.
    pub beta: f64,
}

impl Beta {
    /// Prior with mean `cred` and strength `k` (`alpha = cred*k`, `beta = (1-cred)*k`).
    pub fn from_prior(cred: f64, k: f64) -> Beta {
        let c = cred.clamp(0.0, 1.0);
        Beta {
            alpha: c * k,
            beta: (1.0 - c) * k,
        }
    }

    /// Posterior mean `alpha / (alpha + beta)`.
    pub fn weight(&self) -> f64 {
        let n = self.alpha + self.beta;
        if n <= 0.0 {
            0.0
        } else {
            self.alpha / n
        }
    }

    /// Record one outcome.
    pub fn update(&mut self, accurate: bool) {
        if accurate {
            self.alpha += 1.0;
        } else {
            self.beta += 1.0;
        }
    }
}

/// Per-source-id Beta beliefs, created lazily from the registry prior.
#[derive(Debug, Clone, Default)]
pub struct CredibilityBook {
    k: f64,
    sources: BTreeMap<String, Beta>,
}

impl CredibilityBook {
    /// New book with prior strength `k`.
    pub fn new(k: f64) -> CredibilityBook {
        CredibilityBook {
            k,
            sources: BTreeMap::new(),
        }
    }

    /// Create the entry for `source_id` from `prior` if it does not exist yet.
    pub fn ensure(&mut self, source_id: &str, prior: f64) {
        if !self.sources.contains_key(source_id) {
            self.sources
                .insert(source_id.to_string(), Beta::from_prior(prior, self.k));
        }
    }

    /// Current weight; 0 for a source never seen (fail closed).
    pub fn weight(&self, source_id: &str) -> f64 {
        self.sources.get(source_id).map_or(0.0, Beta::weight)
    }

    /// Every learned belief as `(source_id, [alpha, beta])`, sorted by id.
    pub fn entries(&self) -> Vec<(String, [f64; 2])> {
        self.sources
            .iter()
            .map(|(k, b)| (k.clone(), [b.alpha, b.beta]))
            .collect()
    }

    /// Restore a learned belief (from [`CredibilityBook::entries`]). Invalid values are ignored.
    pub fn restore(&mut self, source_id: &str, alpha: f64, beta: f64) -> bool {
        if alpha.is_finite()
            && beta.is_finite()
            && alpha >= 0.0
            && beta >= 0.0
            && alpha + beta > 0.0
        {
            self.sources
                .insert(source_id.to_string(), Beta { alpha, beta });
            true
        } else {
            false
        }
    }

    /// Record an outcome for `source_id` (no-op if unknown).
    pub fn update(&mut self, source_id: &str, accurate: bool) {
        if let Some(b) = self.sources.get_mut(source_id) {
            b.update(accurate);
        }
    }
}

/// `1 - prod(1 - w)` over independent weights, clamped to `[0, 1]`. Empty input gives 0.
pub fn noisy_or(weights: impl IntoIterator<Item = f64>) -> f64 {
    let miss: f64 = weights
        .into_iter()
        .map(|w| 1.0 - w.clamp(0.0, 1.0))
        .product();
    (1.0 - miss).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_mean_matches_credibility() {
        let b = Beta::from_prior(0.7, 20.0);
        assert!((b.alpha - 14.0).abs() < 1e-12 && (b.beta - 6.0).abs() < 1e-12);
        assert!((b.weight() - 0.7).abs() < 1e-12);
    }

    #[test]
    fn updates_move_weight_the_right_way() {
        let mut book = CredibilityBook::new(20.0);
        book.ensure("s", 0.6);
        let w0 = book.weight("s");
        book.update("s", true);
        let w1 = book.weight("s");
        assert!(w1 > w0);
        book.update("s", false);
        book.update("s", false);
        assert!(book.weight("s") < w1);
    }

    #[test]
    fn ensure_does_not_reset_learning() {
        let mut book = CredibilityBook::new(20.0);
        book.ensure("s", 0.6);
        book.update("s", false);
        let w = book.weight("s");
        book.ensure("s", 0.6);
        assert_eq!(book.weight("s"), w);
    }

    #[test]
    fn unknown_source_has_zero_weight() {
        let mut book = CredibilityBook::new(20.0);
        assert_eq!(book.weight("ghost"), 0.0);
        book.update("ghost", true); // must not panic or create
        assert_eq!(book.weight("ghost"), 0.0);
    }

    #[test]
    fn noisy_or_properties() {
        assert_eq!(noisy_or([]), 0.0);
        assert!((noisy_or([0.5]) - 0.5).abs() < 1e-12);
        assert!((noisy_or([0.5, 0.5]) - 0.75).abs() < 1e-12);
        assert!(noisy_or([0.3, 0.3]) > 0.3);
        assert_eq!(noisy_or([1.0, 0.2]), 1.0);
    }
}
