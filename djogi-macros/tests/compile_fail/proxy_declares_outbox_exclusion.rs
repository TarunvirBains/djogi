// Compile-fail fixture: `#[field(outbox = "...")]` on a proxy's field.
//
// A proxy never builds an outbox event — the table's storage owner decides
// what its events carry — so a payload exclusion declared on a proxy would
// never apply.

use djogi::prelude::*;

#[model(table = "proxy_outbox_orders", events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct Order {
    pub label: String,
    pub note: String,
}

#[model(table = "proxy_outbox_orders", proxy_for = Order)]
#[derive(Debug, Clone)]
pub struct OrderView {
    pub label: String,
    #[field(outbox = "ignore", rationale = "the owner publishes it")]
    pub note: String,
}

fn main() {}
