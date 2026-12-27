// An attribute that cannot be read might hide a column.

use djogi::prelude::*;
use serde::Deserialize;

#[model(table = "accounts", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    #[cfg_attr(false, serde(skip = = 1))]
    pub label: String,
}

fn main() {}
