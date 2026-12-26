// An encrypted-at-rest field cannot be `#[field(generated = "...")]` (#514).
//
// Postgres computes a generated value itself, bypassing the codec, so
// the column could never hold ciphertext.
use djogi::prelude::*;

#[model(table = "enc_generated", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(generated = "'none'::bytea", protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
