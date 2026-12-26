// A proxy inherits its parent's storage identity, so it must read and write
// the parent's table.

use djogi::prelude::*;

#[model(table = "proxy_parity_vaults")]
#[derive(Debug, Clone)]
pub struct Vault {
    pub label: String,
}

#[model(table = "proxy_parity_other_vaults", proxy_for = Vault)]
#[derive(Debug, Clone)]
pub struct VaultView {
    pub label: String,
}

fn main() {}
