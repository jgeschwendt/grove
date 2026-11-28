//! The response envelope — the single serializer for every body on the HTTP surface.
//!
//! ```jsonc
//! {"ok": true,  "data": <T>}
//! {"ok": false, "error": {"code": <ErrorCode>, "message": <string>, "data": <any>?}}
//! ```
//!
//! **Tagged on `ok`.** v1's Rust decoder was `#[serde(untagged)]` and discriminated on
//! which of `data`/`error` was present, never reading `ok` at all: `{"ok":true,
//! "error":{…}}` decoded as a failure and `{"ok":false,"data":…}` as a success. Here
//! `ok` is the tag and a body that disagrees with it is a decode error — the two cases
//! are pinned by tests below.
//!
//! **`error.data` is carried.** v1's `ServerError` decoded only `code` and `message`,
//! dropping the detail every Elixir error path emitted (`data.slug`, `data.reason`,
//! `data.status`). It survives here as [`ApiError::data`], readable typed through
//! [`ApiError::data_as`].

use core::error::Error;
use core::fmt;

use serde::de::{DeserializeOwned, Error as _};
use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::ErrorCode;

/// A response body: either the route's payload, or the failure that replaced it.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers match both halves of the envelope"
)]
// ※ api-envelope
pub enum Envelope<T> {
    /// A failure: the `error` half.
    Err(ApiError),
    /// A success: the `data` half.
    Ok(T),
}

impl<T> Envelope<T> {
    /// The envelope as a `Result`, for a caller that wants `?`.
    #[inline]
    pub fn into_result(self) -> Result<T, ApiError> {
        match self {
            Self::Ok(data) => Ok(data),
            Self::Err(err) => Err(err),
        }
    }

    /// A success envelope carrying `data`.
    #[inline]
    pub const fn ok(data: T) -> Self {
        Self::Ok(data)
    }
}

/// The `error` half of a failure envelope.
///
/// `data` is route-specific detail — a slug, a reason, a boot status — kept as [`Value`]
/// so the envelope stays one type across every route, and read back typed with
/// [`Self::data_as`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the wire's key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers read the fields directly"
)]
pub struct ApiError {
    /// The request-level code, which drives the HTTP status.
    pub code: ErrorCode,
    /// The human-readable message.
    pub message: String,
    /// Route-specific detail, when the route has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ApiError {
    /// Read `error.data` as `T`. `None` when there is no detail *or* when it is
    /// shaped differently than expected: an optional diagnostic must never turn a
    /// reported failure into a decode failure.
    #[inline]
    #[must_use]
    pub fn data_as<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_value(self.data.clone()?).ok()
    }

    /// `error.data` rendered for a human, or `None` when there is nothing to add.
    ///
    /// Two of the seven codes — `doctor_failed` and `remove_failed` — carry a
    /// deliberately generic message whose only content is `data.reason`, so a client
    /// that drops `data` prints a tautology ("`doctor_failed`: doctor failed") at the
    /// exact moment the daemon knows the TOML parse error's line and column. That is
    /// what this exists for: the wire half of "typed `error.data` reaches the client"
    /// was delivered, and the operator still saw nothing.
    ///
    /// `reason` when present (the shape the failure codes define), else the flat
    /// scalar fields — `slug`, `name`, `status` — joined, so a `not_found` names what
    /// was not found.
    #[inline]
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        let data = self.data.as_ref()?;
        if let Some(reason) = data.get("reason").and_then(Value::as_str) {
            return Some(reason.trim().to_owned());
        }
        let pairs: Vec<String> = data
            .as_object()?
            .iter()
            .filter_map(|(key, value)| {
                value.as_str().map_or_else(
                    || (value.is_boolean() || value.is_number()).then(|| format!("{key}={value}")),
                    |text| Some(format!("{key}={text}")),
                )
            })
            .collect();
        (!pairs.is_empty()).then(|| pairs.join(" "))
    }

    /// A failure with no detail payload.
    #[inline]
    pub fn new<M: Into<String>>(code: ErrorCode, message: M) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Attach the route's detail payload (`serde_json::json!({"slug": slug})`, a
    /// serialized [`crate::BootStatus`], …).
    #[inline]
    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl fmt::Display for ApiError {
    /// `code: message` — the code travels into whatever the CLI prints, so an
    /// operator can match what they see against the contract table.
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "std's provided `Error` methods are the right defaults"
)]
impl Error for ApiError {}

impl<T: Serialize> Serialize for Envelope<T> {
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrowing out of `&self` without `ref`, which `ref_patterns` bans"
    )]
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut env = serializer.serialize_struct("Envelope", 2)?;
        match self {
            Self::Ok(data) => {
                env.serialize_field("ok", &true)?;
                env.serialize_field("data", data)?;
            }
            Self::Err(error) => {
                env.serialize_field("ok", &false)?;
                env.serialize_field("error", error)?;
            }
        }
        env.end()
    }
}

/// The decode shape: everything optional but `ok`, so the tag can be read *before*
/// deciding which half the body must carry.
///
/// An absent `Option` field is `None` to serde already; `#[serde(default)]` here would
/// demand `T: Default` of every payload for no gain.
#[derive(Deserialize)]
struct Raw<T> {
    data: Option<T>,
    error: Option<ApiError>,
    ok: bool,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "serde's `deserialize_in_place` default is the right one"
)]
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Envelope<T> {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Raw::<T>::deserialize(deserializer)? {
            Raw {
                data: Some(data),
                error: None,
                ok: true,
            } => Ok(Self::Ok(data)),
            Raw {
                data: None,
                error: Some(error),
                ok: false,
            } => Ok(Self::Err(error)),
            Raw { ok: true, .. } => Err(D::Error::custom(
                "`ok: true` envelope must carry `data` and no `error`",
            )),
            Raw { ok: false, .. } => Err(D::Error::custom(
                "`ok: false` envelope must carry `error` and no `data`",
            )),
        }
    }
}

