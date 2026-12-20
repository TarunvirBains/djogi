// A query cannot write an encrypted column: a literal would bypass the
// codec, and copying the column would move ciphertext bound to another
// identity. The restricted handle has no setters — including the nullable
// `set_optional` — and it cannot stand in for an ordinary handle as the
// source of a plain column's copy.

use djogi::prelude::*;

#[model(table = "restricted_vaults", no_default)]
#[derive(Debug, Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted secret",
        codec = "aes256_gcm_v1"
    ))]
    pub secret: String,
}

fn assignments() {
    let _ = Vault::objects().update(|f| f.secret().set("plain".to_string()));
    let _ = Vault::objects().update(|f| f.token().set_expr(f.label().as_expr()));
    let _ = Vault::objects().update(|f| f.token().set_optional(Some("plain".to_string())));
    let _ = Vault::objects().update(|f| f.token().set_optional(None));
    let _ = Vault::objects().update(|f| f.label().set_field(f.secret()));
}

fn main() {}
