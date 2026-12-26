//! The connection pool of a command.

use djogi::DjogiError;
use djogi::pg::pool::{DjogiPool, PoolSettings};

/// Open a pool for `url` with the configured settings.
pub(crate) async fn open(url: &str, settings: PoolSettings) -> Result<DjogiPool, DjogiError> {
    settings.builder(url).build().await
}
