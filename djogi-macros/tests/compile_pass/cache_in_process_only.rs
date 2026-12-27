// A model that is never written out needs no opt-in, and no serde impls.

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
    #[serde(skip)]
    pub token: String,
}

#[model(table = "parts")]
#[derive(Clone, Debug)]
pub struct Part {
    pub raw: serde_json::Value,
}

fn main() {
    let _ = djogi::cache::Punnu::<Vehicle>::builder().build().get(&Vehicle::default().id);
    let _ = djogi::cache::Punnu::<Part>::builder().build().get(&Part::default().id);
}
