// Live-Postgres integration tests for the typed PostGIS aggregates:
// `convex_hull`, `line_agg`, `polygon_agg`, and a check that every spatial
// aggregate sends SQL the server accepts, except that `extent_3d()` can fail
// when the server casts its result to geography (#584).
//
// # Scope
//
// Each test is annotated `#[djogi_test(extensions = ["postgis"])]` so the
// per-test database is auto-provisioned with PostGIS 3.x. The scenarios
// cover:
//
// 1. **`convex_hull_aggregate_over_herd_points_yields_polygon`** — group a
//    set of geographic points by herd id and fold each group into a convex
//    hull via `FieldRef::convex_hull()`. Verifies the SQL composes through
//    `GroupedQuerySet::annotate(...)` end-to-end and the decoded result is a
//    `Polygon` with a closed ring.
// 2. **`line_agg_*`** — `line_agg()` emits `ST_Collect`: the grouped and
//    scalar forms, `.distinct()`, `.filter(...)`, `.order_by(...)` and their
//    accepted combination, the ungrouped (window) form, the rustdoc example,
//    the SQL NULL cases and the queryset-filter alternative, and the modifier
//    combinations PostgreSQL rejects.
// 3. **`every_spatial_aggregate_calls_a_function_postgis_declares`** — every
//    spatial aggregate method sends SQL that the server accepts. The one
//    exception is `extent_3d()`, whose result the server can refuse to cast
//    to geography (#584).
// 4. **`polygon_agg_collects_each_zones_parcels_into_one_multipolygon`** —
//    `polygon_agg()` emits the same `ST_Collect` aggregate and returns one
//    `MultiPolygon` per group.
//
// # Why a live test
//
// The unit tests in `expr/spatial.rs` and `query/field.rs` pin the SQL token
// stream emitted for each variant. Only a server shows whether PostGIS
// declares the function that SQL calls, which geometry type it returns, and
// which modifier combinations PostgreSQL accepts. These tests use the
// ordinary typed query surface; the scalar `area_of` probes live in
// `tests/internal/spatial_scalar_live.rs` because Djogi does not expose an
// ordinary scalar-expression terminal for literal spatial values.
//
// # Schema
//
// `#[djogi_test(sync_models = [...])]` provisions each test's tables:
// `tracked_points` `(id, herd_id, location)` mirrors the elephant-tracker
// per-elephant location model, `route_tracks` `(id, route_id, leg, path)`
// holds one LineString per route leg, `zone_parcels`
// `(id, zone_id, boundary)` one Polygon per parcel, and `zone_coverages`
// `(id, zone_id, area)` one MultiPolygon per zone.

use djogi::geo::{GeoPoint, LineString, MultiLineString, MultiPolygon, Polygon};
use djogi::prelude::*;

// ---------------------------------------------------------------------------
// Test models
// ---------------------------------------------------------------------------

/// Point with group id — mirrors the `(id, herd_id, location)` triple from the
/// elephant-tracker mating-pairs demo, simplified to the shape these
/// spatial-aggregate tests actually exercise.
#[model(table = "tracked_points", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct TrackedPoint {
    pub herd_id: i64,
    pub location: GeoPoint,
}

/// One leg of a route; `line_agg()` collects a route's legs into one
/// `MultiLineString`.
#[model(table = "route_tracks", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct RouteTrack {
    pub route_id: i64,
    pub leg: i64,
    pub path: LineString,
}

/// One parcel of a zone; `polygon_agg()` collects a zone's parcels into one
/// `MultiPolygon`.
#[model(table = "zone_parcels", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct ZoneParcel {
    pub zone_id: i64,
    pub boundary: Polygon,
}

/// A zone's coverage as one `MultiPolygon`, for the aggregates that take
/// `MultiPolygon` fields.
#[model(table = "zone_coverages", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct ZoneCoverage {
    pub zone_id: i64,
    pub area: MultiPolygon,
}

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

fn tracked_point(herd_id: i64, lat: f64, lon: f64) -> TrackedPoint {
    TrackedPoint {
        id: djogi::HeerId::from_i64(0).expect("HeerId sentinel"),
        created_at: djogi::DateTime::UNIX_EPOCH,
        updated_at: djogi::DateTime::UNIX_EPOCH,
        herd_id,
        location: GeoPoint::new(lat, lon).expect("valid coord"),
    }
}

