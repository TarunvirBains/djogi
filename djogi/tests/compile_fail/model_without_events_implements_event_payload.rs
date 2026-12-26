// A generated model that does not declare `#[model(events)]` has no outbox,
// and a hand-written `EventPayload` impl for it does not compile:
// `#[model(events)]` implements the trait for a keyed storage owner.

use djogi::DjogiError;
use djogi::__private::serde_json;
use djogi::outbox::EventPayload;
use djogi::prelude::*;

#[model(table = "quiet_notes", no_default)]
#[derive(Clone)]
pub struct QuietNote {
    pub body: String,
}

impl EventPayload for QuietNote {
    fn event_payload(&self) -> Result<serde_json::Value, DjogiError> {
        Ok(serde_json::Value::String(self.body.clone()))
    }
}

fn main() {}
