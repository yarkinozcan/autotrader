//! Tamper-evident, append-only journal of every [`PipelineMessage`].
//!
//! Storage is SQLite. Two tables:
//!
//! * `journal(seq, at, kind, id, payload, prev_hash, hash)` - one row per message;
//! * `journal_keys(key, seq, role)` - the identity/causality index (`role` is `id`, `alias` or
//!   `parent`) derived from [`PipelineMessage::trace_keys`], used to reconstruct traces.
//!
//! Triggers abort every `UPDATE` and `DELETE` on both tables. On top of that each row is
//! hash-chained: `hash = sha256(frame(prev_hash) || frame(kind) || frame(at) || frame(id) ||
//! frame(payload))` where `frame` length-prefixes its input. [`Journal::verify_chain`] recomputes
//! the chain and the key index, so editing a row (after dropping the triggers) is detected.
//!
//! Known limit: truncating the tail of the chain cannot be detected from the database alone.
//! Anchor [`Journal::head`] somewhere else (e.g. in the daily report) if that matters.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Context;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use at_core::{Id, PipelineMessage, Timestamp};

/// `prev_hash` of the first row.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Upper bound on the number of entries a single [`Journal::trace`] returns.
pub const MAX_TRACE_ENTRIES: usize = 5_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS journal (
    seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    at        TEXT NOT NULL,
    kind      TEXT NOT NULL,
    id        TEXT NOT NULL,
    payload   TEXT NOT NULL,
    prev_hash TEXT NOT NULL,
    hash      TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS journal_keys (
    key  TEXT NOT NULL,
    seq  INTEGER NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('id', 'alias', 'parent'))
);
CREATE INDEX IF NOT EXISTS journal_keys_key ON journal_keys(key, role);
CREATE INDEX IF NOT EXISTS journal_keys_seq ON journal_keys(seq);
CREATE INDEX IF NOT EXISTS journal_id ON journal(id);
CREATE INDEX IF NOT EXISTS journal_kind ON journal(kind, seq);
CREATE TRIGGER IF NOT EXISTS journal_no_update BEFORE UPDATE ON journal
    BEGIN SELECT RAISE(ABORT, 'journal is append-only'); END;
CREATE TRIGGER IF NOT EXISTS journal_no_delete BEFORE DELETE ON journal
    BEGIN SELECT RAISE(ABORT, 'journal is append-only'); END;
CREATE TRIGGER IF NOT EXISTS journal_keys_no_update BEFORE UPDATE ON journal_keys
    BEGIN SELECT RAISE(ABORT, 'journal is append-only'); END;
CREATE TRIGGER IF NOT EXISTS journal_keys_no_delete BEFORE DELETE ON journal_keys
    BEGIN SELECT RAISE(ABORT, 'journal is append-only'); END;
";

const SELECT_ENTRY: &str = "SELECT seq, at, kind, id, payload, prev_hash, hash FROM journal";

/// Time resolution for [`Journal::equity_series`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EquityBucket {
    Minute,
    Hour,
    Day,
}

impl EquityBucket {
    /// Length of the RFC 3339 prefix that identifies one bucket ("2026-12-19T17:48" = 16).
    fn prefix_len(self) -> i64 {
        match self {
            EquityBucket::Minute => 16,
            EquityBucket::Hour => 13,
            EquityBucket::Day => 10,
        }
    }
}

/// One journal row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JournalEntry {
    /// Monotonic sequence number (never reused).
    pub seq: i64,
    /// Message timestamp (from the injected clock, not the wall clock).
    pub at: Timestamp,
    /// [`PipelineMessage::kind`].
    pub kind: String,
    /// Primary id of the message.
    pub id: Id,
    /// The message as JSON (`{"kind": ..., "data": ...}`).
    pub payload: serde_json::Value,
    /// Hash of the previous row ([`GENESIS_HASH`] for the first).
    pub prev_hash: String,
    /// Hash of this row.
    pub hash: String,
}

impl JournalEntry {
    /// Decode the payload back into a typed message.
    pub fn message(&self) -> anyhow::Result<PipelineMessage> {
        serde_json::from_value(self.payload.clone())
            .with_context(|| format!("decoding journal entry {}", self.seq))
    }
}

/// Causal reconstruction of one decision path, ascending by `seq`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Trace {
    /// The id that was asked about (primary id or alias).
    pub query: Id,
    /// Seqs of the entries the query id resolved to directly.
    pub matched: Vec<i64>,
    /// Ancestors (down to raw items), the matched entries, and descendants (up to fills).
    pub entries: Vec<JournalEntry>,
    /// True if [`MAX_TRACE_ENTRIES`] cut the walk short.
    pub truncated: bool,
}

