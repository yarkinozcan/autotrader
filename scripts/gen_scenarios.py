#!/usr/bin/env python3
"""Generate the acceptance replay: news timeline (JSONL) and hourly bars (CSV).

Three scripted scenarios over 2026-11-02 .. 2026-11-10 (UTC):
  A. TCMB rate-hike rumor -> developing -> confirmed (rate-sensitive funds and banks)
  B. Quantum ECDSA-break paper -> amplified -> officially denied (crypto, gold)
  C. Regional armed conflict breaks on a Saturday while BIST, gold and CME are closed

Prices are synthetic and deterministic (seeded). They are NOT market data.
Usage: python3 scripts/gen_scenarios.py [out_dir]   (default: scenarios/)
"""
import csv
import json
import math
import random
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

UTC = timezone.utc
OUT = Path(sys.argv[1] if len(sys.argv) > 1 else "scenarios")
START = datetime(2026, 10, 1, 0, 0, tzinfo=UTC)
END = datetime(2026, 11, 10, 18, 0, tzinfo=UTC)

BASE = {
    "BTCTRY": 4_000_000.0, "ETHTRY": 150_000.0, "XAUTRY_G": 5_500.0, "THYAO": 300.0,
    "ASELS": 150.0, "TUPRS": 200.0, "AKBNK": 70.0, "FUND_MM": 2.5, "FUND_LTB": 1.8,
    "USDTRY": 43.0, "US100": 21_000.0,
}
HOURLY_VOL = {"BTCTRY": 0.006, "ETHTRY": 0.008, "XAUTRY_G": 0.002, "THYAO": 0.004,
              "ASELS": 0.004, "TUPRS": 0.003, "AKBNK": 0.004, "FUND_MM": 0.0,
              "FUND_LTB": 0.0, "USDTRY": 0.0008, "US100": 0.002}
VENUE = {"BTCTRY": "crypto", "ETHTRY": "crypto", "XAUTRY_G": "gold", "USDTRY": "fx",
         "THYAO": "bist", "ASELS": "bist", "TUPRS": "bist", "AKBNK": "bist",
         "FUND_MM": "tefas", "FUND_LTB": "tefas", "US100": "cme"}


def is_open(venue, t):
    """Hourly-bar version of the venue calendars (UTC). Turkey is UTC+3 all year."""
    wd, h = t.weekday(), t.hour  # Mon=0
    if venue == "crypto":
        return True
    if venue in ("gold", "fx"):
        closed = (wd == 4 and h >= 22) or wd == 5 or (wd == 6 and h < 22)
        return not closed
    if venue == "bist":
        return wd < 5 and 7 <= h < 15  # 10:00-18:00 Istanbul
    if venue == "tefas":
        return wd < 5 and h == 10  # one NAV print per business day
    if venue == "cme":
        # Approximation of Sun 17:00 - Fri 16:00 Chicago (CST = UTC-6 in November)
        closed = (wd == 4 and h >= 22) or wd == 5 or (wd == 6 and h < 23) or (wd < 4 and h == 22)
        return not closed
    raise ValueError(venue)


def ts(y, mo, d, h, mi=0):
    return datetime(y, mo, d, h, mi, tzinfo=UTC)


# (symbol, start, hours over which the move is spread, total log move)
SHOCKS = [
    # A. rates
    ("FUND_LTB", ts(2026, 11, 3, 6), 48, math.log(0.99)),
    ("FUND_LTB", ts(2026, 11, 5, 11), 24, math.log(0.975)),
    ("AKBNK", ts(2026, 11, 5, 11), 3, math.log(0.97)),
    ("USDTRY", ts(2026, 11, 5, 11), 2, math.log(0.992)),
    # B. quantum claim and denial
    ("BTCTRY", ts(2026, 11, 4, 14), 2, math.log(0.96)),
    ("ETHTRY", ts(2026, 11, 4, 14), 2, math.log(0.95)),
    ("XAUTRY_G", ts(2026, 11, 4, 15), 3, math.log(1.01)),
    ("BTCTRY", ts(2026, 11, 5, 9), 4, math.log(1.04)),
    ("ETHTRY", ts(2026, 11, 5, 9), 4, math.log(1.05)),
    ("XAUTRY_G", ts(2026, 11, 5, 9), 4, math.log(0.992)),
    # C. weekend conflict at Sat 10:00 UTC: crypto reacts at once; closed markets accumulate the
    #    move and gap at their next open (gold/FX Sun 22:00, CME Sun 23:00, BIST Mon 07:00).
    ("BTCTRY", ts(2026, 11, 7, 10), 3, math.log(0.97)),
    ("ETHTRY", ts(2026, 11, 7, 10), 3, math.log(0.96)),
    ("XAUTRY_G", ts(2026, 11, 7, 10), 1, math.log(1.025)),
    ("USDTRY", ts(2026, 11, 7, 10), 1, math.log(1.005)),
    ("US100", ts(2026, 11, 7, 10), 1, math.log(0.985)),
    ("THYAO", ts(2026, 11, 7, 10), 1, math.log(0.94)),
    ("ASELS", ts(2026, 11, 7, 10), 1, math.log(1.05)),
    ("TUPRS", ts(2026, 11, 7, 10), 1, math.log(1.02)),
    ("AKBNK", ts(2026, 11, 7, 10), 1, math.log(0.97)),
]
DRIFT_PER_HOUR = {"FUND_MM": math.log(1.0015) / 24}  # money market accrual


