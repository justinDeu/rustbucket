//! The pages a session fetched, kept for 15 minutes.

use super::Format;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a fetched page stays usable.
pub const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Most pages one session keeps.
const MAX_ENTRIES: usize = 64;

/// Most bytes of pages one session keeps: text and addresses. The entry
/// limit alone would let 64 pages of the largest size hold the daemon's
/// memory for a quarter hour.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Largest text the cache takes for one page. The converter's output limit
/// is the same number, so every page the tool renders fits. A page over it
/// was not bounded by the tool, and is not kept.
const MAX_PAGE_BYTES: usize = super::convert::MAX_OUTPUT_BYTES;

/// A page as the tool returns it, before any prompt is applied.
#[derive(Debug, PartialEq, Eq)]
pub struct CachedPage {
    /// Where the page came from after same-host redirects.
    pub final_url: String,
    /// The converted text.
    pub text: String,
    /// The body was longer than the limit and `text` is the start of it.
    pub truncated: bool,
}

/// What a call asked for, normalized: the same page in another format is
/// another entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub url: String,
    pub format: Format,
}

struct Entry {
    stored: Instant,
    page: Arc<CachedPage>,
}

impl Entry {
    /// What the entry holds, counted in bytes.
    fn bytes(&self) -> usize {
        self.page.text.len() + self.page.final_url.len()
    }
}

/// One session's fetched pages. Cloning shares the cache, as every call of
/// a session sees the same one.
#[derive(Clone, Default)]
pub struct WebCache {
    entries: Arc<Mutex<HashMap<CacheKey, Entry>>>,
}

impl WebCache {
    /// The page stored under `key` that is younger than the time to live at
    /// `now`.
    pub fn get(&self, key: &CacheKey, now: Instant) -> Option<Arc<CachedPage>> {
        let mut entries = self.lock();
        let fresh = entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.stored) < CACHE_TTL);
        if fresh {
            entries.get(key).map(|entry| entry.page.clone())
        } else {
            entries.remove(key);
            None
        }
    }

    /// Store `page` under `key` at `now`, dropping what expired and then the
    /// oldest entries while the cache is over its limits. A page over
    /// [`MAX_PAGE_BYTES`] is not stored.
    pub fn put(&self, key: CacheKey, page: Arc<CachedPage>, now: Instant) {
        let entry = Entry { stored: now, page };
        if entry.page.text.len() > MAX_PAGE_BYTES {
            return;
        }
        let mut entries = self.lock();
        entries.retain(|_, entry| now.saturating_duration_since(entry.stored) < CACHE_TTL);
        entries.insert(key, entry);
        let mut total: usize = entries.values().map(Entry::bytes).sum();
        while entries.len() > MAX_ENTRIES || total > MAX_TOTAL_BYTES {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.stored)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(gone) = entries.remove(&oldest) {
                total -= gone.bytes();
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<CacheKey, Entry>> {
        // A panic while holding the lock leaves a map that is still valid.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(url: &str) -> CacheKey {
        CacheKey {
            url: url.to_string(),
            format: Format::Markdown,
        }
    }

    fn page(text: &str) -> Arc<CachedPage> {
        Arc::new(CachedPage {
            final_url: "https://example.com/".to_string(),
            text: text.to_string(),
            truncated: false,
        })
    }

    #[test]
    fn a_page_is_served_until_fifteen_minutes_pass() {
        let cache = WebCache::default();
        let start = Instant::now();
        cache.put(key("https://example.com/"), page("body"), start);

        let almost = start + CACHE_TTL - Duration::from_secs(1);
        assert_eq!(
            cache
                .get(&key("https://example.com/"), almost)
                .unwrap()
                .text,
            "body"
        );
        assert!(
            cache
                .get(&key("https://example.com/"), start + CACHE_TTL)
                .is_none()
        );
        // The expired entry is gone, not just hidden.
        assert!(cache.lock().is_empty());
    }

    #[test]
    fn the_format_is_part_of_the_key() {
        let cache = WebCache::default();
        let now = Instant::now();
        cache.put(key("https://example.com/"), page("md"), now);
        let html = CacheKey {
            url: "https://example.com/".to_string(),
            format: Format::Html,
        };
        assert!(cache.get(&html, now).is_none());
    }

    #[test]
    fn clones_share_the_entries() {
        let cache = WebCache::default();
        let clone = cache.clone();
        let now = Instant::now();
        cache.put(key("https://example.com/"), page("shared"), now);
        assert!(clone.get(&key("https://example.com/"), now).is_some());
    }

    #[test]
    fn the_oldest_entries_go_first_past_the_entry_limit() {
        let cache = WebCache::default();
        let start = Instant::now();
        for i in 0..=MAX_ENTRIES {
            cache.put(
                key(&format!("https://example.com/{i}")),
                page("x"),
                start + Duration::from_millis(i as u64),
            );
        }
        let now = start + Duration::from_secs(1);
        assert!(cache.get(&key("https://example.com/0"), now).is_none());
        assert!(cache.get(&key("https://example.com/1"), now).is_some());
        assert_eq!(cache.lock().len(), MAX_ENTRIES);
    }

    #[test]
    fn the_oldest_entries_go_first_past_the_byte_limit() {
        let cache = WebCache::default();
        let start = Instant::now();
        let big = "x".repeat(MAX_PAGE_BYTES);
        let kept = MAX_TOTAL_BYTES / MAX_PAGE_BYTES;
        for i in 0..=kept {
            cache.put(
                key(&format!("https://example.com/{i}")),
                page(&big),
                start + Duration::from_millis(i as u64),
            );
        }
        let now = start + Duration::from_secs(1);
        assert!(cache.get(&key("https://example.com/0"), now).is_none());
        assert!(
            cache
                .get(&key(&format!("https://example.com/{kept}")), now)
                .is_some()
        );
        let total: usize = cache.lock().values().map(Entry::bytes).sum();
        assert!(total <= MAX_TOTAL_BYTES, "{total}");
    }

    #[test]
    fn a_page_over_the_page_limit_is_not_stored() {
        let cache = WebCache::default();
        let start = Instant::now();
        cache.put(key("https://a.example.com/"), page("small"), start);
        let big = "x".repeat(MAX_PAGE_BYTES + 1);
        cache.put(
            key("https://b.example.com/"),
            page(&big),
            start + Duration::from_millis(1),
        );
        let now = start + Duration::from_secs(1);
        assert!(cache.get(&key("https://a.example.com/"), now).is_some());
        assert!(cache.get(&key("https://b.example.com/"), now).is_none());
    }
}
