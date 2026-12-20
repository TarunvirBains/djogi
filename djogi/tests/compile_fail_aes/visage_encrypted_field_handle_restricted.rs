use djogi::prelude::*;
use djogi::presentation::builtins::Identity;

#[model(table = "vsq_encrypted_handle")]
#[derive(Debug, Clone)]
pub struct SecretNote {
    #[field(
        expose(admin),
        protected(
            sensitivity = "secret",
            rationale = "presented with Identity, still queried as ciphertext",
            codec = "aes256_gcm_v1",
            per_scope = { admin = { presentation_codec = Identity } }
        )
    )]
    pub body: Option<String>,
}

fn main() {
    // Null tests are the only operations, even under a queryable codec.
    let _ = SecretNoteAdmin::filter(|f| f.body().is_not_null());
    let _ = SecretNoteAdmin::filter(|f| f.body().eq(Some("plain".to_string())));
    let _ = SecretNoteAdmin::order_by(|f| f.body().asc());
}
