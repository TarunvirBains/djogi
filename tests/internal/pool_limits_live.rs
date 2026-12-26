#![allow(clippy::disallowed_methods)]
#![allow(clippy::module_inception)]

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#685): connection limits belong to roles and databases, which no typed API manages; the tests create limited roles, occupy their connections and end sessions with raw SQL to observe what the pool does.
mod pool_limits_live {
    include!("sources/pool_limits_live.rs");
}
