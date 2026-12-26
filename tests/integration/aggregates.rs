// Live-Postgres integration tests for the aggregation
// surface.
//
// # Scope
//
// These tests exercise the full round-trip for the aggregation
// additions against a real Postgres instance (provisioned per-test by the
// `#[djogi_test]` harness):
//
// 1. `.group_by(...).annotate(...).fetch_all(...)` — basic GROUP BY + SUM.
// 2. Arity-2 `.group_by(...)` — tuple key decode.
// 3. `.rollup(...)` — hierarchical subtotals, with a trailing `NULL` grand-total row.
// 4. `.cube(...)` — all 2^N subsets plus the grand total.
// 5. `.group_by_sets(...)` — explicit grouping sets (unit-key shape).
// 6. Windowed aggregate inside `.annotate(...)` — running total per partition.
// 7. ROWS frame — 4-row moving sum using `FrameBound::Preceding(3)..=CurrentRow`.
// 8. `.count().distinct()` — DISTINCT modifier on a grouped aggregate.
// 9. `.having(...)` — group-filter predicate via the key's `as_expr().gt(...)` shape.
// 10. `.order_by(...).limit(...)` — top-N by key (aggregate-based top-N deferred;
//     see the per-test doc comment).
//
// # Design notes
//
// - Models are declared inline in this file and scoped to `orders_aggregate` /
//   `runs_aggregate` to avoid colliding with earlier table fixtures if
//   another test file is ever merged into the same binary.
// - Each live test uses `#[djogi_test(sync_models = [...])]` so schema setup
//   flows through Djogi's typed descriptor projection instead of handwritten
//   SQL fixtures.
// - The `.having(|k, a| a.gt(...))` shape named in the plan is not yet
//   expressible through the public surface — `AggregateExpr<V>` has no
//   `Into<Expr<V>>` bridge yet, so the HAVING predicate must close
//   over the key. The test therefore exercises the HAVING code path (SQL
//   `HAVING` clause emission + group filtering) via a key-based comparison.
//   The same constraint applies to scenario #10 — `ORDER BY <aggregate>` is
//   not available through the surface, so we exercise the ORDER BY + LIMIT
//   code path via a key-based ordering.
//
// The aggregate-HAVING / aggregate-ORDER-BY bridge is a small future surface
// addition; once it lands, these two tests should be updated to match the
// original plan wording.

use djogi::cache::Cacheable;
use djogi::expr::FrameBound;
use djogi::prelude::*;

// ---------------------------------------------------------------------------
// Test models
// ---------------------------------------------------------------------------

/// Sales-order fixture: one row per transaction, with `org_id` + `status`
/// suitable for multi-dimensional GROUP BY, `amount` for SUM / AVG, and
/// `user_id` for COUNT(DISTINCT). The table name is suffixed `_aggregate` to avoid
/// colliding with the transactions `accounts` fixture if both files ever land in the
/// same test binary.
// default flip — pin HeerId; grouped-aggregation tests
// rely on HeerId construction via `Order { id: HeerId::..., .. }`.
#[model(table = "orders_aggregate", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Order {
    pub org_id: i64,
    pub user_id: i64,
    pub status: String,
    pub amount: i64,
}

/// Time-series fixture for the running-total / ROWS-frame window tests.
/// `partition_id` groups rows into partitions; `seq` is the in-partition
/// ordering key (integer monotone — avoids the flakiness that would come
/// from relying on `created_at` millisecond resolution).
#[model(table = "runs_aggregate", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct Run {
    pub partition_id: i64,
    pub seq: i64,
    pub amount: i64,
}

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

/// Convenience constructor — framework columns receive sentinel values that
/// the database overwrites via column defaults + `RETURNING *`.
fn order(org_id: i64, user_id: i64, status: &str, amount: i64) -> Order {
    Order {
        id: djogi::HeerId::from_i64(0).expect("0 is a valid HeerId sentinel"),
        created_at: djogi::DateTime::UNIX_EPOCH,
        updated_at: djogi::DateTime::UNIX_EPOCH,
        org_id,
        user_id,
        status: status.to_string(),
        amount,
    }
}

