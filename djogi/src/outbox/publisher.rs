//! The `Publisher` trait and `PublishError` enum.
//! Any struct that can deliver an outbox row to a downstream transport
//! implements `Publisher`. The framework ships one built-in implementation
//! ([`NotifyPublisher`](super::publishers::notify::NotifyPublisher)) that uses
//! Postgres `NOTIFY` with zero extra dependencies.
//! # Object safety
//! `Publisher` is designed to be stored as `Box<dyn Publisher>` or
//! `Arc<dyn Publisher>`. The `#[async_trait::async_trait]` attribute rewrites
//! the `async fn publish` body so the trait is object-safe.
//! # Error variants
//! `PublishError` carries a `Transient` / `Permanent` distinction so the relay
//! loop can decide whether to retry:
//! - [`PublishError::Transient`] — downstream hiccup (network timeout, rate
//!   limit, broker restart). [`mark_failed`](super::worker::mark_failed)
//!   retries it.
//! - [`PublishError::Permanent`] — payload too large, schema violation, unknown
//!   channel. `mark_failed` fails the row terminally.
//! - [`PublishError::Provider`] — wraps an underlying provider error where the
//!   transience is unknown; `mark_failed` treats it as transient.
//!
//! # Failures never carry the payload
//! A publish failure is recorded in the outbox row's `failed_reason` and is
//! commonly logged, so it must not quote the payload it failed to deliver —
//! yet a provider's own error text often echoes its input. `PublishError`
//! is therefore value-free by construction: `Transient` and `Permanent`
//! carry a `&'static str` reason, which can only be text fixed at compile
//! time, and `Provider`'s `Display` and `Debug` name only the failure class.
//! The provider error stays reachable through
//! [`std::error::Error::source`] for code that inspects it deliberately.

use super::worker::OutboxRow;
use async_trait::async_trait;

/// Deliver a single outbox row to a downstream transport.
/// Implementations must be `Send + Sync + 'static` so they can be stored in a
/// `Box<dyn Publisher>` and shared across Tokio tasks.
/// # Error semantics
/// - Return `Ok(())` only after the transport has durably accepted the message
///   (or the implementation is fire-and-forget by design).
/// - Return `Err(PublishError::Transient { .. })` for retriable failures and
///   `Err(PublishError::Permanent { .. })` for terminal ones; pass either to
///   [`mark_failed`](super::worker::mark_failed).
/// - Wrap a provider's own error in `PublishError::Provider` rather than
///   copying its text into a reason: the text can quote the payload.
/// # Payload provenance
/// The relay hands a publisher rows
/// [`claim_pending`](super::worker::claim_pending) returned, whose
/// `payload_version` is at least
/// [`PAYLOAD_VERSION`](super::PAYLOAD_VERSION) — `OutboxRow` cannot be
/// built elsewhere. The type does not hold that for every call: a claimed
/// row's fields are public, so code holding one can change them, and any
/// code may call [`publish`](Self::publish) with a row it holds.
#[async_trait]
pub trait Publisher: Send + Sync + 'static {
    /// Publish one outbox row. Called by the relay loop after `claim_pending`
    /// returns the row.
    async fn publish(&self, row: &OutboxRow) -> Result<(), PublishError>;
}

/// Failure mode for a single publish attempt.
/// The relay loop hands it to [`mark_failed`](super::worker::mark_failed),
/// which decides from it whether to retry the row and records
/// [`failure_reason`](Self::failure_reason) in `failed_reason`. See the
/// [module docs](self#failures-never-carry-the-payload) for why it carries
/// no text a publisher computed at run time.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum PublishError {
    /// Transient failure — the downstream is temporarily unavailable or slow.
    /// `mark_failed` returns the row to `pending` for a later attempt.
    #[error("transient: {reason}")]
    Transient {
        /// What went wrong, as text fixed at compile time (for example
        /// `"broker unavailable"`), stored in `failed_reason`.
        reason: &'static str,
    },

    /// Permanent failure — the message cannot be delivered regardless of
    /// retries (schema violation, payload too large, unknown channel, etc.).
    /// `mark_failed` fails the row terminally.
    #[error("permanent: {reason}")]
    Permanent {
        /// What went wrong, as text fixed at compile time, stored in
        /// `failed_reason`.
        reason: &'static str,
    },

    /// An error from the underlying provider where transience is not known.
    /// `mark_failed` treats it as transient (retry) until the retry budget
    /// is exhausted. Its `Display` is the bare class; the provider error is
    /// its [`source`](std::error::Error::source).
    #[error("provider error")]
    Provider(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl std::fmt::Debug for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishError::Transient { reason } => {
                f.debug_struct("Transient").field("reason", reason).finish()
            }
            PublishError::Permanent { reason } => {
                f.debug_struct("Permanent").field("reason", reason).finish()
            }
            // The provider error's own formatting can quote the payload.
            PublishError::Provider(_) => f.write_str("Provider(..)"),
        }
    }
}

impl PublishError {
    /// Whether a later attempt may succeed: `true` for `Transient` and
    /// `Provider`, `false` for `Permanent`.
    pub fn is_retryable(&self) -> bool {
        !matches!(self, PublishError::Permanent { .. })
    }

    /// The value-free text [`mark_failed`](super::worker::mark_failed)
    /// stores in `failed_reason`: the failure class and, for `Transient` and
    /// `Permanent`, the static reason (`"transient: broker unavailable"`,
    /// `"provider error"`).
    pub fn failure_reason(&self) -> String {
        self.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[derive(Debug, thiserror::Error)]
    #[error("rejected payload {payload}")]
    struct EchoingProviderError {
        payload: String,
    }

    #[test]
    fn provider_failures_never_format_the_provider_text() {
        let err = PublishError::Provider(Box::new(EchoingProviderError {
            payload: "provider-canary-payload".to_owned(),
        }));
        let text = format!("{err} {err:?} {err:#?} {}", err.failure_reason());
        assert!(
            !text.contains("provider-canary"),
            "a provider failure formats the provider's text"
        );
        assert_eq!(err.failure_reason(), "provider error");
        assert!(err.is_retryable());
        // The provider error stays reachable for deliberate inspection.
        assert!(
            err.source()
                .is_some_and(|source| source.to_string().contains("provider-canary"))
        );
    }

    #[test]
    fn static_reasons_name_their_class() {
        let transient = PublishError::Transient {
            reason: "broker unavailable",
        };
        assert_eq!(transient.failure_reason(), "transient: broker unavailable");
        assert!(transient.is_retryable());
        let permanent = PublishError::Permanent {
            reason: "payload too large",
        };
        assert_eq!(permanent.failure_reason(), "permanent: payload too large");
        assert!(!permanent.is_retryable());
        assert_eq!(
            format!("{permanent:?}"),
            r#"Permanent { reason: "payload too large" }"#
        );
    }
}
