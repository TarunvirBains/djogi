#![allow(clippy::disallowed_methods)]
#![allow(clippy::module_inception)]

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#133): DjogiPool deadpool lifecycle — post_connect single-fire, max_size saturation timeout, Status::size on Ok/Err/panic, raw_with_client COPY, and reading pg_backend_pid() and aborting a transaction with raw SQL to observe which session the pool hands out after a cancelled commit.
mod pool_live {
    include!("sources/pool_live.rs");
}
