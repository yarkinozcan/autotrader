//! Bounded "already emitted" key set.

use std::collections::{HashSet, VecDeque};

/// FIFO-evicting set of dedup keys. Memory stays bounded at `capacity` keys; a key older
/// than the last `capacity` distinct keys may be emitted again (documented limit).
#[derive(Debug)]
pub struct SeenSet {
    capacity: usize,
    keys: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenSet {
    /// New set holding at most `capacity` keys (minimum 1).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        SeenSet {
            capacity,
            keys: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Record `key`. Returns `true` if it was new, `false` if already present.
    pub fn insert(&mut self, key: &str) -> bool {
        if self.keys.contains(key) {
            return false;
        }
        if self.order.len() >= self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.keys.remove(&old);
            }
        }
        self.keys.insert(key.to_string());
        self.order.push_back(key.to_string());
        true
    }

    /// Whether `key` is currently remembered.
    pub fn contains(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    /// Number of remembered keys.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// True when no key is remembered.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedups_and_evicts_oldest() {
        let mut s = SeenSet::new(2);
        assert!(s.insert("a"));
        assert!(!s.insert("a"));
        assert!(s.insert("b"));
        assert!(s.insert("c")); // evicts a
        assert_eq!(s.len(), 2);
        assert!(!s.contains("a"));
        assert!(s.contains("b") && s.contains("c"));
        assert!(s.insert("a"));
    }

    #[test]
    fn zero_capacity_is_clamped() {
        let mut s = SeenSet::new(0);
        assert!(s.insert("x"));
        assert!(!s.insert("x"));
    }
}
