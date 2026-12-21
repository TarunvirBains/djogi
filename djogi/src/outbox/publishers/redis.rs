//! Internal placeholder for a Redis outbox publisher.
//!
//! Compiled only with the internal `__unstable-outbox-redis` feature, which is
//! not part of the public feature set. `publish` panics: no Redis integration
//! exists yet.

use crate::outbox::publisher::{PublishError, Publisher};
use crate::outbox::worker::OutboxRow;
use async_trait::async_trait;

/// Placeholder Redis publisher; not part of the supported API.
pub struct RedisPublisher;

#[async_trait]
impl Publisher for RedisPublisher {
    async fn publish(&self, _row: &OutboxRow) -> Result<(), PublishError> {
        // No Redis integration exists yet; panic loudly so this placeholder is
        // never mistaken for a working publisher.
        unimplemented!("RedisPublisher is a placeholder; no Redis integration exists yet")
    }
}
