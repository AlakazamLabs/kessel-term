//! Errors.

use std::fmt;
use std::io;

/// Why an operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// An I/O error (a snapshot file, a PTY).
    Io(io::Error),
    /// A session id that isn't 1 to 128 bytes of `[A-Za-z0-9_-]`.
    InvalidId(String),
    /// The backend can't do this (for example adopt a session it didn't
    /// spawn).
    Unsupported(&'static str),
    /// The PTY backend failed (free text from the backend).
    Backend(String),
    /// A saved screen couldn't be written or used.
    Snapshot(String),
    /// The session has ended (killed, exited, or detached).
    Closed,
    /// The authorizer refused a viewer (its reason).
    Unauthorized(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o: {e}"),
            Error::InvalidId(id) => write!(f, "not a session id: {id:?}"),
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::Backend(s) => write!(f, "pty backend: {s}"),
            Error::Snapshot(s) => write!(f, "saved screen: {s}"),
            Error::Closed => write!(f, "the session has ended"),
            Error::Unauthorized(why) => write!(f, "not authorized: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// Why input was not queued (`Session::try_write`). Nothing was
/// written in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteRefused {
    /// The input queue is over its budget: the program isn't reading.
    Busy {
        /// Bytes queued now.
        queued: usize,
        /// The budget.
        budget: usize,
    },
    /// The session has ended.
    Closed,
}

impl fmt::Display for WriteRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteRefused::Busy { queued, budget } => write!(f, "input queue full ({queued} of {budget} bytes)"),
            WriteRefused::Closed => write!(f, "the session has ended"),
        }
    }
}

impl std::error::Error for WriteRefused {}