impl Trace {
    /// Nothing in the journal answers to the queried id.
    pub fn is_empty(&self) -> bool {
        self.matched.is_empty()
    }

    /// Entries of one message kind (e.g. `"fill"`), in order.
    pub fn of_kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a JournalEntry> + 'a {
        self.entries.iter().filter(move |e| e.kind == kind)
    }
}

/// Why [`Journal::verify_chain`] failed.
#[derive(Debug, Error)]
pub enum ChainError {
    /// The chain or key index is inconsistent at `seq`.
    #[error("journal chain broken at seq {seq}: {reason}")]
    Broken {
        /// First offending sequence number.
        seq: i64,
        /// Human-readable cause.
        reason: String,
    },
    /// The database could not be read.
    #[error("journal storage error: {0:#}")]
    Storage(#[from] anyhow::Error),
}

/// Append-only journal handle. Cloning shares the same connection.
///
/// All methods are blocking and short; the connection sits behind a `std::sync::Mutex`. Async
/// callers that may contend (the HTTP API) wrap calls in `spawn_blocking`.
#[derive(Clone)]
pub struct Journal {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal").finish_non_exhaustive()
    }
}

fn parse_ts(s: &str) -> anyhow::Result<Timestamp> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}

fn fmt_ts(t: Timestamp) -> String {
    t.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn frame(h: &mut Sha256, part: &str) {
    h.update((part.len() as u64).to_be_bytes());
    h.update(part.as_bytes());
}

fn compute_hash(prev: &str, kind: &str, at: &str, id: &str, payload: &str) -> String {
    let mut h = Sha256::new();
    for part in [prev, kind, at, id, payload] {
        frame(&mut h, part);
    }
    hex::encode(h.finalize())
}

struct RawRow {
    seq: i64,
    at: String,
    kind: String,
    id: String,
    payload: String,
    prev_hash: String,
    hash: String,
}

fn raw_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok(RawRow {
        seq: r.get(0)?,
        at: r.get(1)?,
        kind: r.get(2)?,
        id: r.get(3)?,
        payload: r.get(4)?,
        prev_hash: r.get(5)?,
        hash: r.get(6)?,
    })
}

impl RawRow {
    fn into_entry(self) -> anyhow::Result<JournalEntry> {
        Ok(JournalEntry {
            seq: self.seq,
            at: DateTime::parse_from_rfc3339(&self.at)
                .with_context(|| format!("seq {}: bad timestamp", self.seq))?
                .with_timezone(&Utc),
            kind: self.kind,
            id: self
                .id
                .parse()
                .with_context(|| format!("seq {}: bad id", self.seq))?,
            payload: serde_json::from_str(&self.payload)
                .with_context(|| format!("seq {}: bad payload", self.seq))?,
            prev_hash: self.prev_hash,
            hash: self.hash,
        })
    }
}

/// Expected `(role, key)` rows for an entry. `id` is the stored primary id (snapshots mint a fresh
/// one per message, so it is taken from the row rather than recomputed).
fn expected_keys(msg: &PipelineMessage, id: Id) -> Vec<(String, String)> {
    let k = msg.trace_keys();
    let mut set: BTreeSet<(String, String)> = BTreeSet::new();
    set.insert(("id".into(), id.to_string()));
    for a in k.aliases {
        if a != id {
            set.insert(("alias".into(), a.to_string()));
        }
    }
    for p in k.parents {
        set.insert(("parent".into(), p.to_string()));
    }
    set.into_iter().collect()
}

