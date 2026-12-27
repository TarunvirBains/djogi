// A column hidden from serde is not written to a cache backend unasked, and
// is not dropped either.

use djogi::prelude::*;
use serde::Deserialize;

#[model(table = "accounts", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    pub label: String,
    #[serde(skip)]
    pub token: String,
    #[serde(skip_serializing, default)]
    pub pin: i32,
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