/// A LineString through the given `(lat, lon)` vertices.
fn line(vertices: &[(f64, f64)]) -> LineString {
    let points: Vec<GeoPoint> = vertices
        .iter()
        .map(|&(lat, lon)| GeoPoint::new(lat, lon).expect("valid coord"))
        .collect();
    LineString::new(&points).expect("a LineString needs at least two points")
}

/// A closed square whose south-west corner is `(lat, lon)`.
fn square(lat: f64, lon: f64, side: f64) -> Polygon {
    let corner = |dlat: f64, dlon: f64| GeoPoint::new(lat + dlat, lon + dlon).expect("valid coord");
    Polygon::with_ring(vec![
        corner(0.0, 0.0),
        corner(0.0, side),
        corner(side, side),
        corner(side, 0.0),
        corner(0.0, 0.0),
    ])
    .expect("closed five-point ring")
}

async fn create_track(ctx: &mut djogi::DjogiContext, route_id: i64, leg: i64, path: LineString) {
    RouteTrack::create(
        ctx,
        RouteTrack {
            id: djogi::HeerId::from_i64(0).expect("HeerId sentinel"),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            route_id,
            leg,
            path,
        },
    )
    .await
    .expect("create route track");
}

async fn create_parcel(ctx: &mut djogi::DjogiContext, zone_id: i64, boundary: Polygon) {
    ZoneParcel::create(
        ctx,
        ZoneParcel {
            id: djogi::HeerId::from_i64(0).expect("HeerId sentinel"),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            zone_id,
            boundary,
        },
    )
    .await
    .expect("create zone parcel");
}

/// The members of `multi` sorted by their first vertex, so an assertion does
/// not depend on the order in which PostGIS collected them.
fn lines_by_first_vertex(multi: &MultiLineString) -> Vec<LineString> {
    let mut lines = multi.lines().to_vec();
    lines.sort_by(|a, b| {
        let (first_a, first_b) = (a.points()[0], b.points()[0]);
        first_a
            .lat
            .total_cmp(&first_b.lat)
            .then(first_a.lon.total_cmp(&first_b.lon))
    });
    lines
}

/// Whether `err` or an error in its `source()` chain is the
/// `postgres_types::WasNull` that a non-`Option` decode of SQL NULL reports.
fn error_chain_has_was_null(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(err);
    while let Some(current) = next {
        if current.is::<postgres_types::WasNull>() {
            return true;
        }
        next = current.source();
    }
    false
}

/// Asserts that the terminal failed only while decoding SQL NULL: the
/// statement ran (no SQLSTATE) and the cause is `postgres_types::WasNull`.
fn assert_null_decode_failure<T: std::fmt::Debug>(result: Result<T, DjogiError>) {
    match result {
        Err(DjogiError::Db(db)) => {
            assert!(
                db.code().is_none(),
                "expected a decode failure after the statement ran; got SQLSTATE {:?}: {}",
                db.code(),
                db.message()
            );
            assert!(
                error_chain_has_was_null(&db),
                "expected postgres_types::WasNull in the error chain; got {db:?}"
            );
        }
        other => panic!("expected DjogiError::Db for a NULL aggregate, got {other:?}"),
    }
}

/// Asserts that PostgreSQL rejected the statement with `sqlstate`.
fn assert_rejected_with<T: std::fmt::Debug>(result: Result<T, DjogiError>, sqlstate: &str) {
    match result {
        Err(DjogiError::Db(db)) => assert_eq!(
            db.code().map(|state| state.code()),
            Some(sqlstate),
            "expected SQLSTATE {sqlstate}; got: {}",
            db.message()
        ),
        other => {
            panic!("expected PostgreSQL to reject the statement with {sqlstate}, got {other:?}")
        }
    }
}

/// Whether `err` or an error in its `source()` chain is the
/// `djogi::geo::GeoError` that the geography decoders report for a value
/// whose geometry type differs from the declared output type.
fn error_chain_has_geo_decode_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(err);
    while let Some(current) = next {
        if current.is::<djogi::geo::GeoError>() {
            return true;
        }
        next = current.source();
    }
    false
}

