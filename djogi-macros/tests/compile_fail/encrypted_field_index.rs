// An encrypted-at-rest field cannot be `#[field(index)]` (#514).
//
// No query can compare, order, or search randomized ciphertext, so an
// index over it could never serve one.
use djogi::prelude::*;

#[model(table = "enc_index", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(index, protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
