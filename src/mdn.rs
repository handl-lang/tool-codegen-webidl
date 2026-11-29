//! MDN web-docs doc source for the WebIDL backend.

use handl_plugin_codegen::{DocSource, http_get};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

/// Best-effort doc lookup via MDN. Fetches
/// `https://developer.mozilla.org/en-US/docs/Web/API/<path>/index.json`
/// and extracts the `doc.summary` field. Results are cached per key.
/// Returns `None` on network errors, non-200 responses, or missing
/// content.
pub struct MdnDocSource {
    cache: RefCell<HashMap<String, Option<String>>>,
    cache_path: Option<PathBuf>,
}

impl MdnDocSource {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(HashMap::new()),
            cache_path: None,
        }
    }

    /// Like [`MdnDocSource::new`] but persists the lookup cache as a JSON
    /// map at `path` — loaded on construction, written back on drop.
    /// Repeat codegen runs then skip the network entirely for known keys
    /// (misses are cached too, so 404s don't refetch).
    pub fn with_disk_cache(path: PathBuf) -> Self {
        let cache = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            cache: RefCell::new(cache),
            cache_path: Some(path),
        }
    }

    /// Fetch `key`'s doc over HTTP without consulting or writing the
    /// cache. An associated function (no `&self`) so `prefetch` worker
    /// threads can call it without sharing the `RefCell` cache — the
    /// only cache access stays on the calling thread.
    fn lookup_uncached(key: &str) -> Option<String> {
        for path in mdn_paths(key) {
            let url = format!("https://developer.mozilla.org/en-US/docs/Web/API/{path}/index.json");
            let Ok(body) = http_get(&url, 10_000) else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) else {
                continue;
            };
            // The MDN index.json holds `doc.summary` as the short description.
            if let Some(doc) = json["doc"]["summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            {
                return Some(doc);
            }
        }
        None
    }
}

/// Candidate MDN page paths for a doc key, tried in order. Interface
/// keys (`URL`) map to `URL`; member keys (`URL.href`) map to
/// `URL/href`, with the `_static` suffix as fallback — MDN puts static
/// members at `member_static` and there is no way to tell static from
/// instance in the key. Constructors arrive as `URL.constructor` but
/// MDN hosts them at `URL/URL`.
fn mdn_paths(key: &str) -> Vec<String> {
    match key.split_once('.') {
        None => vec![key.to_string()],
        Some((interface, "constructor")) => vec![format!("{interface}/{interface}")],
        Some((interface, member)) => vec![
            format!("{interface}/{member}"),
            format!("{interface}/{member}_static"),
        ],
    }
}

impl Drop for MdnDocSource {
    fn drop(&mut self) {
        if let Some(path) = &self.cache_path
            && let Ok(json) = serde_json::to_string(&*self.cache.borrow())
        {
            let _ = std::fs::write(path, json);
        }
    }
}

impl Default for MdnDocSource {
    fn default() -> Self {
        Self::new()
    }
}

impl DocSource for MdnDocSource {
    fn lookup(&self, key: &str) -> Option<String> {
        if let Some(cached) = self.cache.borrow().get(key) {
            return cached.clone();
        }
        let result = Self::lookup_uncached(key);
        self.cache
            .borrow_mut()
            .insert(key.to_string(), result.clone());
        result
    }

    /// Fetch all uncached `keys` concurrently via `fetch_parallel` —
    /// one blocking `http_get` per key was the cold-run bottleneck
    /// (~2.5k keys × latency). The calling thread is the sole writer to
    /// `self.cache` (workers only run `lookup_uncached`), so the
    /// `RefCell` never crosses a thread boundary and the disk-cache
    /// `Drop` stays consistent.
    fn prefetch(&self, keys: &[&str]) {
        // Dedupe and skip entries the cache already knows (hits *and*
        // cached misses).
        let mut pending: Vec<&str> = Vec::new();
        {
            let cache = self.cache.borrow();
            for &key in keys {
                if !cache.contains_key(key) && !pending.contains(&key) {
                    pending.push(key);
                }
            }
        }
        if pending.is_empty() {
            return;
        }
        let mut cache = self.cache.borrow_mut();
        for (key, doc) in fetch_parallel(&pending, &Self::lookup_uncached) {
            cache.entry(key).or_insert(doc);
        }
    }
}