/// Asserts that PostgreSQL accepted and ran the statement. The result must be
/// `Ok`, or a failure with no SQLSTATE whose cause is a geography decode
/// error: the server returned a value and only the client-side decode of
/// its geometry type failed. Every other error fails the test, including
/// an error with no SQLSTATE that has a different cause (a lost connection,
/// a parameter that could not be encoded, a NULL decode).
fn assert_server_ran<T: std::fmt::Debug>(label: &str, result: Result<T, DjogiError>) {
    match result {
        Ok(_) => {}
        Err(DjogiError::Db(db)) if db.code().is_none() && error_chain_has_geo_decode_error(&db) => {
        }
        Err(other) => panic!(
            "{label}: expected PostgreSQL to run the statement (Ok, or a geography decode error); got {other:?}"
        ),
    }
}

/// Asserts that the statement ran and its result decoded: for aggregates
/// whose PostGIS result type is known to match the declared output type.
fn assert_ran_and_decoded<T: std::fmt::Debug>(label: &str, result: Result<T, DjogiError>) {
    if let Err(err) = result {
        panic!("{label}: expected the statement to run and its result to decode; got {err:?}");
    }
}

/// Like [`assert_server_ran`], and also accepts PostgreSQL rejecting the
/// geography cast of a PolyhedralSurface (SQLSTATE 22023). For
/// two-dimensional input, the box `ST_3DExtent` returns can have a z extent
/// that is not flat, and PostGIS converts such a box to a PolyhedralSurface,
/// which a geography value cannot hold; when the z extent is flat it
/// converts to a POLYGON Z, which `Polygon` does not decode. Either way the
/// function and its argument types were accepted and only the result type
/// is wrong, so the outcome is not an undeclared function. Used for
/// `extent_3d()` only (#584).
fn assert_server_ran_or_box_cast_rejected<T: std::fmt::Debug>(
    label: &str,
    result: Result<T, DjogiError>,
) {
    match result {
        Err(DjogiError::Db(db))
            if db.code().map(|state| state.code()) == Some("22023")
                && db.message().contains("PolyhedralSurface") => {}
        other => assert_server_ran(label, other),
    }
}

// ---------------------------------------------------------------------------
// Scenario 1 — convex_hull aggregate per group
// ---------------------------------------------------------------------------

/// Folding a set of points per `herd_id` via `convex_hull()` must yield a
/// `Polygon` (one row per group) whose area is positive — the points span
/// enough geographic spread that the hull is non-degenerate.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [TrackedPoint])]
async fn convex_hull_aggregate_over_herd_points_yields_polygon(mut ctx: djogi::DjogiContext) {
    // Herd A — 4 points spread around (0, 0).
    for (lat, lon) in &[(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
        TrackedPoint::create(&mut ctx, tracked_point(1, *lat, *lon))
            .await
            .expect("create herd-A point");
    }
    // Herd B — 4 points spread around (10, 10).
    for (lat, lon) in &[(10.0, 10.0), (10.0, 11.0), (11.0, 10.0), (11.0, 11.0)] {
        TrackedPoint::create(&mut ctx, tracked_point(2, *lat, *lon))
            .await
            .expect("create herd-B point");
    }

    // Group by herd_id, fold each group's location set into a convex hull.
    // The terminal returns `Vec<(group_key, Polygon)>` — one row per herd.
    let hulls: Vec<(i64, Polygon)> = TrackedPoint::objects()
        .group_by(|f| f.herd_id())
        .annotate(|f| f.location().convex_hull())
        .fetch_all(&mut ctx)
        .await
        .expect("convex_hull aggregate must execute");

    assert_eq!(hulls.len(), 2, "expected one hull per herd; got: {hulls:?}");

    // Sort by herd_id for deterministic assertions.
    let mut hulls = hulls;
    hulls.sort_by_key(|(herd, _)| *herd);

    // Each herd's hull must decode as a non-degenerate polygon with a closed
    // outer ring. The server-side convex_hull aggregate and typed Polygon
    // decoder have already round-tripped by this point.
    for (herd_id, hull) in &hulls {
        let outer = hull.outer();
        assert!(
            outer.len() >= 4 && outer.first() == outer.last(),
            "herd {herd_id} hull must be a closed polygon; got {hull:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 2 — line_agg
// ---------------------------------------------------------------------------

/// `line_agg()` runs on a stock PostGIS server and returns one
/// `MultiLineString` per group with one member per row, including a group
/// that has a single row.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_collects_each_routes_tracks_into_one_multilinestring(
    mut ctx: djogi::DjogiContext,
) {
    let a = line(&[(0.0, 0.0), (1.0, 1.0)]);
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    let c = line(&[(10.0, 10.0), (11.0, 11.0)]);
    create_track(&mut ctx, 1, 1, a.clone()).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    create_track(&mut ctx, 2, 1, c.clone()).await;

    let mut routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg())
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg must execute");
    routes.sort_by_key(|(route, _)| *route);

    assert_eq!(
        routes.len(),
        2,
        "expected one row per route; got {routes:?}"
    );
    assert_eq!(routes[0].0, 1);
    assert_eq!(lines_by_first_vertex(&routes[0].1), vec![a, b]);
    // A one-row group still comes back as a MultiLineString with one member.
    assert_eq!(routes[1].0, 2);
    assert_eq!(lines_by_first_vertex(&routes[1].1), vec![c]);
}

/// The `FieldRef::line_agg` rustdoc example, run against a server. The
/// harness provides what the example sets up with `djogi::testing`: a
/// throwaway database with PostGIS and the `route_tracks` table.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_rustdoc_example_runs_against_postgis(mut ctx: djogi::DjogiContext) {
    let a = line(&[(0.0, 0.0), (1.0, 1.0)]);
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    let c = line(&[(10.0, 10.0), (11.0, 11.0)]);
    for (route_id, leg, path) in [(1, 1, a.clone()), (1, 2, b.clone()), (2, 1, c.clone())] {
        create_track(&mut ctx, route_id, leg, path).await;
    }

    let mut routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg().order_by(f.leg().asc()))
        .fetch_all(&mut ctx)
        .await
        .expect("the rustdoc example query must execute");
    routes.sort_by_key(|(route_id, _)| *route_id);
    assert_eq!(
        routes,
        vec![
            (1, MultiLineString::new(vec![a, b]).expect("two members")),
            (2, MultiLineString::new(vec![c]).expect("one member")),
        ]
    );
}

