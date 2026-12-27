// `serde(into)` may leave out a column, and no field says which.

use djogi::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub struct Public {
    pub label: String,
}

impl From<Account> for Public {
    fn from(account: Account) -> Self {
        Self {
            label: account.label,
        }
    }
}

#[model(table = "accounts")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(into = "Public")]
pub struct Account {
    pub label: String,
    pub pin: i32,
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
