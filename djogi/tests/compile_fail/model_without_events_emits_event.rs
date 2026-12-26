// The outbox emitters take `T: EventPayload`, so emitting an event for a
// generated model that does not declare `#[model(events)]` does not compile.

use djogi::outbox::{OutboxAction, emit_event};
use djogi::prelude::*;

#[model(table = "quiet_notes", no_default)]
#[derive(Clone)]
pub struct QuietNote {
    pub body: String,
}

fn main() {
    let _ = |mut ctx: djogi::DjogiContext, note: QuietNote| async move {
        let _ = emit_event(&mut ctx, &note, OutboxAction::Create).await;
    };
}
