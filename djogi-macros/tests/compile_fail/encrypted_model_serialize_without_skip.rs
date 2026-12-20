// A derived `Serialize` would serialize a decrypted value, so a model with
// fields encrypted at rest may derive it only when each encrypted field opts
// out with an unconditional `#[serde(skip)]` or `#[serde(skip_serializing)]`;
// a conditional `skip_serializing_if` is not enough. Every offending field is
// reported.

use djogi::prelude::*;

#[model(table = "serialized_vaults", no_default)]
#[derive(Clone, Serialize)]
pub struct SerializedVault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted recovery code",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<String>,
    #[serde(skip_serializing)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "skipped encrypted note",
        codec = "aes256_gcm_v1"
    ))]
    pub note: String,
}

fn main() {}
