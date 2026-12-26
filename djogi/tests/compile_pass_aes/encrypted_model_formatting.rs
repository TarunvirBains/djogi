// A model with fields encrypted at rest implements `Debug` without deriving
// it — `#[model]` generates a redacting impl — so every framework container
// that formats a model does too. `#[model(serialize)]` derives its
// `Serialize`, skipping every encrypted field (an explicit skip is kept
// as written), while serde container attributes such as `rename_all`,
// ordinary skipped fields and a `Deserialize` derive keep working.

use djogi::__private::serde::{Deserialize, Serialize};
use djogi::prelude::*;
use djogi::relation::{JoinedRow, PrefetchedRow};

#[model(table = "formatted_vaults", no_default, serialize)]
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormattedVault {
    pub display_label: String,
    #[serde(skip)]
    pub scratch: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[serde(skip)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable dirty-tracked encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<Tracked<String>>,
}

fn requires_debug<T: std::fmt::Debug>() {}
fn requires_serialize<T: Serialize>() {}

fn formatting(vault: &FormattedVault) -> String {
    requires_debug::<FormattedVault>();
    requires_debug::<ReturningPair<FormattedVault>>();
    requires_debug::<JoinedRow<FormattedVault>>();
    requires_debug::<PrefetchedRow<FormattedVault>>();
    requires_serialize::<FormattedVault>();
    format!("{vault:?} {vault:#?}")
}

fn main() {
    let _ = formatting;
}
