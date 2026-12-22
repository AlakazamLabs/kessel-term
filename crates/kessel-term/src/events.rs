//! What a session tells the code around it, outside any viewer.
//!
//! [`crate::Session::subscribe_events`] returns an [`EventSubscription`]:
//! a bounded queue of [`SessionEvent`]s. Subscribing never counts as a
//! viewer (a session's viewer count is only what attached viewers hold), so
//! internal observers (an exit watcher, an activity tracker) never keep a
//! session looking watched.

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::backend::ExitStatus;

/// Where a session's label comes from, and whether the program's title may
/// change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LabelSource {
    /// The program's title sets the label (the default).
    #[default]
    Pty,
    /// The embedder gave a first label; the program's title may still
    /// change it.
    Seed,
    /// The embedder pinned the label: titles are reported
    /// ([`SessionEvent::Title`]) but never change it.
    Locked,
}

impl LabelSource {
    /// The name used in a host's meta (`"pty"`, `"seed"`, `"locked"`).
    pub fn as_str(self) -> &'static str {
        match self {
            LabelSource::Pty => "pty",
            LabelSource::Seed => "seed",
            LabelSource::Locked => "locked",
        }
    }

    /// The inverse of [`LabelSource::as_str`] (unknown: `Pty`).
    pub fn parse(s: &str) -> LabelSource {
        match s {
            "seed" | "Seed" => LabelSource::Seed,
            "locked" | "Locked" => LabelSource::Locked,
            _ => LabelSource::Pty,
        }
    }
}

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionEvent {
    /// The screen changed.
    Wakeup,
    /// The program set its title.
    Title(String),
    /// The program reset its title.
    ResetTitle,
    /// The program rang the bell (never for output replayed after a
    /// controller restart).
    Bell,
    /// The label changed (a title the label source let through, or the
    /// embedder's `set_label`).
    LabelChanged(String),
    /// The PTY was pinned to a size (`Some`) or unpinned (`None`).
    PinChanged(Option<(u16, u16)>),
    /// The PTY's size changed.
    Resized {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// The program exited (after every byte it wrote reached the screen).
    Exited(ExitStatus),
    /// The controller let go of the session ([`crate::Session::detach`]).
    Detached,
    /// The PTY host is gone; an `Exited` follows.
    HostLost(String),
}

/// A program's clipboard write (OSC 52), addressed when it was parsed to the
/// viewer that held the active claim then (never 0: a copy with no active
/// viewer is dropped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardCopy {
    /// The viewer id it goes to.
    pub target: u64,
    /// The decoded text.
    pub text: Arc<str>,
}

/// Why a receive returned nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvError {
    /// This subscriber fell this many items behind; they were dropped (the
    /// oldest first). Keep receiving: what follows is current.
    Lagged(u64),
    /// The session is gone and every item was received.
    Closed,
    /// Nothing came in time ([`EventSubscription::recv_timeout`],
    /// [`EventSubscription::try_recv`]).
    Empty,
}

/// A wake-up shared by several subscriptions: whoever waits on it wakes
/// when any of them gets an item.
#[derive(Default)]
pub(crate) struct Notify {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl Notify {
    pub(crate) fn bump(&self) {
        *self.seq.lock() += 1;
        self.cv.notify_all();
    }

    pub(crate) fn seq(&self) -> u64 {
        *self.seq.lock()
    }

    /// Wait until the sequence moved past `seen` or `deadline` passed.
    pub(crate) fn wait_past(&self, seen: u64, deadline: Instant) {
        let mut g = self.seq.lock();
        while *g == seen {
            if self.cv.wait_until(&mut g, deadline).timed_out() {
                return;
            }
        }
    }
}

struct Queue<T> {
    items: Mutex<(VecDeque<T>, u64, bool)>,
    cv: Condvar,
    cap: usize,
    notify: Option<Arc<Notify>>,
}

/// A bounded broadcast: every subscriber has its own queue; a full queue
/// drops its oldest item and reports the lag.
pub(crate) struct Hub<T: Clone> {
    /// The subscribers, and whether the hub was closed (a later
    /// subscriber starts closed).
    subs: Mutex<(Vec<Weak<Queue<T>>>, bool)>,
    cap: usize,
}

impl<T: Clone> Hub<T> {
    pub(crate) fn new(cap: usize) -> Hub<T> {
        Hub { subs: Mutex::new((Vec::new(), false)), cap }
    }

    pub(crate) fn subscribe(&self) -> Subscription<T> {
        self.subscribe_inner(None)
    }

    /// A subscription that also bumps `notify` on every item (and on close).
    pub(crate) fn subscribe_with(&self, notify: Arc<Notify>) -> Subscription<T> {
        self.subscribe_inner(Some(notify))
    }

    fn subscribe_inner(&self, notify: Option<Arc<Notify>>) -> Subscription<T> {
        let mut subs = self.subs.lock();
        let q = Arc::new(Queue { items: Mutex::new((VecDeque::new(), 0, subs.1)), cv: Condvar::new(), cap: self.cap, notify });
        subs.0.push(Arc::downgrade(&q));
        Subscription { q }
    }

