// SQL with braces that only names a plain column compiles.
//
// A proxy's attribute SQL is checked against its parent's columns, and the
// check carries that SQL in its diagnostic. Braces in it — here in a comment —
// must not be read as format placeholders.
use djogi::prelude::*;

#[model(table = "proxy_sql_braces")]
#[derive(Debug, Clone)]
pub struct Parent {
    pub label: String,
    #[field(generated = "label /* see {docs} {} } */")]
    pub label_copy: String,
}

#[model(table = "proxy_sql_braces", proxy_for = Parent)]
#[derive(Debug, Clone)]
pub struct Child {
    pub label: String,
    #[field(generated = "label /* see {docs} {} } */")]
    pub label_copy: String,
}

fn main() {}
