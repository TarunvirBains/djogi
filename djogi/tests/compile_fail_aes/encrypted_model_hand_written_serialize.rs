// A hand-written `Serialize` impl on a model with a field encrypted at rest
// is refused unless the model declares `#[model(serialize_insecurely)]`:
// nothing checks what such an impl writes.

use djogi::prelude::*;

#[model(table = "hand_serialized_vaults", no_default)]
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
