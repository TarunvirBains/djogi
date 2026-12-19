// A proxy can only map columns of the table it shares; a column its parent
// does not declare has no at-rest classification to inherit.

use djogi::prelude::*;

#[model(table = "proxy_parity_accounts")]
#[derive(Debug, Clone)]
pub struct Account {
    pub name: String,
}

#[model(table = "proxy_parity_accounts", proxy_for = Account)]
#[derive(Debug, Clone)]
pub struct AccountView {
    pub name: String,
    pub nickname: String,
}

fn main() {}
