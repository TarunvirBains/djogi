// An encrypted-at-rest field cannot be a `#[field(sequence_within = "...")]`
// sequence number (#514).
//
// Sequence numbers are allocated and ordered in SQL.
use djogi::prelude::*;

#[model(table = "enc_sequence_parent", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Parent {
    pub name: String,
}

#[model(table = "enc_sequence_within", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Secret {
    pub parent: ForeignKey<Parent>,
    #[field(sequence_within = "parent", protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub seq: i64,
}

fn main() {}
