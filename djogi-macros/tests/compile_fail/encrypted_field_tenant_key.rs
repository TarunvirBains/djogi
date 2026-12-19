// An encrypted-at-rest field cannot be the model's `tenant_key` (#514).
//
// The row-level security policy compares the stored value with the
// session's tenant id, so no row would ever match.
use djogi::prelude::*;

#[model(
    table = "enc_tenant_key",
    pk = HeerId,
    no_default,
    tenant_key = "org_id"
)]
#[derive(Debug, Clone)]
pub struct Secret {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub org_id: String,
}

fn main() {}
