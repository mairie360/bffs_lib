//! Short in-memory cache of stable upstream reads. Each replica has its own copy, so entries live a short
//! time and the BFF clears them on its own writes. The key holds everything the answer depends on, **the caller
//! first** ([`caller_key`]): an answer filtered by the caller's rights is never served to another caller.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, Shared};

type Loading<V, E> = Shared<BoxFuture<'static, Result<Arc<V>, E>>>;

/// A stored value, shared with every reader, and when it expires.
struct Entry<V> {
    value: Arc<V>,
    expires_at: Instant,
    /// Position of this entry in `Inner::order`.
    stamp: u64,
}

struct Inner<V, E> {
    entries: HashMap<String, Entry<V>>,
    /// Keys in insertion order with their stamp. Every entry has the same TTL, so this is also the expiry order. A
    /// key stored again or dropped leaves a stale item here (its stamp no longer matches), skipped when reached.
    order: VecDeque<(String, u64)>,
    next_stamp: u64,
    loading: HashMap<String, Loading<V, E>>,
    generation: u64,
}

impl<V, E> Inner<V, E> {
    /// Whether the oldest item of `order` still designates a stored entry.
    fn front_is_live(&self) -> Option<bool> {
        self.order.front().map(|(key, stamp)| {
            self.entries
                .get(key)
                .is_some_and(|entry| entry.stamp == *stamp)
        })
    }

    /// Drops the oldest stored entry, and every stale item met on the way.
    fn evict_oldest(&mut self) {
        while let Some((key, stamp)) = self.order.pop_front() {
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.stamp == stamp)
            {
                self.entries.remove(&key);
                return;
            }
        }
    }

    /// Drops the expired entries, oldest first, without waiting for a read of their key.
    fn purge_expired(&mut self, now: Instant) {
        while let Some(live) = self.front_is_live() {
            if live {
                let (key, _) = &self.order[0];
                if self.entries[key].expires_at > now {
                    break;
                }
                self.evict_oldest();
            } else {
                self.order.pop_front();
            }
        }
    }

    /// Rebuilds `order` without its stale items once they outnumber the entries, so it stays bounded.
    fn compact_order(&mut self) {
        if self.order.len() > 2 * self.entries.len() + 16 {
            let entries = &self.entries;
            self.order
                .retain(|(key, stamp)| entries.get(key).is_some_and(|entry| entry.stamp == *stamp));
        }
    }
}

/// TTL cache with shared in-flight loads and invalidations that drop overtaken loads. Values are stored once behind an
/// [`Arc`]: [`MemoryCache::get_shared`] and [`MemoryCache::get_or_load_shared`] hand out that pointer, [`MemoryCache::get`]
/// and [`MemoryCache::get_or_load`] a clone of the value. Expired entries are dropped at each insertion.
pub struct MemoryCache<V, E> {
    ttl: Duration,
    max_entries: usize,
    inner: Mutex<Inner<V, E>>,
}

impl<V: Clone + Send + Sync + 'static, E: Clone + Send + Sync + 'static> MemoryCache<V, E> {
    /// A cache serving entries for `ttl`, keeping at most `max_entries`.
    #[must_use]
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                next_stamp: 0,
                loading: HashMap::new(),
                generation: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<V, E>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The live value of `key`, shared: no copy of the value.
    pub fn get_shared(&self, key: &str) -> Option<Arc<V>> {
        let mut inner = self.lock();
        match inner.entries.get(key) {
            Some(entry) if entry.expires_at > Instant::now() => Some(Arc::clone(&entry.value)),
            Some(_) => {
                inner.entries.remove(key);
                inner.compact_order();
                None
            }
            None => None,
        }
    }

    /// The live value of `key`, cloned. Prefer [`MemoryCache::get_shared`] for large values.
    pub fn get(&self, key: &str) -> Option<V> {
        self.get_shared(key).map(|value| (*value).clone())
    }

