// A proxy reads every column of its storage owner's table, including ones it
// does not declare. SQL that only names such a column is checked against the
// owner's columns — here through a second proxy in the chain — so leaving
// the field out of the proxy does not reveal its ciphertext.

use djogi::prelude::*;

#[model(table = "proxy_reads_vaults")]
#[derive(Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "proxy_reads_vaults", proxy_for = Vault)]
#[derive(Debug, Clone)]
pub struct Labels {
    pub label: String,
}

#[model(table = "proxy_reads_vaults", proxy_for = Labels)]
#[derive(Debug, Clone)]
#[derived(name = leaked, ty = "Vec<u8>", scopes = [public], sql = "TOKEN", rust = "Vec::new()")]
pub struct ChainedLabels {
    pub label: String,
    #[computed(sql = "\"token\"")]
    pub raw_token: Vec<u8>,
}

fn main() {}
