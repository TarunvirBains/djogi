// The condition of a `cfg_attr` does not matter, and `true` is one.

use djogi::prelude::*;
use serde::Deserialize;

#[model(table = "accounts", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    pub label: String,
    #[cfg_attr(true, serde(skip))]
    pub token: String,
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
