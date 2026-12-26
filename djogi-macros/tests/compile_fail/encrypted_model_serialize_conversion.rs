// `#[model(serialize)]` derives `Serialize` with the encrypted fields
// skipped. A container `into` conversion would serialize a converted value
// those skips do not shape, `remote` would derive another type's impl, and
// `crate` would redirect the derive away from the serde Djogi names — so
// each is refused next to the flag.

use djogi::prelude::*;

#[model(table = "converted_vaults", no_default, serialize)]
#[derive(Clone)]
#[serde(into = "VaultDto", crate = "serde")]
pub struct ConvertedVault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
