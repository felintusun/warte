//! The decoded images kept for the conversation shown, bounded by their RGBA bytes.

use std::collections::{HashMap, HashSet};

use crate::chat::ImageKey;

/// Soft budget for decoded images kept in the window, in RGBA bytes.
pub(super) const BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Hard ceiling on decoded images kept in the window, enforced even when every cached image was
/// asked for in the latest render pass so a single oversized entry cannot OOM the window.
pub(super) const HARD_BUDGET_BYTES: usize = 2 * BUDGET_BYTES;

/// What a `Transcript.image-of` evaluation observed, sent back to the cache's owner so LRU
/// order and the currently rendered pass stay accurate without shared mutable state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    /// Found in the cache during render pass `shown`.
    Hit { key: ImageKey, shown: i32 },
    /// Missing from the cache during render pass `shown`; the app was asked to decode it.
    Miss { key: ImageKey, shown: i32 },
}

/// Snapshot handed to `Transcript.image-of` so it can serve hits synchronously and avoid
/// emitting duplicate `WindowAction::ImageWanted` events for keys already in flight.
pub(super) struct Snapshot {
    pub(super) cached: HashMap<ImageKey, slint::Image>,
    pub(super) in_flight: HashSet<ImageKey>,
}

struct Entry {
    image: slint::Image,
    bytes: usize,
    /// Monotonic counter of the last insert or hit; smaller is older.
    last_used: u64,
    /// The `Transcript.images-shown` pass in which this image was last asked for, if any.
    seen_at: Option<i32>,
}

/// Decoded images held for the conversation shown, dropping the least recently asked for once
/// their RGBA bytes exceed `budget`, and unconditionally once they exceed `hard_budget`.
pub(super) struct ImageCache {
    budget: usize,
    hard_budget: usize,
    entries: HashMap<ImageKey, Entry>,
    total_bytes: usize,
    tick: u64,
    /// The latest `Transcript.images-shown` pass observed by any `image-of` call.
    last_rendered: Option<i32>,
    /// Keys missed during a render pass, waiting for their decoded pixels to arrive.
    wanted_at: HashMap<ImageKey, i32>,
}

impl ImageCache {
    pub(super) fn new() -> Self {
        Self::with_budgets(BUDGET_BYTES, HARD_BUDGET_BYTES)
    }

