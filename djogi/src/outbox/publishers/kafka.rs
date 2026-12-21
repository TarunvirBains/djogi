//! Internal placeholder for a Kafka outbox publisher.
//!
//! Compiled only with the internal `__unstable-outbox-kafka` feature, which is
//! not part of the public feature set. `publish` panics: no Kafka integration
//! exists yet.

use crate::outbox::publisher::{PublishError, Publisher};
use crate::outbox::worker::OutboxRow;
use async_trait::async_trait;

/// Placeholder Kafka publisher; not part of the supported API.
pub struct KafkaPublisher;

#[async_trait]
impl Publisher for KafkaPublisher {
    async fn publish(&self, _row: &OutboxRow) -> Result<(), PublishError> {
        // No Kafka integration exists yet; panic loudly so this placeholder is
        // never mistaken for a working publisher.
        unimplemented!("KafkaPublisher is a placeholder; no Kafka integration exists yet")
    }
}
