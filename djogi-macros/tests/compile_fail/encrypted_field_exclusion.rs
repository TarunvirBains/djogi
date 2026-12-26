// An encrypted-at-rest field cannot appear in an `exclusion(...)`
// constraint (#514).
//
// The constraint's operators would compare ciphertext.
use djogi::prelude::*;

#[model(
    table = "enc_exclusion",
    pk = HeerId,
    no_default,
    exclusion(name = "one_token", using = "btree", elements = ["token WITH ="])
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
