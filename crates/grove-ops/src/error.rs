//! `grove_ops::Error` — a categorized failure carrying a stable `snake_case` wire code.
//!
//! Every public op returns this. The category is set at the point the failure is
//! detected (a not-declared root vs. a git subprocess vs. a network fetch); the
//! wrapped `String` is the already-formatted, user-facing message — byte-identical to
//! what the pre-typed `anyhow` `{e:#}` boundary produced, so output is unchanged.
//! Two consumers read the category: the HTTP error envelope surfaces [`Error::code`]
//! so the daemon's engine can tell a terminal failure from a transient one, and the CLI
//! maps it to a process exit code (`impl From<Error> for CliError`, in the `grove`
//! crate). Internals stay on `anyhow` for context building; conversion happens at each
//! public-function boundary via the `map_err` constructors below.

use std::result;

use thiserror::Error;

/// A categorized grove-ops failure. The variant is the category; the `String` is the
/// preserved, already-formatted message.
#[derive(Debug, Error)]
#[expect(
    clippy::error_impl_error,
    reason = "the crate's one error type, named `Error` by every consumer"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers classify every category with a total match"
)]
pub enum Error {
    /// Already-exists / in-progress / would-clobber.
    #[error("{0}")]
    Conflict(String),
    /// A `git` subprocess failure.
    #[error("{0}")]
    Git(String),
    /// Bad or missing caller input (malformed slug/name, missing param, unknown op).
    #[error("{0}")]
    InvalidInput(String),
    /// Filesystem / IO / TOML read-write / serialization failure.
    #[error("{0}")]
    Io(String),
    /// Remote / network / fetch failure.
    #[error("{0}")]
    Network(String),
    /// A root/slug not present in the manifest — nothing declared to act on.
    #[error("{0}")]
    NotDeclared(String),
    /// Declared but not yet realized/ready on disk (a missing bare or trunk).
    #[error("{0}")]
    NotReady(String),
}

/// A grove-ops result whose error carries a category + wire code.
pub type Result<T> = result::Result<T, Error>;

#[expect(
    clippy::needless_pass_by_value,
    reason = "used point-free as `.map_err(Error::git)`; map_err hands over an owned error"
)]
impl Error {
    /// The stable `snake_case` wire code for this category — the error envelope's
    /// `code` field, read by the daemon's engine to tell terminal from transient.
    // ※ wire-error-codes
    #[inline]
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match *self {
            Self::Conflict(_) => "conflict",
            Self::Git(_) => "git",
            Self::InvalidInput(_) => "invalid_input",
            Self::Io(_) => "io",
            Self::Network(_) => "network",
            Self::NotDeclared(_) => "not_declared",
            Self::NotReady(_) => "not_ready",
        }
    }

    /// Category constructor from an internal `anyhow::Error`: format the full chain
    /// (`{:#}`) into the variant, preserving the exact text the pre-typed `{e:#}` boundary
    /// emitted. Used as `.map_err(Error::git)` at each public-function seam. (The
    /// not-declared / not-ready / conflict categories are set inline at their detection
    /// sites, where the message is a literal, so they need no `anyhow` constructor here.)
    pub(crate) fn git(err: anyhow::Error) -> Self {
        Self::Git(format!("{err:#}"))
    }

    /// The `invalid_input` category constructor; see [`Error::git`].
    pub(crate) fn invalid_input(err: anyhow::Error) -> Self {
        Self::InvalidInput(format!("{err:#}"))
    }

    /// The `io` category constructor; see [`Error::git`].
    pub(crate) fn io(err: anyhow::Error) -> Self {
        Self::Io(format!("{err:#}"))
    }

    /// The `network` category constructor; see [`Error::git`].
    #[expect(
        clippy::single_call_fn,
        reason = "a `.map_err` callback, spelled point-free"
    )]
    pub(crate) fn network(err: anyhow::Error) -> Self {
        Self::Network(format!("{err:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_stable_snake_case_per_variant() {
        let msg = || "x".to_owned();
        assert_eq!(Error::NotDeclared(msg()).code(), "not_declared");
        assert_eq!(Error::NotReady(msg()).code(), "not_ready");
        assert_eq!(Error::InvalidInput(msg()).code(), "invalid_input");
        assert_eq!(Error::Conflict(msg()).code(), "conflict");
        assert_eq!(Error::Network(msg()).code(), "network");
        assert_eq!(Error::Git(msg()).code(), "git");
        assert_eq!(Error::Io(msg()).code(), "io");
    }

    #[test]
    fn display_is_the_bare_message() {
        assert_eq!(
            Error::Git("git worktree add failed: boom".into()).to_string(),
            "git worktree add failed: boom"
        );
    }

    #[test]
    fn anyhow_constructors_preserve_the_formatted_chain() {
        let err = anyhow::anyhow!("root cause").context("outer");
        // `{e:#}` joins the chain — the same text the pre-typed boundary produced.
        assert_eq!(Error::git(err).to_string(), "outer: root cause");
    }
}
