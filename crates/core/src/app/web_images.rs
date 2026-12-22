//! The conversation's images in the browser demo, decoded in the page, which is itself the
//! sandbox.

use std::collections::{HashMap, HashSet};

use super::Event;
use crate::chat::ImageKey;
use crate::decode::{self, BoundedImageBytes, Refusal};
use crate::ids::SessionGen;

/// Budget for compressed encoded image bytes kept for re-decoding, in bytes.
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

/// Why an image isn't shown.
#[derive(Debug, thiserror::Error)]
pub enum ShowError {
    #[error(transparent)]
    Refused(#[from] Refusal),
}

#[derive(Debug)]
struct KeptEntry {
    bytes: BoundedImageBytes,
    last_used: u64,
}

/// The images asked for in the browser demo, keeping bounded encoded bytes for re-decoding.
#[derive(Debug)]
pub(super) struct Images {
    events: async_channel::Sender<Event>,
    generation: SessionGen,
    kept: HashMap<ImageKey, KeptEntry>,
    kept_bytes: usize,
    tick: u64,
    failed: HashSet<ImageKey>,
}

impl Images {
    pub(super) fn start(events: async_channel::Sender<Event>) -> Self {
        Self {
            events,
            generation: SessionGen::default(),
            kept: HashMap::new(),
            kept_bytes: 0,
            tick: 0,
            failed: HashSet::new(),
        }
    }

    pub(super) fn generation(&self) -> SessionGen {
        self.generation
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// Decodes image `key`, unless it was already; false if the window's events are gone.
    pub(super) fn ask(&mut self, key: ImageKey, bytes: BoundedImageBytes) -> bool {
        if self.kept.contains_key(&key) || self.failed.contains(&key) {
            return true;
        }
        let shown = decode::shown(&bytes).map_err(ShowError::from);
        if shown.is_ok() {
            let size = bytes.len();
            let tick = self.next_tick();
            self.kept.insert(
                key,
                KeptEntry {
                    bytes,
                    last_used: tick,
                },
            );
            self.kept_bytes = self.kept_bytes.saturating_add(size);
            self.evict_kept(key);
        } else {
            self.failed.insert(key);
        }
        self.events
            .try_send(Event::ImageShown {
                generation: self.generation,
                key,
                shown,
            })
            .is_ok()
    }

    /// Decodes image `key` again after the window dropped its pixels; false if events are gone.
    pub(super) fn want(&mut self, key: ImageKey) -> bool {
        if self.failed.contains(&key) {
            return true;
        }
        let tick = self.next_tick();
        let Some(entry) = self.kept.get_mut(&key) else {
            return true;
        };
        entry.last_used = tick;
        let shown = decode::shown(&entry.bytes).map_err(ShowError::from);
        self.events
            .try_send(Event::ImageShown {
                generation: self.generation,
                key,
                shown,
            })
            .is_ok()
    }

    /// Decodes image `key` at lightbox resolution; false if events are gone.
    pub(super) fn enlarge(&mut self, key: ImageKey) -> bool {
        if self.failed.contains(&key) {
            return true;
        }
        let tick = self.next_tick();
        let Some(entry) = self.kept.get_mut(&key) else {
            return true;
        };
        entry.last_used = tick;
        match decode::shown_large(&entry.bytes) {
            Ok(pixels) => self
                .events
                .try_send(Event::ImageEnlarged {
                    generation: self.generation,
                    key,
                    pixels,
                })
                .is_ok(),
            Err(_) => true,
        }
    }

    /// Drops the images and their bytes but those in `shown`, and clears failed keys.
    pub(super) fn keep(&mut self, shown: &HashSet<ImageKey>) {
        self.generation = self.generation.next();
        self.failed.clear();
        self.kept.retain(|key, entry| {
            let kept = shown.contains(key);
            if !kept {
                self.kept_bytes = self.kept_bytes.saturating_sub(entry.bytes.len());
            }
            kept
        });
    }

    fn evict_kept(&mut self, keep: ImageKey) {
        while self.kept_bytes > MAX_KEPT_BYTES {
            let victim = self
                .kept
                .iter()
                .filter(|(key, _)| **key != keep)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.kept.remove(&victim) {
                self.kept_bytes = self.kept_bytes.saturating_sub(removed.bytes.len());
            }
        }
    }
}
