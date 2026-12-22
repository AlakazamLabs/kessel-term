//! A window onto a session's raw output, each byte marked live or
//! replayed: [`ByteTap`].
//!
//! A tap sees every byte the session feeds to its screen, in order, with
//! its stream offset and whether it is live (written while this controller
//! reads) or replayed after a controller restart (already seen by the
//! previous one: act on none of it). An embedder reads its own escape
//! sequences through a tap (a program-status protocol, an activity
//! tracker) without a second parser or a second copy of the stream.

/// Raw output observer. Called on the session's driver thread, before the
/// bytes reach the screen's parser: return quickly and never block.
pub trait ByteTap: Send + Sync + 'static {
    /// `bytes` start at stream offset `offset`. `is_live` is false for
    /// bytes replayed after a controller restart.
    fn on_bytes(&self, offset: u64, bytes: &[u8], is_live: bool);

    /// Bytes from `wanted` up to `first` were lost (the host's ring
    /// wrapped while nobody read). A sequence cut by the gap never
    /// completes.
    fn on_gap(&self, _wanted: u64, _first: u64) {}

    /// The session's stream continues from a new attach: after an adoption
    /// replay reached its live offset `live_end`, or after a gap
    /// (`gapped`).
    fn on_reattach(&self, _gapped: bool, _live_end: u64) {}

    /// The session ended for this controller (the program exited, or the
    /// controller let go): nothing more comes.
    fn on_close(&self) {}
}
