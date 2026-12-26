// Hand-written Sassi impls on a model with a field encrypted at rest do not
// re-enable Djogi's cache: registry lookup, queryset attachment and delta
// refresh all require `CacheEligible`, which follows from the cache
// classification `#[model]` gives the model — eligible only when it stores
// no encrypted column. Implementing `CacheEligible` or its seal by hand
// fails as well (`encrypted_model_implements_cache_eligible.rs`,
// `encrypted_model_names_the_cache_seal.rs`).

use djogi::cache::{Cacheable, DeltaSyncCacheable, DjogiDeltaSyncMeta, Punnu};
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

impl DeltaSyncCacheable for Vault {
    type Watermark = DateTime;

    fn watermark(&self) -> DateTime {
        self.updated_at
    }
}

impl DjogiDeltaSyncMeta for Vault {
    const WATERMARK_COLUMN: &'static str = "updated_at";
}

fn entry_points(ctx: &DjogiContext, pool: DjogiPool, auth: djogi::auth::AuthContext) {
    let punnu = Punnu::<Vault>::builder().build();
    let _ = ctx.punnu::<Vault>();
    let _ = ctx.use_punnu(&std::sync::Arc::new(punnu.clone()));
    let _ = Vault::objects().cache(&punnu);
    let _ = Vault::objects().refresh_into(&punnu, pool, auth);
}

fn main() {}
