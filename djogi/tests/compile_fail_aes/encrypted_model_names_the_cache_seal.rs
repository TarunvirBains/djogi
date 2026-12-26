// The seal `CacheEligible` requires is private to Djogi: no path reaches
// it, so downstream code cannot implement it for a model encrypted at rest
// (or any other type) and so cannot make the model cache-eligible.

use djogi::prelude::*;

#[model(table = "cache_seal_vaults", no_default)]
#[derive(Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

impl djogi::__private::CacheEligibleSealed for Vault {}

fn main() {}
