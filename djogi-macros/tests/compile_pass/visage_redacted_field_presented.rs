//! A field with a redaction policy can be exposed through a presentation codec,
//! or left out of every visage.
use djogi::prelude::*;
use djogi::presentation::builtins::{Identity, MaskOptionString, MaskString};
use djogi::presentation::{PresentationCodec, PresentationCodecInfo, Queryability, Reversibility};

/// An application's own codec for an identifier.
pub struct HideId;

impl PresentationCodecInfo<HeerId> for HideId {
    type Output = String;
    const REVERSIBILITY: Reversibility = Reversibility::OneWay;
    const QUERYABILITY: Queryability = Queryability::Disabled;
}

impl PresentationCodec<HeerId> for HideId {
    fn present(_: &HeerId) -> String {
        "hidden".to_owned()
    }
}

#[model(table = "redacted_presented")]
#[derive(Debug, Clone)]
pub struct Contact {
    #[field(
        expose(public, admin),
        protected(
            sensitivity = "pii",
            rationale = "contact address",
            redaction = "mask",
            per_scope = {
                public = { presentation_codec = MaskString };
                admin = { presentation_codec = Identity }
            }
        )
    )]
    pub email: String,

    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "contact number",
            redaction = "mask",
            per_scope = { public = { presentation_codec = MaskOptionString } }
        )
    )]
    pub phone: Option<String>,

    #[field(
        expose(public),
        protected(
            sensitivity = "internal",
            rationale = "account number",
            redaction = "hash_id",
            per_scope = { public = { presentation_codec = HideId } }
        )
    )]
    pub account: HeerId,

    #[field(protected(sensitivity = "secret", rationale = "support notes", redaction = "drop"))]
    pub notes: String,
}

#[model(table = "redacted_proxied_owner")]
#[derive(Debug, Clone)]
pub struct Owner {
    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "contact address",
            redaction = "mask",
            per_scope = { public = { presentation_codec = MaskString } }
        )
    )]
    pub email: String,
}

/// A proxy repeats its parent's policy.
#[model(table = "redacted_proxied_owner", proxy_for = Owner)]
#[derive(Debug, Clone)]
pub struct ActiveOwner {
    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "contact address",
            redaction = "mask",
            per_scope = { public = { presentation_codec = MaskString } }
        )
    )]
    pub email: String,
}

fn main() {
    let _public = |contact: &Contact| -> ContactPublic { ContactPublic::from(contact) };
    let _admin = |contact: &Contact| -> ContactAdmin { ContactAdmin::from(contact) };
}