/// The carried v1 fixtures — the literal bytes `crates/grove/src/api.rs` pinned —
/// plus the two bodies its untagged decoder got wrong.
#[cfg(test)]
mod tests {
    use super::{ApiError, Envelope};
    use crate::routes::{DoctorData, HealthData, HealthStatus};
    use crate::{ErrorCode, RootStatus, RootStatusEntry};
    use grove_ops::env::{ShareOutcome, ShareStatus};
    use serde_json::json;

    #[test]
    fn parses_ok_envelope() {
        let json =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        let data = serde_json::from_str::<Envelope<HealthData>>(json)
            .unwrap()
            .into_result()
            .unwrap();
        assert_eq!(data.status, HealthStatus::Ready);
        assert_eq!(data.version, "0.1.0");
    }

    #[test]
    fn parses_error_envelope() {
        let json = r#"{"ok":false,"error":{"code":"unavailable","message":"server booting"}}"#;
        let error = serde_json::from_str::<Envelope<HealthData>>(json)
            .unwrap()
            .into_result()
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.message, "server booting");
        assert_eq!(error.data, None);
    }

    #[test]
    fn doctor_envelope_round_trips() {
        // The exact wire shape /api/doctor emits: lowercase status, `worktree`/
        // `reason` omitted when None.
        let json = r#"{"ok":true,"data":{"report":[
            {"slug":"o/r","path":".env","status":"ok"},
            {"slug":"o/r","worktree":"feat","path":".env","status":"conflict","reason":"real file"}
        ]}}"#;
        let expected = vec![
            ShareOutcome {
                slug: "o/r".into(),
                worktree: None,
                path: ".env".into(),
                status: ShareStatus::Ok,
                reason: None,
            },
            ShareOutcome {
                slug: "o/r".into(),
                worktree: Some("feat".into()),
                path: ".env".into(),
                status: ShareStatus::Conflict,
                reason: Some("real file".into()),
            },
        ];
        let data = serde_json::from_str::<Envelope<DoctorData>>(json)
            .unwrap()
            .into_result()
            .unwrap();
        assert_eq!(data.report, expected);
        assert!(data.pools.is_empty(), "absent arrays default to empty");
        assert!(data.statuses.is_empty());
        assert!(data.checks.is_empty());

        // The round trip v1 never asserted: re-serializing reproduces the same bytes,
        // omit-when-None included. This is what makes the one serializer testable.
        assert_eq!(
            serde_json::to_value(Envelope::Ok(data)).unwrap(),
            json!({"ok": true, "data": {
                "report": [
                    {"slug":"o/r","path":".env","status":"ok"},
                    {"slug":"o/r","worktree":"feat","path":".env","status":"conflict","reason":"real file"}
                ],
                "pools": [],
                "statuses": [],
                "checks": []
            }})
        );
    }

    /// v1's untagged decoder read this as a *failure* — it never looked at `ok`.
    #[test]
    fn an_ok_true_body_carrying_an_error_is_rejected() {
        let json = r#"{"ok":true,"error":{"code":"not_found","message":"gone"}}"#;
        let err = serde_json::from_str::<Envelope<HealthData>>(json).unwrap_err();
        assert!(err.is_data(), "{err}");
    }

    /// The mirror image: `ok: false` with a payload is not a success.
    #[test]
    fn an_ok_false_body_carrying_data_is_rejected() {
        let json =
            r#"{"ok":false,"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        let err = serde_json::from_str::<Envelope<HealthData>>(json).unwrap_err();
        assert!(err.is_data(), "{err}");
    }

    #[test]
    fn a_body_without_ok_is_not_an_envelope() {
        let json = r#"{"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        let err = serde_json::from_str::<Envelope<HealthData>>(json).unwrap_err();
        assert!(err.is_data(), "{err}");
    }

    /// `error.data` survives the trip in both directions — the v1 defect this crate
    /// closes. The payload here is the `not_found` route's, `{"slug": …}`.
    #[test]
    fn error_data_round_trips_and_reads_back_typed() {
        let envelope: Envelope<DoctorData> = Envelope::Err(
            ApiError::new(ErrorCode::NotFound, "root not declared: o/r")
                .with_data(json!({"slug": "o/r"})),
        );
        let bytes = serde_json::to_string(&envelope).unwrap();
        assert_eq!(
            bytes,
            r#"{"ok":false,"error":{"code":"not_found","message":"root not declared: o/r","data":{"slug":"o/r"}}}"#
        );

        let err = serde_json::from_str::<Envelope<DoctorData>>(&bytes)
            .unwrap()
            .into_result()
            .unwrap_err();
        assert_eq!(err.to_string(), "not_found: root not declared: o/r");
        assert_eq!(
            err.data_as::<RootStatusEntry>(),
            None,
            "a payload of another shape reads as absent, never as a decode failure"
        );
        assert_eq!(err.data, Some(json!({"slug": "o/r"})));
    }

    /// `error.data` is typed at the producer too: any `Serialize` payload goes in,
    /// and `data_as` brings the same type back.
    #[test]
    fn error_data_carries_a_typed_payload() {
        let entry = RootStatusEntry {
            slug: "o/r".into(),
            status: RootStatus::Cloning,
            error: None,
        };
        let err = ApiError::new(ErrorCode::Unavailable, "still cloning")
            .with_data(serde_json::to_value(&entry).unwrap());
        assert_eq!(err.data_as::<RootStatusEntry>(), Some(entry));
    }
}