    /// Stores `value` under `key`. A load of `key` still in flight answers its callers but does not overwrite it.
    pub fn insert(&self, key: &str, value: V) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.loading.remove(key);
        Self::store(&mut inner, key, Arc::new(value), self.ttl, self.max_entries);
    }

    fn store(inner: &mut Inner<V, E>, key: &str, value: Arc<V>, ttl: Duration, max_entries: usize) {
        let now = Instant::now();
        inner.purge_expired(now);
        let stamp = inner.next_stamp;
        inner.next_stamp += 1;
        inner.order.push_back((key.to_owned(), stamp));
        inner.entries.insert(
            key.to_owned(),
            Entry {
                value,
                expires_at: now + ttl,
                stamp,
            },
        );
        while inner.entries.len() > max_entries {
            inner.evict_oldest();
        }
        inner.compact_order();
    }

    /// The live value of `key`, or the result of `load` stored under it, shared: no copy of the value. Concurrent
    /// calls share one load; a failed load stores nothing; a load an invalidation overtook answers its caller but is
    /// not stored.
    ///
    /// # Errors
    /// The error of `load`.
    pub async fn get_or_load_shared<F, Fut>(&self, key: &str, load: F) -> Result<Arc<V>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
    {
        if let Some(value) = self.get_shared(key) {
            return Ok(value);
        }
        let (shared, generation) = {
            let mut inner = self.lock();
            let generation = inner.generation;
            let shared = inner
                .loading
                .entry(key.to_owned())
                .or_insert_with(|| load().map(|result| result.map(Arc::new)).boxed().shared())
                .clone();
            drop(inner);
            (shared, generation)
        };
        let result = shared.clone().await;
        let mut inner = self.lock();
        if inner
            .loading
            .get(key)
            .is_some_and(|pending| pending.ptr_eq(&shared))
        {
            inner.loading.remove(key);
        }
        if let Ok(value) = &result {
            if inner.generation == generation {
                Self::store(
                    &mut inner,
                    key,
                    Arc::clone(value),
                    self.ttl,
                    self.max_entries,
                );
            }
        }
        drop(inner);
        result
    }

    /// [`MemoryCache::get_or_load_shared`], with the value cloned.
    ///
    /// # Errors
    /// The error of `load`.
    pub async fn get_or_load<F, Fut>(&self, key: &str, load: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
    {
        self.get_or_load_shared(key, load)
            .await
            .map(|value| (*value).clone())
    }

    /// Drops `key`, or every key starting with it when `prefix`.
    pub fn delete(&self, key: &str, prefix: bool) {
        let mut inner = self.lock();
        inner.generation += 1;
        let matches = |existing: &String| {
            if prefix {
                existing.starts_with(key)
            } else {
                existing == key
            }
        };
        inner.entries.retain(|existing, _| !matches(existing));
        inner.order.retain(|(existing, _)| !matches(existing));
        inner.loading.retain(|existing, _| !matches(existing));
    }

    /// Drops everything: call it after any write that may change the cached reads.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.entries.clear();
        inner.order.clear();
        inner.loading.clear();
    }

    /// Number of stored entries.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// True when no entry is stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Cache key of an answer for `user_id`, made of `parts`: `caller_key(2, &["directory"])` = `user:2:directory`.
