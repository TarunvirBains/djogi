// The columns that need an opt-in, with it, in every wrapper a column can have.

use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// Stands for a type of another crate.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Foreign(u8);

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Part {
    #[default]
    Empty,
    Many(Vec<Part>),
    Sized {
        width: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        height: Option<i32>,
    },
}

// One wrapper gives it a schema for all fields that use it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Wrapped(Foreign);

impl CacheSchema for Wrapped {
    const SCHEMA: u64 = djogi::cache::schema("other_crate::Foreign 1", &[]);
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub struct Specs {
    pub name: String,
    pub parts: std::collections::BTreeMap<String, Part>,
    #[serde(flatten)]
    pub rest: std::collections::HashMap<String, Value>,
    #[cache_schema(version = "1")]
    pub foreign: Option<Foreign>,
    pub wrapped: Vec<Wrapped>,
    #[serde(skip)]
    pub unstored: Foreign,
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
