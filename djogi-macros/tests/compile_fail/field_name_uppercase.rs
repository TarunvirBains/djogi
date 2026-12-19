// User field whose name contains an uppercase letter. Migrations create the
// column quoted (`"displayName"`), while generated queries name it unquoted,
// which Postgres folds to `displayname` — a different column. The
// macro-time validator rejects the name at the field span.

use djogi::prelude::*;

#[model(table = "profiles_upper")]
#[derive(Debug, Clone)]
pub struct Profile {
    #[allow(non_snake_case)]
    pub displayName: String,
}

fn main() {}
