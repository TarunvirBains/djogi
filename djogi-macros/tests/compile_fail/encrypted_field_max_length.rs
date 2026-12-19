// An encrypted-at-rest field cannot carry `#[field(max_length = N)]` (#514).
//
// The codec stores BYTEA ciphertext, so the length limit cannot apply
// to the plaintext.
use djogi::prelude::*;

#[model(table = "enc_max_length", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(max_length = 64, protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
