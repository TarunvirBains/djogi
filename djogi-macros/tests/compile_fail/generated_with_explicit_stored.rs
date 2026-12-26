// `stored = ...` is not accepted alongside
// `generated = "<expr>"` in V1 syntax.
//
// Djogi emits only STORED generated columns, so the macro hard-codes
// `stored: true` at lowering time and rejects the explicit knob with a
// dedicated diagnostic. The slot exists on the descriptor type for
// VIRTUAL columns (PostgreSQL 18 and later) but is intentionally
// inaccessible from the attribute syntax today — one less surface to
// maintain.
use djogi::prelude::*;

#[model(table = "users", no_default)]
#[derive(Debug, Clone)]
pub struct User {
    pub email: String,
    #[field(generated = "LOWER(email)", stored = true)]
    pub email_lower: String,
}

fn main() {}
