// A relation field (`ForeignKey<T>` / `OneToOneField<T>`) cannot be
// encrypted at rest (#514).
//
// The foreign-key constraint and every join compare the stored key.
use djogi::prelude::*;

#[model(table = "enc_relation_owner", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Owner {
    pub name: String,
}

#[model(table = "enc_relation", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub owner: ForeignKey<Owner>,
}

fn main() {}
