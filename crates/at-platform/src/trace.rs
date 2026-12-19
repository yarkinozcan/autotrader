//! Human-readable rendering of journal traces for the ops API and operators.

use at_core::PipelineMessage;

use crate::journal::{JournalEntry, Trace};

/// One-line description of a message, for audit listings.
pub fn describe(msg: &PipelineMessage) -> String {
    match msg {
        PipelineMessage::RawItem(m) => {
            format!("raw item from {}: {}", m.source_id, truncate(&m.title, 120))
        }
        PipelineMessage::EventUpdate(m) => format!(
            "event {} -> {:?} ({:?}, {} independent sources, credibility {:.2}): {}",
            m.event.id,
            m.event.state,
            m.change,
            m.event.independent_sources,
            m.event.credibility,
            truncate(&m.event.title, 120)
        ),
        PipelineMessage::Signal(m) => format!(
            "signal {:?} {} confidence {:.2} expected move {:.1}% ({:?}, {:?})",
            m.direction,
            m.symbol,
            m.confidence,
            m.expected_move * 100.0,
            m.event_state,
            m.urgency
        ),
        PipelineMessage::RiskDecision(m) => format!(
            "risk decision {:?}, {} intent(s){}",
            m.verdict,
            m.intents.len(),
            if m.reasons.is_empty() {
                String::new()
            } else {
                format!(": {}", truncate(&m.reasons.join("; "), 160))
            }
        ),
        PipelineMessage::Order(m) => {
            format!(
                "order {:?} {:?} {} x{} -> {:?} (filled {})",
                m.side, m.order_type, m.symbol, m.quantity, m.status, m.filled_qty
            )
        }
        PipelineMessage::Fill(m) => format!(
            "fill {:?} {} x{} @ {} fee {}",
            m.side, m.symbol, m.quantity, m.price, m.fee
        ),
        PipelineMessage::Alert(m) => format!(
            "alert [{:?}] {}: {}",
            m.severity,
            m.source,
            truncate(&m.message, 200)
        ),
        PipelineMessage::Snapshot(m) => format!(
            "snapshot equity {:.2} cash {:.2}, {} position(s)",
            m.equity,
            m.cash,
            m.positions.len()
        ),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

/// `"#<seq> <time> <kind>: <description>"` for one entry (falls back to the kind if the payload
/// cannot be decoded, e.g. it was written by a newer version).
pub fn describe_entry(e: &JournalEntry) -> String {
    let text = e
        .message()
        .map(|m| describe(&m))
        .unwrap_or_else(|_| "undecodable payload".into());
    format!("#{} {} {}: {}", e.seq, e.at.to_rfc3339(), e.kind, text)
}

impl Trace {
    /// One line per entry, ascending.
    pub fn summary(&self) -> Vec<String> {
        self.entries.iter().map(describe_entry).collect()
    }

    /// Multi-line text form of [`Trace::summary`].
    pub fn to_text(&self) -> String {
        self.summary().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use at_core::testkit::{raw_item, sample_event, t0};
    use at_core::*;

    #[test]
    fn summary_has_one_line_per_entry() {
        let j = Journal::open_in_memory().unwrap();
        let item = raw_item("src", SourceKind::News, "Rate hike", "b", t0());
        let up = EventUpdate {
            id: new_id(),
            at: t0(),
            event: sample_event(EventState::Rumor, t0()),
            change: EventChange::New,
            trigger_item: item.clone(),
        };
        j.append(&PipelineMessage::RawItem(item.clone())).unwrap();
        j.append(&PipelineMessage::EventUpdate(up)).unwrap();
        let t = j.trace(item.id).unwrap();
        let lines = t.summary();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("#1 ") && lines[0].contains("raw item from src: Rate hike"));
        assert!(lines[1].contains("Rumor"));
        assert_eq!(t.to_text().lines().count(), 2);
    }

    #[test]
    fn truncation_is_char_safe() {
        assert_eq!(truncate("çğüöşıİ", 3), "çğü…");
        assert_eq!(truncate("abc", 3), "abc");
    }
}
