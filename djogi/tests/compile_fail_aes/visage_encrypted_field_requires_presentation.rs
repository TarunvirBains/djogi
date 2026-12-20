use djogi::prelude::*;

#[model(table = "vsq_encrypted_unpresented")]
#[derive(Debug, Clone)]
pub struct SecretNote {
    #[field(
        expose(public, admin),
        protected(
            sensitivity = "secret",
            rationale = "exposed without an explicit presentation codec",
            codec = "aes256_gcm_v1"
        )
    )]
    pub body: String,
}

fn main() {}
