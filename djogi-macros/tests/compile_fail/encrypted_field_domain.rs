// An encrypted-at-rest field cannot use `#[field(domain = "...")]` (#514).
//
// The codec stores BYTEA ciphertext, so the domain's type and
// constraints cannot apply to the plaintext.
use djogi::prelude::*;

#[model(table = "enc_domain", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(domain = "email_address", protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
