// Djogi cannot look into a conversion, so its field needs a version.

use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;
use serde::{Deserialize, Serialize};

mod cents {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &i32, out: S) -> Result<S::Ok, S::Error> {
        out.serialize_i32(value * 100)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<i32, D::Error> {
        i32::deserialize(from).map(|value| value / 100)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, CacheSchema)]
pub struct Offer {
    #[serde(with = "cents")]
    pub price: i32,
}

#[model(table = "vehicles", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Vehicle {
    #[field(cache_json)]
    pub offer: Jsonb<Offer>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Vehicle>::builder().build();
    let _ = pool.export_entries_postcard();
}
