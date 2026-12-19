//! [`VerificationEngine`]: clustering, credibility and state classification behind the
//! [`at_core::Verifier`] trait.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use at_core::{
    new_id, Clock, Event, EventChange, EventState, EventUpdate, Id, RawItem, Timestamp, Verifier,
};
use chrono::Duration;
use tracing::{debug, info, warn};

use crate::cluster::{best_match, Centroid};
use crate::config::VerifyConfig;
use crate::credibility::{noisy_or, CredibilityBook};
use crate::embed::{Embedder, HashingEmbedder, SparseVec};
use crate::registry::{ResolvedSource, SourceRegistry};
use crate::state::{next_state, Evidence, Thresholds};
use crate::text::{fold, tokens, PhraseSet};

/// Characters of body used for the embedding (after the title).
const EMBED_BODY_CHARS: usize = 600;
/// Characters of body scanned for denial cues.
const CUE_BODY_CHARS: usize = 4_000;
/// Characters of the longest body kept as the event summary.
const SUMMARY_CHARS: usize = 280;
/// Recent member vectors kept per event for exact-repeat detection.
const REPEAT_MEMORY: usize = 64;

/// Internal bookkeeping for one active event.
struct EventRecord {
    id: Id,
    first_seen: Timestamp,
    last_updated: Timestamp,
    state: EventState,
    title: String,
    summary: String,
    summary_source_chars: usize,
    item_ids: Vec<Id>,
    /// Supporting source id -> independence group.
    supporters: BTreeMap<String, String>,
    /// Sources that reported a denial of this event.
    contesters: BTreeSet<String>,
    centroid: Centroid,
    recent: VecDeque<(String, SparseVec)>,
    outcome_recorded: bool,
}

impl EventRecord {
    /// `(independent groups, combined credibility)` of the supporting sources.
    fn support(&self, book: &CredibilityBook) -> (u32, f64) {
        let mut groups: BTreeMap<&str, f64> = BTreeMap::new();
        for (sid, group) in &self.supporters {
            let w = book.weight(sid);
            let e = groups.entry(group.as_str()).or_insert(0.0);
            if w > *e {
                *e = w;
            }
        }
        (groups.len() as u32, noisy_or(groups.values().copied()))
    }

    fn snapshot(&self, book: &CredibilityBook) -> Event {
        let (independent, credibility) = self.support(book);
        let sources: BTreeSet<&String> = self
            .supporters
            .keys()
            .chain(self.contesters.iter())
            .collect();
        Event {
            id: self.id,
            first_seen: self.first_seen,
            last_updated: self.last_updated,
            state: self.state,
            title: self.title.clone(),
            summary: self.summary.clone(),
            item_ids: self.item_ids.clone(),
            source_ids: sources.into_iter().cloned().collect(),
            independent_sources: independent,
            credibility,
        }
    }

    fn is_repeat(&self, source_id: &str, v: &SparseVec, repeat_similarity: f64) -> bool {
        self.recent
            .iter()
            .any(|(s, rv)| s == source_id && rv.cosine(v) >= repeat_similarity)
    }

    fn remember(&mut self, source_id: &str, v: SparseVec) {
        if self.recent.len() >= REPEAT_MEMORY {
            self.recent.pop_front();
        }
        self.recent.push_back((source_id.to_string(), v));
    }

    fn note_body(&mut self, body: &str) {
        let n = body.chars().count();
        if n > self.summary_source_chars {
            self.summary_source_chars = n;
            self.summary = summarize(body);
        }
    }
}

fn summarize(body: &str) -> String {
    body.chars().take(SUMMARY_CHARS).collect()
}

/// Compact record of an expired event, kept so `record_outcome` still works.
struct Archived {
    supporters: Vec<String>,
    contesters: Vec<String>,
    last_updated: Timestamp,
    outcome_recorded: bool,
}

struct State {
    next_seq: u64,
    /// Active events by creation sequence (deterministic iteration and tie-breaking).
    events: BTreeMap<u64, EventRecord>,
    by_id: BTreeMap<Id, u64>,
    archive: BTreeMap<Id, Archived>,
    book: CredibilityBook,
}