/// `.distinct()` drops a LineString that repeats another member's
/// coordinates; the plain aggregate over the same rows keeps the repeat.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_distinct_drops_repeated_linestrings(mut ctx: djogi::DjogiContext) {
    let a = line(&[(0.0, 0.0), (1.0, 1.0)]);
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    create_track(&mut ctx, 1, 1, a.clone()).await;
    create_track(&mut ctx, 1, 2, a.clone()).await;
    create_track(&mut ctx, 1, 3, b.clone()).await;

    let routes: Vec<(i64, (MultiLineString, MultiLineString))> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| (f.path().line_agg(), f.path().line_agg().distinct()))
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg and line_agg().distinct() must execute");

    assert_eq!(
        routes.len(),
        1,
        "expected one row for the route; got {routes:?}"
    );
    let (all, distinct) = &routes[0].1;
    assert_eq!(
        lines_by_first_vertex(all),
        vec![a.clone(), a.clone(), b.clone()]
    );
    assert_eq!(lines_by_first_vertex(distinct), vec![a, b]);
}

/// `.filter(...)` collects only the rows that satisfy the condition.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_filter_collects_only_matching_rows(mut ctx: djogi::DjogiContext) {
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    let c = line(&[(4.0, 4.0), (5.0, 5.0)]);
    let d = line(&[(10.0, 10.0), (11.0, 11.0)]);
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    create_track(&mut ctx, 1, 3, c.clone()).await;
    create_track(&mut ctx, 2, 1, line(&[(8.0, 8.0), (9.0, 9.0)])).await;
    create_track(&mut ctx, 2, 2, d.clone()).await;

    let mut routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| {
            f.path()
                .line_agg()
                .filter(f.leg().as_expr().gt(Expr::literal(1_i64)))
        })
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg().filter(...) must execute");
    routes.sort_by_key(|(route, _)| *route);

    assert_eq!(
        routes.len(),
        2,
        "expected one row per route; got {routes:?}"
    );
    assert_eq!(lines_by_first_vertex(&routes[0].1), vec![b, c]);
    assert_eq!(lines_by_first_vertex(&routes[1].1), vec![d]);
}

/// `.order_by(...)` orders the collected members: legs fed in descending order
/// come back in descending order, the reverse of insertion order.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_order_by_orders_the_members(mut ctx: djogi::DjogiContext) {
    let a = line(&[(0.0, 0.0), (1.0, 1.0)]);
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    let c = line(&[(4.0, 4.0), (5.0, 5.0)]);
    create_track(&mut ctx, 1, 1, a.clone()).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    create_track(&mut ctx, 1, 3, c.clone()).await;

    let routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg().order_by(f.leg().desc()))
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg().order_by(...) must execute");

    assert_eq!(
        routes.len(),
        1,
        "expected one row for the route; got {routes:?}"
    );
    assert_eq!(routes[0].1.lines().to_vec(), vec![c, b, a]);
}

