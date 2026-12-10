//! Held calls (long polling): `GET /api/library/pending?wait=N` and
//! `GET /api/sync?wait=N` answer as soon as something changed for their library or
//! account, or after at most [`WAIT_MAX`] seconds.
//!
//! Everything here is in memory and carries no data: a wake is a hint, and the
//! answer is read from the database afterwards as without waiting. A library's
//! waiters are woken by a device pushing a request record (`book_request`,
//! `cover_request`), an account's by any push to it. Each token holds at most
//! `[limits] max_held_calls_per_token` calls and the hub at most `max_held_calls`
//! (by default [`MAX_HELD_PER_TOKEN`] and [`MAX_HELD`]; a reload changes them without
//! dropping the calls held); a call over a cap,
//! or after the hub began to shut down, is answered at once (no error, so the client
//! falls back to its interval). Shutting down wakes every held call.
//!
//! Held also remembers what was last read of each topic (Phase A, decision 10): an
//! account's sequence number, a library's pending mark. A held call whose cursor or
//! mark is still the one remembered waits without reading the database first; it
//! reads once at its end, as before. A signal forgets the topic's value, and a value
//! is remembered only when no signal came since its read began ([`Held::generation`]),
//! so it is never newer than the database and never hides a change made in this
//! process. A change made elsewhere (the CLI, expiry) that signals nothing is seen
//! at the latest when the call ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;

/// The longest hold in seconds: under the 60 s of nginx's default
/// `proxy_read_timeout` (named as `wait_max` in `GET /api/info`).
pub const WAIT_MAX: u32 = 25;

/// The default of `[limits] max_held_calls_per_token`: the most calls one token holds
/// at once.
pub const MAX_HELD_PER_TOKEN: usize = 2;

/// The default of `[limits] max_held_calls`: the most calls the hub holds at once.
pub const MAX_HELD: usize = 4096;

/// The most topics remembered; past it, all are forgotten (an extra read each).
const MAX_KNOWN: usize = 200_000;

/// What was last read of a topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Known {
    /// An account's current sequence number.
    Seq(i64),
    /// A library's pending mark.
    Mark(String),
}

/// A topic's generation, taken before a read: `(forgettings of all, its signals)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation(u64, u64);

/// What a held call waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Topic {
    /// A request record pushed by a device of the library (internal id).
    Requests(i64),
    /// Any push to the account (internal id).
    Account(i64),
}

/// The held calls of the hub.
pub(super) struct Held {
    inner: Mutex<Inner>,
    closing: watch::Sender<bool>,
    max_per_token: AtomicUsize,
    max: AtomicUsize,
    /// Calls answered at once because a cap was reached, since the start.
    over_cap: AtomicU64,
}

#[derive(Default)]
struct Inner {
    /// One sender per topic someone waits for; removed with its last waiter.
    topics: HashMap<Topic, watch::Sender<()>>,
    /// The held calls per token (its rate-limit bucket).
    per_token: HashMap<i64, usize>,
    total: usize,
    /// Per topic its signals so far and what was last read of it.
    known: HashMap<Topic, (u64, Option<Known>)>,
    /// How often `known` was emptied (part of every [`Generation`]).
    cleared: u64,
}

impl Default for Held {
    fn default() -> Self {
        Self::with_caps(MAX_HELD_PER_TOKEN, MAX_HELD)
    }
}