/// Max concurrent doc fetches — enough to hide MDN latency without
/// hammering the host.
const MAX_FETCH_WORKERS: usize = 16;

/// Run `fetch` over `keys` on up to [`MAX_FETCH_WORKERS`] scoped
/// threads, returning `(key, result)` pairs. Workers pull keys off a
/// shared atomic index and stream results back over a channel, so
/// output order is completion order, not input order. `fetch` is
/// shared by reference (`Sync`) and must not touch the caller's cache —
/// callers merge results afterwards.
fn fetch_parallel<'a>(
    keys: &[&'a str],
    fetch: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Vec<(String, Option<String>)> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers = std::thread::available_parallelism()
        .map(std::num::NonZero::get)
        .unwrap_or(4)
        .min(keys.len())
        .min(MAX_FETCH_WORKERS);
    let next = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<(String, Option<String>)>();
    let keys = &keys;
    let next = &next;
    let mut out = Vec::with_capacity(keys.len());
    std::thread::scope(|s| {
        for _ in 0..workers {
            let tx = tx.clone();
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&key) = keys.get(i) else {
                        break;
                    };
                    // A dead receiver means the caller went away; stop
                    // rather than fail the whole batch.
                    if tx.send((key.to_string(), fetch(key))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for _ in 0..keys.len() {
            if let Ok(pair) = rx.recv() {
                out.push(pair);
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::{MdnDocSource, fetch_parallel, mdn_paths};
    use handl_plugin_codegen::DocSource;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn paths_map_member_keys_to_slugs() {
        assert_eq!(mdn_paths("URL"), vec!["URL".to_string()]);
        assert_eq!(
            mdn_paths("URL.href"),
            vec!["URL/href".to_string(), "URL/href_static".to_string()]
        );
        // Constructor keys resolve to the `Interface/Interface` page.
        assert_eq!(mdn_paths("URL.constructor"), vec!["URL/URL".to_string()]);
    }

    /// `fetch_parallel` must actually overlap fetches — a serial
    /// implementation would never see `in_flight > 1`.
    #[test]
    fn fetch_parallel_overlaps_fetches() {
        let in_flight = AtomicUsize::new(0);
        let max_in_flight = AtomicUsize::new(0);
        let fetch = |key: &str| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Some(key.to_string())
        };
        let keys: Vec<String> = (0..32).map(|i| format!("K{i}")).collect();
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut results = fetch_parallel(&refs, &fetch);
        // Completion order is arbitrary — sort and verify the full set.
        results.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(results.len(), 32);
        let mut seen: Vec<&str> = results.iter().map(|(k, _)| k.as_str()).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 32, "every key fetched exactly once");
        for (key, doc) in &results {
            assert_eq!(doc.as_deref(), Some(key.as_str()));
        }
        assert!(
            max_in_flight.load(Ordering::SeqCst) > 1,
            "fetches ran serially — prefetch would not help"
        );
    }

    /// `prefetch` on already-cached keys is a no-op — no network, and
    /// cached misses are not refetched.
    #[test]
    fn prefetch_skips_cached_keys() {
        let source = MdnDocSource::new();
        source
            .cache
            .borrow_mut()
            .insert("URL".to_string(), Some("doc".to_string()));
        source.cache.borrow_mut().insert("MISS".to_string(), None);
        DocSource::prefetch(&source, &["URL", "MISS", "URL"]);
        assert_eq!(source.cache.borrow().len(), 2);
        assert_eq!(
            source.lookup("URL").as_deref(),
            Some("doc"),
            "cached value preserved"
        );
    }
}
