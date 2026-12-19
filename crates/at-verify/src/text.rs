//! Text folding and tokenisation used for matching.
//!
//! Folding turns "Faiz artırımı" and "FAIZ ARTIRIMI" into the same string
//! (`"faiz artirimi"`): Turkish-aware lowercasing (`I -> ı`, `İ -> i`), diacritic folding,
//! punctuation stripped, whitespace collapsed. Folding is idempotent.

/// Fold `input` for matching. See the module docs.
pub fn fold(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    let push = |c: char, out: &mut String, pending_space: &mut bool| {
        if *pending_space && !out.is_empty() {
            out.push(' ');
        }
        *pending_space = false;
        out.push(c);
    };
    for c in input.chars() {
        match c {
            // Turkish dotted/dotless i. Both fold to plain 'i' in the end.
            'I' | 'İ' | 'ı' => push('i', &mut out, &mut pending_space),
            _ => {
                for lc in c.to_lowercase() {
                    let f = fold_diacritic(lc);
                    if ('\u{0300}'..='\u{036f}').contains(&f) {
                        // Combining mark (e.g. the dot left by lowercasing 'İ' elsewhere): ignore.
                        continue;
                    }
                    if f.is_alphanumeric() {
                        push(f, &mut out, &mut pending_space);
                    } else {
                        pending_space = true;
                    }
                }
            }
        }
    }
    out
}

fn fold_diacritic(c: char) -> char {
    match c {
        'ç' => 'c',
        'ğ' => 'g',
        'ı' => 'i',
        'ö' | 'ó' | 'ò' | 'ô' | 'õ' => 'o',
        'ş' => 's',
        'ü' | 'ú' | 'ù' | 'û' => 'u',
        'â' | 'á' | 'à' | 'ä' | 'ã' => 'a',
        'î' | 'í' | 'ì' | 'ï' => 'i',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'ñ' => 'n',
        other => other,
    }
}

/// Split folded text into tokens.
pub fn tokens(folded: &str) -> Vec<&str> {
    folded.split(' ').filter(|t| !t.is_empty()).collect()
}

/// Function words (English and Turkish, folded) that carry no topical signal. Turkish suffix
/// fragments left behind by apostrophes ("TCMB'nin" -> "tcmb nin") are included.
const STOPWORDS: &[&str] = &[
    // English
    "a",
    "an",
    "the",
    "of",
    "to",
    "in",
    "on",
    "for",
    "and",
    "or",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "will",
    "would",
    "has",
    "have",
    "had",
    "that",
    "this",
    "with",
    "as",
    "by",
    "at",
    "from",
    "it",
    "its",
    "into",
    "over",
    "after",
    "about",
    "says",
    "said",
    "say",
    "per",
    "than",
    "then",
    "but",
    "also",
    "s",
    "reportedly",
    "sources",
    "report",
    "reports",
    "according",
    // Turkish
    "ve",
    "bir",
    "bu",
    "su",
    "o",
    "icin",
    "ile",
    "de",
    "da",
    "mi",
    "mu",
    "ki",
    "gibi",
    "daha",
    "cok",
    "en",
    "ama",
    "veya",
    "ya",
    "ise",
    "olarak",
    "nin",
    "nun",
    "in",
    "un",
    "dan",
    "den",
    "tan",
    "ten",
    "ye",
    "yi",
    "yu",
    "nda",
    "nde",
    "la",
    "le",
    "ni",
    "nu",
    "iddia",
    "iddialari",
    "iddiasi",
    "haberlere",
    "gore",
    "kaynaklara",
    "sonra",
];

/// True for tokens that should not be used as features.
pub fn is_stopword(tok: &str) -> bool {
    STOPWORDS.contains(&tok)
}

/// One token of a [`Phrase`]: exact word, or prefix when written with a trailing `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PhraseToken {
    text: String,
    prefix: bool,
}

/// A word sequence matched against folded tokens. A trailing `*` on a word makes it a prefix
/// match (`"faiz*"` matches `faiz`, `faizi`, `faizleri`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phrase {
    toks: Vec<PhraseToken>,
}

impl Phrase {
    /// Parse and fold `raw`. Returns `None` if nothing remains (empty or punctuation-only).
    pub fn parse(raw: &str) -> Option<Phrase> {
        let mut toks = Vec::new();
        for word in raw.split_whitespace() {
            let prefix = word.ends_with('*');
            let folded = fold(word.trim_end_matches('*'));
            for part in folded.split(' ').filter(|p| !p.is_empty()) {
                toks.push(PhraseToken {
                    text: part.to_string(),
                    prefix: false,
                });
            }
            if prefix {
                if let Some(last) = toks.last_mut() {
                    last.prefix = true;
                }
            }
        }
        if toks.is_empty() {
            None
        } else {
            Some(Phrase { toks })
        }
    }

    /// Number of tokens, i.e. how many input tokens a match consumes.
    pub fn len(&self) -> usize {
        self.toks.len()
    }

