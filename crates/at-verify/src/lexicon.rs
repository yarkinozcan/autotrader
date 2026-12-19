//! A small bilingual concept lexicon.
//!
//! A hashing embedder sees `faiz` and `rate` as unrelated strings. The lexicon maps surface
//! forms in both languages to shared concept features (`rate`, `hike`, `central_bank`, ...) that
//! the embedder adds next to the lexical features. It is a deliberately small, curated list and
//! can be replaced or extended through `verify.concepts` in the config.

use serde::{Deserialize, Serialize};

use crate::text::{Phrase, PhraseSet};

/// A named concept and the surface forms (folded; trailing `*` = prefix) that express it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Concept {
    /// Feature name, e.g. `"hike"`.
    pub name: String,
    /// Words or phrases, e.g. `["artir*", "artirim*", "hike*", "raise*"]`.
    pub terms: Vec<String>,
}

fn c(name: &str, terms: &[&str]) -> Concept {
    Concept {
        name: name.to_string(),
        terms: terms.iter().map(|t| t.to_string()).collect(),
    }
}

/// The built-in English/Turkish lexicon.
pub fn default_concepts() -> Vec<Concept> {
    vec![
        c(
            "central_bank",
            &[
                "tcmb",
                "merkez bankasi*",
                "central bank*",
                "turkish central bank",
            ],
        ),
        c("rate", &["faiz*", "rate", "rates", "interest*"]),
        c(
            "hike",
            &[
                "artir*",
                "hike*",
                "raise*",
                "raising",
                "increase*",
                "tighten*",
                "yukselt*",
            ],
        ),
        c(
            "cut",
            &[
                "indirim*", "indir*", "cut", "cuts", "cutting", "lower*", "ease*",
            ],
        ),
        c("quantum", &["kuantum*", "quantum*"]),
        c("computer", &["bilgisayar*", "computer*"]),
        c(
            "break",
            &[
                "kirdi",
                "kiriyor",
                "kirabil*",
                "break*",
                "broke",
                "broken",
                "crack*",
                "compromis*",
            ],
        ),
        c("bitcoin", &["bitcoin*", "btc*"]),
        c("attack", &["saldiri*", "attack*", "strike*", "struck"]),
        c("war", &["savas*", "war", "wars", "conflict*", "catisma*"]),
        c("sanction", &["yaptirim*", "sanction*"]),
        c("ban", &["yasak*", "ban", "bans", "banned", "banning"]),
        c(
            "explosion",
            &["patlama*", "explosion*", "explod*", "blast*", "patla*"],
        ),
        c("nuclear", &["nukleer*", "nuclear*"]),
        c(
            "facility",
            &["tesis*", "facilit*", "plant", "site", "sites"],
        ),
        c(
            "hack",
            &["hack*", "hacklen*", "saldirgan*", "breach*", "exploit*"],
        ),
        c("suspend", &["askiya*", "suspend*", "halt*", "durdur*"]),
        c(
            "expect",
            &[
                "bekleni*",
                "beklen*",
                "expect*",
                "anticipat*",
                "gidecek",
                "likely",
                "muhtemel",
            ],
        ),
    ]
}

/// Compiled lexicon: concept name + phrases.
#[derive(Debug, Clone, Default)]
pub struct Lexicon {
    entries: Vec<(String, PhraseSet)>,
}

impl Lexicon {
    /// Compile `concepts`. Concepts whose terms all fold to nothing are skipped.
    pub fn new(concepts: &[Concept]) -> Lexicon {
        let entries = concepts
            .iter()
            .filter_map(|c| {
                let set = PhraseSet::new(&c.terms);
                if c.terms.iter().any(|t| Phrase::parse(t).is_some()) {
                    Some((c.name.clone(), set))
                } else {
                    None
                }
            })
            .collect();
        Lexicon { entries }
    }

    /// Names of concepts present in `tokens`, in lexicon order, each at most once.
    pub fn concepts_in<'a>(&'a self, tokens: &[&str]) -> Vec<&'a str> {
        self.entries
            .iter()
            .filter(|(_, set)| set.contains_any(tokens))
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{fold, tokens};

    #[test]
    fn bilingual_concepts_line_up() {
        let lex = Lexicon::new(&default_concepts());
        let tr = fold("TCMB faiz artırımına gidecek");
        let en = fold("Central bank expected to hike rates");
        let tr_c = lex.concepts_in(&tokens(&tr));
        let en_c = lex.concepts_in(&tokens(&en));
        for shared in ["central_bank", "rate", "hike"] {
            assert!(tr_c.contains(&shared), "tr missing {shared}: {tr_c:?}");
            assert!(en_c.contains(&shared), "en missing {shared}: {en_c:?}");
        }
    }

    #[test]
    fn prefix_does_not_overmatch_bank() {
        let lex = Lexicon::new(&default_concepts());
        let t = fold("bank of something");
        assert!(!lex.concepts_in(&tokens(&t)).contains(&"ban"));
    }
}
