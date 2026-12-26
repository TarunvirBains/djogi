// With `#[model(serialize)]` the model's `Serialize` impl is the one
// `#[model]` derives, with the encrypted fields skipped; any other impl —
// here a hand-written one that writes the decrypted token — conflicts with
// it.

use djogi::prelude::*;

#[model(table = "doubly_serialized_vaults", no_default, serialize)]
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

impl djogi::__private::serde::Serialize for Vault {
    fn serialize<S: djogi::__private::serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.token)
    }
}

fn main() {}
