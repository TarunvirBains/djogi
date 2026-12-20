// Ordering, distinct keys, grouping and aggregates would all compare or
// combine ciphertext, so the restricted handle supports none of them.

use djogi::prelude::*;

#[model(table = "restricted_vaults", no_default)]
#[derive(Debug, Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted secret",
        codec = "aes256_gcm_v1"
    ))]
    pub secret: String,
}

fn ordering_and_grouping() {
    let _ = Vault::objects().order_by(|f| f.secret().asc());
    let _ = Vault::objects().distinct_on(|f| f.secret());
    let _ = Vault::objects().group_by(|f| f.secret());
    let _ = Vault::objects().aggregate(|f| f.token().count());
}

fn main() {}
