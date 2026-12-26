//! A field with a redaction policy cannot be exposed in a scope that names no
//! presentation codec, whatever the policy.
use djogi::prelude::*;

#[model(table = "redacted_mask")]
#[derive(Debug, Clone)]
pub struct Masked {
    // `public` is presented; `admin` is not.
    #[field(
        expose(public, admin),
        protected(
            sensitivity = "pii",
            rationale = "contact address",
            redaction = "mask",
            per_scope = {
                public = { presentation_codec = djogi::presentation::builtins::MaskString }
            }
        )
    )]
    pub email: String,
}

#[model(table = "redacted_drop")]
#[derive(Debug, Clone)]
pub struct Dropped {
    #[field(
        expose(export),
        protected(sensitivity = "secret", rationale = "support notes", redaction = "drop")
    )]
    pub notes: String,
}

#[model(table = "redacted_hash", visage_scopes(partner = Partner))]
#[derive(Debug, Clone)]
pub struct Hashed {
    #[field(
        expose(partner),
        protected(sensitivity = "internal", rationale = "account number", redaction = "hash_id")
    )]
    pub account: HeerId,
}

fn main() {}