impl State {
    fn archive_event(&mut self, seq: u64) {
        if let Some(rec) = self.events.remove(&seq) {
            self.by_id.remove(&rec.id);
            self.archive.insert(
                rec.id,
                Archived {
                    supporters: rec.supporters.keys().cloned().collect(),
                    contesters: rec.contesters.into_iter().collect(),
                    last_updated: rec.last_updated,
                    outcome_recorded: rec.outcome_recorded,
                },
            );
        }
    }

    fn prune(&mut self, now: Timestamp, cfg: &VerifyConfig) {
        let cutoff = now - Duration::hours(i64::from(cfg.window_hours));
        let expired: Vec<u64> = self
            .events
            .iter()
            .filter(|(_, e)| e.last_updated < cutoff)
            .map(|(s, _)| *s)
            .collect();
        for seq in expired {
            self.archive_event(seq);
        }
        while self.events.len() >= cfg.max_active_events {
            // Evict the least recently active event (lowest sequence on ties).
            let oldest = self
                .events
                .iter()
                .min_by_key(|(s, e)| (e.last_updated, **s))
                .map(|(s, _)| *s);
            match oldest {
                Some(seq) => {
                    warn!(
                        seq,
                        "active event cap reached, evicting least recently active event"
                    );
                    self.archive_event(seq);
                }
                None => break,
            }
        }
        let archive_cutoff = now - Duration::days(i64::from(cfg.archive_days));
        self.archive.retain(|_, a| a.last_updated >= archive_cutoff);
    }
}

/// Layer 2 implementation of [`Verifier`].
pub struct VerificationEngine {
    cfg: VerifyConfig,
    clock: Arc<dyn Clock>,
    registry: SourceRegistry,
    cues: PhraseSet,
    embedder: Box<dyn Embedder>,
    thresholds: Thresholds,
    state: Mutex<State>,
}

/// `(source id, configured weight, learned weight)` as shown by `autotrader sources`.
pub type SourceWeight = (String, Option<f64>, Option<f64>);

impl VerificationEngine {
    /// Build an engine with the default [`HashingEmbedder`] (using `cfg.concepts`).
    ///
    /// Fails if the config does not validate.
    pub fn new(cfg: VerifyConfig, clock: Arc<dyn Clock>) -> anyhow::Result<Self> {
        let embedder = HashingEmbedder::new(&cfg.concepts);
        Self::with_embedder(cfg, clock, Box::new(embedder))
    }

    /// Build an engine with a custom [`Embedder`].
    pub fn with_embedder(
        cfg: VerifyConfig,
        clock: Arc<dyn Clock>,
        embedder: Box<dyn Embedder>,
    ) -> anyhow::Result<Self> {
        cfg.validate()?;
        let registry = SourceRegistry::new(&cfg);
        let cues = PhraseSet::new(&cfg.denial_cues);
        let thresholds = Thresholds {
            confirm_min_weight: cfg.confirm_min_weight,
            developing_min_credibility: cfg.developing_min_credibility,
        };
        let state = State {
            next_seq: 0,
            events: BTreeMap::new(),
            by_id: BTreeMap::new(),
            archive: BTreeMap::new(),
            book: CredibilityBook::new(cfg.prior_strength),
        };
        Ok(VerificationEngine {
            cfg,
            clock,
            registry,
            cues,
            embedder,
            thresholds,
            state: Mutex::new(state),
        })
    }

    /// Current learned weight of `source_id` (the registry prior if never seen), for monitoring.
    pub fn source_weight(&self, source_id: &str, kind: at_core::SourceKind) -> anyhow::Result<f64> {
        let st = self.lock()?;
        let seen = st.book.weight(source_id);
        if seen > 0.0 {
            return Ok(seen);
        }
        Ok(self.registry.resolve(source_id, kind).prior)
    }

    /// Learned source beliefs, for saving across restarts: `source_id -> [alpha, beta]`.
    pub fn export_credibility(&self) -> anyhow::Result<BTreeMap<String, [f64; 2]>> {
        Ok(self.lock()?.book.entries().into_iter().collect())
    }

