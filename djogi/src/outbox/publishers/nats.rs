//! Internal placeholder for a NATS outbox publisher.
//!
//! Compiled only with the internal `__unstable-outbox-nats` feature, which is
//! not part of the public feature set. `publish` panics: no NATS integration
//! exists yet.

use crate::outbox::publisher::{PublishError, Publisher};
use crate::outbox::worker::OutboxRow;
use async_trait::async_trait;

/// Placeholder NATS publisher; not part of the supported API.
pub struct NatsPublisher;

#[async_trait]
impl Publisher for NatsPublisher {
    async fn publish(&self, _row: &OutboxRow) -> Result<(), PublishError> {
        // No NATS integration exists yet; panic loudly so this placeholder is
        // never mistaken for a working publisher.
        unimplemented!("NatsPublisher is a placeholder; no NATS integration exists yet")
    }
}
