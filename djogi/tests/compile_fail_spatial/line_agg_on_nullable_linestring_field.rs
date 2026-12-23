//! `line_agg()` exists only on non-nullable `LineString` fields. An
//! `Option<LineString>` field has no `line_agg()`, so SQL NULL values cannot
//! reach the aggregate through the typed surface.

use djogi::geo::LineString;
use djogi::prelude::*;

#[model(table = "line_agg_nullable_path", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct OptionalTrack {
    pub route_id: i64,
    pub path: Option<LineString>,
}

fn main() {
    let _ = OptionalTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg());
}