    pub(crate) fn send(&self, item: T) {
        let mut subs = self.subs.lock();
        subs.0.retain(|w| {
            let Some(q) = w.upgrade() else { return false };
            let mut g = q.items.lock();
            if g.0.len() >= q.cap {
                g.0.pop_front();
                g.1 += 1;
            }
            g.0.push_back(item.clone());
            drop(g);
            q.cv.notify_all();
            if let Some(n) = &q.notify {
                n.bump();
            }
            true
        });
    }

    /// No more items: every subscriber gets `Closed` once its queue is
    /// empty.
    pub(crate) fn close(&self) {
        let subs = {
            let mut g = self.subs.lock();
            g.1 = true;
            std::mem::take(&mut g.0)
        };
        for w in subs {
            if let Some(q) = w.upgrade() {
                q.items.lock().2 = true;
                q.cv.notify_all();
                if let Some(n) = &q.notify {
                    n.bump();
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let mut subs = self.subs.lock();
        subs.0.retain(|w| w.strong_count() > 0);
        subs.0.len()
    }
}

/// One subscriber's queue.
pub(crate) struct Subscription<T> {
    q: Arc<Queue<T>>,
}

impl<T> Subscription<T> {
    pub(crate) fn try_recv(&self) -> Result<T, RecvError> {
        let mut g = self.q.items.lock();
        Self::take(&mut g)
    }

    fn take(g: &mut (VecDeque<T>, u64, bool)) -> Result<T, RecvError> {
        if g.1 > 0 {
            let n = std::mem::take(&mut g.1);
            return Err(RecvError::Lagged(n));
        }
        match g.0.pop_front() {
            Some(v) => Ok(v),
            None if g.2 => Err(RecvError::Closed),
            None => Err(RecvError::Empty),
        }
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvError> {
        let deadline = Instant::now().checked_add(timeout).unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 86_400));
        let mut g = self.q.items.lock();
        loop {
            match Self::take(&mut g) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            if self.q.cv.wait_until(&mut g, deadline).timed_out() {
                return Self::take(&mut g);
            }
        }
    }

    pub(crate) fn recv(&self) -> Result<T, RecvError> {
        let mut g = self.q.items.lock();
        loop {
            match Self::take(&mut g) {
                Err(RecvError::Empty) => self.q.cv.wait(&mut g),
                other => return other,
            }
        }
    }
}

/// A subscription to a session's [`SessionEvent`]s. Bounded (4096 events);
/// a subscriber that falls further behind gets [`RecvError::Lagged`] once
/// and keeps going. Dropping it unsubscribes.
pub struct EventSubscription {
    pub(crate) inner: Subscription<SessionEvent>,
}

impl EventSubscription {
    /// The next event, waiting as long as it takes. `Err(Closed)` once the
    /// session is gone and every event was received.
    pub fn recv(&self) -> Result<SessionEvent, RecvError> {
        self.inner.recv()
    }

    /// The next event, waiting at most `timeout` (`Err(Empty)` then).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<SessionEvent, RecvError> {
        self.inner.recv_timeout(timeout)
    }

    /// The next event if one is queued (`Err(Empty)` if not).
    pub fn try_recv(&self) -> Result<SessionEvent, RecvError> {
        self.inner.try_recv()
    }
}

impl std::fmt::Debug for EventSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventSubscription").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_subscriber_gets_every_item_and_a_full_queue_reports_its_lag() {
        let hub: Hub<u32> = Hub::new(3);
        let a = hub.subscribe();
        let b = hub.subscribe();
        for i in 0..5 {
            hub.send(i);
        }
        assert_eq!(a.try_recv(), Err(RecvError::Lagged(2)));
        assert_eq!(a.try_recv(), Ok(2));
        assert_eq!(a.try_recv(), Ok(3));
        assert_eq!(a.try_recv(), Ok(4));
        assert_eq!(a.try_recv(), Err(RecvError::Empty));
        assert_eq!(b.try_recv(), Err(RecvError::Lagged(2)));
        drop(b);
        assert_eq!(hub.len(), 1);
        hub.close();
        assert_eq!(a.recv(), Err(RecvError::Closed));
        assert_eq!(hub.subscribe().try_recv(), Err(RecvError::Closed), "a late subscriber starts closed");
    }

    #[test]
    fn recv_timeout_waits_then_reports_empty() {
        let hub: Hub<u32> = Hub::new(4);
        let a = hub.subscribe();
        assert_eq!(a.recv_timeout(Duration::from_millis(5)), Err(RecvError::Empty));
        hub.send(7);
        assert_eq!(a.recv_timeout(Duration::from_secs(5)), Ok(7));
    }

    #[test]
    fn label_sources_round_trip() {
        for s in [LabelSource::Pty, LabelSource::Seed, LabelSource::Locked] {
            assert_eq!(LabelSource::parse(s.as_str()), s);
        }
        assert_eq!(LabelSource::parse("Locked"), LabelSource::Locked);
        assert_eq!(LabelSource::parse("?"), LabelSource::Pty);
    }
}
