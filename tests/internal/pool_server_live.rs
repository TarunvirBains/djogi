#![allow(clippy::disallowed_methods)]
#![allow(clippy::module_inception)]

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#685): the tests fill every connection slot of a dedicated server and restart it, which needs raw driver connections and statements.
mod pool_server_live {
    include!("sources/pool_server_live.rs");
}
