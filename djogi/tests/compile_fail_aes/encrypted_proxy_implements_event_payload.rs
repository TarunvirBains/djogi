// A proxy has no outbox payload of its own: `#[model(events)]` implements
// `EventPayload` for a storage owner with a primary key and `events`, so a
// hand-written impl on a generated proxy — here one that would hand the
// emitters the decrypted value of an encrypted column — does not compile.

use djogi::DjogiError;
use djogi::__private::serde_json;
use djogi::outbox::EventPayload;
use djogi::prelude::*;

#[model(table = "payload_vaults", no_default, events)]
#[derive(Clone)]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "payload_vaults", no_default, proxy_for = Vault)]
#[derive(Clone)]
pub struct VaultTokenView {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

impl EventPayload for VaultTokenView {
    fn event_payload(&self) -> Result<serde_json::Value, DjogiError> {
        Ok(serde_json::Value::String(self.token.clone()))
    }
}

fn main() {}
