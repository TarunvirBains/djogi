// A `Serialize` derive renamed by an import is invisible to `#[model]`'s
// reading of the derive list, but it still gives the model a `Serialize`
// impl — one that would write the decrypted value. The compile-time
// exclusion is decided by the impl, not by the derive's spelling.

use djogi::__private::serde::Serialize as Ser;
use djogi::prelude::*;

#[model(table = "aliased_serialize_vaults", no_default)]
#[derive(Clone, Ser)]
#[serde(crate = "::djogi::__private::serde")]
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
