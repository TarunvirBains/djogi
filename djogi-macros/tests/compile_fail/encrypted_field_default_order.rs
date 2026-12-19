// An encrypted-at-rest field cannot be a proxy `default_order` key (#514).
//
// Ordering by randomized ciphertext is meaningless.
use djogi::prelude::*;

#[model(table = "enc_default_order", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct Account {
    pub label: String,
    pub token: Option<String>,
}

#[model(
    table = "enc_default_order",
    pk = HeerId,
    no_default,
    proxy_for = Account,
    default_order = [(token, Asc)]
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
