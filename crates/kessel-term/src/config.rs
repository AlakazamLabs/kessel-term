//! Session identity and configuration.

use std::fmt;

use crate::error::Error;

/// A session's id, chosen by the embedder: 1 to 128 bytes of
/// `[A-Za-z0-9_-]` (a UUID fits) and not a Windows device name (`NUL`,
/// `COM1`…), so it is safe as a file name and as a PTY host's session id. Never reuse one for a new session while the old
/// one may still be saved or hosted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(String);

impl SessionId {
    /// Check and wrap an id.
    pub fn new(id: impl Into<String>) -> Result<SessionId, Error> {
        let id = id.into();
        let ok = !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && !is_dos_device(&id);
        if ok {
            Ok(SessionId(id))
        } else {
            Err(Error::InvalidId(id))
        }
    }

    /// The id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for SessionId {
    type Err = Error;

    fn from_str(s: &str) -> Result<SessionId, Error> {
        SessionId::new(s)
    }
}

/// A name Windows treats as a device whatever its extension (`NUL`,
/// `COM1`…): never a file name.
fn is_dos_device(id: &str) -> bool {
    let u = id.to_ascii_uppercase();
    matches!(u.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((u.starts_with("COM") || u.starts_with("LPT")) && u.len() == 4 && u.as_bytes()[3].is_ascii_digit() && u.as_bytes()[3] != b'0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_file_name_safe() {
        assert!(SessionId::new("1ade4322-dfe4-47d9-af31-de9b03a6baf7").is_ok());
        assert!(SessionId::new("a_b").is_ok());
        assert!(SessionId::new("x".repeat(128)).is_ok());
        for bad in ["", "../x", "a/b", "x.snap", "a b", "é"] {
            assert!(SessionId::new(bad).is_err(), "{bad:?}");
        }
        assert!(SessionId::new("x".repeat(129)).is_err());
        for dev in ["CON", "nul", "Aux", "COM1", "lpt9"] {
            assert!(SessionId::new(dev).is_err(), "{dev}");
        }
        assert!(SessionId::new("COM0").is_ok() && SessionId::new("console").is_ok());
    }
}
