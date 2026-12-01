//! Short in-memory cache of stable upstream reads. Each replica has its own copy, so entries live a short
//! time and the BFF clears them on its own writes. The key holds everything the answer depends on, **the caller
//! first** ([`caller_key`]): an answer filtered by the caller's rights is never served to another caller.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, Shared};

type Loading<V, E> = Shared<BoxFuture<'static, Result<V, E>>>;

struct Inner<V, E> {
    entries: HashMap<String, (V, Instant)>,
    order: Vec<String>,
    loading: HashMap<String, Loading<V, E>>,
    generation: u64,
}

/// TTL cache with shared in-flight loads and invalidations that drop overtaken loads.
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
                order: Vec::new(),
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

    /// The live value of `key`.
    pub fn get(&self, key: &str) -> Option<V> {
        let mut inner = self.lock();
        let expired = match inner.entries.get(key) {
            Some((value, expires_at)) if *expires_at > Instant::now() => {
                return Some(value.clone())
            }
            Some(_) => true,
            None => false,
        };
        if expired {
            inner.entries.remove(key);
            inner.order.retain(|existing| existing != key);
        }
        None
    }

    /// Stores `value` under `key`. A load of `key` still in flight answers its callers but does not overwrite it.
    pub fn insert(&self, key: &str, value: V) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.loading.remove(key);
        Self::store(&mut inner, key, value, self.ttl, self.max_entries);
    }

    fn store(inner: &mut Inner<V, E>, key: &str, value: V, ttl: Duration, max_entries: usize) {
        inner.order.retain(|existing| existing != key);
        inner.order.push(key.to_owned());
        inner
            .entries
            .insert(key.to_owned(), (value, Instant::now() + ttl));
        while inner.entries.len() > max_entries && !inner.order.is_empty() {
            let oldest = inner.order.remove(0);
            inner.entries.remove(&oldest);
        }
    }

    /// The live value of `key`, or the result of `load` stored under it. Concurrent calls share one load; a failed
    /// load stores nothing; a load an invalidation overtook answers its caller but is not stored.
    ///
    /// # Errors
    /// The error of `load`.
    pub async fn get_or_load<F, Fut>(&self, key: &str, load: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
    {
        if let Some(value) = self.get(key) {
            return Ok(value);
        }
        let (shared, generation) = {
            let mut inner = self.lock();
            let generation = inner.generation;
            let shared = inner
                .loading
                .entry(key.to_owned())
                .or_insert_with(|| load().boxed().shared())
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
                Self::store(&mut inner, key, value.clone(), self.ttl, self.max_entries);
            }
        }
        drop(inner);
        result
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
        inner.order.retain(|existing| !matches(existing));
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
}
