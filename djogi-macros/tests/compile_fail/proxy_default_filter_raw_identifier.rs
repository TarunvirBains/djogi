// A proxy's `default_filter` is lowered to SQL text at expansion, and the
// encrypted-column operand check does not read that text, so the filter may
// name only fields declared without `r#`. A raw-identifier field is refused
// with a diagnostic on the accessor; `default_order` still accepts one,
// because an ordering stays a typed column the check classifies.

use djogi::prelude::*;

#[model(table = "proxy_raw_filter_items")]
#[derive(Debug, Clone)]
pub struct Item {
    pub r#type: String,
}

#[model(
    table = "proxy_raw_filter_items",
    proxy_for = Item,
    default_filter = |f| f.r#type.eq("x"),
    default_order = [(r#type, Asc)],
)]
#[derive(Debug, Clone)]
pub struct TypedItem {
    pub r#type: String,
}

fn main() {}