    pub(super) fn with_budgets(budget: usize, hard_budget: usize) -> Self {
        Self {
            budget,
            hard_budget: hard_budget.max(budget),
            entries: HashMap::new(),
            total_bytes: 0,
            tick: 0,
            last_rendered: None,
            wanted_at: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// Updates recency and the latest rendered pass from a `Transcript.image-of` evaluation.
    pub(super) fn record(&mut self, access: Access) {
        match access {
            Access::Hit { key, shown } => {
                self.last_rendered = Some(shown);
                let tick = self.next_tick();
                if let Some(entry) = self.entries.get_mut(&key) {
                    entry.last_used = tick;
                    entry.seen_at = Some(shown);
                }
            }
            Access::Miss { key, shown } => {
                self.last_rendered = Some(shown);
                self.wanted_at.insert(key, shown);
            }
        }
    }

    /// Clears `last_rendered` once `published` moves past it by more than one pass (for instance
    /// when every image scrolled off screen or its tool card collapsed), so off-screen images do
    /// not stay pinned.
    pub(super) fn note_published(&mut self, published: i32) {
        if let Some(rendered) = self.last_rendered
            && published.wrapping_sub(rendered) > 1
        {
            self.last_rendered = None;
        }
    }

    /// Stores `image` (`bytes` RGBA bytes) for `key` and evicts least recently asked for entries:
    /// first off-screen entries down to `budget`, then any oldest entry down to `hard_budget`.
    pub(super) fn insert(&mut self, key: ImageKey, image: slint::Image, bytes: usize) {
        let seen_at = self.wanted_at.remove(&key);
        let tick = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            Entry {
                image,
                bytes,
                last_used: tick,
                seen_at,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.evict(key);
    }

    /// Clears `key` from `wanted_at` after decoding failed so it is no longer treated as in flight.
    pub(super) fn mark_failed(&mut self, key: ImageKey) {
        self.wanted_at.remove(&key);
    }

    fn evict(&mut self, keep: ImageKey) {
        // First pass: drop off-screen entries down to the soft budget.
        while self.total_bytes > self.budget {
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| {
                    **key != keep
                        && !self
                            .last_rendered
                            .is_some_and(|shown| entry.seen_at == Some(shown))
                })
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        // Second pass: hard ceiling, unconditionally evicting oldest entries so a single oversized
        // tool card cannot exhaust memory.
        while self.total_bytes > self.hard_budget {
            let victim = self
                .entries
                .iter()
                .filter(|(key, _)| **key != keep)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    /// Keeps only the images in `shown`; returns whether any cached image or in-flight request
    /// was dropped.
    pub(super) fn keep(&mut self, shown: &HashSet<ImageKey>) -> bool {
        let before_entries = self.entries.len();
        let before_wanted = self.wanted_at.len();
        self.entries.retain(|key, entry| {
            let kept = shown.contains(key);
            if !kept {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            }
            kept
        });
        self.wanted_at.retain(|key, _| shown.contains(key));
        self.last_rendered = None;
        self.entries.len() != before_entries || self.wanted_at.len() != before_wanted
    }

    /// Returns a snapshot of cached handles and in-flight keys for `Transcript.image-of`.
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            cached: self
                .entries
                .iter()
                .map(|(key, entry)| (*key, entry.image.clone()))
                .collect(),
            in_flight: self.wanted_at.keys().copied().collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(super) fn contains(&self, key: ImageKey) -> bool {
        self.entries.contains_key(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> ImageKey {
        format!("{n:032x}")
            .parse::<ImageKey>()
            .expect("32 hex digits form an ImageKey")
    }

    #[test]
    fn evicts_least_recently_inserted_when_over_budget() {
        let mut cache = ImageCache::with_budgets(200, 400);
        cache.insert(key(1), slint::Image::default(), 100);
        cache.insert(key(2), slint::Image::default(), 100);
        cache.insert(key(3), slint::Image::default(), 100);

        assert!(!cache.contains(key(1)));
        assert!(cache.contains(key(2)));
        assert!(cache.contains(key(3)));
        assert_eq!(cache.bytes(), 200);
    }

    #[test]
    fn hit_refreshes_recency_so_older_unseen_image_evicts_first() {
        let mut cache = ImageCache::with_budgets(200, 400);
        cache.insert(key(1), slint::Image::default(), 100);
        cache.insert(key(2), slint::Image::default(), 100);
        cache.record(Access::Hit {
            key: key(1),
            shown: 1,
        });
        cache.insert(key(3), slint::Image::default(), 100);

        assert!(cache.contains(key(1)));
        assert!(!cache.contains(key(2)));
        assert!(cache.contains(key(3)));
        assert_eq!(cache.bytes(), 200);
    }

    #[test]
    fn spares_latest_rendered_pass_up_to_hard_budget_then_caps() {
        let mut cache = ImageCache::with_budgets(200, 300);
        for n in 1..=4 {
            cache.record(Access::Miss {
                key: key(n),
                shown: 1,
            });
        }
        cache.insert(key(1), slint::Image::default(), 100);
        cache.insert(key(2), slint::Image::default(), 100);
        cache.insert(key(3), slint::Image::default(), 100);

        // Soft budget is 200, hard budget is 300: all three on pass 1 stay to avoid thrashing.
        assert_eq!(cache.bytes(), 300);

        // Fourth image exceeds hard budget (400 > 300): oldest is evicted even though on pass 1.
        cache.insert(key(4), slint::Image::default(), 100);
        assert!(!cache.contains(key(1)));
        assert_eq!(cache.bytes(), 300);

        // Once pass 2 renders only key(4), older pass-1 images are evicted down to soft budget.
        cache.record(Access::Hit {
            key: key(4),
            shown: 2,
        });
        cache.insert(key(5), slint::Image::default(), 100);
        assert!(cache.contains(key(4)));
        assert!(cache.contains(key(5)));
        assert_eq!(cache.bytes(), 200);
    }

    #[test]
    fn advancing_published_past_stale_render_unpins_collapsed_images() {
        let mut cache = ImageCache::with_budgets(200, 400);
        cache.record(Access::Miss {
            key: key(1),
            shown: 1,
        });
        cache.record(Access::Miss {
            key: key(2),
            shown: 1,
        });
        cache.insert(key(1), slint::Image::default(), 100);
        cache.insert(key(2), slint::Image::default(), 100);

        // Two publishes with no renders (e.g. collapsed card) unpin pass 1.
        cache.note_published(3);
        cache.insert(key(3), slint::Image::default(), 100);
        assert!(!cache.contains(key(1)));
        assert_eq!(cache.bytes(), 200);
    }

    #[test]
    fn keep_drops_removed_images_and_reclaims_budget() {
        let mut cache = ImageCache::with_budgets(300, 600);
        cache.insert(key(1), slint::Image::default(), 100);
        cache.insert(key(2), slint::Image::default(), 150);

        let kept = HashSet::from([key(2)]);
        assert!(cache.keep(&kept));
        assert!(!cache.contains(key(1)));
        assert!(cache.contains(key(2)));
        assert_eq!(cache.bytes(), 150);

        assert!(!cache.keep(&kept));
    }
}
