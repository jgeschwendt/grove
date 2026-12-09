//! CLI error type with stable process exit codes.
//!
//! Codes are a contract — scripts and the installer branch on them, so the
//! mapping stays fixed.

use std::error::Error;
use std::fmt;

/// A CLI failure, each variant a published process exit code.
#[derive(Debug)]
#[non_exhaustive]
pub enum CliError {
    /// General failure or API error. Exit 1.
    Api(String),
    /// Conflicting state — already exists / in progress. Exit 5.
    Conflict(String),
    /// The daemon is unreachable or failed. Exit 4.
    Daemon(String),
    /// Requested resource not found. Exit 3.
    NotFound(String),
    /// Health check failed. Exit 6.
    Unhealthy(String),
    /// A mutation reached the daemon and no answer came back: it may or may not have
    /// happened. Exit 7.
    Unknown(String),
}

impl CliError {
    /// Process exit code for this error.
    #[inline]
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match *self {
            Self::Api(_) => 1,
            Self::NotFound(_) => 3,
            Self::Daemon(_) => 4,
            Self::Conflict(_) => 5,
            Self::Unhealthy(_) => 6,
            Self::Unknown(_) => 7,
        }
    }

    /// The message every variant carries.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "the payload is borrowed through `&self`; `ref` is banned by ref_patterns"
    )]
    fn message(&self) -> &str {
        let (Self::Api(message)
        | Self::NotFound(message)
        | Self::Daemon(message)
        | Self::Conflict(message)
        | Self::Unhealthy(message)
        | Self::Unknown(message)) = self;
        message
    }
}

impl fmt::Display for CliError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "`type_id` is std's sealed provided method; it cannot be written here"
)]
impl Error for CliError {
    #[inline]
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        None
    }
}

/// Map a categorized `grove_ops::Error` onto the CLI's exit-code taxonomy, carrying
/// the message through unchanged. This is what makes the offline-ops exit codes
/// reachable: `?` on a `grove_ops` call at a CLI dispatch site routes the category to
/// its code (a not-declared root → `NotFound(3)`, a not-ready/conflict → `Conflict(5)`)
/// instead of the old blanket `Api(1)`.
impl From<grove_ops::Error> for CliError {
    #[inline]
    fn from(error: grove_ops::Error) -> Self {
        use grove_ops::Error::{Conflict, Git, InvalidInput, Io, Network, NotDeclared, NotReady};
        let message = error.to_string();
        match error {
            NotDeclared(_) => Self::NotFound(message),
            NotReady(_) | Conflict(_) => Self::Conflict(message),
            InvalidInput(_) | Network(_) | Git(_) | Io(_) => Self::Api(message),
        }
    }
}

/// An error envelope from the server reaches the operator as an `Api(1)` failure
/// carrying `code: message` — the `ErrorCode` travels into what gets printed, so
/// what an operator sees can be matched against the contract table — **plus
/// `error.data`'s detail when the route sent any**.
///
/// The detail is not decoration. `doctor_failed` and `remove_failed` carry
/// deliberately generic messages whose whole content is `data.reason`, so dropping it
/// printed `doctor_failed: doctor failed` at the moment the daemon knew the manifest's
/// TOML parse error down to the line and column — and `remove_failed: remove failed`
/// when the removal was refused precisely to protect the operator's uncommitted work.
/// v2 carries `error.data` on the wire; this is where it reaches a human.
///
/// The HTTP taxonomy is *not* remapped onto the exit codes here: the two partitions
/// are unrelated (a 404 `not_found` from the API is a declared-state failure, not the
/// `grove_ops::Error::NotDeclared` that exit 3 names), and v1 pinned this collapse
/// with `remove_tree_error_envelope_maps_to_api`.
impl From<grove_api::ApiError> for CliError {
    #[inline]
    fn from(error: grove_api::ApiError) -> Self {
        Self::Api(
            error
                .detail()
                .map_or_else(|| error.to_string(), |detail| format!("{error}: {detail}")),
        )
    }
}

/// The daemon's own startup failures — a refused `run/`, a held lock — reach the
/// operator through `grove serve` as a daemon failure (exit 4).
impl From<grove_daemon::Error> for CliError {
    #[inline]
    fn from(error: grove_daemon::Error) -> Self {
        Self::Daemon(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use grove_api::{ApiError, ErrorCode};

    use super::CliError;

    #[test]
    fn exit_codes_are_stable() {
        let text = || "x".to_owned();
        assert_eq!(CliError::Api(text()).exit_code(), 1);
        assert_eq!(CliError::NotFound(text()).exit_code(), 3);
        assert_eq!(CliError::Daemon(text()).exit_code(), 4);
        assert_eq!(CliError::Conflict(text()).exit_code(), 5);
        assert_eq!(CliError::Unhealthy(text()).exit_code(), 6);
        assert_eq!(CliError::Unknown(text()).exit_code(), 7);
    }

    #[test]
    fn a_grove_ops_error_keeps_its_category_and_message() {
        let err = CliError::from(grove_ops::Error::NotDeclared("root o/r".into()));
        assert_eq!(err.exit_code(), 3);
        assert_eq!(err.to_string(), "root o/r");
        assert_eq!(
            CliError::from(grove_ops::Error::Conflict("busy".into())).exit_code(),
            5
        );
        assert_eq!(
            CliError::from(grove_ops::Error::Network("down".into())).exit_code(),
            1
        );
    }

    /// v1's `remove_tree_error_envelope_maps_to_api`: an error envelope at any HTTP
    /// status becomes exit 1, and the code string reaches the operator's message.
    #[test]
    fn an_error_envelope_maps_to_api_and_carries_the_code() {
        let err = CliError::from(ApiError::new(ErrorCode::NotFound, "root not declared"));
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.to_string(), "not_found: root not declared");
    }

    /// …and `error.data` reaches the operator, which is the whole of what the two
    /// generic codes have to say. Without this, the diagnostic command prints
    /// `doctor_failed: doctor failed` over a manifest whose parse error the daemon
    /// knows exactly, and the destructive command prints `remove_failed: remove
    /// failed` over work it just refused to destroy.
    #[test]
    fn an_error_envelope_carries_its_data_detail_to_the_operator() {
        let err = CliError::from(
            ApiError::new(ErrorCode::DoctorFailed, "doctor failed").with_data(
                serde_json::json!({"reason": "parse manifest: TOML parse error at line 24, column 6"}),
            ),
        );
        assert_eq!(
            err.to_string(),
            "doctor_failed: doctor failed: parse manifest: TOML parse error at line 24, column 6"
        );

        let refused = CliError::from(
            ApiError::new(ErrorCode::RemoveFailed, "remove failed")
                .with_data(serde_json::json!({"reason": "o/r has unsaved work in feat"})),
        );
        assert!(
            refused.to_string().contains("unsaved work in feat"),
            "{refused}"
        );

        // A payload with no `reason` still names what it is about: every scalar field,
        // and nothing nested.
        let missing = CliError::from(
            ApiError::new(ErrorCode::NotFound, "worktree not declared").with_data(
                serde_json::json!({"depth": 2, "forced": true, "name": "feat", "nested": {"x": 1}, "slug": "o/r"}),
            ),
        );
        assert_eq!(
            missing.to_string(),
            "not_found: worktree not declared: depth=2 forced=true name=feat slug=o/r"
        );
    }
}
