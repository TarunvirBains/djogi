// An encrypted-at-rest field cannot appear in a model-level
// `indexes(...)` declaration (#514).
//
// No query can compare, order, or search the ciphertext, and a unique
// constraint over it would never reject a duplicate value.
use djogi::prelude::*;

#[model(
    table = "enc_model_index",
    pk = HeerId,
    no_default,
    indexes(unique(fields = [token]))
)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
