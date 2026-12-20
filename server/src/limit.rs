//! A fixed window per address. Memory is bounded: when the table is full,
//! old windows go first.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const MAX_KEYS: usize = 50_000;

pub struct Limiter {
    per_window: u32,
    seen: Mutex<HashMap<String, (Instant, u32)>>,
}

impl Limiter {
    pub fn new(per_window: u32) -> Self {
        Self {
            per_window,
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `cost` more is allowed for this key now.
    pub fn allow(&self, key: &str, cost: u32) -> bool {
        let now = Instant::now();
        let mut seen = self.seen.lock();
        if seen.len() >= MAX_KEYS {
            seen.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
            if seen.len() >= MAX_KEYS {
                return false;
            }
        }
        let entry = seen.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        if entry.1.saturating_add(cost) > self.per_window {
            return false;
        }
        entry.1 += cost;
        true
    }
}
