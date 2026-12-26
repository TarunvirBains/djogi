// An encrypted-at-rest field cannot be an `fts(source = ...)` column (#514).
//
// Full-text search would index the ciphertext.
use djogi::prelude::*;

#[model(
    table = "enc_fts_source",
    pk = HeerId,
    no_default,
    fts(source = "body", dictionary = "english")
)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub body: String,
}

fn main() {}
