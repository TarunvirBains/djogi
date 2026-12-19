// A proxy that declares an at-rest codec on a column its parent stores as
// plaintext would write ciphertext the parent then reads as a plain value.

use djogi::prelude::*;

#[model(table = "proxy_parity_labels")]
#[derive(Debug, Clone)]
pub struct Label {
    pub text: String,
}

#[model(table = "proxy_parity_labels", proxy_for = Label)]
#[derive(Debug, Clone)]
pub struct SealedLabel {
    #[field(protected(
        sensitivity = "secret",
        rationale = "the parent stores this column as plaintext",
        codec = "aes256_gcm_v1"
    ))]
    pub text: String,
}

fn main() {}
