// A `#[computed]` field whose `sql` only names a column encrypted at rest
// would hand a query the ciphertext as a plain expression, past the operand
// checks that refuse the column's own field handle.

use djogi::prelude::*;

#[model(table = "computed_reads_vaults")]
#[derive(Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,

    #[computed(sql = "token")]
    pub bare: Vec<u8>,
    #[computed(sql = "Token")]
    pub folded: Vec<u8>,
    #[computed(sql = "\"token\"")]
    pub quoted: Vec<u8>,
    #[computed(sql = "(computed_reads_vaults.token)::text")]
    pub cast: String,
}

fn main() {}
