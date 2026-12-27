// A redaction policy says that the value must not leave the model as stored.

use djogi::prelude::*;
use serde::Deserialize;

#[model(table = "accounts", serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct Account {
    pub label: String,
    #[field(protected(sensitivity = "pii", rationale = "contact", redaction = "mask"))]
    pub phone: String,
}

fn main() {
    let pool = djogi::cache::Punnu::<Account>::builder().build();
    let _ = pool.export_entries_postcard();
}
