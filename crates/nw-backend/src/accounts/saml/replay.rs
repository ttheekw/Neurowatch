//! Assertions are single use: each accepted assertion's ID is remembered
//! until it would have expired anyway (its `NotOnOrAfter`, plus the clock
//! skew), and a second use is refused.
//!
//! This is a second line: an assertion must also answer a sign-in that is
//! waiting (its `InResponseTo`), and a waiting sign-in takes one answer.
//! The cache is bounded ([`MAX_ENTRIES`]); when it is full of unexpired IDs
//! the one closest to expiring makes room.

use std::collections::HashMap;
use std::sync::Mutex;

use time::OffsetDateTime;

use super::response::CLOCK_SKEW;

pub const MAX_ENTRIES: usize = 4096;

/// Assertion IDs already used, and until when each is remembered.
#[derive(Default)]
pub struct ReplayCache {
    seen: Mutex<HashMap<String, OffsetDateTime>>,
}

impl ReplayCache {
    /// Use `id` (valid until `valid_until`) at `now`: false when it was
    /// used before.
    pub fn use_once(&self, id: &str, valid_until: OffsetDateTime, now: OffsetDateTime) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.retain(|_, until| *until > now);
        if seen.contains_key(id) {
            return false;
        }
        if seen.len() >= MAX_ENTRIES {
            let soonest = seen
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(key, _)| key.clone());
            if let Some(key) = soonest {
                seen.remove(&key);
            }
        }
        seen.insert(id.to_owned(), valid_until + CLOCK_SKEW);
        true
    }

    pub fn len(&self) -> usize {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_assertion_is_accepted_once_until_it_expires() {
        let cache = ReplayCache::default();
        let now = OffsetDateTime::now_utc();
        let until = now + time::Duration::minutes(5);
        assert!(cache.use_once("_a", until, now));
        assert!(!cache.use_once("_a", until, now), "replayed");
        assert!(
            !cache.use_once("_a", until, now + time::Duration::minutes(5)),
            "skew"
        );
        // Forgotten once it could no longer be accepted anyway.
        let later = until + CLOCK_SKEW + time::Duration::seconds(1);
        assert!(cache.use_once("_a", later + time::Duration::minutes(5), later));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn the_cache_is_bounded() {
        let cache = ReplayCache::default();
        let now = OffsetDateTime::now_utc();
        for i in 0..MAX_ENTRIES + 10 {
            let until = now + time::Duration::minutes(5) + time::Duration::seconds(i as i64);
            assert!(cache.use_once(&format!("_{i}"), until, now));
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        // The newest are still remembered.
        let last = format!("_{}", MAX_ENTRIES + 9);
        assert!(!cache.use_once(&last, now + time::Duration::hours(1), now));
        assert!(!cache.is_empty());
    }
}