/// `.filter(...)` and `.order_by(...)` compose: only matching rows are
/// collected, in the requested order.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_filter_and_order_by_compose(mut ctx: djogi::DjogiContext) {
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    let c = line(&[(4.0, 4.0), (5.0, 5.0)]);
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    create_track(&mut ctx, 1, 3, c.clone()).await;

    let routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| {
            f.path()
                .line_agg()
                .filter(f.leg().as_expr().gt(Expr::literal(1_i64)))
                .order_by(f.leg().desc())
        })
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg().filter(...).order_by(...) must execute");

    assert_eq!(
        routes.len(),
        1,
        "expected one row for the route; got {routes:?}"
    );
    assert_eq!(routes[0].1.lines().to_vec(), vec![c, b]);
}

/// `aggregate(...)` collects every row of the queryset into one
/// `MultiLineString`.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_scalar_aggregate_collects_every_row(mut ctx: djogi::DjogiContext) {
    let a = line(&[(0.0, 0.0), (1.0, 1.0)]);
    let c = line(&[(10.0, 10.0), (11.0, 11.0)]);
    create_track(&mut ctx, 1, 1, a.clone()).await;
    create_track(&mut ctx, 2, 1, c.clone()).await;

    let all: MultiLineString = RouteTrack::objects()
        .aggregate(|f| f.path().line_agg())
        .fetch_one(&mut ctx)
        .await
        .expect("scalar line_agg must execute");
    assert_eq!(lines_by_first_vertex(&all), vec![a, c]);
}

/// In `annotate(...)` on an ungrouped queryset the aggregate runs as a window
/// function over every row. `.filter(...)` is accepted there, and each row
/// carries the table-wide collection of matching rows.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_with_filter_in_ungrouped_annotate_gives_every_row_the_collection(
    mut ctx: djogi::DjogiContext,
) {
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    create_track(&mut ctx, 2, 1, line(&[(10.0, 10.0), (11.0, 11.0)])).await;

    let rows: Vec<(RouteTrack, MultiLineString)> = RouteTrack::objects()
        .annotate(|f| {
            f.path()
                .line_agg()
                .filter(f.leg().as_expr().gt(Expr::literal(1_i64)))
        })
        .fetch_all(&mut ctx)
        .await
        .expect("line_agg().filter(...) in ungrouped annotate must execute");

    assert_eq!(rows.len(), 3, "expected every row; got {rows:?}");
    for (track, collected) in &rows {
        assert_eq!(
            collected.lines().to_vec(),
            vec![b.clone()],
            "route {} leg {} must carry the table-wide collection",
            track.route_id,
            track.leg
        );
    }
}

/// A group whose rows are all excluded by `.filter(...)` reaches `ST_Collect`
/// with no input, and PostGIS returns SQL NULL for it. `MultiLineString` does
/// not decode NULL, so `fetch_all` fails with a client-side `DjogiError::Db`
/// caused by `postgres_types::WasNull`.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_group_with_no_input_rows_fails_to_decode_null(mut ctx: djogi::DjogiContext) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, line(&[(2.0, 2.0), (3.0, 3.0)])).await;
    // Route 2 has only leg 1, which the filter below excludes.
    create_track(&mut ctx, 2, 1, line(&[(10.0, 10.0), (11.0, 11.0)])).await;

    let result = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| {
            f.path()
                .line_agg()
                .filter(f.leg().as_expr().gt(Expr::literal(1_i64)))
        })
        .fetch_all(&mut ctx)
        .await;
    assert_null_decode_failure(result);
}

/// `aggregate(...)` over a queryset that matches no rows gives `ST_Collect` no
/// input; PostGIS returns SQL NULL, which `MultiLineString` cannot decode.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_scalar_aggregate_over_no_rows_fails_to_decode_null(mut ctx: djogi::DjogiContext) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;

    let result = RouteTrack::objects()
        .filter(|f| f.leg().gt(100_i64))
        .aggregate(|f| f.path().line_agg())
        .fetch_one(&mut ctx)
        .await;
    assert_null_decode_failure(result);
}

