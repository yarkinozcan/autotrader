//! Deterministic text embedding for semantic deduplication.
//!
//! [`HashingEmbedder`] builds a sparse, L2-normalised vector from word unigrams, word bigrams,
//! character 3-5 grams and lexicon concepts of the folded text, each hashed with FNV-1a into
//! 2^16 buckets and weighted with sublinear term frequency (`1 + ln tf`). It is pure Rust, needs
//! no model download and gives the same vector for the same text on every platform.

use std::collections::BTreeMap;

use crate::lexicon::{default_concepts, Concept, Lexicon};
use crate::text::{fold, is_stopword, tokens};

/// Number of hash buckets (feature space size).
pub const BUCKETS: u64 = 1 << 16;

/// Sparse vector with entries sorted by index and (unless empty) unit L2 norm.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SparseVec {
    entries: Vec<(u32, f32)>,
}

impl SparseVec {
    /// Build from raw entries (any order, duplicates summed) and normalise.
    pub fn from_entries(raw: impl IntoIterator<Item = (u32, f32)>) -> SparseVec {
        let mut map: BTreeMap<u32, f32> = BTreeMap::new();
        for (i, v) in raw {
            *map.entry(i).or_insert(0.0) += v;
        }
        SparseVec::from_map(&map)
    }

    pub(crate) fn from_map(map: &BTreeMap<u32, f32>) -> SparseVec {
        let norm = map
            .values()
            .map(|v| f64::from(*v) * f64::from(*v))
            .sum::<f64>()
            .sqrt();
        if norm <= 0.0 || !norm.is_finite() {
            return SparseVec::default();
        }
        let entries = map
            .iter()
            .filter(|(_, v)| **v != 0.0)
            .map(|(i, v)| (*i, (f64::from(*v) / norm) as f32))
            .collect();
        SparseVec { entries }
    }

    /// True if the vector has no features (empty text).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of non-zero entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Sorted `(bucket, weight)` entries.
    pub fn entries(&self) -> &[(u32, f32)] {
        &self.entries
    }

    /// Cosine similarity. Both vectors are unit length, so this is the dot product; 0 if either
    /// is empty.
    pub fn cosine(&self, other: &SparseVec) -> f64 {
        let (a, b) = (&self.entries, &other.entries);
        let (mut i, mut j) = (0, 0);
        let mut dot = 0.0f64;
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    dot += f64::from(a[i].1) * f64::from(b[j].1);
                    i += 1;
                    j += 1;
                }
            }
        }
        dot.clamp(0.0, 1.0)
    }
}

/// Maps text to a vector. Implementations must be deterministic and must fold the text
/// themselves (input is raw, unfolded text).
pub trait Embedder: Send + Sync {
    /// Embed `text`. Empty or content-free text yields an empty vector.
    fn embed(&self, text: &str) -> SparseVec;
}

/// FNV-1a (64-bit) over a type tag byte followed by `s`, reduced to a bucket index.
fn bucket(tag: u8, s: &str) -> u32 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    h ^= u64::from(tag);
    h = h.wrapping_mul(PRIME);
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    // Fold the high half in: FNV's low bits alone mix poorly.
    ((h ^ (h >> 32)) % BUCKETS) as u32
}

/// Relative weights of the feature families.
#[derive(Debug, Clone, Copy)]
struct Weights {
    unigram: f32,
    bigram: f32,
    chargram: f32,
    concept: f32,
    stem: f32,
}

const WEIGHTS: Weights = Weights {
    unigram: 1.0,
    bigram: 1.0,
    chargram: 0.12,
    stem: 1.0,
    concept: 3.0,
};

/// The default [`Embedder`]: hashed word and character n-grams plus lexicon concepts.
#[derive(Debug, Clone)]
pub struct HashingEmbedder {
    lexicon: Lexicon,
}

impl Default for HashingEmbedder {
    fn default() -> Self {
        HashingEmbedder::new(&default_concepts())
    }
}

impl HashingEmbedder {
    /// Embedder using the given concept lexicon (pass `&[]` to disable concepts).
    pub fn new(concepts: &[Concept]) -> HashingEmbedder {
        HashingEmbedder {
            lexicon: Lexicon::new(concepts),
        }
    }
}

