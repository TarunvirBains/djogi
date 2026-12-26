// An encrypted-at-rest field cannot be the model's `idempotency_key` (#514).
//
// `create_or_find` matches the key through `ON CONFLICT` and an equality
// lookup, which would never fire over randomized ciphertext.
use djogi::prelude::*;

#[model(
    table = "enc_idempotency_key",
    pk = HeerId,
    no_default,
    idempotency_key = "request_key"
)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub request_key: String,
}

fn main() {}