/// Filtering the queryset before grouping removes rows before `ST_Collect`
/// sees them, so a group left without rows is not produced at all.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_queryset_filter_keeps_only_groups_with_matching_rows(
    mut ctx: djogi::DjogiContext,
) {
    let b = line(&[(2.0, 2.0), (3.0, 3.0)]);
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, b.clone()).await;
    // Route 2 has only leg 1, which the queryset filter removes.
    create_track(&mut ctx, 2, 1, line(&[(10.0, 10.0), (11.0, 11.0)])).await;

    let routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .filter(|f| f.leg().gt(1_i64))
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg())
        .fetch_all(&mut ctx)
        .await
        .expect("pre-group filtering must execute");

    assert_eq!(
        routes.len(),
        1,
        "only route 1 has a matching row; got {routes:?}"
    );
    assert_eq!(routes[0].0, 1);
    assert_eq!(routes[0].1.lines().to_vec(), vec![b]);
}

/// A queryset that matches no rows produces no groups: an empty `Vec`.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_queryset_filter_matching_no_rows_returns_no_groups(mut ctx: djogi::DjogiContext) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;

    let routes: Vec<(i64, MultiLineString)> = RouteTrack::objects()
        .filter(|f| f.leg().gt(100_i64))
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg())
        .fetch_all(&mut ctx)
        .await
        .expect("a grouped query over no rows must execute");
    assert!(routes.is_empty(), "expected no groups; got {routes:?}");
}

/// PostgreSQL rejects `.distinct()` combined with `.order_by(...)`: with
/// DISTINCT every ORDER BY key must be one of the aggregate's arguments, and
/// the argument here is `path::geometry` (SQLSTATE 42P10).
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_distinct_with_order_by_is_rejected_by_postgres(mut ctx: djogi::DjogiContext) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;

    let result = RouteTrack::objects()
        .group_by(|f| f.route_id())
        .annotate(|f| f.path().line_agg().distinct().order_by(f.leg().asc()))
        .fetch_all(&mut ctx)
        .await;
    assert_rejected_with(result, "42P10");
}

/// In `annotate(...)` on an ungrouped queryset the aggregate runs as a window
/// function, and PostgreSQL does not implement DISTINCT for window functions
/// (SQLSTATE 0A000).
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_distinct_in_ungrouped_annotate_is_rejected_by_postgres(
    mut ctx: djogi::DjogiContext,
) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;

    let result = RouteTrack::objects()
        .annotate(|f| f.path().line_agg().distinct())
        .fetch_all(&mut ctx)
        .await;
    assert_rejected_with(result, "0A000");
}

/// In `annotate(...)` on an ungrouped queryset the aggregate runs as a window
/// function, and PostgreSQL does not implement an aggregate ORDER BY for
/// window functions (SQLSTATE 0A000).
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [RouteTrack])]
async fn line_agg_order_by_in_ungrouped_annotate_is_rejected_by_postgres(
    mut ctx: djogi::DjogiContext,
) {
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;

    let result = RouteTrack::objects()
        .annotate(|f| f.path().line_agg().order_by(f.leg().asc()))
        .fetch_all(&mut ctx)
        .await;
    assert_rejected_with(result, "0A000");
}

// ---------------------------------------------------------------------------
// Scenario 3 — every spatial aggregate calls a function the server declares
// ---------------------------------------------------------------------------

