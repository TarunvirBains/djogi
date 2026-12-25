// Attribute SQL on a model that stores a field encrypted at rest: naming a
// plain column, and expressions that compute from the encrypted column
// without returning it, stay available on the model and on its proxies.

use djogi::prelude::*;

#[model(table = "attribute_sql_vaults", indexes(index(expr = "lower(label)")))]
#[derive(Clone)]
#[derived(name = title, ty = "String", scopes = [public], sql = "Attribute_Sql_Vaults.LABEL", rust = "model.label.clone()")]
#[derived(name = quoted_title, ty = "String", scopes = [public], sql = "(\"label\")::text", rust = "model.label.clone()")]
#[derived(name = has_token, ty = "bool", scopes = [public], sql = "token IS NOT NULL", rust = "model.token.is_some()")]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Option<String>,
    #[field(generated = "label")]
    pub label_copy: String,

    #[computed(sql = "label")]
    pub alias: String,
    // A quoted name keeps its case, so this names no column of the table.
    #[computed(sql = "\"TOKEN\"")]
    pub unrelated: String,
}

#[model(table = "attribute_sql_vaults", proxy_for = Vault)]
#[derive(Debug, Clone)]
#[derived(name = title, ty = "String", scopes = [public], sql = "label", rust = "model.label.clone()")]
pub struct Labels {
    pub label: String,
    #[computed(sql = "octet_length(token)")]
    pub token_size: i32,
}

fn main() {
    let _ = Vault::computed().alias();
    let _ = Labels::computed().token_size();
}