impl Journal {
    /// Open (creating if needed) a journal file. Parent directories are created.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening journal {}", path.display()))?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        Self::init(conn)
    }

    /// In-memory journal (tests, replays that do not need persistence).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)
            .context("initialising journal schema")?;
        Ok(Journal {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("journal connection mutex poisoned"))
    }

    /// Append one message and return its sequence number. Atomic: row and key index commit together.
    pub fn append(&self, msg: &PipelineMessage) -> anyhow::Result<i64> {
        let keys = msg.trace_keys();
        let payload = serde_json::to_string(msg).context("serialising journal payload")?;
        let at = fmt_ts(msg.at());
        let kind = msg.kind();
        let id = keys.id.to_string();

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev: String = tx
            .query_row(
                "SELECT hash FROM journal ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| GENESIS_HASH.to_string());
        let hash = compute_hash(&prev, kind, &at, &id, &payload);
        tx.execute(
            "INSERT INTO journal (at, kind, id, payload, prev_hash, hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![at, kind, id, payload, prev, hash],
        )?;
        let seq = tx.last_insert_rowid();
        for (role, key) in expected_keys(msg, keys.id) {
            tx.execute(
                "INSERT INTO journal_keys (key, seq, role) VALUES (?1, ?2, ?3)",
                params![key, seq, role],
            )?;
        }
        tx.commit()?;
        Ok(seq)
    }

    /// Latest entry whose primary id is `id` (orders are journaled once per status change).
    pub fn get(&self, id: Id) -> anyhow::Result<Option<JournalEntry>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                &format!("{SELECT_ENTRY} WHERE id = ?1 ORDER BY seq DESC LIMIT 1"),
                params![id.to_string()],
                raw_row,
            )
            .optional()?;
        row.map(RawRow::into_entry).transpose()
    }

    /// Entry by sequence number.
    pub fn get_seq(&self, seq: i64) -> anyhow::Result<Option<JournalEntry>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                &format!("{SELECT_ENTRY} WHERE seq = ?1"),
                params![seq],
                raw_row,
            )
            .optional()?;
        row.map(RawRow::into_entry).transpose()
    }

    /// Number of entries.
    pub fn len(&self) -> anyhow::Result<u64> {
        let conn = self.lock()?;
        Ok(conn
            .query_row("SELECT COUNT(*) FROM journal", [], |r| r.get::<_, i64>(0))?
            .max(0) as u64)
    }

    /// True if nothing has been journaled yet.
    pub fn is_empty(&self) -> anyhow::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// `(seq, hash)` of the newest entry; anchor this externally to detect tail truncation.
    pub fn head(&self) -> anyhow::Result<Option<(i64, String)>> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT seq, hash FROM journal ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Direct children of `id`: entries listing `id` (or an alias of an entry with that id) as parent.
    pub fn children(&self, id: Id) -> anyhow::Result<Vec<JournalEntry>> {
        let conn = self.lock()?;
        let start = seqs_for_key(&conn, &id.to_string(), &["id", "alias"])?;
        let mut keys: BTreeSet<String> = BTreeSet::from([id.to_string()]);
        for s in &start {
            keys.extend(own_keys(&conn, *s)?);
        }
        let min_start = start.iter().min().copied().unwrap_or(0);
        let mut seqs = BTreeSet::new();
        for k in &keys {
            seqs.extend(
                seqs_for_key(&conn, k, &["parent"])?
                    .into_iter()
                    .filter(|s| *s > min_start),
            );
        }
        load_entries(&conn, seqs)
    }

    /// Reconstruct the causal path around `id` (a primary id or an alias such as an event id or
    /// intent id): ancestors via `parents` (restricted to earlier entries) down to raw items,
    /// the matching entries, and descendants up to fills.
    ///
    /// Because [`at_core::TraceKeys`] only records an event id as the parent of a signal, a signal's
    /// ancestry contains every earlier update of that event, and an event's descendants contain
    /// every later signal for it.
    pub fn trace(&self, id: Id) -> anyhow::Result<Trace> {
        let conn = self.lock()?;
        let matched: BTreeSet<i64> = seqs_for_key(&conn, &id.to_string(), &["id", "alias"])?
            .into_iter()
            .collect();
        let mut all: BTreeSet<i64> = matched.clone();
        let mut truncated = false;

        // Ancestors.
        let mut queue: VecDeque<i64> = matched.iter().copied().collect();
        'anc: while let Some(s) = queue.pop_front() {
            for p in parent_keys(&conn, s)? {
                for cand in seqs_for_key(&conn, &p, &["id", "alias"])? {
                    if cand < s && all.insert(cand) {
                        queue.push_back(cand);
                        if all.len() >= MAX_TRACE_ENTRIES {
                            truncated = true;
                            break 'anc;
                        }
                    }
                }
            }
        }
        // Descendants.
        let mut queue: VecDeque<i64> = matched.iter().copied().collect();
        'desc: while let Some(s) = queue.pop_front() {
            for k in own_keys(&conn, s)? {
                for cand in seqs_for_key(&conn, &k, &["parent"])? {
                    if cand > s && all.insert(cand) {
                        queue.push_back(cand);
                        if all.len() >= MAX_TRACE_ENTRIES {
                            truncated = true;
                            break 'desc;
                        }
                    }
                }
            }
        }
        let entries = load_entries(&conn, all)?;
        Ok(Trace {
            query: id,
            matched: matched.into_iter().collect(),
            entries,
            truncated,
        })
    }

    /// Entries with `from_seq <= seq <= to_seq`, optionally of one kind, ascending, at most `limit`.
    pub fn range(
        &self,
        kind: Option<&str>,
        from_seq: i64,
        to_seq: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<JournalEntry>> {
        let conn = self.lock()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(&format!(
            "{SELECT_ENTRY} WHERE seq >= ?1 AND seq <= ?2 AND (?3 IS NULL OR kind = ?3) ORDER BY seq ASC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(params![from_seq, to_seq, kind, limit], raw_row)?;
        rows.map(|r| r.map_err(anyhow::Error::from).and_then(RawRow::into_entry))
            .collect()
    }

    /// The newest `limit` entries (optionally of one kind), returned ascending.
    pub fn tail(&self, kind: Option<&str>, limit: usize) -> anyhow::Result<Vec<JournalEntry>> {
        let conn = self.lock()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(&format!(
            "{SELECT_ENTRY} WHERE (?1 IS NULL OR kind = ?1) ORDER BY seq DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![kind, limit], raw_row)?;
        let mut out: Vec<JournalEntry> = rows
            .map(|r| r.map_err(anyhow::Error::from).and_then(RawRow::into_entry))
            .collect::<Result<_, _>>()?;
        out.reverse();
        Ok(out)
    }

    /// Portfolio value over time: `(at, equity, cash)` of the last snapshot in each time bucket
    /// since `since`, ascending. `bucket` sets the resolution: [`EquityBucket::Minute`],
    /// `Hour` or `Day`. Reads only the two numbers, not whole snapshots.
    pub fn equity_series(
        &self,
        since: Timestamp,
        bucket: EquityBucket,
    ) -> anyhow::Result<Vec<(Timestamp, f64, f64)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT at, json_extract(payload, '$.data.equity'), json_extract(payload, '$.data.cash') \
             FROM journal WHERE seq IN ( \
               SELECT max(seq) FROM journal WHERE kind = 'snapshot' AND at >= ?1 \
               GROUP BY substr(at, 1, ?2)) \
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![fmt_ts(since), bucket.prefix_len()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<f64>>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (at, equity, cash) = row?;
            if let (Ok(at), Some(e), Some(c)) = (parse_ts(&at), equity, cash) {
                out.push((at, e, c));
            }
        }
        Ok(out)
    }

    /// Equity of the last snapshot at or before `at`, or (if the journal is younger than that)
    /// of the first snapshot ever. The flag is true when it is the latter.
    pub fn equity_at(&self, at: Timestamp) -> anyhow::Result<Option<(Timestamp, f64, bool)>> {
        let conn = self.lock()?;
        let one = |sql: &str, arg: Option<String>| -> anyhow::Result<Option<(String, f64)>> {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = match &arg {
                Some(a) => stmt.query(params![a])?,
                None => stmt.query([])?,
            };
            Ok(match rows.next()? {
                Some(r) => r
                    .get::<_, Option<f64>>(1)?
                    .map(|e| (r.get::<_, String>(0).unwrap_or_default(), e)),
                None => None,
            })
        };
        let before = one(
            "SELECT at, json_extract(payload, '$.data.equity') FROM journal \
             WHERE kind = 'snapshot' AND at <= ?1 ORDER BY seq DESC LIMIT 1",
            Some(fmt_ts(at)),
        )?;
        let (row, first) = match before {
            Some(r) => (Some(r), false),
            None => (
                one(
                    "SELECT at, json_extract(payload, '$.data.equity') FROM journal \
                     WHERE kind = 'snapshot' ORDER BY seq ASC LIMIT 1",
                    None,
                )?,
                true,
            ),
        };
        Ok(row.and_then(|(t, e)| parse_ts(&t).ok().map(|t| (t, e, first))))
    }

    /// How many entries of each kind were journaled since `since`, plus how many risk decisions
    /// approved (fully or modified) a trade.
    pub fn activity_since(&self, since: Timestamp) -> anyhow::Result<(BTreeMap<String, i64>, i64)> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT kind, count(*) FROM journal WHERE at >= ?1 GROUP BY kind")?;
        let counts = stmt
            .query_map(params![fmt_ts(since)], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let approved: i64 = conn.query_row(
            "SELECT count(*) FROM journal WHERE kind = 'risk_decision' AND at >= ?1 \
             AND json_extract(payload, '$.data.verdict') IN ('approved', 'modified')",
            params![fmt_ts(since)],
            |r| r.get(0),
        )?;
        Ok((counts, approved))
    }

    /// Recompute the hash chain and the key index. Returns the number of entries verified.
    /// Holds the connection for the duration, so run it off the hot path.
    pub fn verify_chain(&self) -> Result<u64, ChainError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(&format!("{SELECT_ENTRY} ORDER BY seq ASC"))
            .map_err(anyhow::Error::from)?;
        let mut key_stmt = conn
            .prepare("SELECT role, key FROM journal_keys WHERE seq = ?1 ORDER BY role, key")
            .map_err(anyhow::Error::from)?;
        let mut rows = stmt.query([]).map_err(anyhow::Error::from)?;
        let mut prev = GENESIS_HASH.to_string();
        let mut prev_seq = 0i64;
        let mut count = 0u64;
        let broken = |seq: i64, reason: &str| ChainError::Broken {
            seq,
            reason: reason.to_string(),
        };

        while let Some(row) = rows.next().map_err(anyhow::Error::from)? {
            let r = raw_row(row).map_err(anyhow::Error::from)?;
            if r.seq <= prev_seq {
                return Err(broken(r.seq, "sequence not increasing"));
            }
            if r.prev_hash != prev {
                return Err(broken(
                    r.seq,
                    "prev_hash does not match previous entry (row removed or edited)",
                ));
            }
            if compute_hash(&r.prev_hash, &r.kind, &r.at, &r.id, &r.payload) != r.hash {
                return Err(broken(r.seq, "hash mismatch (row edited)"));
            }
            let msg: PipelineMessage = serde_json::from_str(&r.payload)
                .map_err(|_| broken(r.seq, "payload is not a pipeline message"))?;
            if msg.kind() != r.kind {
                return Err(broken(r.seq, "kind does not match payload"));
            }
            let id: Id =
                r.id.parse()
                    .map_err(|_| broken(r.seq, "id is not a uuid"))?;
            let expected = expected_keys(&msg, id);
            if msg.kind() != "snapshot" && msg.trace_keys().id != id {
                return Err(broken(r.seq, "id does not match payload"));
            }
            let actual: Vec<(String, String)> = key_stmt
                .query_map(params![r.seq], |k| Ok((k.get(0)?, k.get(1)?)))
                .map_err(anyhow::Error::from)?
                .collect::<Result<_, _>>()
                .map_err(anyhow::Error::from)?;
            if actual != expected {
                return Err(broken(r.seq, "key index does not match payload"));
            }
            prev = r.hash;
            prev_seq = r.seq;
            count += 1;
        }
        let orphan: Option<i64> = conn
            .query_row(
                "SELECT MIN(seq) FROM journal_keys WHERE seq NOT IN (SELECT seq FROM journal)",
                [],
                |r| r.get(0),
            )
            .map_err(anyhow::Error::from)?;
        if let Some(seq) = orphan {
            return Err(broken(seq, "key index entry without a journal row"));
        }
        Ok(count)
    }

    /// Test-only access to the raw connection (to simulate tampering).
    #[cfg(test)]
    pub(crate) fn with_raw<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let conn = self.conn.lock().expect("journal mutex");
        f(&conn)
    }
}

fn seqs_for_key(conn: &Connection, key: &str, roles: &[&str]) -> anyhow::Result<Vec<i64>> {
    let mut stmt =
        conn.prepare_cached("SELECT DISTINCT seq FROM journal_keys WHERE key = ?1 AND role = ?2")?;
    let mut out = Vec::new();
    for role in roles {
        let rows = stmt.query_map(params![key, role], |r| r.get::<_, i64>(0))?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

/// Primary id and aliases of an entry.
fn own_keys(conn: &Connection, seq: i64) -> anyhow::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT key FROM journal_keys WHERE seq = ?1 AND role IN ('id', 'alias')",
    )?;
    let rows = stmt.query_map(params![seq], |r| r.get::<_, String>(0))?;
    rows.map(|r| r.map_err(anyhow::Error::from)).collect()
}

fn parent_keys(conn: &Connection, seq: i64) -> anyhow::Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT key FROM journal_keys WHERE seq = ?1 AND role = 'parent'")?;
    let rows = stmt.query_map(params![seq], |r| r.get::<_, String>(0))?;
    rows.map(|r| r.map_err(anyhow::Error::from)).collect()
}

