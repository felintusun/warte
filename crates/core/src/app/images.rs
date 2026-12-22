//! The conversation's images, decoded by a single-owner Tokio actor through the confined helper
//! (see [`crate::decode`]); the Android app, which starts no programs, decodes them itself.

use std::collections::{HashMap, HashSet, VecDeque};

use tokio::sync::mpsc;

use super::Event;
use crate::chat::ImageKey;
#[cfg(target_os = "android")]
use crate::decode::Refusal;
use crate::decode::{self, BoundedImageBytes, Pixels};
use crate::ids::SessionGen;

/// Budget for compressed encoded image bytes kept for re-decoding after the window drops decoded
/// RGBA pixels, in bytes.
const MAX_KEPT_BYTES: usize = 64 * 1024 * 1024;

/// Why an image isn't shown.
#[derive(Debug, thiserror::Error)]
pub enum ShowError {
    #[error(transparent)]
    Decoder(#[from] decode::Error),
    #[cfg(target_os = "android")]
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// Why is in the log, once.
    #[error("the window couldn't start decoding images")]
    NoRuntime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Inline,
    Large,
}

enum Order {
    Ask {
        generation: SessionGen,
        key: ImageKey,
        bytes: BoundedImageBytes,
    },
    Want {
        generation: SessionGen,
        key: ImageKey,
    },
    Enlarge {
        generation: SessionGen,
        key: ImageKey,
    },
    Reset {
        generation: SessionGen,
        keep: HashSet<ImageKey>,
    },
}

struct KeptEntry {
    bytes: BoundedImageBytes,
    decoded: bool,
    last_used: u64,
}

/// Owns kept encoded bytes, failed keys, and priority queues for the active conversation.
struct Actor {
    generation: SessionGen,
    budget: usize,
    kept: HashMap<ImageKey, KeptEntry>,
    kept_bytes: usize,
    tick: u64,
    failed: HashSet<ImageKey>,
    enlarge: Option<ImageKey>,
    want: VecDeque<ImageKey>,
    ask: VecDeque<ImageKey>,
}

impl Actor {
    fn new(budget: usize) -> Self {
        Self {
            generation: SessionGen::default(),
            budget,
            kept: HashMap::new(),
            kept_bytes: 0,
            tick: 0,
            failed: HashSet::new(),
            enlarge: None,
            want: VecDeque::new(),
            ask: VecDeque::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn apply(&mut self, order: Order) {
        match order {
            Order::Reset { generation, keep } => {
                self.generation = generation;
                self.failed.clear();
                self.enlarge = None;
                self.want.clear();
                self.ask.clear();
                self.kept.retain(|key, entry| {
                    let kept = keep.contains(key);
                    if !kept {
                        self.kept_bytes = self.kept_bytes.saturating_sub(entry.bytes.len());
                    }
                    kept
                });
            }
            Order::Ask {
                generation,
                key,
                bytes,
            } => {
                if generation != self.generation || self.failed.contains(&key) {
                    return;
                }
                let tick = self.next_tick();
                if let Some(entry) = self.kept.get_mut(&key) {
                    entry.last_used = tick;
                    if !entry.decoded && !self.want.contains(&key) && !self.ask.contains(&key) {
                        self.ask.push_back(key);
                    }
                    return;
                }
                let size = bytes.len();
                self.kept.insert(
                    key,
                    KeptEntry {
                        bytes,
                        decoded: false,
                        last_used: tick,
                    },
                );
                self.kept_bytes = self.kept_bytes.saturating_add(size);
                self.evict_kept(key);
                if !self.want.contains(&key) && !self.ask.contains(&key) {
                    self.ask.push_back(key);
                }
            }
            Order::Want { generation, key } => {
                if generation != self.generation || self.failed.contains(&key) {
                    return;
                }
                let tick = self.next_tick();
                let Some(entry) = self.kept.get_mut(&key) else {
                    return;
                };
                entry.last_used = tick;
                self.ask.retain(|queued| *queued != key);
                if !self.want.contains(&key) {
                    self.want.push_back(key);
                }
            }
            Order::Enlarge { generation, key } => {
                if generation != self.generation || self.failed.contains(&key) {
                    return;
                }
                let tick = self.next_tick();
                let Some(entry) = self.kept.get_mut(&key) else {
                    return;
                };
                entry.last_used = tick;
                self.enlarge = Some(key);
            }
        }
    }

    fn evict_kept(&mut self, keep: ImageKey) {
        while self.kept_bytes > self.budget {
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

    fn next_job(&mut self) -> Option<(SessionGen, JobKind, ImageKey, BoundedImageBytes)> {
        if let Some(key) = self.enlarge.take()
            && let Some(entry) = self.kept.get(&key)
        {
            return Some((self.generation, JobKind::Large, key, entry.bytes.clone()));
        }
        while let Some(key) = self.want.pop_front() {
            if let Some(entry) = self.kept.get(&key) {
                return Some((self.generation, JobKind::Inline, key, entry.bytes.clone()));
            }
        }
        while let Some(key) = self.ask.pop_front() {
            if let Some(entry) = self.kept.get(&key) {
                return Some((self.generation, JobKind::Inline, key, entry.bytes.clone()));
            }
        }
        None
    }

    fn mark_decoded(&mut self, generation: SessionGen, key: ImageKey) {
        if generation == self.generation
            && let Some(entry) = self.kept.get_mut(&key)
        {
            entry.decoded = true;
        }
    }

    fn mark_failed(&mut self, generation: SessionGen, key: ImageKey) {
        if generation != self.generation {
            return;
        }
        if let Some(removed) = self.kept.remove(&key) {
            self.kept_bytes = self.kept_bytes.saturating_sub(removed.bytes.len());
        }
        self.failed.insert(key);
    }
}

/// Handle to the background Tokio actor that decodes and caches encoded image bytes.
#[derive(Debug)]
pub(super) struct Images {
    orders: mpsc::UnboundedSender<Order>,
    generation: SessionGen,
}

impl Images {
    pub(super) fn start(events: async_channel::Sender<Event>) -> Self {
        let (orders, taken) = mpsc::unbounded_channel();
        std::thread::spawn(move || decode_all(taken, &events));
        Self {
            orders,
            generation: SessionGen::default(),
        }
    }

    /// Returns the current conversation generation; late events from older generations are dropped.
    pub(super) fn generation(&self) -> SessionGen {
        self.generation
    }

    /// Asks the actor to decode `key` (low priority); false if the actor thread is gone.
    pub(super) fn ask(&self, key: ImageKey, bytes: BoundedImageBytes) -> bool {
        self.orders
            .send(Order::Ask {
                generation: self.generation,
                key,
                bytes,
            })
            .is_ok()
    }

    /// Asks the actor to re-decode `key` at high priority after the window dropped its pixels;
    /// false if the actor thread is gone.
    pub(super) fn want(&self, key: ImageKey) -> bool {
        self.orders
            .send(Order::Want {
                generation: self.generation,
                key,
            })
            .is_ok()
    }

    /// Asks the actor to decode `key` at lightbox resolution (highest priority); false if gone.
    pub(super) fn enlarge(&self, key: ImageKey) -> bool {
        self.orders
            .send(Order::Enlarge {
                generation: self.generation,
                key,
            })
            .is_ok()
    }

    /// Bumps the generation, cancels any in-flight decode, and drops bytes not in `shown`.
    pub(super) fn keep(&mut self, shown: &HashSet<ImageKey>) {
        self.generation = self.generation.next();
        if self
            .orders
            .send(Order::Reset {
                generation: self.generation,
                keep: shown.clone(),
            })
            .is_err()
        {
            tracing::debug!("the image decoder actor is gone");
        }
    }
}

/// Runs the single-owner image actor on its own current-thread Tokio runtime until closed.
fn decode_all(mut orders: mpsc::UnboundedReceiver<Order>, events: &async_channel::Sender<Event>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::warn!(%error, "no images are shown: no runtime to decode them on");
            let mut generation = SessionGen::default();
            while let Some(order) = orders.blocking_recv() {
                match order {
                    Order::Reset { generation: g, .. } => generation = g,
                    Order::Ask {
                        generation: g, key, ..
                    }
                    | Order::Want { generation: g, key }
                        if g == generation =>
                    {
                        if events
                            .send_blocking(Event::ImageShown {
                                generation: g,
                                key,
                                shown: Err(ShowError::NoRuntime),
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Order::Ask { .. } | Order::Want { .. } | Order::Enlarge { .. } => {}
                }
            }
            return;
        }
    };
    runtime.block_on(run_actor(orders, events));
}

async fn run_actor(
    mut orders: mpsc::UnboundedReceiver<Order>,
    events: &async_channel::Sender<Event>,
) {
    let mut actor = Actor::new(MAX_KEPT_BYTES);
    loop {
        while let Ok(order) = orders.try_recv() {
            actor.apply(order);
        }
        let Some((generation, kind, key, bytes)) = actor.next_job() else {
            let Some(order) = orders.recv().await else {
                return;
            };
            actor.apply(order);
            continue;
        };
        let decoding = show(kind, bytes);
        tokio::pin!(decoding);
        let outcome = loop {
            tokio::select! {
                result = &mut decoding => break Some(result),
                order = orders.recv() => match order {
                    Some(order) => {
                        let prev = actor.generation;
                        actor.apply(order);
                        if actor.generation != prev {
                            // Session changed: dropping `decoding` kills the helper process.
                            break None;
                        }
                    }
                    None => return,
                }
            }
        };
        let Some(shown) = outcome else {
            continue;
        };
        match kind {
            JobKind::Inline => {
                if shown.is_ok() {
                    actor.mark_decoded(generation, key);
                } else {
                    actor.mark_failed(generation, key);
                }
                if events
                    .send(Event::ImageShown {
                        generation,
                        key,
                        shown,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            JobKind::Large => match shown {
                Ok(pixels) => {
                    if events
                        .send(Event::ImageEnlarged {
                            generation,
                            key,
                            pixels,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, %key, "lightbox image decode failed; keeping inline preview");
                }
            },
        }
    }
}

async fn show(kind: JobKind, bytes: BoundedImageBytes) -> Result<Pixels, ShowError> {
    #[cfg(target_os = "android")]
    return Ok(match kind {
        JobKind::Inline => decode::shown(&bytes)?,
        JobKind::Large => decode::shown_large(&bytes)?,
    });
    #[cfg(not(target_os = "android"))]
    Ok(match kind {
        JobKind::Inline => decode::show(&bytes).await?,
        JobKind::Large => decode::show_large(&bytes).await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> ImageKey {
        format!("{n:032x}")
            .parse::<ImageKey>()
            .expect("32 hex digits form an ImageKey")
    }

    fn bytes(len: usize) -> BoundedImageBytes {
        BoundedImageBytes::from_bytes(vec![7u8; len]).expect("small test bytes fit")
    }

    #[test]
    fn priority_orders_enlarge_before_want_before_ask() {
        let mut actor = Actor::new(1024);
        let g = actor.generation;
        actor.apply(Order::Ask {
            generation: g,
            key: key(1),
            bytes: bytes(10),
        });
        actor.apply(Order::Ask {
            generation: g,
            key: key(2),
            bytes: bytes(10),
        });
        actor.apply(Order::Ask {
            generation: g,
            key: key(3),
            bytes: bytes(10),
        });
        actor.apply(Order::Want {
            generation: g,
            key: key(2),
        });
        actor.apply(Order::Enlarge {
            generation: g,
            key: key(3),
        });

        let first = actor.next_job().expect("enlarge first");
        assert_eq!((first.1, first.2), (JobKind::Large, key(3)));
        let second = actor.next_job().expect("want second");
        assert_eq!((second.1, second.2), (JobKind::Inline, key(2)));
        let third = actor.next_job().expect("ask third");
        assert_eq!((third.1, third.2), (JobKind::Inline, key(1)));
        let fourth = actor.next_job().expect("remaining ask");
        assert_eq!((fourth.1, fourth.2), (JobKind::Inline, key(3)));
        assert!(actor.next_job().is_none());
    }

    #[test]
    fn reset_drops_stale_jobs_and_clears_failed_keys() {
        let mut actor = Actor::new(1024);
        let g0 = actor.generation;
        actor.apply(Order::Ask {
            generation: g0,
            key: key(1),
            bytes: bytes(10),
        });
        actor.apply(Order::Ask {
            generation: g0,
            key: key(2),
            bytes: bytes(10),
        });
        actor.mark_failed(g0, key(1));
        actor.apply(Order::Want {
            generation: g0,
            key: key(1),
        });
        // key(1) failed in g0 so want is ignored; only key(2) was queued.
        let g1 = g0.next();
        actor.apply(Order::Reset {
            generation: g1,
            keep: HashSet::new(),
        });
        assert!(actor.next_job().is_none(), "reset clears stale queued jobs");
        assert_eq!(actor.kept_bytes, 0);

        // Stale order from g0 is ignored; key(1) can be retried cleanly in g1.
        actor.apply(Order::Ask {
            generation: g0,
            key: key(2),
            bytes: bytes(10),
        });
        assert!(actor.next_job().is_none());

        actor.apply(Order::Ask {
            generation: g1,
            key: key(1),
            bytes: bytes(10),
        });
        let job = actor
            .next_job()
            .expect("key(1) retries in fresh generation");
        assert_eq!((job.0, job.2), (g1, key(1)));
    }

    #[test]
    fn kept_bytes_are_bounded_by_lru_budget() {
        let mut actor = Actor::new(25);
        let g = actor.generation;
        actor.apply(Order::Ask {
            generation: g,
            key: key(1),
            bytes: bytes(10),
        });
        actor.apply(Order::Ask {
            generation: g,
            key: key(2),
            bytes: bytes(10),
        });
        // Touch key(1) so key(2) becomes oldest.
        actor.apply(Order::Want {
            generation: g,
            key: key(1),
        });
        actor.apply(Order::Ask {
            generation: g,
            key: key(3),
            bytes: bytes(10),
        });

        assert!(actor.kept.contains_key(&key(1)));
        assert!(!actor.kept.contains_key(&key(2)));
        assert!(actor.kept.contains_key(&key(3)));
        assert_eq!(actor.kept_bytes, 20);
    }
}
