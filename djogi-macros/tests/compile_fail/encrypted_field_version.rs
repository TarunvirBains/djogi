// An encrypted-at-rest field cannot be the `#[field(version)]` counter (#514).
//
// Optimistic locking increments and compares the stored value in SQL.
use djogi::prelude::*;

#[model(table = "enc_version", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(version, protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub revision: i64,
}

fn main() {}
