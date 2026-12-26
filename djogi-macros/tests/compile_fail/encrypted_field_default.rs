// An encrypted-at-rest field cannot have `#[field(default = "...")]` (#514).
//
// Postgres would write the default itself, bypassing the codec, and
// store unencrypted bytes that cannot be decrypted.
use djogi::prelude::*;

#[model(table = "enc_default", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(default = "'none'", protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
