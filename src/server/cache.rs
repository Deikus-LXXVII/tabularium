use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Slot<V> {
    value: V,
    stored: Instant,
    used: u64,
    epoch: u64,
}

pub struct Lru<K, V> {
    capacity: usize,
    ttl: Option<Duration>,
    inner: Mutex<LruState<K, V>>,
}

struct LruState<K, V> {
    entries: HashMap<K, Slot<V>>,
    tick: u64,
    epoch: u64,
}

impl<K: Eq + Hash + Clone, V: Clone> Lru<K, V> {
    pub fn new(capacity: usize, ttl: Option<Duration>) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl,
            inner: Mutex::new(LruState { entries: HashMap::new(), tick: 0, epoch: 0 }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LruState<K, V>> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn get(&self, key: &K) -> Option<V> {
        let mut state = self.state();
        state.tick += 1;
        let tick = state.tick;
        let epoch = state.epoch;
        let fresh = match state.entries.get(key) {
            Some(slot) => slot.epoch == epoch && self.ttl.is_none_or(|ttl| slot.stored.elapsed() <= ttl),
            None => return None,
        };
        if !fresh {
            state.entries.remove(key);
            return None;
        }
        let slot = state.entries.get_mut(key)?;
        slot.used = tick;
        Some(slot.value.clone())
    }

    pub fn put(&self, key: K, value: V) {
        let mut state = self.state();
        state.tick += 1;
        let tick = state.tick;
        let epoch = state.epoch;
        state.entries.insert(key, Slot { value, stored: Instant::now(), used: tick, epoch });
        while state.entries.len() > self.capacity {
            let oldest = state.entries.iter().min_by_key(|(_, slot)| slot.used).map(|(k, _)| k.clone());
            match oldest {
                Some(key) => {
                    state.entries.remove(&key);
                }
                None => break,
            }
        }
    }

    pub fn invalidate(&self) {
        let mut state = self.state();
        state.epoch += 1;
        state.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.state().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::Lru;
    use std::time::Duration;

    #[test]
    fn evicts_least_recently_used_and_honors_invalidation() {
        let cache: Lru<u32, u32> = Lru::new(2, None);
        cache.put(1, 10);
        cache.put(2, 20);
        assert_eq!(cache.get(&1), Some(10));
        cache.put(3, 30);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&1), Some(10));
        cache.invalidate();
        assert!(cache.is_empty());
    }

    #[test]
    fn expires_after_ttl() {
        let cache: Lru<u32, u32> = Lru::new(4, Some(Duration::from_millis(1)));
        cache.put(1, 1);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(cache.get(&1), None);
    }
}
