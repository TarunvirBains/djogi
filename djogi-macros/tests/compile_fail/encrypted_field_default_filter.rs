// A proxy `default_filter` cannot compare an encrypted-at-rest field with a
// value (#514).
//
// The comparison would run against ciphertext and never match;
// `is_null` / `is_not_null` remain available.
use djogi::prelude::*;

#[model(table = "enc_default_filter", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Account {
    pub label: String,
    pub token: Option<String>,
}

#[model(
    table = "enc_default_filter",
    pk = HeerId,
    no_default,
    proxy_for = Account,
    default_filter = |f| f.token.eq("x")
)]
#[derive(Debug, Clone)]
pub struct SecretAccount {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted proxy view",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
}

fn main() {}
