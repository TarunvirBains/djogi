// The closure-free filter builder accepts only a null test for a nullable
// encrypted column, and has no setter for a non-nullable one.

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

fn filter_struct() {
    let _ = VaultFilter::new().token(Lookup::Eq(Some("a".to_string())));
    let _ = VaultFilter::new().secret(NullLookup::IsNull);
}

fn main() {}
