// `#[model(table = "...")]` with an uppercase letter. Migrations create the
// table quoted (`"Accounts"`), while generated queries name it unquoted,
// which Postgres folds to `accounts` — a different table. The macro rejects
// the name at the string literal.

use djogi::prelude::*;

#[model(table = "Accounts")]
#[derive(Debug, Clone)]
pub struct Account {
    pub balance: i64,
}

fn main() {}
