// `#[model(serialize_insecurely)]` admits a hand-written `Serialize` impl on
// a model with a field encrypted at rest — an impl the adopter vouches for,
// here one that writes only the plain columns. The suffix keeps every such
// model searchable.

use djogi::__private::serde::ser::SerializeStruct as _;
use djogi::__private::serde::{Serialize, Serializer};
use djogi::prelude::*;

#[model(table = "manually_serialized_vaults", no_default, serialize_insecurely)]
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

impl Serialize for Vault {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Vault", 1)?;
        state.serialize_field("label", &self.label)?;
        state.end()
    }
}

fn requires_serialize<T: Serialize>() {}

fn main() {
    requires_serialize::<Vault>();
}
