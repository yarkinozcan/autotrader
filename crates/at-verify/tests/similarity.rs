//! Threshold tuning: realistic paraphrase pairs (EN, TR, mixed) versus unrelated and
//! confusable-but-different pairs. `cargo test -p at-verify --test similarity -- --nocapture`
//! prints the measured similarities.

use at_verify::{Embedder, HashingEmbedder, VerifyConfig};

/// Same-event pairs, same language.
const PARAPHRASES: &[(&str, &str)] = &[
    // Turkish
    (
        "TCMB faiz artırımına gidecek",
        "Merkez Bankası'nın faizi artırması bekleniyor",
    ),
    (
        "TCMB faiz artırımına gidecek",
        "Merkez Bankası faiz artırımı yapacak: kulis",
    ),
    (
        "TCMB sürpriz faiz artırımı yapacak",
        "TCMB faiz artırımına gidecek iddiası",
    ),
    (
        "Merkez Bankası politika faizini artıracak",
        "TCMB politika faizini yükseltecek, kaynaklar",
    ),
    (
        "Kuantum bilgisayar ECDSA'yı kırdı",
        "ECDSA şifrelemesi kuantum bilgisayarla kırıldı",
    ),
    (
        "Kuantum bilgisayar ECDSA'yı kırdı iddiası",
        "Bitcoin'in ECDSA imzaları kuantum bilgisayarla kırıldı",
    ),
    (
        "İran'da büyük patlama, tesis hedef alındı",
        "İran'da tesise saldırı: büyük patlama yaşandı",
    ),
    (
        "Merkez Bankası faiz indirimine gidiyor",
        "TCMB faizi indirecek, piyasada beklenti güçlendi",
    ),
    // English
    (
        "Central bank expected to hike rates",
        "Central bank set to raise interest rates, sources say",
    ),
    (
        "Central bank expected to hike rates",
        "Rate hike expected from the central bank",
    ),
    (
        "Quantum computer breaks ECDSA",
        "ECDSA broken by quantum computer, researchers claim",
    ),
    (
        "Quantum computer breaks ECDSA",
        "Researchers say a quantum computer has broken ECDSA signatures",
    ),
    (
        "Quantum computer breaks ECDSA",
        "ECDSA cracked: quantum computer recovers private key",
    ),
    (
        "Explosion reported at Iranian nuclear facility",
        "Blast at Iran nuclear site, state media report",
    ),
    (
        "Fed to cut interest rates in March, sources say",
        "Federal Reserve expected to lower rates in March",
    ),
    (
        "Binance hacked, withdrawals suspended",
        "Binance suspends withdrawals after hack",
    ),
];

/// Cross-language pairs of the same event (supported through the concept lexicon only).
const CROSS_LANGUAGE: &[(&str, &str)] = &[
    (
        "TCMB faiz artırımına gidecek",
        "Central bank expected to hike rates",
    ),
    (
        "TCMB faiz artırımına gidecek",
        "TCMB expected to hike interest rates",
    ),
    (
        "Kuantum bilgisayar ECDSA'yı kırdı",
        "Quantum computer breaks ECDSA",
    ),
    (
        "Merkez Bankası faiz indirimine gidiyor",
        "Central bank to cut interest rates",
    ),
];

/// Clearly different events.
const UNRELATED: &[(&str, &str)] = &[
    (
        "TCMB faiz artırımına gidecek",
        "Kuantum bilgisayar ECDSA'yı kırdı",
    ),
    (
        "Central bank expected to hike rates",
        "Quantum computer breaks ECDSA",
    ),
    (
        "Central bank expected to hike rates",
        "Explosion reported at Iranian nuclear facility",
    ),
    (
        "Binance hacked, withdrawals suspended",
        "Fed to cut interest rates in March, sources say",
    ),
    (
        "THY yeni uçak siparişi verdi",
        "Altın ons fiyatı rekor kırdı",
    ),
    (
        "Apple unveils new iPhone with faster chip",
        "Oil prices fall as OPEC raises output",
    ),
    (
        "Ethereum ağ güncellemesi tamamlandı",
        "Merkez Bankası faiz indirimine gidiyor",
    ),
    (
        "Tesla quarterly deliveries beat estimates",
        "Quantum computer breaks ECDSA",
    ),
    (
        "ASELS yeni savunma ihalesini kazandı",
        "TUPRS rafineri bakım çalışmasına girdi",
    ),
];

