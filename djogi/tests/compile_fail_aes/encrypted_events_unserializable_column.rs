// The outbox payload of an `events` model with a field encrypted at rest is
// projected column by column, so every published column's type must
// implement `Serialize`; one that does not is reported at its declaration.
// (`PasswordHash` has no `Serialize` impl.)

use djogi::auth::PasswordHash;
use djogi::prelude::*;

#[model(table = "unserializable_events", no_default, events)]
#[derive(Clone)]
pub struct UnserializableEvents {
    pub label: String,
    pub login: PasswordHash,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