impl Held {
    /// Held calls with these caps.
    pub(super) fn with_caps(max_per_token: usize, max: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            closing: watch::Sender::new(false),
            max_per_token: AtomicUsize::new(max_per_token),
            max: AtomicUsize::new(max),
            over_cap: AtomicU64::new(0),
        }
    }

    /// New caps from now on (a reload); the calls held now stay until they end.
    pub(super) fn set_caps(&self, max_per_token: usize, max: usize) {
        self.max_per_token.store(max_per_token, Ordering::Relaxed);
        self.max.store(max, Ordering::Relaxed);
    }

    /// The calls held now.
    pub(super) fn total(&self) -> usize {
        self.lock().total
    }

    /// The calls answered at once over a cap since the start.
    pub(super) fn over_cap(&self) -> u64 {
        self.over_cap.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A slot for the token `bucket` to wait on `topic`; `None` over a cap or while
    /// shutting down (the call is then answered at once). Taken before the database
    /// is read, so a change committed after that read wakes it.
    pub(super) fn hold(self: &Arc<Self>, bucket: i64, topic: Topic) -> Option<Slot> {
        if *self.closing.borrow() {
            return None;
        }
        let mut inner = self.lock();
        let count = inner.per_token.get(&bucket).copied().unwrap_or(0);
        if count >= self.max_per_token.load(Ordering::Relaxed)
            || inner.total >= self.max.load(Ordering::Relaxed)
        {
            tracing::debug!("a held call over the cap is answered at once");
            self.over_cap.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        *inner.per_token.entry(bucket).or_insert(0) += 1;
        inner.total += 1;
        let changed = inner
            .topics
            .entry(topic)
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe();
        Some(Slot {
            held: Arc::clone(self),
            bucket,
            topic,
            changed: Some(changed),
            closing: self.closing.subscribe(),
        })
    }

    /// Wakes the calls waiting on `topic` (if any), and forgets what was read of it.
    pub(super) fn signal(&self, topic: Topic) {
        let mut inner = self.lock();
        Self::forget_in(&mut inner, topic);
        if let Some(sender) = inner.topics.get(&topic) {
            sender.send_replace(());
        }
    }

    /// Forgets what was read of `topic` without waking anyone: a change its waiters
    /// need not hear of at once (the library's own answers), which their next call
    /// must still read.
    pub(super) fn forget(&self, topic: Topic) {
        Self::forget_in(&mut self.lock(), topic);
    }

    fn forget_in(inner: &mut Inner, topic: Topic) {
        if inner.known.len() >= MAX_KNOWN && !inner.known.contains_key(&topic) {
            inner.known.clear();
            inner.cleared += 1;
        }
        let entry = inner.known.entry(topic).or_insert((0, None));
        entry.0 += 1;
        entry.1 = None;
    }

    /// `topic`'s generation, to be taken before reading it from the database.
    pub(super) fn generation(&self, topic: Topic) -> Generation {
        let inner = self.lock();
        Generation(inner.cleared, inner.known.get(&topic).map_or(0, |e| e.0))
    }

    /// Remembers `value`, read of `topic` after `generation` was taken, unless a
    /// signal came since (the value may then be older than the database).
    pub(super) fn learn(&self, topic: Topic, generation: Generation, value: Known) {
        let mut inner = self.lock();
        let signals = inner.known.get(&topic).map_or(0, |e| e.0);
        if Generation(inner.cleared, signals) != generation {
            return;
        }
        if inner.known.len() >= MAX_KNOWN && !inner.known.contains_key(&topic) {
            return;
        }
        inner.known.insert(topic, (signals, Some(value)));
    }

    /// What was last read of `topic`, if nothing changed it since.
    pub(super) fn known(&self, topic: Topic) -> Option<Known> {
        self.lock().known.get(&topic).and_then(|e| e.1.clone())
    }

    /// Wakes every held call and holds no more (the hub shuts down).
    pub(super) fn close(&self) {
        self.closing.send_replace(true);
    }
}

/// A held call's place: released when dropped (also when the client goes away and
/// the handler is cancelled).
pub(super) struct Slot {
    held: Arc<Held>,
    bucket: i64,
    topic: Topic,
    changed: Option<watch::Receiver<()>>,
    closing: watch::Receiver<bool>,
}

impl Slot {
    /// Waits until the topic is signalled, the hub shuts down or `limit` passes.
    pub(super) async fn wait(&mut self, limit: Duration) {
        let Some(changed) = self.changed.as_mut() else {
            return;
        };
        let closing = self.closing.wait_for(|closing| *closing);
        tokio::select! {
            _ = changed.changed() => {}
            _ = closing => {}
            () = tokio::time::sleep(limit) => {}
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // The receiver goes first, so the count below no longer includes it.
        self.changed = None;
        let mut inner = self.held.lock();
        if let Some(count) = inner.per_token.get_mut(&self.bucket) {
            *count -= 1;
            if *count == 0 {
                inner.per_token.remove(&self.bucket);
            }
        }
        inner.total -= 1;
        if inner
            .topics
            .get(&self.topic)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            inner.topics.remove(&self.topic);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_remembered_only_without_a_signal_since_its_read() {
        let held = Held::default();
        let topic = Topic::Account(7);
        assert_eq!(held.known(topic), None);
        let before = held.generation(topic);
        held.learn(topic, before, Known::Seq(5));
        assert_eq!(held.known(topic), Some(Known::Seq(5)));
        // A signal forgets it; a read begun before the signal is not remembered.
        let stale = held.generation(topic);
        held.signal(topic);
        assert_eq!(held.known(topic), None);
        held.learn(topic, stale, Known::Seq(5));
        assert_eq!(held.known(topic), None);
        let fresh = held.generation(topic);
        held.learn(topic, fresh, Known::Seq(6));
        assert_eq!(held.known(topic), Some(Known::Seq(6)));
        // Forgetting wakes nobody but forgets as a signal does.
        let library = Topic::Requests(1);
        held.learn(library, held.generation(library), Known::Mark("a".into()));
        let read = held.generation(library);
        held.forget(library);
        held.learn(library, read, Known::Mark("a".into()));
        assert_eq!(held.known(library), None);
        assert_eq!(held.known(topic), Some(Known::Seq(6)), "other topics stay");
    }

    #[tokio::test]
    async fn caps_are_kept_and_slots_released() {
        let held = Arc::new(Held::with_caps(2, 3));
        let a = held.hold(1, Topic::Account(1)).unwrap();
        let b = held.hold(1, Topic::Account(1)).unwrap();
        assert!(held.hold(1, Topic::Account(2)).is_none(), "per token");
        let c = held.hold(2, Topic::Requests(1)).unwrap();
        assert!(held.hold(3, Topic::Account(3)).is_none(), "on the hub");
        assert_eq!(held.total(), 3);
        drop((a, b, c));
        assert_eq!(held.total(), 0);
        assert!(held.lock().topics.is_empty());
        assert!(held.lock().per_token.is_empty());
        assert!(held.hold(1, Topic::Account(1)).is_some());
        assert_eq!(held.over_cap(), 2);
    }

    #[tokio::test]
    async fn new_caps_keep_the_calls_held() {
        let held = Arc::new(Held::with_caps(1, 2));
        let a = held.hold(1, Topic::Account(1)).unwrap();
        let b = held.hold(2, Topic::Account(2)).unwrap();
        held.set_caps(1, 1);
        assert_eq!(held.total(), 2, "nothing dropped");
        assert!(held.hold(3, Topic::Account(3)).is_none());
        drop((a, b));
        held.set_caps(2, 3);
        let _c = held.hold(1, Topic::Account(1)).unwrap();
        let _d = held.hold(1, Topic::Account(1)).unwrap();
        assert!(held.hold(1, Topic::Account(1)).is_none());
    }

    #[tokio::test]
    async fn a_signal_wakes_only_its_topic() {
        let held = Arc::new(Held::default());
        let mut account = held.hold(1, Topic::Account(1)).unwrap();
        let mut other = held.hold(2, Topic::Account(2)).unwrap();
        // Signalled before waiting: still seen (the slot was taken first).
        held.signal(Topic::Account(1));
        let limit = Duration::from_secs(5);
        tokio::time::timeout(Duration::from_secs(1), account.wait(limit))
            .await
            .expect("woken");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), other.wait(limit))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn closing_wakes_every_slot_and_holds_no_more() {
        let held = Arc::new(Held::default());
        let mut slot = held.hold(1, Topic::Requests(1)).unwrap();
        held.close();
        tokio::time::timeout(Duration::from_secs(1), slot.wait(Duration::from_secs(5)))
            .await
            .expect("woken");
        assert!(held.hold(1, Topic::Requests(1)).is_none());
    }
}
