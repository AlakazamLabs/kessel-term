//! OSC 5377, the Terminal Lifecycle and Presence Protocol, host side
//! (feature `osc-5377`; the protocol is the [`osc_5377`] crate's).
//!
//! A program on the session's PTY may ask the host what it supports
//! (`query`), subscribe to notices (`subscribe`), and then be told when the
//! session survived a controller restart (`attached`), how many viewers
//! watch and whether one is active (`presence`), and when to redraw
//! (`repaint`). The session is that host:
//!
//! - **Consent is the embedder's, never the stream's.** Every session
//!   starts without it and answers nothing until
//!   [`Session::grant_osc5377_consent`] (for a program the embedder started
//!   and knows speaks the protocol). [`Session::revoke_osc5377_consent`]
//!   drops the subscription and every queued notice.
//! - **Live output only.** Output replayed after a controller restart is
//!   never answered.
//! - **Privacy.** A session offers only [`Osc5377Options::supported`]:
//!   `attached` and `repaint` by default; `presence` (who watches) only
//!   when the embedder adds it.
//! - **Limits** are the protocol's: at most 4 replies a second, `presence`
//!   at most every 150 ms, `repaint` once a second, the newest notice of a
//!   kind replacing an older one, notices from an earlier grant never sent.
//! - **Restarts.** The counters (`gen`, `pseq`, `rseq`) and the
//!   subscription are kept in the host's meta (under the session's own
//!   key), written whenever `gen` moves and at every detach, so a hard
//!   crash never repeats a `gen`. A new controller starts `pseq` and
//!   `rseq` well past the saved values (a crash may have lost the last
//!   ones), bumps `gen`, restores the subscription once the embedder grants
//!   consent again, and then sends `attached` (`loss=gap` unless the
//!   screen was restored exactly).
//!
//! [`Session::grant_osc5377_consent`]: crate::Session::grant_osc5377_consent
//! [`Session::revoke_osc5377_consent`]: crate::Session::revoke_osc5377_consent

use std::time::Instant;

use osc_5377::mux::PaneCounters;
use osc_5377::{AttachEvent, Direction, Features, HostSession, Loss, Message, NoticeQueue, PresenceReason, RepaintReason, Scanner};

/// How far past the saved `pseq` and `rseq` a new controller starts.
pub const COUNTER_MARGIN: u64 = 1 << 20;

/// What a session offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Osc5377Options {
    /// The features offered (and so ever granted).
    pub supported: Features,
}

impl Default for Osc5377Options {
    /// `attached` and `repaint`; `presence` withheld.
    fn default() -> Self {
        Osc5377Options { supported: Features::ATTACHED.union(Features::REPAINT) }
    }
}

/// A session's OSC 5377 state, for the embedder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Osc5377State {
    /// The embedder granted consent.
    pub consent: bool,
    /// What the program subscribed to (and was granted).
    pub subscribed: Features,
    /// The last `gen` issued.
    pub gen: u64,
    /// The last `pseq` issued.
    pub pseq: u64,
    /// The last `rseq` issued.
    pub rseq: u64,
}

/// What a controller keeps across restarts (a session keeps it in its
/// host's meta).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Osc5377Saved {
    /// The last `gen` issued.
    pub gen: u64,
    /// The last `pseq` issued.
    pub pseq: u64,
    /// The last `rseq` issued.
    pub rseq: u64,
    /// The grant the program held.
    pub subscribed: Features,
}

impl Osc5377Saved {
    /// As JSON: `{"gen", "pseq", "rseq", "subscribed": [tokens]}`.
    pub fn to_json(self) -> serde_json::Value {
        let subscribed: Vec<&str> = self.subscribed.tokens().collect();
        serde_json::json!({"gen": self.gen, "pseq": self.pseq, "rseq": self.rseq, "subscribed": subscribed})
    }

    /// From [`Osc5377Saved::to_json`]'s form.
    pub fn from_json(v: &serde_json::Value) -> Option<Osc5377Saved> {
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64());
        let mut subscribed = Features::NONE;
        for t in v.get("subscribed").and_then(|x| x.as_array()).into_iter().flatten() {
            if let Some(f) = t.as_str().and_then(Features::from_token) {
                subscribed = subscribed | f;
            }
        }
        Some(Osc5377Saved { gen: n("gen")?, pseq: n("pseq")?, rseq: n("rseq")?, subscribed })
    }
}