fn load_entries(conn: &Connection, seqs: BTreeSet<i64>) -> anyhow::Result<Vec<JournalEntry>> {
    let mut stmt = conn.prepare_cached(&format!("{SELECT_ENTRY} WHERE seq = ?1"))?;
    let mut by_seq: BTreeMap<i64, JournalEntry> = BTreeMap::new();
    for s in seqs {
        if let Some(row) = stmt.query_row(params![s], raw_row).optional()? {
            by_seq.insert(s, row.into_entry()?);
        }
    }
    Ok(by_seq.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use at_core::testkit::{raw_item, sample_event, sample_signal, t0};
    use at_core::*;
    use chrono::Duration;

    /// raw item -> event update -> signal -> decision(intent) -> order -> fill
    struct Chain {
        item: RawItem,
        update: EventUpdate,
        signal: Signal,
        decision: RiskDecision,
        order: Order,
        fill: Fill,
    }

    fn chain() -> Chain {
        let at = t0();
        let item = raw_item("src", SourceKind::News, "t", "b", at);
        let event = sample_event(EventState::Confirmed, at);
        let update = EventUpdate {
            id: new_id(),
            at,
            event: event.clone(),
            change: EventChange::New,
            trigger_item: item.clone(),
        };
        let mut signal =
            sample_signal("BTCTRY", Direction::Bullish, EventState::Confirmed, 0.8, at);
        signal.event_id = event.id;
        let intent = OrderIntent {
            id: new_id(),
            decision_id: new_id(),
            signal_id: Some(signal.id),
            event_id: Some(event.id),
            created_at: at,
            symbol: "BTCTRY".into(),
            side: Side::Buy,
            quantity: 1.0,
            kind: IntentKind::Increase,
            urgency: Urgency::Normal,
            reference_price: 100.0,
            limit_price: None,
            not_before: None,
            expires_at: at + Duration::hours(1),
        };
        let decision = RiskDecision {
            id: intent.decision_id,
            signal_id: Some(signal.id),
            event_id: Some(event.id),
            at,
            verdict: Verdict::Approved,
            reasons: vec![],
            checks: vec![],
            intents: vec![intent.clone()],
        };
        let order = Order {
            id: new_id(),
            intent_id: intent.id,
            client_order_id: format!("{}-0", intent.id),
            broker: "paper".into(),
            venue: Venue::Crypto,
            symbol: "BTCTRY".into(),
            side: Side::Buy,
            quantity: 1.0,
            order_type: OrderType::Market,
            limit_price: None,
            status: OrderStatus::Filled,
            filled_qty: 1.0,
            avg_fill_price: Some(100.0),
            created_at: at,
            updated_at: at,
            reject_reason: None,
            parent_order_id: None,
        };
        let fill = Fill {
            id: new_id(),
            order_id: order.id,
            intent_id: intent.id,
            event_id: Some(event.id),
            symbol: "BTCTRY".into(),
            side: Side::Buy,
            quantity: 1.0,
            price: 100.0,
            fee: 0.1,
            at,
            broker: "paper".into(),
        };
        Chain {
            item,
            update,
            signal,
            decision,
            order,
            fill,
        }
    }

    fn fill_journal(j: &Journal, c: &Chain) {
        j.append(&PipelineMessage::RawItem(c.item.clone())).unwrap();
        j.append(&PipelineMessage::EventUpdate(c.update.clone()))
            .unwrap();
        j.append(&PipelineMessage::Signal(c.signal.clone()))
            .unwrap();
        j.append(&PipelineMessage::RiskDecision(c.decision.clone()))
            .unwrap();
        j.append(&PipelineMessage::Order(c.order.clone())).unwrap();
        j.append(&PipelineMessage::Fill(c.fill.clone())).unwrap();
    }

    fn kinds(t: &Trace) -> Vec<&str> {
        t.entries.iter().map(|e| e.kind.as_str()).collect()
    }

    #[test]
    fn append_get_and_chain_verifies() {
        let j = Journal::open_in_memory().unwrap();
        assert!(j.is_empty().unwrap());
        assert_eq!(j.verify_chain().unwrap(), 0);
        let c = chain();
        fill_journal(&j, &c);
        assert_eq!(j.len().unwrap(), 6);
        let e = j.get(c.signal.id).unwrap().unwrap();
        assert_eq!(e.kind, "signal");
        assert_eq!(
            e.message().unwrap(),
            PipelineMessage::Signal(c.signal.clone())
        );
        assert_eq!(e.at, t0());
        assert_eq!(j.verify_chain().unwrap(), 6);
        let (seq, hash) = j.head().unwrap().unwrap();
        assert_eq!(seq, 6);
        assert_eq!(hash, j.get(c.fill.id).unwrap().unwrap().hash);
        assert!(j.get(new_id()).unwrap().is_none());
    }

    #[test]
    fn trace_from_fill_reaches_raw_item() {
        let j = Journal::open_in_memory().unwrap();
        let c = chain();
        fill_journal(&j, &c);
        let t = j.trace(c.fill.id).unwrap();
        assert_eq!(
            kinds(&t),
            [
                "raw_item",
                "event_update",
                "signal",
                "risk_decision",
                "order",
                "fill"
            ]
        );
        assert!(!t.truncated);
        assert_eq!(t.matched.len(), 1);
    }

    #[test]
    fn trace_works_from_any_id_in_the_chain() {
        let j = Journal::open_in_memory().unwrap();
        let c = chain();
        fill_journal(&j, &c);
        let intent_id = c.decision.intents[0].id;
        for id in [
            c.item.id,
            c.update.id,
            c.update.event.id,
            c.signal.id,
            c.decision.id,
            intent_id,
            c.order.id,
        ] {
            let t = j.trace(id).unwrap();
            assert_eq!(
                kinds(&t),
                [
                    "raw_item",
                    "event_update",
                    "signal",
                    "risk_decision",
                    "order",
                    "fill"
                ],
                "trace from {id}"
            );
        }
        assert!(j.trace(new_id()).unwrap().is_empty());
    }

    #[test]
    fn trace_excludes_unrelated_branches() {
        let j = Journal::open_in_memory().unwrap();
        let a = chain();
        let b = chain();
        fill_journal(&j, &a);
        fill_journal(&j, &b);
        let t = j.trace(b.fill.id).unwrap();
        assert_eq!(t.entries.len(), 6);
        assert!(t.entries.iter().all(|e| e.seq > 6));
    }

    #[test]
    fn order_status_updates_share_an_id() {
        let j = Journal::open_in_memory().unwrap();
        let c = chain();
        let mut working = c.order.clone();
        working.status = OrderStatus::Submitted;
        j.append(&PipelineMessage::RiskDecision(c.decision.clone()))
            .unwrap();
        j.append(&PipelineMessage::Order(working)).unwrap();
        j.append(&PipelineMessage::Order(c.order.clone())).unwrap();
        j.append(&PipelineMessage::Fill(c.fill.clone())).unwrap();
        // get() returns the latest status.
        assert_eq!(j.get(c.order.id).unwrap().unwrap().seq, 3);
        let t = j.trace(c.fill.id).unwrap();
        assert_eq!(kinds(&t), ["risk_decision", "order", "order", "fill"]);
    }

    #[test]
    fn children_are_direct_only() {
        let j = Journal::open_in_memory().unwrap();
        let c = chain();
        fill_journal(&j, &c);
        // Orders hang off the intent alias, which belongs to the decision entry.
        let kids = j.children(c.decision.id).unwrap();
        assert_eq!(
            kids.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["order"]
        );
        let kids = j.children(c.signal.id).unwrap();
        assert_eq!(
            kids.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["risk_decision"]
        );
        let kids = j.children(c.decision.intents[0].id).unwrap();
        assert_eq!(
            kids.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["order"]
        );
        let kids = j.children(c.update.event.id).unwrap();
        assert_eq!(
            kids.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["signal"]
        );
        let kids = j.children(c.item.id).unwrap();
        assert_eq!(
            kids.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["event_update"]
        );
    }

    #[test]
    fn range_and_tail() {
        let j = Journal::open_in_memory().unwrap();
        let c = chain();
        fill_journal(&j, &c);
        assert_eq!(j.range(None, 2, 4, 100).unwrap().len(), 3);
        assert_eq!(j.range(Some("fill"), 0, i64::MAX, 100).unwrap().len(), 1);
        assert_eq!(j.range(None, 0, i64::MAX, 2).unwrap().len(), 2);
        let tail = j.tail(None, 2).unwrap();
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), [5, 6]);
        assert!(j.tail(Some("alert"), 5).unwrap().is_empty());
    }

    #[test]
    fn triggers_reject_update_and_delete() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        j.with_raw(|c| {
            assert!(c
                .execute("UPDATE journal SET payload = '{}' WHERE seq = 1", [])
                .is_err());
            assert!(c.execute("DELETE FROM journal WHERE seq = 1", []).is_err());
            assert!(c.execute("UPDATE journal_keys SET key = 'x'", []).is_err());
            assert!(c.execute("DELETE FROM journal_keys", []).is_err());
        });
        assert_eq!(j.verify_chain().unwrap(), 6);
    }

    fn drop_triggers(j: &Journal) {
        j.with_raw(|c| {
            c.execute_batch(
                "DROP TRIGGER journal_no_update; DROP TRIGGER journal_no_delete;
                 DROP TRIGGER journal_keys_no_update; DROP TRIGGER journal_keys_no_delete;",
            )
            .unwrap();
        });
    }

    fn expect_broken(j: &Journal, seq: i64) {
        match j.verify_chain() {
            Err(ChainError::Broken { seq: s, .. }) => assert_eq!(s, seq),
            other => panic!("expected break at {seq}, got {other:?}"),
        }
    }

    #[test]
    fn detects_edited_payload() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        drop_triggers(&j);
        j.with_raw(|c| {
            c.execute(
                "UPDATE journal SET payload = replace(payload, '0.8', '0.9') WHERE seq = 3",
                [],
            )
            .unwrap()
        });
        expect_broken(&j, 3);
    }

    #[test]
    fn detects_edited_hash_even_if_recomputed_locally() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        drop_triggers(&j);
        // Attacker rewrites payload and fixes that row's own hash; the next row's prev_hash exposes it.
        let (kind, at, id, prev): (String, String, String, String) = j.with_raw(|c| {
            c.query_row(
                "SELECT kind, at, id, prev_hash FROM journal WHERE seq = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        });
        let payload: String = j.with_raw(|c| {
            c.query_row("SELECT payload FROM journal WHERE seq = 2", [], |r| {
                r.get(0)
            })
            .unwrap()
        });
        let forged = payload.replace("Sample event", "Forged event");
        let h = compute_hash(&prev, &kind, &at, &id, &forged);
        j.with_raw(|c| {
            c.execute(
                "UPDATE journal SET payload = ?1, hash = ?2 WHERE seq = 2",
                params![forged, h],
            )
            .unwrap()
        });
        expect_broken(&j, 3);
    }

    #[test]
    fn detects_deleted_row() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        drop_triggers(&j);
        j.with_raw(|c| c.execute("DELETE FROM journal WHERE seq = 4", []).unwrap());
        expect_broken(&j, 5);
    }

    #[test]
    fn detects_tampered_key_index() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        drop_triggers(&j);
        j.with_raw(|c| {
            c.execute(
                "DELETE FROM journal_keys WHERE seq = 6 AND role = 'parent'",
                [],
            )
            .unwrap()
        });
        expect_broken(&j, 6);
    }

    #[test]
    fn detects_orphan_keys() {
        let j = Journal::open_in_memory().unwrap();
        fill_journal(&j, &chain());
        drop_triggers(&j);
        j.with_raw(|c| {
            c.execute(
                "INSERT INTO journal_keys (key, seq, role) VALUES ('x', 99, 'alias')",
                [],
            )
            .unwrap()
        });
        expect_broken(&j, 99);
    }

    #[test]
    fn persists_and_continues_chain_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/dir/journal.sqlite");
        let c = chain();
        {
            let j = Journal::open(&path).unwrap();
            j.append(&PipelineMessage::RawItem(c.item.clone())).unwrap();
        }
        let j = Journal::open(&path).unwrap();
        j.append(&PipelineMessage::EventUpdate(c.update.clone()))
            .unwrap();
        assert_eq!(j.verify_chain().unwrap(), 2);
        assert_eq!(j.trace(c.update.id).unwrap().entries.len(), 2);
    }

    #[test]
    fn snapshots_and_alerts_journal_cleanly() {
        let j = Journal::open_in_memory().unwrap();
        let snap = at_core::testkit::sample_portfolio(t0());
        j.append(&PipelineMessage::Snapshot(snap.clone())).unwrap();
        j.append(&PipelineMessage::Snapshot(snap)).unwrap();
        let mut alert = Alert::new(t0(), Severity::Warning, "test", "m");
        let related = new_id();
        alert.related_ids = vec![related];
        j.append(&PipelineMessage::Alert(alert.clone())).unwrap();
        assert_eq!(j.verify_chain().unwrap(), 3);
        // The alert is a descendant of whatever it relates to.
        let item = raw_item("s", SourceKind::News, "t", "b", t0());
        let mut alert2 = Alert::new(t0(), Severity::Info, "test", "m2");
        alert2.related_ids = vec![item.id];
        j.append(&PipelineMessage::RawItem(item.clone())).unwrap();
        j.append(&PipelineMessage::Alert(alert2)).unwrap();
        let t = j.trace(item.id).unwrap();
        assert_eq!(kinds(&t), ["raw_item", "alert"]);
    }
}
