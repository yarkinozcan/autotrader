//! Price history for studying what comes before big crypto rises: one year of hourly BtcTurk
//! bars for every lira coin, stored **in US dollars** (each bar divided by USDT/TRY of the same
//! hour) as `<data_dir>/research/crypto-usd/<PAIR>.csv`. The USDT/TRY bars themselves are kept
//! in `<data_dir>/research/usdttry.csv`, refreshed hourly for the dashboard's dollar figures.
//! Read-only public endpoints, polled gently.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use at_core::HttpClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const TICKER: &str = "https://api.btcturk.com/api/v2/ticker";
const KLINES: &str = "https://graph-api.btcturk.com/v1/klines/history";
const RATE_PAIR: &str = "USDTTRY";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchConfig {
    /// Download the coin history once, and keep the USDT/TRY rate up to date.
    #[serde(default)]
    pub crypto_history: bool,
}

/// hour (unix seconds) -> open, high, low, close, volume in coins
type Hours = BTreeMap<i64, [f64; 5]>;

/// Waits after "too many requests" before trying the same address again, in seconds.
const BACKOFF: [u64; 4] = [30, 60, 120, 240];

async fn get_json(http: &dyn HttpClient, url: &str) -> anyhow::Result<Value> {
    let headers = vec![("User-Agent".to_string(), "Mozilla/5.0".to_string())];
    let mut resp = http.get(url, &headers).await?;
    for wait in BACKOFF {
        if resp.status != 429 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        resp = http.get(url, &headers).await?;
    }
    anyhow::ensure!(resp.status == 200, "HTTP {}", resp.status);
    Ok(serde_json::from_str(&resp.body)?)
}

fn parse_hours(v: &Value) -> anyhow::Result<Hours> {
    let status = v.get("s").and_then(Value::as_str).unwrap_or("");
    if status == "no_data" {
        return Ok(Hours::new());
    }
    anyhow::ensure!(status == "ok", "history status {status:?}");
    let column = |k: &str| -> Vec<f64> {
        v.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| {
                        x.as_f64()
                            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                            .unwrap_or(f64::NAN)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let cols = ["t", "o", "h", "l", "c", "v"].map(column);
    let n = cols[0].len();
    anyhow::ensure!(
        cols.iter().all(|c| c.len() == n),
        "history: arrays of different length"
    );
    Ok((0..n)
        .map(|i| {
            (
                cols[0][i] as i64,
                [cols[1][i], cols[2][i], cols[3][i], cols[4][i], cols[5][i]],
            )
        })
        .collect())
}

async fn download(http: &dyn HttpClient, pair: &str, from: i64, to: i64) -> anyhow::Result<Hours> {
    let mut out = Hours::new();
    let mut a = from;
    while a < to {
        let b = (a + 30 * 86_400).min(to);
        let url = format!("{KLINES}?symbol={pair}&resolution=60&from={a}&to={b}");
        out.extend(parse_hours(&get_json(http, &url).await?)?);
        a = b;
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    Ok(out)
}

/// Lira bars to dollar bars. Hours without a rate use the last one before them.
fn to_dollars(bars: &Hours, rate: &Hours) -> Hours {
    bars.iter()
        .filter_map(|(t, b)| {
            let r = rate.range(..=*t).next_back()?.1[3];
            (r > 0.0).then(|| (*t, [b[0] / r, b[1] / r, b[2] / r, b[3] / r, b[4]]))
        })
        .collect()
}

fn write_csv(path: &Path, bars: &Hours) -> anyhow::Result<()> {
    let mut s = String::from("t,o,h,l,c,v\n");
    for (t, [o, h, l, c, v]) in bars {
        let _ = writeln!(s, "{t},{o},{h},{l},{c},{v}");
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, s)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn lira_pairs(ticker: &Value) -> Vec<String> {
    ticker["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|x| x["denominatorSymbol"] == "TRY")
                .filter_map(|x| x["pair"].as_str())
                // The name becomes a file name and part of a URL.
                .filter(|p| p.chars().all(|c| c.is_ascii_alphanumeric()))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// One pass: refresh the rate, then fetch whatever coin files are still missing. The list of
/// finished work is the folder itself, so an interrupted run carries on where it stopped.
pub async fn update(http: &dyn HttpClient, data_dir: &Path, now: i64) -> anyhow::Result<()> {
    let dir = data_dir.join("research");
    let coins = dir.join("crypto-usd");
    std::fs::create_dir_all(&coins)?;
    let from = now - 365 * 86_400;
    let rate = download(http, RATE_PAIR, from, now).await?;
    anyhow::ensure!(!rate.is_empty(), "no {RATE_PAIR} history");
    write_csv(&dir.join("usdttry.csv"), &rate)?;

    let done = dir.join("crypto-usd.done");
    if done.exists() {
        return Ok(());
    }
    let pairs = lira_pairs(&get_json(http, TICKER).await?);
    anyhow::ensure!(!pairs.is_empty(), "no lira pairs in the ticker");
    let mut failed = Vec::new();
    for pair in &pairs {
        let file = coins.join(format!("{pair}.csv"));
        if pair == RATE_PAIR || file.exists() {
            continue;
        }
        match download(http, pair, from, now).await {
            Ok(bars) => write_csv(&file, &to_dollars(&bars, &rate))?,
            Err(e) => failed.push(format!("{pair}: {e:#}")),
        }
    }
    if failed.is_empty() {
        std::fs::write(&done, format!("{} pairs\n", pairs.len()))?;
    }
    tracing::info!(
        pairs = pairs.len(),
        failed = failed.len(),
        first_failure = failed.first().map(String::as_str),
        "crypto history (in dollars) updated"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bars_become_dollars_at_the_rate_of_their_hour() {
        let bars = parse_hours(
            &json!({"s":"ok","t":[3600,7200],"o":[100.0,100.0],"h":[120.0,120.0],
            "l":[80.0,80.0],"c":[100.0,110.0],"v":[5.0,6.0]}),
        )
        .unwrap();
        let rate = parse_hours(
            &json!({"s":"ok","t":[3600],"o":[50.0],"h":[50.0],"l":[50.0],
            "c":[50.0],"v":[1.0]}),
        )
        .unwrap();
        let usd = to_dollars(&bars, &rate);
        assert_eq!(usd[&3600], [2.0, 2.4, 1.6, 2.0, 5.0]);
        assert_eq!(usd[&7200][3], 2.2);
    }

    #[test]
    fn only_plain_lira_pairs_are_taken() {
        let t = json!({"data":[{"pair":"BTCTRY","denominatorSymbol":"TRY"},
            {"pair":"BTCUSDT","denominatorSymbol":"USDT"},
            {"pair":"../X","denominatorSymbol":"TRY"}]});
        assert_eq!(lira_pairs(&t), vec!["BTCTRY".to_string()]);
    }
}
