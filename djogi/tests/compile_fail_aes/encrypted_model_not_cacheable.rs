// A model with a field encrypted at rest is never cached: `#[model]` gives it
// no `Cacheable` or `CacheEligible` impl, so a cached row can never hold the
// decrypted value — and neither does a proxy that maps the encrypted column.

use djogi::prelude::*;

#[model(table = "cache_vaults", no_default)]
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

#[model(table = "cache_vaults", no_default, proxy_for = Vault)]
#[derive(Clone)]
pub struct VaultTokens {
    #[field(protected(
        sensitivity = "secret",
        rationale = "proxy view of the encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn requires_cacheable<T: djogi::cache::Cacheable>() {}
fn requires_cache_eligible<T: djogi::cache::CacheEligible>() {}

fn not_cacheable() {
    requires_cacheable::<Vault>();
    requires_cache_eligible::<Vault>();
    requires_cacheable::<VaultTokens>();
    requires_cache_eligible::<VaultTokens>();
}

fn main() {}
