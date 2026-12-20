// A model with a field encrypted at rest keeps its whole typed ORM surface
// without the cache: field handles (including `Vault::fields()`), filtering,
// retrieval and CRUD all compile. Plain models in the same crate stay
// cacheable, and so does a proxy that maps only plain columns of the
// encrypted table.

use djogi::cache::{CacheEligible, Cacheable, Punnu};
use djogi::prelude::*;

#[model(table = "cache_vaults", no_default)]
#[derive(Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
}

#[model(table = "cache_vaults", no_default, proxy_for = Vault)]
#[derive(Clone)]
pub struct VaultLabels {
    pub label: String,
}

#[model(table = "cache_plain_rows", no_default)]
#[derive(Clone)]
pub struct PlainRow {
    pub label: String,
}

fn requires_cache_eligible<T: CacheEligible + Cacheable>() {}

async fn typed_surface(ctx: &mut DjogiContext) -> djogi::Result<()> {
    let _handles: VaultFields = Vault::fields();
    let mut vault = Vault::create(
        ctx,
        Vault {
            id: <HeerIdDesc as PrimaryKey>::sentinel(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            label: "vault".to_string(),
            token: Some("secret".to_string()),
        },
    )
    .await?;
    let _ = Vault::get(ctx, vault.id).await?;
    let _ = Vault::objects()
        .filter(|f| f.label().eq("vault") & f.token().is_not_null())
        .fetch_all(ctx)
        .await?;
    vault.label = "renamed".to_string();
    vault.save(ctx).await?;
    vault.delete(ctx).await?;
    Ok(())
}

fn cacheable_neighbours(ctx: &DjogiContext) {
    requires_cache_eligible::<PlainRow>();
    requires_cache_eligible::<VaultLabels>();
    let _ = ctx.punnu::<PlainRow>();
    let punnu = Punnu::<VaultLabels>::builder().build();
    let _ = VaultLabels::objects().cache(&punnu);
}

fn main() {}
