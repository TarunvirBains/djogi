// An `events` model with a field encrypted at rest needs no `Serialize` impl:
// its outbox payload serializes each published column on its own, so only
// those columns' types must implement `Serialize`. A column whose type does
// not is kept out of the payload with `outbox = "ignore"`.

use djogi::outbox::EventPayload;
use djogi::prelude::*;

#[model(table = "projected_events", no_default, events)]
#[derive(Clone)]
pub struct ProjectedEvents {
    pub label: String,
    #[field(outbox = "ignore", rationale = "an interval is not published")]
    pub every: Interval,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn requires_event_payload<T: EventPayload>() {}

fn main() {
    requires_event_payload::<ProjectedEvents>();
}