/// Same topic, different event (must preferably stay apart; reported, not gated tightly).
const CONFUSABLE: &[(&str, &str)] = &[
    (
        "TCMB faiz artırımına gidecek",
        "Fed faiz artırımına gidecek",
    ),
    (
        "Central bank expected to hike rates",
        "Central bank expected to cut rates",
    ),
    (
        "Quantum computer breaks ECDSA",
        "Quantum computer breaks RSA",
    ),
];

fn sims(pairs: &[(&str, &str)]) -> Vec<(f64, &'static str)> {
    let e = HashingEmbedder::default();
    pairs
        .iter()
        .map(|(a, b)| (e.embed(a).cosine(&e.embed(b)), ""))
        .collect()
}

fn report(name: &str, pairs: &[(&str, &str)]) -> (f64, f64) {
    let s = sims(pairs);
    println!("--- {name}");
    for ((a, b), (v, _)) in pairs.iter().zip(&s) {
        println!("{v:.3}  {a}  |  {b}");
    }
    let min = s.iter().map(|x| x.0).fold(f64::MAX, f64::min);
    let max = s.iter().map(|x| x.0).fold(f64::MIN, f64::max);
    println!("range {min:.3} .. {max:.3}");
    (min, max)
}

#[test]
fn measure_and_separate() {
    let thr = VerifyConfig::default().similarity_threshold;
    let (p_min, _) = report("paraphrases", PARAPHRASES);
    let (c_min, _) = report("cross-language", CROSS_LANGUAGE);
    let (_, u_max) = report("unrelated", UNRELATED);
    let (_, f_max) = report("confusable", CONFUSABLE);
    println!("threshold {thr}");
    let _ = (c_min, f_max);
    assert!(
        p_min >= thr + 0.03,
        "paraphrase min {p_min} too close to threshold {thr}"
    );
    assert!(
        u_max <= thr - 0.15,
        "unrelated max {u_max} too close to threshold {thr}"
    );
}

/// Full articles (title, body) about the same event, as the engine embeds them.
/// `(title, body)`.
type Article = (&'static str, &'static str);

const ARTICLE_PAIRS: &[(Article, Article)] = &[
    (
        ("TCMB faiz artırımına gidecek", "Kulis bilgilerine göre Türkiye Cumhuriyet Merkez Bankası yarınki toplantıda politika faizini 250 baz puan artırmayı değerlendiriyor. Enflasyon beklentilerindeki bozulma kararın arkasındaki ana neden olarak gösteriliyor."),
        ("Merkez Bankası politika faizini yükseltecek", "Türkiye Cumhuriyet Merkez Bankası'nın yarınki PPK toplantısında politika faizini 250 baz puan yükseltmesi bekleniyor. Kaynaklar enflasyon beklentilerindeki bozulmaya dikkat çekti."),
    ),
    (
        ("Central bank expected to hike rates", "Turkey's central bank is expected to raise its policy rate by 250 basis points at tomorrow's meeting, sources said, as inflation expectations deteriorated."),
        ("Turkish central bank set to raise interest rates", "Sources say the central bank will hike its policy rate by 250 basis points tomorrow after inflation expectations worsened, according to people familiar with the matter."),
    ),
    (
        ("Quantum computer breaks ECDSA", "Researchers claim a quantum computer has recovered a private key from an ECDSA signature, raising concerns for Bitcoin and Ethereum wallets that rely on the secp256k1 curve."),
        ("ECDSA cracked by quantum machine, preprint says", "A new preprint says a quantum computer recovered a secp256k1 private key from an ECDSA signature. The claim, if true, threatens Bitcoin and Ethereum wallet security."),
    ),
    (
        ("Kuantum bilgisayar ECDSA'yı kırdı", "Araştırmacılar kuantum bilgisayarın ECDSA imzasından özel anahtarı çıkardığını öne sürdü. İddia Bitcoin ve Ethereum cüzdanlarının güvenliği konusunda endişe yarattı."),
        ("ECDSA şifrelemesi kuantum bilgisayarla kırıldı iddiası", "Yayımlanan ön baskıya göre kuantum bilgisayar, secp256k1 eğrisi üzerindeki bir ECDSA imzasından özel anahtarı elde etti. Bitcoin cüzdanlarının güvenliği tartışılıyor."),
    ),
];