    /// Never true for a parsed phrase; provided for API completeness.
    pub fn is_empty(&self) -> bool {
        self.toks.is_empty()
    }

    /// Does the phrase match `tokens` starting at `pos`?
    pub fn matches_at(&self, tokens: &[&str], pos: usize) -> bool {
        if pos + self.toks.len() > tokens.len() {
            return false;
        }
        self.toks.iter().zip(&tokens[pos..]).all(|(p, t)| {
            if p.prefix {
                t.starts_with(p.text.as_str())
            } else {
                *t == p.text
            }
        })
    }
}

/// A set of phrases, e.g. the denial cues.
#[derive(Debug, Clone, Default)]
pub struct PhraseSet {
    phrases: Vec<Phrase>,
}

impl PhraseSet {
    /// Build from raw strings; entries that fold to nothing are skipped.
    pub fn new<S: AsRef<str>>(raw: &[S]) -> PhraseSet {
        PhraseSet {
            phrases: raw
                .iter()
                .filter_map(|r| Phrase::parse(r.as_ref()))
                .collect(),
        }
    }

    /// Length of the longest phrase matching at `pos`, if any.
    pub fn match_len_at(&self, tokens: &[&str], pos: usize) -> Option<usize> {
        self.phrases
            .iter()
            .filter(|p| p.matches_at(tokens, pos))
            .map(Phrase::len)
            .max()
    }

    /// Does any phrase occur in `tokens`?
    pub fn contains_any(&self, tokens: &[&str]) -> bool {
        (0..tokens.len()).any(|i| self.match_len_at(tokens, i).is_some())
    }

    /// Remove every occurrence of every phrase (leftmost, longest) and return the rest.
    pub fn strip<'a>(&self, tokens: &[&'a str]) -> Vec<&'a str> {
        let mut out = Vec::with_capacity(tokens.len());
        let mut i = 0;
        while i < tokens.len() {
            match self.match_len_at(tokens, i) {
                Some(n) => i += n,
                None => {
                    out.push(tokens[i]);
                    i += 1;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_case_and_diacritics_fold() {
        assert_eq!(fold("Faiz artırımı"), "faiz artirimi");
        assert_eq!(fold("FAİZ ARTIRIMI"), "faiz artirimi");
        assert_eq!(fold("faiz artirimi"), "faiz artirimi");
        assert_eq!(fold("ÇĞİÖŞÜ çğıöşü âîû"), "cgiosu cgiosu aiu");
    }

    #[test]
    fn dotted_capital_i_is_not_decomposed() {
        // Rust's default lowercase of 'İ' yields "i\u{307}"; we must not leave a stray mark.
        assert_eq!(fold("İSTANBUL"), "istanbul");
        assert_eq!(fold("ISPARTA"), "isparta");
    }

    #[test]
    fn punctuation_is_stripped_and_whitespace_collapsed() {
        assert_eq!(
            fold("  TCMB'nin   kararı:\n\t\"sürpriz\"!  "),
            "tcmb nin karari surpriz"
        );
        assert_eq!(fold("ECDSA—broken?"), "ecdsa broken");
        assert_eq!(fold(""), "");
        assert_eq!(fold("...!!!"), "");
    }

    #[test]
    fn numbers_are_kept() {
        assert_eq!(fold("Hike 25 bps"), "hike 25 bps");
    }

    #[test]
    fn folding_is_idempotent() {
        let s = "Merkez Bankası'ndan SÜRPRİZ faiz kararı — İSTANBUL";
        assert_eq!(fold(&fold(s)), fold(s));
    }

    #[test]
    fn phrase_exact_and_prefix_matching() {
        let set = PhraseSet::new(&["dogru degil", "yalanla*", "no plans to"]);
        let t = fold("Bakanlik: haber doğru değil");
        assert!(set.contains_any(&tokens(&t)));
        let t = fold("Bakanlık iddiaları yalanladı");
        assert!(set.contains_any(&tokens(&t)));
        let t = fold("Bank has no plans to hike");
        assert!(set.contains_any(&tokens(&t)));
        let t = fold("Bank hikes after no big plans");
        assert!(!set.contains_any(&tokens(&t)));
    }

    #[test]
    fn phrase_exact_does_not_match_inside_longer_word() {
        let set = PhraseSet::new(&["fake"]);
        assert!(!set.contains_any(&tokens(&fold("fakery and fakes"))));
        assert!(set.contains_any(&tokens(&fold("a FAKE report"))));
    }

    #[test]
    fn strip_removes_longest_leftmost() {
        let set = PhraseSet::new(&["not true", "not"]);
        let t = fold("this is not true really");
        assert_eq!(set.strip(&tokens(&t)), vec!["this", "is", "really"]);
    }

    #[test]
    fn empty_phrases_are_skipped() {
        let set = PhraseSet::new(&["", "  ", "!!!"]);
        assert!(!set.contains_any(&tokens("anything at all")));
    }
}