/// Convenience constructor for `Run`.
fn run(partition_id: i64, seq: i64, amount: i64) -> Run {
    Run {
        id: djogi::HeerId::from_i64(0).expect("0 is a valid HeerId sentinel"),
        created_at: djogi::DateTime::UNIX_EPOCH,
        updated_at: djogi::DateTime::UNIX_EPOCH,
        partition_id,
        seq,
        amount,
    }
}

// ---------------------------------------------------------------------------
// Scenario 1 — basic group_by + sum
// ---------------------------------------------------------------------------

/// `.group_by(|f| f.org_id()).annotate(|f| f.amount().sum())` must produce one
/// result row per distinct `org_id`, with the summed amount matching the
/// hand-computed total.
#[djogi::djogi_test(sync_models = [Order])]
async fn group_by_org_id_sums_amount(mut ctx: djogi::DjogiContext) {
    // Three orgs: 1 with three orders (10+20+30), 2 with two orders (15+25),
    // 3 with one order (100).
    for o in [
        order(1, 10, "ok", 10),
        order(1, 10, "ok", 20),
        order(1, 11, "pending", 30),
        order(2, 20, "ok", 15),
        order(2, 21, "ok", 25),
        order(3, 30, "ok", 100),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let rows: Vec<(i64, i64)> = Order::objects()
        .group_by(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("group_by + annotate(sum) must succeed");

    // Three groups, one row each.
    assert_eq!(rows.len(), 3, "expected 3 rows, got {:?}", rows);

    // Verify each org's sum without relying on row ordering.
    let mut map: std::collections::BTreeMap<i64, i64> = Default::default();
    for (org, sum) in rows {
        map.insert(org, sum);
    }
    assert_eq!(map.get(&1), Some(&60), "org 1 sum: {:?}", map);
    assert_eq!(map.get(&2), Some(&40), "org 2 sum: {:?}", map);
    assert_eq!(map.get(&3), Some(&100), "org 3 sum: {:?}", map);
}

// ---------------------------------------------------------------------------
// Scenario 2 — arity-2 tuple key
// ---------------------------------------------------------------------------

/// `.group_by(|f| (f.org_id(), f.status()))` decodes into `(i64, String)` keys.
#[djogi::djogi_test(sync_models = [Order])]
async fn group_by_two_columns_decodes_tuple_key(mut ctx: djogi::DjogiContext) {
    // Two orgs × two statuses = four possible groups; seed representatives so
    // each of the four groups has at least one row.
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "ok", 20),      // (1, "ok") sums to 30
        order(1, 12, "pending", 5),  // (1, "pending") sums to 5
        order(2, 20, "ok", 100),     // (2, "ok") sums to 100
        order(2, 21, "pending", 50), // (2, "pending") sums to 50
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let rows: Vec<((i64, String), i64)> = Order::objects()
        .group_by(|f| (f.org_id(), f.status()))
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("arity-2 group_by must succeed");

    assert_eq!(rows.len(), 4, "expected 4 groups, got {:?}", rows);

    // Build a map keyed by the tuple and verify each expected sum.
    let mut map: std::collections::BTreeMap<(i64, String), i64> = Default::default();
    for ((org, status), sum) in rows {
        map.insert((org, status), sum);
    }
    assert_eq!(map.get(&(1, "ok".to_string())), Some(&30));
    assert_eq!(map.get(&(1, "pending".to_string())), Some(&5));
    assert_eq!(map.get(&(2, "ok".to_string())), Some(&100));
    assert_eq!(map.get(&(2, "pending".to_string())), Some(&50));
}

// ---------------------------------------------------------------------------
// Scenario 3 — rollup
// ---------------------------------------------------------------------------

/// `.rollup(|f| f.org_id())` is exposed through the typed aggregate builder.
/// The current typed decoder still uses the non-null field type for the key,
/// so Postgres' grand-total `NULL` row is expected to surface as a decode
/// error until extended grouping keys gain an `Option<K>` decode path.
#[djogi::djogi_test(sync_models = [Order])]
async fn rollup_typed_surface_reports_null_key_decode_gap(mut ctx: djogi::DjogiContext) {
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "ok", 20),
        order(2, 20, "ok", 100),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let err = Order::objects()
        .rollup(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect_err("typed ROLLUP fetch currently cannot decode the NULL grand-total key");
    let err_detail = format!("{err:?}");
    assert!(
        err.to_string().contains("NULL")
            || err.to_string().contains("null")
            || err_detail.contains("WasNull"),
        "ROLLUP decode gap should mention a NULL key; got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 4 — cube
// ---------------------------------------------------------------------------

/// `.cube(|f| (f.org_id(), f.status()))` emits every subset of the key set —
/// one row per (org_id, status) cell, per-org subtotal (status=NULL),
/// per-status subtotal (org_id=NULL), and the grand total (both NULL).
///
/// Same decode caveat as `rollup_typed_surface_reports_null_key_decode_gap`:
/// CUBE emits subtotal rows with `NULL` key columns, while the current typed
/// key decoder expects non-null `(i64, String)`.
#[djogi::djogi_test(sync_models = [Order])]
async fn cube_typed_surface_reports_null_key_decode_gap(mut ctx: djogi::DjogiContext) {
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "pending", 5),
        order(2, 20, "ok", 100),
        order(2, 21, "pending", 50),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let err = Order::objects()
        .cube(|f| (f.org_id(), f.status()))
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect_err("typed CUBE fetch currently cannot decode NULL subtotal keys");
    let err_detail = format!("{err:?}");
    assert!(
        err.to_string().contains("NULL")
            || err.to_string().contains("null")
            || err_detail.contains("WasNull"),
        "CUBE decode gap should mention a NULL key; got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 5 — group_by_sets
// ---------------------------------------------------------------------------

/// `.group_by_sets(|_| ["org_id", "status"])` emits `GROUP BY GROUPING SETS
/// ((org_id), (status))` — the UNION ALL of `GROUP BY org_id` and
/// `GROUP BY status`. The key tuple type is `()` because each result row's
/// key column depends on which grouping set matched; typed key decoding is
/// not meaningful for this shape.
///
/// This test stays on the public typed surface and observes the aggregate
/// values from the unit-key rows.
#[djogi::djogi_test(sync_models = [Order])]
async fn group_by_sets_emits_union_of_single_column_sets(mut ctx: djogi::DjogiContext) {
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "pending", 20),
        order(2, 20, "ok", 100),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let rows: Vec<((), i64)> = Order::objects()
        .group_by_sets(|_| ["org_id", "status"])
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("grouping-sets typed query must succeed");

    assert_eq!(
        rows.len(),
        4,
        "GROUPING SETS over two single-column sets must produce 4 rows; got {}",
        rows.len()
    );

    let mut sums: Vec<i64> = rows.into_iter().map(|(_, sum)| sum).collect();
    sums.sort();
    assert_eq!(sums, vec![20, 30, 100, 110]);
}

/// Grouping-set columns keep the spellings PostgreSQL reads as column
/// names: padded with whitespace, double-quoted, Unicode-escaped with
/// `U&"..."`, qualified by the table, or by its schema too. Each spelling
/// groups exactly as the bare names above do.
#[djogi::djogi_test(sync_models = [Order])]
async fn grouping_sets_accept_quoted_and_qualified_column_names(mut ctx: djogi::DjogiContext) {
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "pending", 20),
        order(2, 20, "ok", 100),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    for spelling in [
        ["\"org_id\"", "\"status\""],
        ["orders_aggregate.org_id", "public.orders_aggregate.status"],
        [
            "\"orders_aggregate\".org_id",
            "public.\"orders_aggregate\".\"status\"",
        ],
        [
            "orders_aggregate . org_id",
            "public .orders_aggregate. status",
        ],
        [" org_id ", "\tstatus\n"],
        ["U&\"org_id\"", "u&\"st\\0061tus\""],
        [
            "U&\"orders_aggregate\".org_id",
            "public.U&\"orders_aggregate\" . U&\"\\+000073tatus\"",
        ],
    ] {
        let rows: Vec<((), i64)> = Order::objects()
            .group_by_sets(move |_| spelling)
            .annotate(|f| f.amount().sum())
            .fetch_all(&mut ctx)
            .await
            .unwrap_or_else(|e| panic!("{spelling:?}: {e:?}"));
        let mut sums: Vec<i64> = rows.into_iter().map(|(_, sum)| sum).collect();
        sums.sort();
        assert_eq!(sums, vec![20, 30, 100, 110], "{spelling:?}");
    }

    let rows: Vec<((), i64)> = Order::objects()
        .grouping_sets(|_| vec![vec!["\"org_id\"", "public.orders_aggregate.status"], vec![]])
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("multi-column grouping sets with quoted and qualified names");
    let mut sums: Vec<i64> = rows.into_iter().map(|(_, sum)| sum).collect();
    sums.sort();
    // (1, ok) = 10, (1, pending) = 20, (2, ok) = 100, and the grand total.
    assert_eq!(sums, vec![10, 20, 100, 130]);
}

/// A table's system columns group as in SQL: `tableoid` puts every row of
/// one table in one group, `ctid` each row in its own.
#[djogi::djogi_test(sync_models = [Order])]
async fn grouping_sets_reach_system_columns(mut ctx: djogi::DjogiContext) {
    for o in [order(1, 10, "ok", 10), order(2, 20, "ok", 100)] {
        Order::create(&mut ctx, o).await.expect("create order");
    }
    for spelling in ["tableoid", "orders_aggregate.tableoid", "U&\"tableoid\""] {
        let rows: Vec<((), i64)> = Order::objects()
            .group_by_sets(move |_| [spelling])
            .annotate(|f| f.amount().sum())
            .fetch_all(&mut ctx)
            .await
            .unwrap_or_else(|e| panic!("{spelling}: {e:?}"));
        let sums: Vec<i64> = rows.into_iter().map(|(_, sum)| sum).collect();
        assert_eq!(sums, vec![110], "{spelling}");
    }
    let rows: Vec<((), i64)> = Order::objects()
        .group_by_sets(|_| ["ctid"])
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("group by ctid");
    let mut sums: Vec<i64> = rows.into_iter().map(|(_, sum)| sum).collect();
    sums.sort();
    assert_eq!(sums, vec![10, 100]);
}

/// The schema and catalog parts of a qualified grouping-set column are
/// PostgreSQL's to verify: the builder resolves the relation and column
/// parts and leaves the rest to PostgreSQL, which refuses a schema or a
/// database that does not hold the table.
#[djogi::djogi_test(sync_models = [Order])]
async fn grouping_sets_leave_schema_and_catalog_to_postgres(mut ctx: djogi::DjogiContext) {
    Order::create(&mut ctx, order(1, 10, "ok", 10))
        .await
        .expect("create order");
    for (spelling, sqlstate) in [
        // invalid reference to FROM-clause entry
        ("missing_schema.orders_aggregate.status", "42P01"),
        // cross-database references are not implemented
        ("other_database.public.orders_aggregate.status", "0A000"),
    ] {
        let refused = Order::objects()
            .group_by_sets(move |_| [spelling])
            .annotate(|f| f.amount().sum())
            .fetch_all(&mut ctx)
            .await;
        match &refused {
            Err(DjogiError::Db(err)) if err.code().map(|code| code.code()) == Some(sqlstate) => {}
            other => {
                panic!("{spelling}: expected PostgreSQL to refuse it ({sqlstate}), got {other:?}")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario 6 — windowed aggregate (running total)
// ---------------------------------------------------------------------------

/// `.annotate(|f| f.amount().sum().over(|w| w.partition_by(f.partition_id()).order_by(f.seq())))`
/// must produce a running total per partition. Each row carries the sum of
/// all amounts up to and including its own `seq` value within the partition.
#[djogi::djogi_test(sync_models = [Run])]
async fn window_sum_produces_running_total_per_partition(mut ctx: djogi::DjogiContext) {
    // Two partitions × 5 rows each. Values chosen so the cumulative sum is
    // easy to read: partition 1 = 1, 3, 6, 10, 15; partition 2 = 10, 30, 60,
    // 100, 150.
    for r in [
        run(1, 1, 1),
        run(1, 2, 2),
        run(1, 3, 3),
        run(1, 4, 4),
        run(1, 5, 5),
        run(2, 1, 10),
        run(2, 2, 20),
        run(2, 3, 30),
        run(2, 4, 40),
        run(2, 5, 50),
    ] {
        Run::create(&mut ctx, r).await.expect("create run");
    }

    // `.annotate` (un-grouped path) emits `<aggregate> OVER (...) AS
    // __djogi_agg_0` — one row per Run, each carrying its running total.
    let rows: Vec<(Run, i64)> = Run::objects()
        .order_by(|f| f.partition_id().asc())
        .order_by(|f| f.seq().asc())
        .annotate(|f| {
            f.amount()
                .sum()
                .over(|w| w.partition_by(f.partition_id()).order_by(f.seq()))
        })
        .fetch_all(&mut ctx)
        .await
        .expect("running-total window query must succeed");

    assert_eq!(rows.len(), 10, "expected 10 rows, got {}", rows.len());

    // Partition 1 cumulative sums: 1, 3, 6, 10, 15.
    let partition_1: Vec<i64> = rows
        .iter()
        .filter(|(r, _)| r.partition_id == 1)
        .map(|(_, sum)| *sum)
        .collect();
    assert_eq!(
        partition_1,
        vec![1, 3, 6, 10, 15],
        "partition 1 running totals incorrect"
    );

    // Partition 2 cumulative sums: 10, 30, 60, 100, 150.
    let partition_2: Vec<i64> = rows
        .iter()
        .filter(|(r, _)| r.partition_id == 2)
        .map(|(_, sum)| *sum)
        .collect();
    assert_eq!(
        partition_2,
        vec![10, 30, 60, 100, 150],
        "partition 2 running totals incorrect"
    );
}

// ---------------------------------------------------------------------------
// Scenario 7 — ROWS frame (4-row moving sum)
// ---------------------------------------------------------------------------

/// `.rows(FrameBound::Preceding(3), FrameBound::CurrentRow)` produces a 4-row
/// moving sum. For the sequence 1..=10 the expected windowed sums are:
/// 1, 3, 6, 10, 14, 18, 22, 26, 30, 34 (each window covers at most 4 rows).
#[djogi::djogi_test(sync_models = [Run])]
async fn rows_frame_produces_4_row_moving_sum(mut ctx: djogi::DjogiContext) {
    for i in 1i64..=10 {
        Run::create(&mut ctx, run(1, i, i))
            .await
            .expect("create run");
    }

    let rows: Vec<(Run, i64)> = Run::objects()
        .order_by(|f| f.seq().asc())
        .annotate(|f| {
            f.amount().sum().over(|w| {
                w.order_by(f.seq())
                    .rows(FrameBound::Preceding(3), FrameBound::CurrentRow)
            })
        })
        .fetch_all(&mut ctx)
        .await
        .expect("moving-sum window query must succeed");

    assert_eq!(rows.len(), 10, "expected 10 rows");

    // Compare against hand-computed 4-row moving sums for 1..=10.
    let actual: Vec<i64> = rows.iter().map(|(_, sum)| *sum).collect();
    let expected = vec![1, 3, 6, 10, 14, 18, 22, 26, 30, 34];
    assert_eq!(
        actual, expected,
        "4-row moving sum mismatch: got {:?}, expected {:?}",
        actual, expected
    );
}

// ---------------------------------------------------------------------------
// Scenario 8 — count(distinct)
// ---------------------------------------------------------------------------

/// `.count().distinct()` on a grouped query must emit `COUNT(DISTINCT col)`
/// and return the count of distinct non-null values per group.
#[djogi::djogi_test(sync_models = [Order])]
async fn count_distinct_users_per_org(mut ctx: djogi::DjogiContext) {
    // Org 1: user_ids 10, 10, 11 → distinct count = 2.
    // Org 2: user_ids 20, 21    → distinct count = 2.
    // Org 3: user_id  30        → distinct count = 1.
    for o in [
        order(1, 10, "ok", 1),
        order(1, 10, "ok", 1),
        order(1, 11, "ok", 1),
        order(2, 20, "ok", 1),
        order(2, 21, "ok", 1),
        order(3, 30, "ok", 1),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    let rows: Vec<(i64, i64)> = Order::objects()
        .group_by(|f| f.org_id())
        .annotate(|f| f.user_id().count().distinct())
        .fetch_all(&mut ctx)
        .await
        .expect("count(distinct) must succeed");

    let mut map: std::collections::BTreeMap<i64, i64> = Default::default();
    for (org, count) in rows {
        map.insert(org, count);
    }
    assert_eq!(map.get(&1), Some(&2));
    assert_eq!(map.get(&2), Some(&2));
    assert_eq!(map.get(&3), Some(&1));
}

// ---------------------------------------------------------------------------
// Scenario 9 — HAVING
// ---------------------------------------------------------------------------

/// Exercises the `HAVING` clause code path. The plan's original wording
/// (`.having(|k, a| a.gt(Expr::literal(1000i64)))`) is not currently
/// expressible: `AggregateExpr<V>` has no public `Into<Expr<V>>` bridge, so
/// the HAVING closure cannot name the aggregate as an operand. Until that
/// bridge exists, the HAVING code path is exercised by filtering on the
/// GROUP BY key — the SQL emitter still lowers the closure's `Expr<bool>`
/// into a `HAVING <predicate>` clause, which is what this test is pinning.
///
/// Aggregate-predicate HAVING is a small future surface addition; when it
/// lands, update this test to the aggregate-based form.
#[djogi::djogi_test(sync_models = [Order])]
async fn having_clause_filters_groups(mut ctx: djogi::DjogiContext) {
    // Three orgs; only orgs 2 and 3 should pass a `org_id >= 2` filter.
    for o in [
        order(1, 10, "ok", 10),
        order(2, 20, "ok", 100),
        order(3, 30, "ok", 1000),
    ] {
        Order::create(&mut ctx, o).await.expect("create order");
    }

    // `k.as_expr().gte(Expr::literal(2i64))` produces the `Expr<bool>` the
    // HAVING emitter lowers to `HAVING org_id >= $n`. The aggregate `a` is
    // unused until the aggregate bridge exists.
    let rows: Vec<(i64, i64)> = Order::objects()
        .group_by(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .having(|k, _a| k.as_expr().gte(Expr::literal(2i64)))
        .fetch_all(&mut ctx)
        .await
        .expect("having query must succeed");

    assert_eq!(
        rows.len(),
        2,
        "expected 2 groups (orgs 2 and 3) to pass HAVING; got {:?}",
        rows
    );
    let mut orgs: Vec<i64> = rows.iter().map(|(o, _)| *o).collect();
    orgs.sort();
    assert_eq!(orgs, vec![2, 3]);
}

// ---------------------------------------------------------------------------
// Scenario 10 — order_by + limit
// ---------------------------------------------------------------------------

/// Exercises the `.order_by(...).limit(N)` code path on a grouped query. The
/// plan's original wording (`.order_by(|k, a| a.desc()).limit(5)`) is not
/// currently expressible because `AggregateExpr<V>` has no `asc()` / `desc()`
/// methods — those live on `FieldRef` and `Expr<V>` but there is no public
/// bridge from `AggregateExpr` into either. Until the aggregate → order bridge
/// exists, the ORDER BY + LIMIT code path is exercised by ordering on the
/// GROUP BY key.
///
/// Aggregate-based ORDER BY is a small future surface addition; when it
/// lands, update this test to the aggregate-based form.
#[djogi::djogi_test(sync_models = [Order])]
async fn order_by_key_with_limit(mut ctx: djogi::DjogiContext) {
    // Seed five distinct orgs so LIMIT 3 actually drops rows.
    for org in 1..=5i64 {
        Order::create(&mut ctx, order(org, 1, "ok", org * 10))
            .await
            .expect("create order");
    }

    let rows: Vec<(i64, i64)> = Order::objects()
        .group_by(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .order_by(|k, _a| k.desc())
        .limit(3)
        .fetch_all(&mut ctx)
        .await
        .expect("order_by + limit must succeed");

    assert_eq!(rows.len(), 3, "LIMIT 3 must cap the result to 3 rows");
    // Ordering must be descending on org_id — first row is org 5.
    assert_eq!(
        rows.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        vec![5, 4, 3],
        "expected org_ids 5, 4, 3 in that order; got {:?}",
        rows
    );
}

// ---------------------------------------------------------------------------
// Queryset modifiers under aggregates
// ---------------------------------------------------------------------------

/// Two `ok` orders and one `pending` order; the amounts total 35.
async fn seed_status_orders(ctx: &mut djogi::DjogiContext) {
    for o in [
        order(1, 10, "ok", 10),
        order(1, 11, "ok", 20),
        order(2, 20, "pending", 5),
    ] {
        Order::create(ctx, o).await.expect("create order");
    }
}

/// `distinct_on` keeps one row per status. The annotation is still computed
/// over all three rows, because PostgreSQL evaluates window functions before
/// it removes duplicates.
#[djogi::djogi_test(sync_models = [Order])]
async fn annotated_distinct_on_keeps_one_row_per_key(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let rows: Vec<(Order, i64)> = Order::objects()
        .distinct_on(|f| f.status())
        .order_by(|f| vec![f.status().asc(), f.amount().desc()])
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("annotated distinct_on must succeed");

    let seen: Vec<(String, i64, i64)> = rows
        .into_iter()
        .map(|(o, total)| (o.status, o.amount, total))
        .collect();
    assert_eq!(
        seen,
        vec![("ok".to_string(), 20, 35), ("pending".to_string(), 5, 35)]
    );
}

/// `limit` counts the rows that remain after duplicates are removed.
#[djogi::djogi_test(sync_models = [Order])]
async fn annotated_distinct_on_applies_limit_after_dedup(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let rows: Vec<(Order, i64)> = Order::objects()
        .distinct_on(|f| f.status())
        .order_by(|f| vec![f.status().asc(), f.amount().desc()])
        .limit(2)
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("annotated distinct_on with a limit must succeed");

    let statuses: Vec<String> = rows.into_iter().map(|(o, _)| o.status).collect();
    assert_eq!(statuses, vec!["ok".to_string(), "pending".to_string()]);
}

/// A scalar aggregate folds exactly the rows the queryset would return.
#[djogi::djogi_test(sync_models = [Order])]
async fn scalar_aggregate_reads_the_selected_rows(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let distinct: i64 = Order::objects()
        .distinct_on(|f| f.status())
        .order_by(|f| vec![f.status().asc(), f.amount().desc()])
        .aggregate(|f| f.amount().sum())
        .fetch_one(&mut ctx)
        .await
        .expect("aggregate over distinct rows must succeed");
    assert_eq!(distinct, 25, "20 for `ok` plus 5 for `pending`");

    let top_two: i64 = Order::objects()
        .order_by(|f| f.amount().desc())
        .limit(2)
        .aggregate(|f| f.amount().sum())
        .fetch_one(&mut ctx)
        .await
        .expect("aggregate over limited rows must succeed");
    assert_eq!(top_two, 30);

    let locked: i64 = Order::objects()
        .select_for_update()
        .aggregate(|f| f.amount().sum())
        .fetch_one(&mut ctx)
        .await
        .expect("aggregate over locked rows must succeed");
    assert_eq!(locked, 35);
}

/// A row lock applies to the rows an aggregate reads: with `nowait`, the
/// aggregate fails while another transaction holds one of them.
#[djogi::djogi_test(sync_models = [Order])]
async fn a_locking_aggregate_takes_the_row_locks(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;
    let mut holder = ctx.begin().await.expect("begin the holder");
    Order::objects()
        .select_for_update()
        .fetch_all(&mut holder)
        .await
        .expect("lock every order");

    let mut other = ctx.begin().await.expect("begin the other");
    let refused = Order::objects()
        .select_for_update()
        .nowait()
        .aggregate(|f| f.amount().sum())
        .fetch_one(&mut other)
        .await;
    assert!(
        matches!(refused, Err(djogi::DjogiError::LockConflict(_))),
        "{refused:?}"
    );
    other.rollback().await.expect("rollback");
    holder.rollback().await.expect("rollback");
}

/// Grouping folds exactly the rows the queryset would return.
#[djogi::djogi_test(sync_models = [Order])]
async fn group_by_reads_the_selected_rows(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let distinct: Vec<(String, i64)> = Order::objects()
        .distinct_on(|f| f.status())
        .order_by(|f| vec![f.status().asc(), f.amount().desc()])
        .group_by(|f| f.status())
        .annotate(|f| f.amount().sum())
        .order_by(|k, _a| k.asc())
        .fetch_all(&mut ctx)
        .await
        .expect("group_by over distinct rows must succeed");
    assert_eq!(
        distinct,
        vec![("ok".to_string(), 20), ("pending".to_string(), 5)]
    );

    let top_two: Vec<(i64, i64)> = Order::objects()
        .order_by(|f| f.amount().desc())
        .limit(2)
        .group_by(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .fetch_all(&mut ctx)
        .await
        .expect("group_by over limited rows must succeed");
    assert_eq!(top_two, vec![(1, 30)]);
}

/// `in_bulk` returns the requested rows that the queryset selects.
#[djogi::djogi_test(sync_models = [Order])]
async fn in_bulk_returns_only_selected_rows(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;
    let ids: Vec<djogi::HeerId> = Order::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("fetch orders")
        .into_iter()
        .map(|o| o.id)
        .collect();
    assert_eq!(ids.len(), 3);

    let found = Order::objects()
        .order_by(|f| f.amount().desc())
        .limit(1)
        .in_bulk(&mut ctx, ids)
        .await
        .expect("in_bulk over a limited queryset must succeed");
    let amounts: Vec<i64> = found.values().map(|o| o.amount).collect();
    assert_eq!(amounts, vec![20]);
}

/// Subqueries read exactly the rows their queryset selects.
#[djogi::djogi_test(sync_models = [Order])]
async fn subqueries_read_the_selected_rows(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let largest = Order::objects()
        .filter_expr(|f| {
            let top = Order::objects().order_by(|o| o.amount().desc()).limit(1);
            f.amount()
                .as_expr()
                .eq(Subquery::new(top, f.amount()).as_expr())
        })
        .fetch_all(&mut ctx)
        .await
        .expect("scalar subquery with a limit must succeed");
    assert_eq!(largest.len(), 1);
    assert_eq!(largest[0].amount, 20);

    let beyond = Order::objects()
        .filter_expr(|_| Exists::new(Order::objects().offset(3)).as_expr())
        .fetch_all(&mut ctx)
        .await
        .expect("exists with an offset must succeed");
    assert!(beyond.is_empty(), "only three orders exist: {beyond:?}");
}

/// A correlated subquery with an ordering and a limit picks its row anew for
/// every outer row.
#[djogi::djogi_test(sync_models = [Order, Run])]
async fn correlated_subquery_takes_the_first_row_per_outer_row(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;
    for r in [run(1, 1, 20), run(1, 2, 10), run(2, 1, 5)] {
        Run::create(&mut ctx, r).await.expect("create run");
    }

    let at_the_top = Run::objects()
        .filter_expr(|r| {
            let largest = Order::objects()
                .filter_expr(|o| {
                    o.org_id()
                        .as_expr()
                        .eq(RunOuterRef::partition_id().as_qualified_expr())
                })
                .order_by(|o| o.amount().desc())
                .limit(1);
            r.amount()
                .as_expr()
                .eq(Subquery::new(largest, Order::fields().amount()).as_expr())
        })
        .order_by(|r| r.partition_id().asc())
        .fetch_all(&mut ctx)
        .await
        .expect("a correlated subquery with a limit must succeed");
    let amounts: Vec<i64> = at_the_top.into_iter().map(|r| r.amount).collect();
    assert_eq!(amounts, vec![20, 5]);
}

/// A row must meet the condition of every `qualify` call.
#[djogi::djogi_test(sync_models = [Order])]
async fn repeated_qualify_calls_combine(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let middle: Vec<(Order, i64)> = Order::objects()
        .annotate(|f| {
            RowNumber::new()
                .order_by(f.amount().asc())
                .alias("position")
        })
        .qualify(|w| w.gte(2))
        .qualify(|w| w.lte(2))
        .fetch_all(&mut ctx)
        .await
        .expect("two qualify conditions must succeed");
    let amounts: Vec<i64> = middle.into_iter().map(|(o, _)| o.amount).collect();
    assert_eq!(amounts, vec![10]);
}

/// A row must meet every condition given to an aggregate's `filter`, and a
/// group every condition given to `having`, whichever call added it.
#[djogi::djogi_test(sync_models = [Order])]
async fn repeated_filter_and_having_calls_combine(mut ctx: djogi::DjogiContext) {
    seed_status_orders(&mut ctx).await;

    let counted: i64 = Order::objects()
        .aggregate(|f| {
            f.amount()
                .count()
                .filter(f.amount().as_expr().gt(Expr::literal(5i64)))
                .filter(f.amount().as_expr().lt(Expr::literal(20i64)))
        })
        .fetch_one(&mut ctx)
        .await
        .expect("two aggregate filters must succeed");
    assert_eq!(counted, 1);

    let organizations: Vec<(i64, i64)> = Order::objects()
        .group_by(|f| f.org_id())
        .annotate(|f| f.amount().sum())
        .having(|k, _a| k.as_expr().lte(Expr::literal(1i64)))
        .having(|k, _a| k.as_expr().gte(Expr::literal(0i64)))
        .fetch_all(&mut ctx)
        .await
        .expect("two having conditions must succeed");
    assert_eq!(organizations, vec![(1, 30)]);
}
