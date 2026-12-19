// An encrypted-at-rest field cannot carry `#[field(check = "...")]` (#514).
//
// The CHECK expression would evaluate the stored ciphertext, not the
// plaintext.
use djogi::prelude::*;

#[model(table = "enc_check", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(check = "length(token) > 0", protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
