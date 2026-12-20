// An encrypted column holds randomized ciphertext, so its restricted handle
// offers no value predicate: equality, membership, patterns, the explicit
// PostgreSQL predicate surface and the present-value view are all absent,
// on the root handle and on the SQL-only handle alike.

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

fn value_predicates() {
    let _ = Vault::objects().filter(|f| f.secret().eq("plain".to_string()));
    let _ = Vault::objects().filter(|f| f.token().in_(vec![Some("a".to_string())]));
    let _ = Vault::objects().filter(|f| f.token().some().eq("a".to_string()));
    let _ = Vault::objects().filter(|f| f.secret().explicit_pg_predicate().contains("a"));
    let _ = Vault::objects().filter(|_| VaultSqlFields::new().secret().icontains("a"));
}

fn main() {}
