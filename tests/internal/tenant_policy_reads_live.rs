#![allow(clippy::disallowed_methods)]
#![allow(clippy::module_inception)]

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#133): internal row-policy probe requires session role and catalog setup outside ordinary typed tests.
mod tenant_policy_reads_live {
    include!("sources/tenant_policy_reads_live.rs");
}