    /// Restore beliefs saved by [`VerificationEngine::export_credibility`]. Entries with invalid
    /// numbers are skipped. Returns how many were restored.
    pub fn import_credibility(&self, saved: &BTreeMap<String, [f64; 2]>) -> anyhow::Result<usize> {
        let mut st = self.lock()?;
        Ok(saved
            .iter()
            .filter(|(id, [a, b])| st.book.restore(id, *a, *b))
            .count())
    }

    /// `(source_id, configured prior, learned weight)` for every registered or seen source,
    /// sorted by id. The prior is `None` for a source matched by no registry entry (exact id or
    /// the part before ':'); `learned` is `None` for a source never seen.
    pub fn source_report(&self) -> anyhow::Result<Vec<SourceWeight>> {
        let st = self.lock()?;
        let learned: BTreeMap<String, f64> = st
            .book
            .entries()
            .into_iter()
            .map(|(id, [a, b])| (id, if a + b > 0.0 { a / (a + b) } else { 0.0 }))
            .collect();
        let mut ids: BTreeSet<String> = learned.keys().cloned().collect();
        ids.extend(self.cfg.sources.iter().map(|e| e.id.clone()));
        let prior_of = |id: &str| {
            let family = id.split(':').next().unwrap_or(id);
            self.cfg
                .sources
                .iter()
                .find(|e| e.id == id)
                .or_else(|| self.cfg.sources.iter().find(|e| e.id == family))
                .map(|e| e.credibility)
        };
        Ok(ids
            .into_iter()
            .map(|id| {
                let p = prior_of(&id);
                let l = learned.get(&id).copied();
                (id, p, l)
            })
            .collect())
    }

