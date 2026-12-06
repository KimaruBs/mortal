//! A small LRU cache bounded by total byte size rather than item count.
//!
//! Plain "keep the last N items" doesn't work well for images: a cache of "100 images" could
//! be 2MB or 200MB depending on what people are sending. Bounding by bytes keeps the memory
//! promise in the brief (point B) regardless of content.

use std::collections::HashMap;
use std::hash::Hash;

struct Entry<V> {
    value: V,
    size_bytes: usize,
}

/// Intrusive-ish doubly linked list via indices into a Vec would be the fully optimal version;
/// this uses `lru::LruCache` (already an LRU-ordered map) for the ordering and just tracks
/// total bytes alongside it so we don't have to hand-roll pointer-stable linked-list code for
/// a cache that's only ever tens to low hundreds of entries.
pub struct ByteBoundedLru<K: Eq + Hash, V> {
    inner: lru::LruCache<K, Entry<V>>,
    max_bytes: usize,
    current_bytes: usize,
}

impl<K: Eq + Hash + Clone, V> ByteBoundedLru<K, V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            // Capacity cap of 100_000 entries is just a safety ceiling so a pathological case
            // (many tiny inserts) can't grow the index map itself without bound; byte eviction
            // below is what actually enforces the memory budget in normal use.
            inner: lru::LruCache::new(std::num::NonZeroUsize::new(100_000).unwrap()),
            max_bytes,
            current_bytes: 0,
        }
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.inner.get(key).map(|e| &e.value)
    }

    pub fn contains(&mut self, key: &K) -> bool {
        self.inner.contains(key)
    }

    /// Inserts `value`, costed at `size_bytes`, evicting the least-recently-used entries until
    /// the total fits within `max_bytes` (an item larger than `max_bytes` on its own is still
    /// inserted - callers that care should check `size_bytes` against their own ceiling first
    /// and skip caching oversized items rather than rely on this to reject them).
    pub fn put(&mut self, key: K, value: V, size_bytes: usize) {
        if let Some(old) = self.inner.pop(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(old.size_bytes);
        }

        while self.current_bytes + size_bytes > self.max_bytes {
            match self.inner.pop_lru() {
                Some((_, evicted)) => {
                    self.current_bytes = self.current_bytes.saturating_sub(evicted.size_bytes);
                }
                None => break, // cache already empty, nothing left to evict
            }
        }

        self.inner.put(key, Entry { value, size_bytes });
        self.current_bytes += size_bytes;
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let entry = self.inner.pop(key)?;
        self.current_bytes = self.current_bytes.saturating_sub(entry.size_bytes);
        Some(entry.value)
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_first_when_over_budget() {
        let mut cache: ByteBoundedLru<i32, Vec<u8>> = ByteBoundedLru::new(10);
        cache.put(1, vec![0; 4], 4);
        cache.put(2, vec![0; 4], 4);
        cache.put(3, vec![0; 4], 4); // now 12 bytes wanted, budget 10 -> evict key 1
        assert!(!cache.contains(&1));
        assert!(cache.contains(&2));
        assert!(cache.contains(&3));
        assert!(cache.current_bytes() <= 10);
    }

    #[test]
    fn touching_an_entry_protects_it_from_eviction() {
        let mut cache: ByteBoundedLru<i32, Vec<u8>> = ByteBoundedLru::new(10);
        cache.put(1, vec![0; 4], 4);
        cache.put(2, vec![0; 4], 4);
        let _ = cache.get(&1); // 1 is now more-recently-used than 2
        cache.put(3, vec![0; 4], 4); // must evict 2, not 1
        assert!(cache.contains(&1));
        assert!(!cache.contains(&2));
    }
}
