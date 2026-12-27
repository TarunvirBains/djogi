// A `serialize_with` function may mask the value, whatever reads it back.

use djogi::prelude::*;
use serde::{Deserialize, Deserializer, Serializer};

#[model(table = "accounts", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    pub label: String,
    #[serde(serialize_with = "last_digits", deserialize_with = "any_text")]
    pub card: String,
}

fn last_digits<S: Serializer>(card: &str, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(&card[card.len() - 4..])
}

fn any_text<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    String::deserialize(input)
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
