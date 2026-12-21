// A model with fields encrypted at rest gets its `Serialize` impl from
// `#[model(serialize)]`, which derives it with every encrypted field
// skipped. A `Serialize` derive of its own is refused in any spelling —
// even with every encrypted field skipped — because a macro cannot tell
// which derive a path names. Each derive path is reported once.

use djogi::prelude::*;

#[model(table = "serialized_vaults", no_default)]
#[derive(Clone, Serialize)]
#[cfg_attr(all(), derive(djogi::__private::serde::Serialize))]
pub struct SerializedVault {
    pub label: String,
    #[serde(skip_serializing)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