/// Full articles about unrelated events that share generic financial vocabulary.
const ARTICLE_UNRELATED: &[(Article, Article)] = &[
    (
        ("TCMB faiz artırımına gidecek", "Kulis bilgilerine göre Merkez Bankası yarınki toplantıda politika faizini 250 baz puan artırmayı değerlendiriyor. Enflasyon beklentilerindeki bozulma kararın arkasındaki ana neden olarak gösteriliyor."),
        ("THY yeni uçak siparişi verdi", "Türk Hava Yolları 50 adet dar gövdeli uçak için sipariş verdi. Şirket açıklamasında filo yenileme programının piyasa beklentilerine uygun olduğunu ve teslimatların 2028'de başlayacağını bildirdi."),
    ),
    (
        ("Quantum computer breaks ECDSA", "Researchers claim a quantum computer has recovered a private key from an ECDSA signature, raising concerns for Bitcoin and Ethereum wallets that rely on the secp256k1 curve."),
        ("Oil falls as OPEC+ agrees output increase", "Oil prices fell more than 2% on Monday after OPEC+ agreed to raise output, raising concerns about oversupply and weaker demand growth in the second half, analysts said."),
    ),
    (
        ("Central bank expected to hike rates", "Turkey's central bank is expected to raise its policy rate by 250 basis points at tomorrow's meeting, sources said, as inflation expectations deteriorated."),
        ("Apple shares rise after record iPhone sales", "Apple shares rose 3% in premarket trading after the company reported record iPhone sales, with analysts saying demand growth in emerging markets exceeded expectations."),
    ),
    (
        ("Binance hacked, withdrawals suspended", "Binance said it suspended withdrawals after detecting unauthorised access to a hot wallet. The exchange said user funds are covered and an investigation is under way."),
        ("Altın ons fiyatı rekor kırdı", "Altının ons fiyatı jeopolitik risklerin artmasıyla rekor seviyeye çıktı. Analistler yatırımcıların güvenli liman talebinin sürdüğünü ve faiz beklentilerinin fiyatları desteklediğini belirtti."),
    ),
];

#[test]
fn measure_articles() {
    let e = HashingEmbedder::default();
    let text = |(t, b): Article| format!("{t} {}", b.chars().take(600).collect::<String>());
    let thr = VerifyConfig::default().similarity_threshold;
    let mut same = vec![];
    let mut diff = vec![];
    for (a, b) in ARTICLE_PAIRS {
        let s = e.embed(&text(*a)).cosine(&e.embed(&text(*b)));
        println!("article same {s:.3}  {}", a.0);
        same.push(s);
    }
    for (a, b) in ARTICLE_UNRELATED {
        let s = e.embed(&text(*a)).cosine(&e.embed(&text(*b)));
        println!("article unrelated {s:.3}  {} | {}", a.0, b.0);
        diff.push(s);
    }
    let same_min = same.iter().cloned().fold(f64::MAX, f64::min);
    let diff_max = diff.iter().cloned().fold(f64::MIN, f64::max);
    println!("articles: same min {same_min:.3}, unrelated max {diff_max:.3}, threshold {thr}");
    assert!(same_min >= thr + 0.05);
    assert!(diff_max <= thr - 0.06);
}
