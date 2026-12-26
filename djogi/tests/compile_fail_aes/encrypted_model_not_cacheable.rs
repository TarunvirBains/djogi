// Djogi does not cache a generated model with a field encrypted at rest:
// `#[model]` gives it no `Cacheable` impl and Djogi no `CacheEligible` one,
// so no Djogi cache holds the decrypted value — nor for a proxy mapping it.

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
