// `cache_hidden` answers a serde attribute; without one it is a mistake.

use djogi::prelude::*;

#[model(table = "accounts")]
pub struct Account {
    #[field(cache_hidden)]
    pub label: String,
}

fn main() {}
