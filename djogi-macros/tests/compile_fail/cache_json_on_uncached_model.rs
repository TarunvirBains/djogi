// A model without a primary key is never cached, so a cache option on it is a
// mistake.

use djogi::prelude::*;

#[model(table = "readings", pk = None)]
pub struct Reading {
    #[field(cache_json)]
    pub raw: serde_json::Value,
}

fn main() {}
