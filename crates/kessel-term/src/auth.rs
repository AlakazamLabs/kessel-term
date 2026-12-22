//! Who may do what in a session: a pluggable [`Authorizer`].
//!
//! The crate has no accounts, tokens or roles of its own. The embedder
//! decides, per viewer, what that viewer may do ([`ViewerCapabilities`]),
//! and whether it is still allowed to watch at all
//! ([`Authorizer::still_authorized`], checked on the embedder's timer and
//! whenever [`Authorizer::auth_generation`] moves).

use std::fmt;

/// What one viewer may do. Fixed when the viewer attaches; a change of
/// rights is a new attach (or a revocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewerCapabilities {
    /// The viewer starts as a claimer (a viewer whose input and size drive
    /// the PTY) rather than a watcher. Needs `can_claim`.
    pub initial_claimer: bool,
    /// The viewer may become a claimer.
    pub can_claim: bool,
    /// The viewer may send input (as a claimer).
    pub can_type: bool,
    /// The viewer may pin the PTY to a size.
    pub can_pin: bool,
    /// The viewer may receive clipboard writes from the program (OSC 52),
    /// when it is the active claimer.
    pub can_clipboard: bool,
}

impl ViewerCapabilities {
    /// Everything: a claimer from the start that may type, pin and receive
    /// the clipboard.
    pub const FULL: ViewerCapabilities = ViewerCapabilities { initial_claimer: true, can_claim: true, can_type: true, can_pin: true, can_clipboard: true };

    /// Watch only: never a claimer, no input, no pin, no clipboard.
    pub const READ_ONLY: ViewerCapabilities =
        ViewerCapabilities { initial_claimer: false, can_claim: false, can_type: false, can_pin: false, can_clipboard: false };

    /// The capabilities as they can be used: a viewer that may not claim
    /// starts as a watcher.
    pub fn normalized(self) -> ViewerCapabilities {
        ViewerCapabilities { initial_claimer: self.initial_claimer && self.can_claim, ..self }
    }
}

/// A viewer's access ended. The viewer must be disconnected; `reason` is
/// free text for logs, never shown as a security decision to the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRevoked {
    /// Why (free text).
    pub reason: String,
}

impl AuthRevoked {
    /// A revocation with this reason.
    pub fn new(reason: impl Into<String>) -> AuthRevoked {
        AuthRevoked { reason: reason.into() }
    }
}

impl fmt::Display for AuthRevoked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "access revoked: {}", self.reason)
    }
}

impl std::error::Error for AuthRevoked {}

/// Per-viewer authorization and live revocation.
///
/// `Context` is what the embedder knows about one viewer (an identity, a
/// token's claims, a connection). [`Authorizer::capabilities`] is asked
/// once when the viewer attaches. [`Authorizer::still_authorized`] is
/// asked whenever [`Authorizer::auth_generation`] has moved since the
/// viewer last checked (a cheap per-frame test), and on every
/// `ViewerHandle::check_auth` call (the embedder's timer).
pub trait Authorizer: Send + Sync + 'static {
    /// What the embedder knows about one viewer.
    type Context: Clone + Send + Sync + 'static;

    /// What this viewer may do.
    fn capabilities(&self, ctx: &Self::Context) -> ViewerCapabilities;

    /// Whether this viewer may still watch. An error ends the viewer.
    fn still_authorized(&self, ctx: &Self::Context) -> Result<(), AuthRevoked>;

    /// A counter that moves whenever any access may have changed (a role
    /// change, a revoked token). Read on every inbound and outbound frame,
    /// so it must be cheap (an atomic load). The default never moves:
    /// only the explicit checks run.
    fn auth_generation(&self) -> u64 {
        0
    }
}

/// Everyone may do everything, forever. For a single-user embedder, tests
/// and examples.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Authorizer for AllowAll {
    type Context = ();

    fn capabilities(&self, _ctx: &()) -> ViewerCapabilities {
        ViewerCapabilities::FULL
    }

    fn still_authorized(&self, _ctx: &()) -> Result<(), AuthRevoked> {
        Ok(())
    }
}

/// Every viewer gets exactly the capabilities in its context, forever.
/// Handy when the embedder decides rights at connect time and never
/// revokes them.
#[derive(Debug, Clone, Copy, Default)]
pub struct Fixed;

impl Authorizer for Fixed {
    type Context = ViewerCapabilities;

    fn capabilities(&self, ctx: &ViewerCapabilities) -> ViewerCapabilities {
        *ctx
    }

    fn still_authorized(&self, _ctx: &ViewerCapabilities) -> Result<(), AuthRevoked> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_viewer_that_may_not_claim_starts_as_a_watcher() {
        let c = ViewerCapabilities { initial_claimer: true, can_claim: false, ..ViewerCapabilities::FULL }.normalized();
        assert!(!c.initial_claimer);
        assert!(ViewerCapabilities::FULL.normalized().initial_claimer);
    }

    #[test]
    fn allow_all_and_fixed() {
        assert_eq!(AllowAll.capabilities(&()), ViewerCapabilities::FULL);
        assert_eq!(AllowAll.auth_generation(), 0);
        assert!(AllowAll.still_authorized(&()).is_ok());
        assert_eq!(Fixed.capabilities(&ViewerCapabilities::READ_ONLY), ViewerCapabilities::READ_ONLY);
    }
}
