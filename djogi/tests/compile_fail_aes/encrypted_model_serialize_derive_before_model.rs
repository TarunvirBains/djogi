// A `Serialize` derive placed before `#[model]` expands on the struct as
// written, out of `#[model]`'s sight, and still gives the model a
// `Serialize` impl that would write the decrypted value. The compile-time
// exclusion refuses it.

use djogi::prelude::*;

#[derive(djogi::__private::serde::Serialize)]
#[serde(crate = "::djogi::__private::serde")]
#[model(table = "early_serialize_vaults", no_default)]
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