def shock_at(sym, t):
    total = 0.0
    for s, start, hours, move in SHOCKS:
        if s == sym and start <= t < start + timedelta(hours=hours):
            total += move / hours
    return total


def bars():
    rng = random.Random(42)
    logp = {s: math.log(p) for s, p in BASE.items()}
    rows = []
    t = START
    gap = {s: 0.0 for s in BASE}  # moves accrued while the venue was closed
    while t <= END:
        for sym in sorted(BASE):
            noise = rng.gauss(0, HOURLY_VOL[sym])
            move = shock_at(sym, t) + DRIFT_PER_HOUR.get(sym, 0.0)
            if not is_open(VENUE[sym], t):
                # Closed markets accumulate news and drift, and gap at the next open.
                gap[sym] += move
                continue
            o = math.exp(logp[sym] + gap[sym])
            gap[sym] = 0.0
            logp[sym] = math.log(o) + noise + move
            c = math.exp(logp[sym])
            wig = abs(rng.gauss(0, HOURLY_VOL[sym] / 2))
            rows.append([sym, t.strftime("%Y-%m-%dT%H:%M:%SZ"), f"{o:.6f}", f"{max(o, c) * (1 + wig):.6f}",
                         f"{min(o, c) * (1 - wig):.6f}", f"{c:.6f}", f"{rng.uniform(100, 1000):.2f}"])
        t += timedelta(hours=1)
    return rows


NEWS = [
    # A. TCMB rate hike
    ("x_macro:ekonomist_a", "social", ts(2026, 11, 2, 7, 30), "Kulis: TCMB bu ay faiz artırımına gidebilir",
     "Piyasa kulislerinde Merkez Bankası'nın bu ayki toplantıda politika faizini artırabileceği konuşuluyor. Uzun vadeli tahvil fonlarında satış baskısı beklenebilir.", "tr"),
    ("telegram_finans:kanal_b", "social", ts(2026, 11, 2, 9, 10), "TCMB faiz artırımı kulisi güçleniyor",
     "Kaynaklara göre Merkez Bankası bu ay faiz artırımına gitmeyi değerlendiriyor; faiz artırımı ihtimali konuşuluyor.", "tr"),
    ("news_tr_finance", "news", ts(2026, 11, 3, 6, 0), "Central bank weighing rate hike this month, sources say",
     "Turkey's central bank (TCMB) is considering a policy rate hike at this month's meeting, according to people familiar with the discussions. Long-duration bond funds could come under pressure.", "en"),
    ("tcmb_press", "official", ts(2026, 11, 5, 11, 0), "Politika faizi 250 baz puan artırıldı",
     "Para Politikası Kurulu politika faizini 250 baz puan artırmaya karar vermiştir. Merkez Bankası faiz artırımı ile sıkı para politikası duruşunu sürdürecektir.", "tr"),
    # B. Quantum claim, then denial
    ("arxiv_crypto", "research", ts(2026, 11, 4, 14, 0), "Polynomial-time quantum attack recovers secp256k1 ECDSA private keys",
     "We present a quantum algorithm based on an optimised Shor variant that recovers secp256k1 ECDSA private keys from public keys using fewer logical qubits than previously estimated, implying exposed Bitcoin and Ethereum keys could be broken.", "en"),
    ("x_crypto:security_researcher", "social", ts(2026, 11, 4, 15, 30), "New paper claims quantum attack breaks Bitcoin ECDSA keys",
     "A new arXiv paper claims a quantum attack that recovers secp256k1 ECDSA private keys, which would break Bitcoin and Ethereum signatures if it holds up.", "en"),
    ("newswire_intl", "news_wire", ts(2026, 11, 5, 9, 0), "Authors withdraw quantum ECDSA attack claim after error found",
     "The authors of a paper claiming a quantum attack on Bitcoin's secp256k1 ECDSA keys withdrew it after reviewers found an error. Cryptographers said the claim was not true and that Bitcoin and Ethereum keys remain secure.", "en"),
    # C. Weekend conflict
    ("newswire_intl", "news_wire", ts(2026, 11, 7, 10, 0), "Armed conflict breaks out between two neighbouring states in the region",
     "Armed clashes broke out on Saturday between two neighbouring states in the region and regional airspace was closed. Analysts expect defense stocks and gold to rise and airlines and risk assets to fall when markets open.", "en"),
    ("x_geo:analyst_c", "social", ts(2026, 11, 7, 10, 40), "Regional war: airspace closed, mobilisation announced",
     "Armed conflict in the region escalates; airspace closed and mobilisation announced. Airlines and risk-on assets exposed, gold and defense in demand.", "en"),
    # Noise that must not trade
    ("news_tr_finance", "news", ts(2026, 11, 3, 12, 0), "Istanbul hosts annual technology fair",
     "The annual technology fair opened in Istanbul with exhibitors from 40 countries.", "en"),
]


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    with open(OUT / "bars.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["symbol", "start", "open", "high", "low", "close", "volume"])
        w.writerows(bars())
    with open(OUT / "news.jsonl", "w") as f:
        for sid, kind, at, title, body, lang in sorted(NEWS, key=lambda n: n[2]):
            f.write(json.dumps({"source_id": sid, "source_kind": kind, "at": at.strftime("%Y-%m-%dT%H:%M:%SZ"),
                                "title": title, "body": body, "lang": lang}, ensure_ascii=False) + "\n")
    print(f"wrote {OUT/'bars.csv'} and {OUT/'news.jsonl'}")


if __name__ == "__main__":
    main()
