//! Errors from the Discord IPC transport.

use std::fmt;

/// Why a Discord IPC operation failed.
#[derive(Debug)]
pub enum Error {
    /// No Discord IPC socket could be opened.
    ///
    /// The string is the last OS error from the candidate paths (or a note that
    /// no candidate path existed); Discord is usually not running when this
    /// happens.
    IpcUnavailable(String),
    /// A command was sent before [`Client::connect`](crate::Client::connect)
    /// completed.
    NotConnected,
    /// Reading from or writing to the local socket failed.
    ///
    /// A failure here means the socket should be considered dead; the caller
    /// drops the client and reconnects on the next attempt.
    Io(std::io::Error),
    /// A JSON body could not be encoded or decoded.
    Json(serde_json::Error),
    /// Discord's reply did not have the shape the protocol documents.
    Protocol(String),
    /// The handshake was rejected or not acknowledged with a `READY` dispatch.
    Handshake(String),
}

impl Error {
    /// Whether there is no Discord at the other end: its socket does not exist,
    /// or it closed the connection (it quit or restarted).
    ///
    /// A missed deadline is *not* one of these. Discord may have received that
    /// request and only been slow to answer, so a caller has to pace the retry
    /// like any other update.
    pub fn is_disconnected(&self) -> bool {
        use std::io::ErrorKind;
        match self {
            Self::IpcUnavailable(_) => true,
            Self::Io(error) => matches!(
                error.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::UnexpectedEof
            ),
            Self::NotConnected | Self::Json(_) | Self::Protocol(_) | Self::Handshake(_) => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IpcUnavailable(detail) => {
                write!(f, "no Discord IPC socket is available: {detail}")
            }
            Self::NotConnected => write!(f, "the Discord IPC client is not connected"),
            // What a missed socket deadline looks like; the system's own text for
            // it is "Resource temporarily unavailable" on Linux.
            Self::Io(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                write!(f, "Discord didn't answer in time")
            }
            Self::Io(error) => write!(f, "Discord IPC I/O failed: {error}"),
            Self::Json(error) => write!(f, "Discord IPC JSON failed: {error}"),
            Self::Protocol(detail) => write!(f, "unexpected Discord IPC protocol: {detail}"),
            Self::Handshake(detail) => write!(f, "Discord RPC handshake failed: {detail}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::IpcUnavailable(_)
            | Self::NotConnected
            | Self::Protocol(_)
            | Self::Handshake(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_connection_is_told_apart_from_a_slow_one() {
        use std::io::ErrorKind;

        assert!(Error::IpcUnavailable("no socket".to_owned()).is_disconnected());
        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::UnexpectedEof,
        ] {
            assert!(Error::from(std::io::Error::from(kind)).is_disconnected());
        }
        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut] {
            assert!(!Error::from(std::io::Error::from(kind)).is_disconnected());
        }
        assert!(!Error::Handshake("rejected".to_owned()).is_disconnected());
    }

    #[test]
    fn a_missed_deadline_is_described_in_words() {
        for kind in [std::io::ErrorKind::WouldBlock, std::io::ErrorKind::TimedOut] {
            let error = Error::from(std::io::Error::from(kind));
            assert_eq!(error.to_string(), "Discord didn't answer in time");
        }
        let broken = Error::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(broken.to_string().starts_with("Discord IPC I/O failed"));
    }
}
