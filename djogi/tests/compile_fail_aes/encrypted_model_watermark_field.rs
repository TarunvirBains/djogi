// `watermark_field` sets the cache-refresh watermark, and a model with a field
// encrypted at rest is never cached, so the attribute is rejected instead of
// silently ignored.

use djogi::prelude::*;

#[model(table = "cache_vaults", no_default, watermark_field = "created_at")]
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

fn main() {}