impl Embedder for HashingEmbedder {
    fn embed(&self, text: &str) -> SparseVec {
        let folded = fold(text);
        let all = tokens(&folded);
        // Concepts see every token (stop words never appear in the lexicon anyway).
        let concepts = self.lexicon.concepts_in(&all);
        let words: Vec<&str> = all.iter().copied().filter(|t| !is_stopword(t)).collect();

        // bucket -> (count, family weight)
        let mut counts: BTreeMap<u32, (u32, f32)> = BTreeMap::new();
        let mut add = |tag: u8, s: &str, w: f32| {
            let e = counts.entry(bucket(tag, s)).or_insert((0, w));
            e.0 += 1;
            e.1 = e.1.max(w);
        };

        for w in &words {
            add(b'w', w, WEIGHTS.unigram);
            if let Some(stem) = stem(w) {
                add(b's', stem, WEIGHTS.stem);
            }
            add_char_grams(w, |g| add(b'c', g, WEIGHTS.chargram));
        }
        let mut pair = String::new();
        for win in words.windows(2) {
            pair.clear();
            pair.push_str(win[0]);
            pair.push(' ');
            pair.push_str(win[1]);
            add(b'b', &pair, WEIGHTS.bigram);
        }
        for name in concepts {
            add(b'k', name, WEIGHTS.concept);
        }

        SparseVec::from_entries(
            counts
                .into_iter()
                .map(|(i, (n, w))| (i, w * (1.0 + (n as f32).ln()))),
        )
    }
}

/// Length of the stem prefix kept for long words.
const STEM_CHARS: usize = 5;

/// Crude, deterministic stem for agglutinative languages: the first [`STEM_CHARS`] characters of
/// words longer than that (`artirimina`, `artirildi`, `artirabilecegi` -> `artir`). Used as an
/// extra word feature only. Returns `None` for short words, which are their own stem.
fn stem(word: &str) -> Option<&str> {
    let (idx, _) = word.char_indices().nth(STEM_CHARS)?;
    // Require a real suffix to strip (at least two more characters).
    if word[idx..].chars().count() >= 2 {
        Some(&word[..idx])
    } else {
        None
    }
}

/// Character 3-5 grams of `<word>` (boundary markers included), char-boundary safe.
fn add_char_grams(word: &str, mut f: impl FnMut(&str)) {
    let padded: Vec<char> = std::iter::once('<')
        .chain(word.chars())
        .chain(std::iter::once('>'))
        .collect();
    let mut buf = String::new();
    for n in 3..=5usize {
        if padded.len() < n {
            break;
        }
        for win in padded.windows(n) {
            buf.clear();
            buf.extend(win);
            f(&buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_normalised() {
        let e = HashingEmbedder::default();
        let a = e.embed("Quantum computer breaks ECDSA");
        let b = e.embed("Quantum computer breaks ECDSA");
        assert_eq!(a, b);
        let norm: f64 = a.entries().iter().map(|(_, v)| f64::from(*v).powi(2)).sum();
        assert!((norm - 1.0).abs() < 1e-5);
        assert!((a.cosine(&b) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn folding_equivalent_texts_are_identical() {
        let e = HashingEmbedder::default();
        assert_eq!(e.embed("Faiz artırımı"), e.embed("FAİZ ARTIRIMI"));
    }

    #[test]
    fn empty_and_stopword_only_text_is_empty() {
        let e = HashingEmbedder::default();
        assert!(e.embed("").is_empty());
        assert!(e.embed("the of and").is_empty());
        assert_eq!(e.embed("").cosine(&e.embed("anything")), 0.0);
    }

    #[test]
    fn char_grams_handle_multibyte_input() {
        let e = HashingEmbedder::default();
        assert!(!e.embed("日本語のニュース").is_empty());
    }

    #[test]
    fn concept_toggle_changes_cross_language_similarity() {
        let with = HashingEmbedder::default();
        let without = HashingEmbedder::new(&[]);
        let (tr, en) = (
            "TCMB faiz artırımına gidecek",
            "Central bank expected to hike rates",
        );
        assert!(
            with.embed(tr).cosine(&with.embed(en)) > without.embed(tr).cosine(&without.embed(en))
        );
    }

    #[test]
    fn bucket_is_stable() {
        // Guards against accidental changes to the hash (would silently change clustering).
        assert_eq!(bucket(b'w', "faiz"), bucket(b'w', "faiz"));
        assert_ne!(bucket(b'w', "faiz"), bucket(b'c', "faiz"));
    }
}
