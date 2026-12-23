// A proxy maps another model's table, so `proxy_for` must name that model,
// or an alias of it. Naming the proxy's own type is refused at the
// attribute, like `Self`, before any storage metadata refers back to the
// proxy.

use djogi::prelude::*;

#[model(table = "fleets", proxy_for = Fleet)]
#[derive(Debug, Clone)]
pub struct Fleet {
    pub label: String,
}

fn main() {}
