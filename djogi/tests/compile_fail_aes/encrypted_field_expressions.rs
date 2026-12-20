// An encrypted column cannot enter the expression IR: not from the root
// handle, not from the SQL-only handle, and not as a correlated outer
// reference.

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

fn expressions() {
    let _ = Vault::objects().filter_expr(|f| f.secret().as_expr().eq(f.label().as_expr()));
    let _ = VaultSqlFields::new().secret().as_expr();
    let _ = VaultOuterRef::secret().as_expr();
}

fn main() {}
