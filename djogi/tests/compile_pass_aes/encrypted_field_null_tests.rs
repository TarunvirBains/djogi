// What a restricted encrypted-column handle permits: SQL null tests on a
// nullable encrypted field through the root handle, the SQL-only handle and
// the filter builder, while every plain column of the same model keeps its
// full surface — including updates.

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

fn permitted() {
    let _ = Vault::objects().filter(|f| f.token().is_null());
    let _ = Vault::objects().exclude(|f| f.token().is_not_null());
    let _ = Vault::objects().filter(|f| f.token().is_not_null() & f.label().eq("a"));
    let _ = Vault::objects().filter(|_| VaultSqlFields::new().token().is_null());
    let _ = Vault::objects().filter_struct(VaultFilter::new().token(NullLookup::IsNotNull));
    let _ = Vault::objects().update(|f| f.label().set("renamed".to_string()));
    let _ = Vault::objects().order_by(|f| f.label().asc());
    let _: djogi::query::EncryptedOuterRef<Vault, String> = VaultOuterRef::secret();
}

fn main() {}
