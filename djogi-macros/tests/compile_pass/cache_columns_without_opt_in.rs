// These models reach a snapshot without any cache attribute: every column has
// a cache form, and serde attributes that shape JSON do not affect it.

use djogi::prelude::*;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(DjogiEnum, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[djogi_enum(name = "wire_level")]
pub enum Level {
    #[default]
    Low,
    High,
}

#[model(table = "riders", serialize)]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rider {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(rename = "points", default)]
    pub score: i32,
    #[serde(skip_deserializing)]
    pub balance: Decimal,
    pub prices: Vec<Decimal>,
    pub level: Level,
    pub period: Option<Range<DateTime>>,
    pub mentor: Option<ForeignKey<Rider>>,
}

// Names that generated code might use for its own generic parameters.
#[derive(DjogiEnum, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[djogi_enum(name = "single_letter")]
pub enum S {
    #[default]
    One,
}

primary_key! {
    pub struct D(i64);
    sql_type = "BIGINT";
    default_sql = "d_next()";
}

#[model(table = "single_letters", pk = D, serialize)]
#[derive(Clone, Debug, Deserialize)]
pub struct A {
    pub kind: S,
    pub other: Option<ForeignKey<A>>,
}

fn main() {
    let pool = djogi::cache::Punnu::<Rider>::builder().build();
    let _ = pool.export_entries_postcard();
    let pool = djogi::cache::Punnu::<A>::builder().build();
    let _ = pool.export_entries_postcard();
}
