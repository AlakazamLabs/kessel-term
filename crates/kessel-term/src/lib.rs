//! A headless terminal session: one PTY, one authoritative screen, any
//! number of viewers, and a controller that can restart without losing
//! either.
//!
//! - [`Session`]: one PTY from a [`PtyBackend`] and the screen its output
//!   builds; spawn, detach, adopt, kill; input with a budget; debounced,
//!   pin-clamped resizes; labels; screen inspection; events
//!   ([`SessionEvent`]) that never count as a viewer;
//! - [`viewer`]: any number of viewers ([`Session::attach_viewer`],
//!   [`ViewerHandle`]): one shared frame emitter ([`emitter`]) with
//!   JSON or k1 frames encoded once each, claimer arbitration, ack-gated
//!   pacing, a settle fence and paced refreshes, so a slow viewer never
//!   holds up the PTY or the other viewers;
//! - OSC 5377 lifecycle and presence notices for the program (feature
//!   `osc-5377`, module `osc5377`), consent off until the embedder grants
//!   it; [`tap`]: the embedder's own view of the raw output, each byte
//!   marked live or replayed;
//! - [`backend`]: where PTYs live: a `kessel-ptyd` host (`ptyd`, Unix), an
//!   in-process PTY or Windows ConPTY (`backend::local::LocalPtyBackend`,
//!   feature `local-pty`), an in-memory host for tests
//!   ([`backend::fake::FakePtyBackend`]);
//! - [`shadow`]: the byte-exact scanner that says which stream offset the
//!   screen has fully seen;
//! - [`snapshot`]: saved screens ([`snapshot::Snapshot`], magic `KTSNAP01`,
//!   postcard then gzip) and where they are kept ([`SnapshotStore`],
//!   [`FileSnapshotStore`], [`MemorySnapshotStore`]);
//! - [`vte_safe`]: the guard in front of the `vte` parser that makes the
//!   crate safe on the unpatched `vte` 0.15.0 from crates.io;
//! - [`auth`]: who may do what ([`Authorizer`]);
//! - [`clock`]: injectable time ([`Clock`], [`ManualClock`]).
//!
//! `alacritty_terminal` is licensed Apache-2.0 only, so a build that uses
//! this crate carries an Apache-2.0 dependency whichever licence you take
//! this crate under.

pub mod auth;
pub mod backend;
pub mod clock;
pub mod config;
pub mod emitter;
pub mod error;
pub mod events;
#[cfg(feature = "osc-5377")]
pub mod osc5377;
/// The OSC 5377 crate this one is built with (feature `osc-5377`).
#[cfg(feature = "osc-5377")]
pub use osc_5377;
pub mod session;
pub mod shadow;
pub mod snapshot;
pub mod tap;
pub mod viewer;
pub mod vte_safe;

mod resync_gate;
mod screen;

/// The `alacritty_terminal` this crate is built with (the types in a
/// [`snapshot::Snapshot`] are its).
pub use alacritty_terminal;

pub use auth::{AllowAll, AuthRevoked, Authorizer, Fixed, ViewerCapabilities};
pub use backend::{ExitStatus, HostedSession, PtyBackend, SpawnSpec};
pub use clock::{Clock, ManualClock, SystemClock};
pub use config::SessionId;
pub use emitter::{GridFrame, GridPayload};
pub use error::{Error, WriteRefused};
pub use events::{EventSubscription, LabelSource, RecvError, SessionEvent};
pub use screen::{ScanRow, VisibleRow};
pub use screen::{MAX_COLS, MAX_ROWS, SCROLLBACK_CAP};
pub use session::{AdoptedScreen, DetachResult, Session, SessionHooks, SessionOptions};
pub use snapshot::{FileSnapshotStore, MemorySnapshotStore, SnapshotStore};
pub use tap::ByteTap;
pub use viewer::{InputDenyReason, ViewerHandle, ViewerInbound, ViewerOptions, ViewerOutbound, ViewerWaker, WireFormat};

// The README's examples compile and run as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
