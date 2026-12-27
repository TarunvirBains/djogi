// The version belongs on a field of the document, not on the model's column.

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
    #[field(cache_json)]
    #[cache_schema(version = "1")]
    pub specs: Jsonb<Specs>,
}

fn main() {}
