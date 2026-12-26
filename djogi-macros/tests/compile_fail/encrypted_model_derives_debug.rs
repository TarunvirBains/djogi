// A model with a field encrypted at rest holds its plaintext in memory, so a
// derived `Debug` would print it. `#[model]` implements `Debug` for the model
// itself, printing encrypted fields as `<redacted>`, and rejects the derive —
// in any spelling, including one behind `cfg_attr`.

use djogi::prelude::*;

#[model(table = "debug_vaults", no_default)]
#[derive(Debug, Clone)]
pub struct DebugVault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

#[model(table = "debug_vault_copies", no_default)]
#[derive(Clone)]
#[cfg_attr(not(test), derive(std::fmt::Debug))]
pub struct DebugVaultCopy {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
