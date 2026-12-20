// Compile-fail fixture: `events` on a proxy model.
//
// The outbox belongs to the table, so the table's storage owner — the root
// `proxy_for` model — decides whether writes publish events. A proxy maps
// its own columns and cannot build the owner's event, so it cannot declare
// an event policy of its own.

use djogi::prelude::*;

#[model(table = "proxy_events_orders", events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct Order {
    pub label: String,
}

#[model(table = "proxy_events_orders", proxy_for = Order, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct OrderView {
    pub label: String,
}

fn main() {}