/// One terminal's OSC 5377 host: what a [`crate::Session`] runs for its
/// program, usable on its own by a host that isn't a `Session`. No I/O and
/// no clock of its own: feed it the program's output with
/// [`Osc5377Host::feed`] (and write the replies it returns to the
/// program's input), tell it about viewers and restarts, and write what
/// [`Osc5377Host::pop`] returns when [`Osc5377Host::next_ready`] says.
/// Times are milliseconds since `base`.
pub struct Osc5377Host {
    scanner: Scanner,
    host: HostSession,
    queue: NoticeQueue,
    counters: PaneCounters,
    base: Instant,
    /// A subscription to restore when consent comes (after an adoption).
    restore: Features,
    /// An `attached` waiting for consent and a subscription to it.
    pending_attached: Option<Message>,
    last_presence: Option<(u32, bool)>,
    /// Something changed what must be kept (`gen`).
    dirty_saved: bool,
}

impl std::fmt::Debug for Osc5377Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Osc5377Host").field("state", &self.state()).finish_non_exhaustive()
    }
}

impl Osc5377Host {
    /// A host offering `opts.supported`, without consent. `saved`: what a
    /// previous controller kept (its counters resume past their values and
    /// its grant comes back with consent).
    pub fn new(opts: Osc5377Options, base: Instant, saved: Option<Osc5377Saved>) -> Osc5377Host {
        let (counters, restore) = match saved {
            Some(s) => (PaneCounters::resume(s.gen, s.pseq.saturating_add(COUNTER_MARGIN), s.rseq.saturating_add(COUNTER_MARGIN)), s.subscribed),
            None => (PaneCounters::new(), Features::NONE),
        };
        Osc5377Host {
            scanner: Scanner::new(Direction::ToHost),
            host: HostSession::new(opts.supported),
            queue: NoticeQueue::new(),
            counters,
            base,
            restore: restore & opts.supported,
            pending_attached: None,
            last_presence: None,
            dirty_saved: false,
        }
    }

