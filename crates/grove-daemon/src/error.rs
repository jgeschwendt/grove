//! Startup failures. Nothing here crosses the wire — a daemon that cannot bind
//! never answers a request; these reach the operator through `grove serve`'s exit.

use std::io;

/// A failure that stops the daemon before it serves.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::error_impl_error,
    reason = "consumers name it `grove_daemon::Error`"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers match both arms and the shape is shared across crates"
)]
pub enum Error {
    /// The socket's directory is not this user's alone, or another daemon holds the
    /// home's lock.
    #[error("{0}")]
    Bind(String),
    /// The listener could not be opened — the home is unwritable, or its socket path
    /// is too long for a `sockaddr_un`.
    #[error("bind: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;

    /// The two arms an operator reads at `grove serve`'s exit, and the io cause kept
    /// as the source rather than flattened into the message alone.
    #[test]
    fn an_io_failure_reads_as_bind_and_keeps_its_cause() {
        let held = super::Error::from(io::Error::other("path too long"));
        assert_eq!(held.to_string(), "bind: path too long");
        assert_eq!(held.source().unwrap().to_string(), "path too long");
        let bind = super::Error::Bind("another grove server".into());
        assert_eq!(bind.to_string(), "another grove server");
        assert!(bind.source().is_none());
    }
}
