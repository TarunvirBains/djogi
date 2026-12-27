// `#[model]` cannot see that this impl keeps `pin` back.

use djogi::prelude::*;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

#[model(table = "accounts")]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    pub label: String,
    #[serde(default)]
    pub pin: i32,
}

impl Serialize for Account {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_struct("Account", 1)?;
        out.serialize_field("label", &self.label)?;
        out.end()
    }
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
