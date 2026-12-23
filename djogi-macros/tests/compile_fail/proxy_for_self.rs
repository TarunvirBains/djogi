// A proxy maps another model's table, so `proxy_for` must name that
// model, or an alias of it. `Self` names the proxy itself and is refused at
// the attribute, before any storage metadata refers back to the proxy.

use djogi::prelude::*;

#[model(table = "proxy_self_items", proxy_for = Self)]
#[derive(Debug, Clone)]
pub struct SelfProxy {
    pub label: String,
}

fn main() {}
