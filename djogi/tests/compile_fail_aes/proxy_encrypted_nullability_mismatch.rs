// An encrypted column must have the same nullability on a proxy as on its
// parent: the codec decodes SQL NULL only into an `Option`.

use djogi::prelude::*;

#[model(table = "proxy_parity_recoveries")]
#[derive(Debug, Clone)]
pub struct Recovery {
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub code: Option<String>,
}

#[model(table = "proxy_parity_recoveries", proxy_for = Recovery)]
#[derive(Debug, Clone)]
pub struct RecoveryView {
    #[field(protected(
        sensitivity = "secret",
        rationale = "declared non-nullable on the proxy",
        codec = "aes256_gcm_v1"
    ))]
    pub code: String,
}

fn main() {}
