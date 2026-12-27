// A `Jsonb<T>` or `serde_json::Value` column has no cache form of its own. The
// model is refused where it is written out, once for each such column.

use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Specs {
    pub name: String,
}

#[model(table = "vehicles", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Vehicle {
    pub specs: Jsonb<Specs>,
    pub raw: Option<serde_json::Value>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Vehicle>::builder().build();
    let _ = pool.export_entries_postcard();
}
