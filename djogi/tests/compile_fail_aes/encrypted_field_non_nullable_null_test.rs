// A non-nullable encrypted column is never NULL, so its restricted handle
// offers no null test.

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

fn null_test() {
    let _ = Vault::objects().filter(|f| f.secret().is_null());
}

fn main() {}
