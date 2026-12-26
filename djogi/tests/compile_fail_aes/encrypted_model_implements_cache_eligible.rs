// `CacheEligible` cannot be implemented by hand for a model encrypted at
// rest: its seal follows from the cache classification `#[model]`
// generated, which is ineligible here, and no path outside Djogi names the
// seal itself.

use djogi::cache::Cacheable;
use djogi::prelude::*;

#[model(table = "cache_impl_vaults", no_default)]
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

impl Cacheable for Vault {
    type Id = HeerIdDesc;
    type Fields = VaultFields;

    fn id(&self) -> HeerIdDesc {
        self.id
    }

    fn fields() -> VaultFields {
        VaultFields::default()
    }
}

impl djogi::cache::CacheEligible for Vault {}

fn main() {}