    /// Number of events currently in the active window.
    pub fn active_events(&self) -> anyhow::Result<usize> {
        Ok(self.lock()?.events.len())
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("verification state poisoned"))
    }

    /// Prepare the item: folded text for cue detection and the (cue-stripped) embedding.
    fn analyse(&self, item: &RawItem) -> (bool, SparseVec) {
        let cue_text: String = format!(
            "{} {}",
            item.title,
            item.body.chars().take(CUE_BODY_CHARS).collect::<String>()
        );
        let folded = fold(&cue_text);
        let has_cue = self.cues.contains_any(&tokens(&folded));

        let embed_text: String = format!(
            "{} {}",
            item.title,
            item.body.chars().take(EMBED_BODY_CHARS).collect::<String>()
        );
        let embed_folded = fold(&embed_text);
        let stripped = self.cues.strip(&tokens(&embed_folded)).join(" ");
        (has_cue, self.embedder.embed(&stripped))
    }

    fn process_item(&self, item: RawItem) -> anyhow::Result<Option<EventUpdate>> {
        self.process_item_with(item, None)
    }

    /// `replay`: rebuilding after a restart. The item is processed as of its arrival time, and a
    /// new event gets the id it had before (`Some(id)`), so trades and outcomes still match it.
    fn process_item_with(
        &self,
        item: RawItem,
        replay: Option<Option<Id>>,
    ) -> anyhow::Result<Option<EventUpdate>> {
        let now = if replay.is_some() {
            item.received_at
        } else {
            self.clock.now()
        };
        let forced_id = replay.flatten();
        let src = self.registry.resolve(&item.source_id, item.source_kind);
        let (has_cue, vec) = self.analyse(&item);
        if vec.is_empty() {
            debug!(item = %item.id, source = %item.source_id, "item has no content features, ignored");
            return Ok(None);
        }
        let official_denial = has_cue && src.can_confirm;
        let threshold = if has_cue {
            self.cfg.denial_similarity_threshold
        } else {
            self.cfg.similarity_threshold
        };

        let mut guard = self.lock()?;
        let st = &mut *guard;
        st.prune(now, &self.cfg);
        st.book.ensure(&item.source_id, src.prior);
        let weight = st.book.weight(&item.source_id);

        let matched = best_match(
            st.events.iter().map(|(s, e)| (*s, &e.centroid)),
            &vec,
            threshold,
        );
        let ctx = ItemCtx {
            item: &item,
            src: &src,
            vec,
            has_cue,
            official_denial,
            weight,
            now,
            forced_id,
        };

        let (event, change) = match matched {
            Some((seq, sim)) => {
                debug!(item = %item.id, seq, sim, "item matched existing event");
                match self.attach(st, seq, ctx) {
                    Some(r) => r,
                    None => return Ok(None),
                }
            }
            None => self.create(st, ctx),
        };
        if replay.is_some() {
            debug!(event = %event.id, state = ?event.state, "story rebuilt");
        } else {
            info!(event = %event.id, state = ?event.state, change = ?change, "event update");
        }
        Ok(Some(EventUpdate {
            id: new_id(),
            at: now,
            event,
            change,
            trigger_item: item,
        }))
    }

    fn evidence(&self, ctx: &ItemCtx<'_>, rec: &EventRecord, book: &CredibilityBook) -> Evidence {
        let (independent_sources, credibility) = rec.support(book);
        Evidence {
            official_denial: ctx.official_denial,
            confirming_report: !ctx.has_cue
                && ctx.src.can_confirm
                && ctx.weight >= self.cfg.confirm_min_weight,
            independent_sources,
            credibility,
        }
    }

    /// Create a new event from `ctx`.
    fn create(&self, st: &mut State, ctx: ItemCtx<'_>) -> (Event, EventChange) {
        let seq = st.next_seq;
        st.next_seq += 1;
        let mut rec = EventRecord {
            id: ctx.forced_id.unwrap_or_else(new_id),
            first_seen: ctx.now,
            last_updated: ctx.now,
            state: EventState::Rumor,
            title: ctx.item.title.clone(),
            summary: String::new(),
            summary_source_chars: 0,
            item_ids: vec![ctx.item.id],
            supporters: BTreeMap::new(),
            contesters: BTreeSet::new(),
            centroid: Centroid::from_vec(&ctx.vec),
            recent: VecDeque::new(),
            outcome_recorded: false,
        };
        rec.note_body(&ctx.item.body);
        if rec.summary.is_empty() {
            rec.summary = summarize(&ctx.item.title);
        }
        rec.remember(&ctx.item.source_id, ctx.vec.clone());
        if ctx.has_cue {
            // A denial never supports the claim it denies.
            rec.contesters.insert(ctx.item.source_id.clone());
        } else {
            rec.supporters
                .insert(ctx.item.source_id.clone(), ctx.src.group.clone());
        }
        let ev = self.evidence(&ctx, &rec, &st.book);
        rec.state = next_state(EventState::Rumor, &ev, &self.thresholds);
        let event = rec.snapshot(&st.book);
        st.by_id.insert(rec.id, seq);
        st.events.insert(seq, rec);
        (event, EventChange::New)
    }

    /// Attach `ctx` to event `seq`. `None` means no update is emitted.
    fn attach(&self, st: &mut State, seq: u64, ctx: ItemCtx<'_>) -> Option<(Event, EventChange)> {
        let State { events, book, .. } = st;
        let rec = events.get_mut(&seq)?;
        if rec.is_repeat(&ctx.item.source_id, &ctx.vec, self.cfg.repeat_similarity) {
            debug!(item = %ctx.item.id, "exact repeat from same source dropped");
            return None;
        }

        let (groups_before, _) = rec.support(book);
        let prev = rec.state;

        rec.last_updated = ctx.now;
        rec.item_ids.push(ctx.item.id);
        rec.note_body(&ctx.item.body);
        rec.centroid.add(&ctx.vec);
        rec.remember(&ctx.item.source_id, ctx.vec.clone());
        if ctx.has_cue {
            rec.contesters.insert(ctx.item.source_id.clone());
        } else {
            rec.supporters
                .insert(ctx.item.source_id.clone(), ctx.src.group.clone());
        }

        if prev == EventState::Debunked {
            // Terminal: bookkeeping only, nothing downstream can act on it.
            return None;
        }
        if ctx.has_cue && !ctx.official_denial {
            // An unofficial denial is recorded (for learning) but moves nothing.
            return None;
        }

        let ev = self.evidence(&ctx, rec, book);
        let next = next_state(prev, &ev, &self.thresholds);
        rec.state = next;
        let change = if next != prev {
            EventChange::StateChanged { from: prev }
        } else if ev.independent_sources > groups_before {
            EventChange::Corroborated
        } else {
            return None;
        };
        Some((rec.snapshot(book), change))
    }

    fn apply_outcome(&self, event_id: Id, accurate: bool) -> anyhow::Result<()> {
        let mut guard = self.lock()?;
        let State {
            events,
            by_id,
            archive,
            book,
            ..
        } = &mut *guard;
        let (supporters, contesters, already): (Vec<String>, Vec<String>, bool) =
            if let Some(rec) = by_id.get(&event_id).and_then(|s| events.get_mut(s)) {
                let done = rec.outcome_recorded;
                rec.outcome_recorded = true;
                (
                    rec.supporters.keys().cloned().collect(),
                    rec.contesters.iter().cloned().collect(),
                    done,
                )
            } else if let Some(a) = archive.get_mut(&event_id) {
                let done = a.outcome_recorded;
                a.outcome_recorded = true;
                (a.supporters.clone(), a.contesters.clone(), done)
            } else {
                anyhow::bail!(
                    "unknown event {event_id} (never seen or archived more than {} days ago)",
                    self.cfg.archive_days
                );
            };
        if already {
            warn!(event = %event_id, "outcome already recorded, ignoring duplicate");
            return Ok(());
        }
        for s in &supporters {
            book.update(s, accurate);
        }
        // Sources that denied the event were right exactly when the event was not accurate.
        for s in &contesters {
            if !supporters.contains(s) {
                book.update(s, !accurate);
            }
        }
        info!(event = %event_id, accurate, supporters = supporters.len(), contesters = contesters.len(), "outcome recorded");
        Ok(())
    }
}

