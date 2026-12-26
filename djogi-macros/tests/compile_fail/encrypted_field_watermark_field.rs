// An encrypted-at-rest field cannot be the model's `watermark_field` (#514).
//
// Delta sync orders and compares watermark values.
use djogi::prelude::*;

#[model(
    table = "enc_watermark_field",
    pk = HeerId,
    no_default,
    watermark_field = "seen_at"
)]
#[derive(Debug, Clone)]
pub struct Secret {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub seen_at: String,
}

fn main() {}
