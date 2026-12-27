// The columns that need an opt-in, with it, in every wrapper a column can have.

use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Specs {
    pub name: String,
}

#[model(table = "vehicles", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Vehicle {
    #[field(cache_json)]
    pub specs: Jsonb<Specs>,
    #[field(cache_json)]
    pub raw: Option<Value>,
    #[field(cache_json)]
    pub tracked: Tracked<Value>,
    #[field(cache_json)]
    pub tracked_option: Tracked<Option<Value>>,
    #[field(cache_json)]
    pub option_tracked: Option<Tracked<Value>>,
    #[serde(skip)]
    #[field(cache_hidden)]
    pub token: String,
    #[field(cache_hidden, protected(sensitivity = "pii", rationale = "contact", redaction = "mask"))]
    pub phone: String,
    #[serde(skip)]
    #[field(cache_hidden, cache_json)]
    pub audit: Option<Value>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Vehicle>::builder().build();
    let _ = pool.export_entries_postcard();
}
