// User field named after a Postgres keyword that is reserved except as a
// function or type name. `left` parses as a column name only when quoted
// or qualified: `INSERT INTO t (left)` and `SELECT left FROM t` are syntax
// errors. The macro-time validator rejects it at the field span instead of
// letting every generated statement fail at runtime.

use djogi::prelude::*;

#[model(table = "panes_funckw")]
#[derive(Debug, Clone)]
pub struct Pane {
    pub width: i64,
    pub left: i64,
}

fn main() {}
