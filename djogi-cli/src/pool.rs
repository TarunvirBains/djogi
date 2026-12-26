//! The connection pool of a command.

use djogi::DjogiError;
use djogi::pg::pool::{DjogiPool, PoolSettings};

/// Open a pool of at least `min_size` connections for `url` with the
/// configured settings.
pub(crate) async fn open(
    url: &str,
    settings: PoolSettings,
    min_size: usize,
) -> Result<DjogiPool, DjogiError> {
    let pool = settings
        .builder(url)
        .require_min_size(min_size)
        .build()
        .await?;
    print_limit_warning(&pool);
    Ok(pool)
}

/// The commands collect no `tracing` events, so without this a pool that is
/// smaller than configured, or was not checked, would go unnoticed.
pub(crate) fn print_limit_warning(pool: &DjogiPool) {
    if let Some(warning) = pool.limit_warning() {
        eprintln!("djogi: warning: {warning}");
    }
}
