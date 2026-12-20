use djogi::__private::serde::{Deserialize, Serialize};
use djogi::prelude::*;

#[model(table = "vsq_full_peer_secret")]
#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "::djogi::__private::serde")]
pub struct Secret {
    #[serde(skip_serializing)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted column of an embedded peer",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "vsq_full_peer_holder", no_default)]
#[derive(Debug, Clone)]
pub struct Holder {
    #[field(expose(admin -> Secret))]
    pub secret: ForeignKey<Secret>,
}

fn main() {}
