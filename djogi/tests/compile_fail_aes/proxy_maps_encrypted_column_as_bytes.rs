// A proxy shares its parent's table. Mapping the parent's encrypted column
// as plain bytes would let the proxy read the stored ciphertext and write
// arbitrary bytes into the column, so the proxy's declaration must match
// the parent's at-rest codec exactly.

use djogi::prelude::*;

#[model(table = "proxy_parity_secrets")]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "proxy_parity_secrets", proxy_for = Secret)]
#[derive(Debug, Clone)]
pub struct SecretBytes {
    pub token: Vec<u8>,
}

fn main() {}