/// Per-item facts shared by `create` and `attach`.
struct ItemCtx<'a> {
    item: &'a RawItem,
    src: &'a ResolvedSource,
    vec: SparseVec,
    has_cue: bool,
    official_denial: bool,
    weight: f64,
    now: Timestamp,
    /// Rebuild only: the id this event had before the restart.
    forced_id: Option<Id>,
}

/// What [`VerificationEngine::warm_start`] rebuilt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WarmStart {
    pub items: usize,
    pub active_events: usize,
}

impl VerificationEngine {
    /// Rebuild the story memory after a restart by re-reading the items of the last
    /// `window_hours` (oldest first), each paired with the event id the journal recorded for it.
    /// Nothing is emitted: the updates were already journaled and acted on. `outcomes_recorded`
    /// lists events whose outcome was already learned, so it is never learned twice.
    pub fn warm_start(
        &self,
        history: impl IntoIterator<Item = (RawItem, Option<Id>)>,
        outcomes_recorded: &[Id],
    ) -> anyhow::Result<WarmStart> {
        let mut items = 0;
        for (item, event_id) in history {
            self.process_item_with(item, Some(event_id))?;
            items += 1;
        }
        let mut st = self.lock()?;
        // Expire what is already too old as of now.
        let now = self.clock.now();
        st.prune(now, &self.cfg);
        for id in outcomes_recorded {
            if let Some(seq) = st.by_id.get(id).copied() {
                if let Some(rec) = st.events.get_mut(&seq) {
                    rec.outcome_recorded = true;
                }
            }
            if let Some(a) = st.archive.get_mut(id) {
                a.outcome_recorded = true;
            }
        }
        Ok(WarmStart {
            items,
            active_events: st.events.len(),
        })
    }
}

#[async_trait]
impl Verifier for VerificationEngine {
    /// Cluster `item` into an event and classify it. `Ok(None)` for content-free items, exact
    /// repeats, items attached to a debunked event, unofficial denials and same-group repeats
    /// that change nothing.
    async fn process(&self, item: RawItem) -> anyhow::Result<Option<EventUpdate>> {
        self.process_item(item)
    }

    /// Update the Beta credibility of every source that contributed to `event_id`. A second call
    /// for the same event is ignored; an unknown event is an error.
    async fn record_outcome(&self, event_id: Id, accurate: bool) -> anyhow::Result<()> {
        self.apply_outcome(event_id, accurate)
    }
}
