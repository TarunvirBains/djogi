// Attribute values are emitted into SQL unquoted, so Postgres folds them to
// lowercase: `tenant_key = "TOKEN"` names the encrypted column `token`. The
// encrypted-role check resolves the reference the same way instead of
// letting the different spelling slip past it.

use djogi::prelude::*;

#[model(table = "enc_case_variant", tenant_key = "TOKEN")]
#[derive(Debug, Clone)]
pub struct CaseVariant {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted tenant",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
