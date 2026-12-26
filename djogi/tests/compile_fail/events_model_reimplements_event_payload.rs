// `#[model(events)]` implements `EventPayload` for a keyed storage owner; a
// second, hand-written impl that would replace the generated payload
// conflicts with it.

use djogi::DjogiError;
use djogi::__private::serde_json;
use djogi::outbox::EventPayload;
use djogi::prelude::*;

#[model(table = "published_notes", no_default, events)]
#[derive(Clone, djogi::__private::serde::Serialize)]
#[serde(crate = "djogi::__private::serde")]
pub struct PublishedNote {
    pub body: String,
}

impl EventPayload for PublishedNote {
    fn event_payload(&self) -> Result<serde_json::Value, DjogiError> {
        Ok(serde_json::Value::String(self.body.clone()))
    }
}

fn main() {}