    /// Milliseconds from `base` to `now`.
    pub fn now_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.base).as_millis() as u64
    }

    /// The state now.
    pub fn state(&self) -> Osc5377State {
        Osc5377State {
            consent: self.host.has_consent(),
            subscribed: self.host.subscribed(),
            gen: self.counters.gen(),
            pseq: self.counters.pseq(),
            rseq: self.counters.rseq(),
        }
    }

    /// What to keep for the next controller.
    pub fn saved(&self) -> Osc5377Saved {
        let subscribed = if self.host.has_consent() { self.host.subscribed() } else { self.restore };
        Osc5377Saved { gen: self.counters.gen(), pseq: self.counters.pseq(), rseq: self.counters.rseq(), subscribed }
    }

    /// Whether `gen` moved since the last call (keep [`Osc5377Host::saved`]
    /// now).
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty_saved)
    }

    /// Program output (`live`: written while this host reads; replayed
    /// output is never acted on). Returns the replies to write to its
    /// input.
    pub fn feed(&mut self, bytes: &[u8], live: bool, now_ms: u64) -> Vec<Vec<u8>> {
        self.feed_observed(bytes, live, now_ms, |_| {})
    }

    /// [`Osc5377Host::feed`], showing `observe` every frame that ends in
    /// `bytes` as the scanner read it (accepted or why not).
    pub fn feed_observed(&mut self, bytes: &[u8], live: bool, now_ms: u64, mut observe: impl FnMut(&Result<Message, osc_5377::Error>)) -> Vec<Vec<u8>> {
        let mut msgs = Vec::new();
        self.scanner.feed(bytes, live, |r| msgs.push(r));
        let mut out = Vec::new();
        for r in msgs {
            observe(&r);
            let Ok(msg) = r else { continue };
            self.receive(&msg, now_ms, &mut out);
        }
        out
    }

    fn receive(&mut self, msg: &Message, now_ms: u64, out: &mut Vec<Vec<u8>>) {
        let had_presence = self.host.may_send(Features::PRESENCE);
        let had_attached = self.host.may_send(Features::ATTACHED);
        let subscribed = self.host.subscribed();
        if let Some(reply) = self.host.receive(msg, now_ms) {
            if let Ok(b) = reply.to_vec() {
                out.push(b);
            }
        }
        // A new presence grant is followed by the current presence.
        if !had_presence && self.host.may_send(Features::PRESENCE) {
            if let Some((viewers, active)) = self.last_presence {
                self.push_presence(viewers, active, None);
            }
        }
        if !had_attached && self.host.may_send(Features::ATTACHED) {
            self.queue_attached();
        }
        // The grant is kept for the next controller as soon as it changes.
        if self.host.subscribed() != subscribed {
            self.dirty_saved = true;
        }
    }

    /// The stream has a hole here (bytes were lost). Returns the partial
    /// frame it cut, if any, as the scanner reports it.
    pub fn gap(&mut self) -> Option<osc_5377::Error> {
        self.scanner.gap()
    }

    /// Whether the output ends inside an OSC 5377 frame.
    pub fn in_frame(&self) -> bool {
        self.scanner.in_frame()
    }

    /// The reader consented (established by the host, never the stream).
    pub fn grant(&mut self, now_ms: u64) {
        if self.host.has_consent() {
            return;
        }
        self.host.grant_consent();
        // After an adoption: the previous controller's grant comes back
        // (the program believes it is subscribed). Its reply is the
        // previous controller's business: not sent.
        let restore = std::mem::replace(&mut self.restore, Features::NONE);
        if !restore.is_empty() {
            let _ = self.host.receive(&Message::Subscribe { features: restore, nonce: None }, now_ms);
        }
        if let Some((viewers, active)) = self.last_presence {
            self.push_presence(viewers, active, None);
        }
        self.queue_attached();
        // Consent is on: an `attached` the program didn't subscribe to is
        // not kept for a later grant.
        self.pending_attached = None;
        self.dirty_saved = true;
    }

    /// The reader's consent ended: the grant and every queued notice go.
    pub fn revoke(&mut self) {
        self.host.revoke_consent();
        self.restore = Features::NONE;
        self.queue.clear();
        // A notice from before never reaches a later reader.
        self.pending_attached = None;
        self.dirty_saved = true;
    }

    fn push_presence(&mut self, viewers: u32, active: bool, reason: Option<PresenceReason>) {
        if !self.host.may_send(Features::PRESENCE) {
            return;
        }
        let msg = Message::Presence { viewers, active: active && viewers > 0, pseq: self.counters.next_pseq(), reason };
        self.queue.push_granted(msg, &self.host);
        self.keep_counter(self.counters.pseq());
    }

    /// The viewers changed: `viewers` attached, one of them active.
    pub fn presence(&mut self, viewers: u32, active: bool, reason: PresenceReason) {
        let now = (viewers, active && viewers > 0);
        if self.last_presence == Some(now) {
            return;
        }
        self.last_presence = Some(now);
        self.push_presence(now.0, now.1, Some(reason));
    }

    /// Ask the program to redraw once.
    pub fn repaint(&mut self, reason: RepaintReason) {
        if !self.host.may_send(Features::REPAINT) {
            return;
        }
        let msg = Message::Repaint { rseq: self.counters.next_rseq(), reason: Some(reason) };
        self.queue.push_granted(msg, &self.host);
        self.keep_counter(self.counters.rseq());
    }

    /// `pseq` and `rseq` are kept every half margin, so a crash can never
    /// take them back past what a program saw. `n` is the counter that just
    /// moved.
    fn keep_counter(&mut self, n: u64) {
        if n > 0 && n.is_multiple_of(COUNTER_MARGIN / 2) {
            self.dirty_saved = true;
        }
    }

    /// The terminal survived `event` (a new `gen`: keep
    /// [`Osc5377Host::saved`] at once).
    pub fn attached(&mut self, event: AttachEvent, loss: Loss, cols: u16, rows: u16) {
        let gen = self.counters.next_gen();
        self.dirty_saved = true;
        let loss = match self.pending_attached {
            Some(Message::Attached { loss: Loss::Gap, .. }) => Loss::Gap,
            _ => loss,
        };
        self.pending_attached = Some(Message::Attached { event, gen, loss, cols, rows });
        self.queue_attached();
    }

    fn queue_attached(&mut self) {
        if let Some(msg) = self.pending_attached {
            if self.queue.push_granted(msg, &self.host) {
                self.pending_attached = None;
            } else if self.host.has_consent() {
                // Consent without a subscription to it: not wanted, and not
                // kept for a later reader.
                self.pending_attached = None;
            }
        }
    }

    /// Notices that may go out at `now_ms`, encoded, in order.
    pub fn pop(&mut self, now_ms: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(m) = self.queue.pop_permitted(now_ms, &self.host) {
            if let Ok(b) = m.to_vec() {
                out.push(b);
            }
        }
        out
    }

    /// When the next notice may go out (`None`: nothing waits).
    pub fn next_ready(&self, now_ms: u64) -> Option<u64> {
        self.queue.next_ready(now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(supported: Features) -> Osc5377Host {
        Osc5377Host::new(Osc5377Options { supported }, Instant::now(), None)
    }

    const QUERY: &[u8] = b"\x1b]5377;query:v=1\x1b\\";

    #[test]
    fn silent_without_consent_then_answers() {
        let mut e = engine(Features::ALL);
        assert!(e.feed(QUERY, true, 0).is_empty());
        e.grant(0);
        let r = e.feed(QUERY, true, 0);
        assert_eq!(r, vec![b"\x1b]5377;capabilities:v=1:features=attached,presence,repaint\x1b\\".to_vec()]);
    }

    #[test]
    fn replayed_output_is_never_answered() {
        let mut e = engine(Features::ALL);
        e.grant(0);
        let mut seen = Vec::new();
        assert!(e.feed_observed(QUERY, false, 0, |r| seen.push(*r)).is_empty());
        assert!(matches!(seen.last(), Some(Err(osc_5377::Error::NotLive))));
    }

    #[test]
    fn presence_is_withheld_by_default_and_sent_when_offered() {
        let mut e = engine(Osc5377Options::default().supported);
        e.grant(0);
        let r = e.feed(b"\x1b]5377;subscribe:features=presence,repaint\x1b\\", true, 0);
        assert_eq!(r, vec![b"\x1b]5377;subscribed:v=1:features=repaint\x1b\\".to_vec()]);
        e.presence(1, true, PresenceReason::Attach);
        assert!(e.pop(0).is_empty(), "no presence without the grant");

        let mut e = engine(Features::ALL);
        e.grant(0);
        e.presence(2, true, PresenceReason::Attach);
        e.feed(b"\x1b]5377;subscribe:features=presence\x1b\\", true, 0);
        let notices = e.pop(0);
        assert_eq!(notices.len(), 1, "the current presence follows the grant");
        assert!(String::from_utf8_lossy(&notices[0]).contains("presence:viewers=2:active=1"));
        e.presence(1, false, PresenceReason::Detach);
        assert!(e.pop(100).is_empty(), "150 ms apart");
        assert_eq!(e.next_ready(100), Some(150));
        assert!(String::from_utf8_lossy(&e.pop(150)[0]).contains("viewers=1:active=0"));
    }

    /// An `attached` waiting for consent never reaches a reader
    /// that consents after a revocation.
    #[test]
    fn a_revocation_drops_a_pending_attached() {
        let saved = Osc5377Saved { gen: 1, pseq: 0, rseq: 0, subscribed: Features::ATTACHED };
        let mut e = Osc5377Host::new(Osc5377Options::default(), Instant::now(), Some(saved));
        e.attached(AttachEvent::Adopt, Loss::None, 80, 24);
        e.revoke();
        e.grant(0);
        e.feed(b"\x1b]5377;subscribe:features=attached\x1b\\", true, 0);
        assert!(e.pop(0).is_empty(), "the old notice leaked to a new reader");
    }

    /// Presence and repaint notices don't touch what is kept, except every
    /// half margin.
    #[test]
    fn notices_keep_nothing_between_margins() {
        let mut e = engine(Features::ALL);
        e.grant(0);
        e.feed(b"\x1b]5377;subscribe:features=presence,repaint\x1b\\", true, 0);
        let _ = e.take_dirty();
        for i in 0..10u32 {
            e.presence(i % 3, i % 2 == 0, PresenceReason::Attach);
        }
        assert!(!e.take_dirty(), "a presence with rseq still 0 marked the state dirty");
    }

    /// A change of the grant is kept at once.
    #[test]
    fn a_changed_grant_is_kept_at_once() {
        let mut e = engine(Features::ALL);
        e.grant(0);
        assert!(e.take_dirty());
        e.feed(b"\x1b]5377;subscribe:features=attached\x1b\\", true, 0);
        assert!(e.take_dirty(), "subscribe");
        assert_eq!(e.saved().subscribed, Features::ATTACHED);
        e.feed(b"\x1b]5377;query:v=1\x1b\\", true, 0);
        assert!(!e.take_dirty(), "a query changes nothing kept");
        e.feed(b"\x1b]5377;unsubscribe\x1b\\", true, 0);
        assert!(e.take_dirty(), "unsubscribe");
        assert_eq!(e.saved().subscribed, Features::NONE);
    }

    #[test]
    fn revoking_drops_queued_notices() {
        let mut e = engine(Features::ALL);
        e.grant(0);
        e.feed(b"\x1b]5377;subscribe:features=repaint\x1b\\", true, 0);
        e.repaint(RepaintReason::Resync);
        e.revoke();
        assert!(e.pop(5000).is_empty());
        assert_eq!(e.state().subscribed, Features::NONE);
    }

    #[test]
    fn an_adoption_restores_the_grant_on_consent_and_sends_attached() {
        let saved = Osc5377Saved { gen: 3, pseq: 10, rseq: 2, subscribed: Features::ATTACHED };
        let back = Osc5377Saved::from_json(&saved.to_json()).unwrap();
        assert_eq!(back, saved);
        let mut e = Osc5377Host::new(Osc5377Options::default(), Instant::now(), Some(saved));
        e.attached(AttachEvent::Adopt, Loss::Gap, 80, 24);
        assert!(e.take_dirty());
        assert_eq!(e.state().gen, 4, "a new gen");
        assert!(e.state().pseq > 10 + COUNTER_MARGIN - 1);
        assert!(e.pop(0).is_empty(), "no consent yet");
        e.grant(0);
        let n = e.pop(0);
        assert_eq!(n, vec![b"\x1b]5377;attached:event=adopt:gen=4:loss=gap:cols=80:rows=24\x1b\\".to_vec()]);
    }
}