#[must_use]
pub fn caller_key(user_id: i64, parts: &[&str]) -> String {
    std::iter::once(format!("user:{user_id}"))
        .chain(parts.iter().map(|part| (*part).to_owned()))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[actix_rt::test]
    async fn shares_loads_and_expires() {
        let cache: Arc<MemoryCache<u32, String>> =
            Arc::new(MemoryCache::new(Duration::from_millis(50), 2));
        let calls = Arc::new(AtomicUsize::new(0));
        let load = |calls: Arc<AtomicUsize>| {
            move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok::<u32, String>(7)
            }
        };
        let (a, b) = futures_util::join!(
            cache.get_or_load("k", load(calls.clone())),
            cache.get_or_load("k", load(calls.clone()))
        );
        assert_eq!(
            (a.unwrap(), b.unwrap(), calls.load(Ordering::SeqCst)),
            (7, 7, 1)
        );
        assert_eq!(cache.get("k"), Some(7));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cache.get("k"), None);
        let failed = cache
            .get_or_load("e", || async { Err::<u32, String>("x".into()) })
            .await;
        assert!(failed.is_err());
        assert!(cache.is_empty());
    }

    #[actix_rt::test]
    async fn invalidates_and_bounds() {
        let cache: MemoryCache<u32, ()> = MemoryCache::new(Duration::from_secs(60), 2);
        cache.insert("user:1:a", 1);
        cache.insert("user:1:b", 2);
        cache.insert("user:2:a", 3);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("user:1:a"), None);
        cache.delete("user:1", true);
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(caller_key(2, &["directory", "3"]), "user:2:directory:3");
    }

    #[tokio::test]
    async fn mair_1236_an_insert_is_not_overwritten_by_an_older_load() {
        let cache = Arc::new(MemoryCache::<u32, ()>::new(Duration::from_secs(60), 10));
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let loading = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .get_or_load("k", || async move {
                        wait.await.ok();
                        Ok(1)
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        cache.insert("k", 2);
        release.send(()).unwrap();
        assert_eq!(
            loading.await.unwrap(),
            Ok(1),
            "the load still answers its caller"
        );
        assert_eq!(cache.get("k"), Some(2));
    }

    #[test]
    fn mair_1334_an_insertion_purges_expired_entries_of_other_keys() {
        let cache: MemoryCache<u32, ()> = MemoryCache::new(Duration::from_millis(30), 100);
        cache.insert("old:1", 1);
        cache.insert("old:2", 2);
        std::thread::sleep(Duration::from_millis(40));
        cache.insert("new", 3);
        assert_eq!(cache.len(), 1, "the expired entries were kept until read");
        assert_eq!(cache.get("new"), Some(3));
    }

    #[test]
    fn mair_1334_a_hit_shares_the_stored_value() {
        let cache: MemoryCache<Vec<u32>, ()> = MemoryCache::new(Duration::from_secs(60), 10);
        cache.insert("k", vec![1, 2, 3]);
        let first = cache.get_shared("k").unwrap();
        let second = cache.get_shared("k").unwrap();
        assert!(Arc::ptr_eq(&first, &second), "a hit copied the value");
        assert_eq!(cache.get("k"), Some(vec![1, 2, 3]));
    }

    #[actix_rt::test]
    async fn mair_1334_a_shared_load_is_stored_once() {
        let cache: MemoryCache<Vec<u32>, ()> = MemoryCache::new(Duration::from_secs(60), 10);
        let loaded = cache
            .get_or_load_shared("k", || async { Ok(vec![4, 5]) })
            .await
            .unwrap();
        let hit = cache
            .get_or_load_shared("k", || async { Ok(vec![9]) })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&loaded, &hit));
    }

    #[test]
    fn mair_1334_the_oldest_entry_is_evicted_first_even_after_a_refresh() {
        let cache: MemoryCache<u32, ()> = MemoryCache::new(Duration::from_secs(60), 2);
        cache.insert("a", 1);
        cache.insert("b", 2);
        // "a" stored again: "b" is now the oldest.
        cache.insert("a", 10);
        cache.insert("c", 3);
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(10));
        assert_eq!(cache.get("c"), Some(3));
    }

    #[test]
    fn mair_1334_the_insertion_order_stays_bounded() {
        let cache: MemoryCache<u32, ()> = MemoryCache::new(Duration::from_secs(60), 4);
        for round in 0..1_000 {
            cache.insert("same", round);
        }
        let order = cache.lock().order.len();
        assert!(order <= 18, "order grew to {order} items for one key");
        assert_eq!(cache.get("same"), Some(999));
    }
}
