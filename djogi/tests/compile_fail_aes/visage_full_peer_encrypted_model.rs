use djogi::__private::serde::Deserialize;
use djogi::prelude::*;

#[model(table = "vsq_full_peer_secret", serialize)]
#[derive(Clone, Deserialize)]
pub struct Secret {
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
