// The type of a `#[field(cache_json)]` document must say how it is stored, or a
// change of it would be read as other values. That holds at every depth.

use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Engine {
    pub cylinders: i32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub struct Specs {
    pub engine: Option<Engine>,
}

#[model(table = "vehicles", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Vehicle {
    #[field(cache_json)]
    pub specs: Jsonb<Specs>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Vehicle>::builder().build();
    let _ = pool.export_entries_postcard();
}
