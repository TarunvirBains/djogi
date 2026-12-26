// Schema attributes that carry SQL read columns too: a generated column or
// a type change would copy the ciphertext into a plain column, and an index
// or exclusion constraint would compare it. An expression that only names
// the encrypted column is refused in each of them.

use djogi::prelude::*;

#[model(
    table = "schema_reads_vaults",
    indexes(index(expr = "(token)")),
    exclusion(
        name = "schema_reads_vaults_excl",
        using = "gist",
        elements = ["(schema_reads_vaults.token) WITH ="]
    )
)]
#[derive(Clone)]
pub struct Vault {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(generated = "TOKEN")]
    pub copied: Vec<u8>,
    #[field(type_change_using = "token::text")]
    pub converted: String,
}

fn main() {}
