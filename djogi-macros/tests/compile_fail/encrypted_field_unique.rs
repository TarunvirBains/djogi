// An encrypted-at-rest field cannot be `#[field(unique)]` (#514).
//
// Each encryption draws a fresh random nonce, so equal plaintexts are
// stored as different ciphertext: a unique constraint over the column
// would never reject a duplicate value.
use djogi::prelude::*;

#[model(table = "enc_unique", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(unique, protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