/// Every spatial aggregate method sends SQL that PostgreSQL accepts: each
/// emitted PostGIS function exists, with the emitted argument types, on this
/// server. A statement the server rejects fails this test with its SQLSTATE
/// (an undeclared function is 42883). Some of these aggregates return a
/// geometry type their declared Rust output does not decode; that
/// client-side failure carries no SQLSTATE and is outside this check.
/// Likewise outside this check: `extent_3d()` (#584), whose box can convert
/// to a PolyhedralSurface that the `::geography` cast rejects on the server
/// (see `assert_server_ran_or_box_cast_rejected`).
#[djogi::djogi_test(
    extensions = ["postgis"],
    sync_models = [TrackedPoint, RouteTrack, ZoneParcel, ZoneCoverage]
)]
async fn every_spatial_aggregate_calls_a_function_postgis_declares(mut ctx: djogi::DjogiContext) {
    for (lat, lon) in [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0)] {
        TrackedPoint::create(&mut ctx, tracked_point(1, lat, lon))
            .await
            .expect("create point");
    }
    create_track(&mut ctx, 1, 1, line(&[(0.0, 0.0), (1.0, 1.0)])).await;
    create_track(&mut ctx, 1, 2, line(&[(2.0, 2.0), (3.0, 3.0)])).await;
    create_parcel(&mut ctx, 1, square(0.0, 0.0, 1.0)).await;
    create_parcel(&mut ctx, 1, square(0.0, 2.0, 1.0)).await;
    ZoneCoverage::create(
        &mut ctx,
        ZoneCoverage {
            id: djogi::HeerId::from_i64(0).expect("HeerId sentinel"),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            zone_id: 1,
            area: MultiPolygon::new(vec![square(0.0, 0.0, 1.0), square(0.0, 2.0, 1.0)])
                .expect("two members"),
        },
    )
    .await
    .expect("create zone coverage");

    let points = || TrackedPoint::objects().group_by(|f| f.herd_id());
    let tracks = || RouteTrack::objects().group_by(|f| f.route_id());
    let parcels = || ZoneParcel::objects().group_by(|f| f.zone_id());
    let coverages = || ZoneCoverage::objects().group_by(|f| f.zone_id());

    assert_server_ran(
        "convex_hull",
        points()
            .annotate(|f| f.location().convex_hull())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "centroid",
        points()
            .annotate(|f| f.location().centroid())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "collect",
        points()
            .annotate(|f| f.location().collect())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "extent",
        points()
            .annotate(|f| f.location().extent())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran_or_box_cast_rejected(
        "extent_3d",
        points()
            .annotate(|f| f.location().extent_3d())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "make_line",
        points()
            .annotate(|f| f.location().make_line())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_ran_and_decoded(
        "line_agg",
        tracks()
            .annotate(|f| f.path().line_agg())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "polygonize",
        tracks()
            .annotate(|f| f.path().polygonize())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "union on Polygon",
        parcels()
            .annotate(|f| f.boundary().union())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_ran_and_decoded(
        "polygon_agg",
        parcels()
            .annotate(|f| f.boundary().polygon_agg())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "cluster_intersecting on Polygon",
        parcels()
            .annotate(|f| f.boundary().cluster_intersecting())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "cluster_within on Polygon",
        parcels()
            .annotate(|f| f.boundary().cluster_within(1.0))
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "mem_union on Polygon",
        parcels()
            .annotate(|f| f.boundary().mem_union())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "union on MultiPolygon",
        coverages()
            .annotate(|f| f.area().union())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "mem_union on MultiPolygon",
        coverages()
            .annotate(|f| f.area().mem_union())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "cluster_intersecting on MultiPolygon",
        coverages()
            .annotate(|f| f.area().cluster_intersecting())
            .fetch_all(&mut ctx)
            .await,
    );
    assert_server_ran(
        "cluster_within on MultiPolygon",
        coverages()
            .annotate(|f| f.area().cluster_within(1.0))
            .fetch_all(&mut ctx)
            .await,
    );
}

// ---------------------------------------------------------------------------
// Scenario 4 — polygon_agg per group
// ---------------------------------------------------------------------------

/// `polygon_agg()` emits the same `ST_Collect` aggregate: one `MultiPolygon`
/// per group with one member per row, including a group that has a single
/// row.
#[djogi::djogi_test(extensions = ["postgis"], sync_models = [ZoneParcel])]
async fn polygon_agg_collects_each_zones_parcels_into_one_multipolygon(
    mut ctx: djogi::DjogiContext,
) {
    let p = square(0.0, 0.0, 1.0);
    let q = square(0.0, 2.0, 1.0);
    let r = square(10.0, 10.0, 1.0);
    create_parcel(&mut ctx, 1, p.clone()).await;
    create_parcel(&mut ctx, 1, q.clone()).await;
    create_parcel(&mut ctx, 2, r.clone()).await;

    let mut zones: Vec<(i64, MultiPolygon)> = ZoneParcel::objects()
        .group_by(|f| f.zone_id())
        .annotate(|f| f.boundary().polygon_agg())
        .fetch_all(&mut ctx)
        .await
        .expect("polygon_agg must execute");
    zones.sort_by_key(|(zone, _)| *zone);

    assert_eq!(zones.len(), 2, "expected one row per zone; got {zones:?}");
    let mut first: Vec<Polygon> = zones[0].1.polygons().to_vec();
    first.sort_by(|a, b| a.outer()[0].lon.total_cmp(&b.outer()[0].lon));
    assert_eq!(first, vec![p, q]);
    assert_eq!(zones[1].1.polygons().to_vec(), vec![r]);
}
