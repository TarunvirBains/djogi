// Live Postgres checks for `PairWindowExt::*_pair_expr`
// methods (GH #302).
//
// Verifies that:
//
//  1. `order_by_pair_expr_desc` ranks self-pairs by a scaled scalar expression
//     (`l.score * 10`), producing row numbers that reflect the left-side score
//     ordering under the left alias.
//
//  2. `partition_by_pair_expr` combined with `order_by_pair_expr_desc` resets
//     rank numbering per group (expressed via `l.group_id * 1` and
//     `l.score * 1` identity-multiplication expressions to exercise the
//     `WindowTerm::Expr` code path rather than the bare-column path).
//
// Both tests exercise the `Expr`-backed pair window path introduced in GH #302
// and confirm the `is_joined_safe` contract: window functions whose spec
// contains only `WindowTerm::Expr` entries are pair-qualified by construction
// and pass the joined-annotation safety gate.

use djogi::prelude::*;

// Table name is unique to this fixture — avoids collisions with other tests
// that share the Postgres instance.
#[model(table = "pair_window_expr_items")]
#[derive(Debug, Clone)]
pub struct Item {
    pub name: String,
    pub score: i32,
    pub group_id: i32,
    pub tags: Vec<String>,
}

/// Result rows for a self-pair annotation: each row is the `(left, right)`
/// `Item` pair plus the `i64` window-function value. Aliased so the rejection
/// tests can name `Result<PairRankRows, _>` without tripping
/// `clippy::type_complexity`.
type PairRankRows = Vec<((Item, Item), i64)>;

/// Verify that `order_by_pair_expr_desc` ranks self-pairs by a scaled score.
///
/// Seeds three items (alpha=10, beta=20, gamma=30) all in group 1. The window
/// function is `ROW_NUMBER() OVER (ORDER BY l.score * 10 DESC)`. Gamma has the
/// highest scaled score (300), so all pairs where the left member is gamma
/// must have `row_number ≤ 3` — only two other items exist, so three is the
/// maximum row number any item can ever reach in the ordering across all pairs
/// sharing the same left item.
#[djogi::djogi_test(sync_models = [Item])]
async fn order_by_pair_expr_desc_ranks_by_scaled_score(mut ctx: djogi::DjogiContext) {
    Item::create(
        &mut ctx,
        Item {
            name: "alpha".to_string(),
            score: 10,
            group_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Item::create(
        &mut ctx,
        Item {
            name: "beta".to_string(),
            score: 20,
            group_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Item::create(
        &mut ctx,
        Item {
            name: "gamma".to_string(),
            score: 30,
            group_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // `self_pairs()` excludes the identity row (l.id <> r.id), so with 3 rows
    // the cross-join produces 6 ordered pairs.
    let results: Vec<((Item, Item), i64)> = Item::objects()
        .self_pairs()
        .annotate(|lf, _rf| {
            // Pair-expr ordering: ROW_NUMBER() OVER (ORDER BY l.score * 10 DESC)
            // Using `order_by_pair_expr_desc` produces a `WindowTerm::Expr`
            // entry qualified under the left alias, which the joined-safe gate
            // accepts. The expression `l.score * 10` scales the raw score so
            // the test exercises the full arithmetic pipeline, not a no-op.
            RowNumber::new()
                .order_by_pair_expr_desc(
                    PairSide::Left,
                    lf.score().as_expr() * Expr::literal(10i32),
                )
                .alias("rn")
        })
        .fetch_all(&mut ctx)
        .await
        .unwrap();

    assert!(!results.is_empty(), "expected at least one pair");

    // All pairs where the left item is "gamma" (scaled score = 300, highest)
    // must have row_number ≤ 3 — there are only 3 items so the row number
    // for any left item never exceeds 3 across the global ordering.
    let gamma_pairs: Vec<_> = results
        .iter()
        .filter(|((l, _r), _rn)| l.name == "gamma")
        .collect();

    assert!(
        !gamma_pairs.is_empty(),
        "expected at least one pair with left='gamma'"
    );

    for ((l, _r), rn) in &gamma_pairs {
        assert_eq!(l.name, "gamma");
        assert!(
            *rn <= 3,
            "gamma has highest scaled score (300); all its pairs should rank \
             in top 3, got row_number={rn}"
        );
    }
}

/// Verify that `partition_by_pair_expr` resets rank numbering per group.
///
/// Seeds four items across two groups (group 1: scores 100 and 200; group 2:
/// scores 50 and 75). The window function is:
///
/// ```text
/// RANK() OVER (PARTITION BY l.group_id * 1 ORDER BY l.score * 1 DESC)
/// ```
///
/// Within each partition the highest scorer should receive `rank = 1`.
/// Identity multiplication (`* 1`) is used deliberately — it exercises the
/// `WindowTerm::Expr` code path rather than the bare-column `WindowTerm::Column`
/// path, which is what GH #302 added.
#[djogi::djogi_test(sync_models = [Item])]
async fn partition_by_pair_expr_resets_rank_per_group(mut ctx: djogi::DjogiContext) {
    Item::create(
        &mut ctx,
        Item {
            name: "g1_a".to_string(),
            score: 100,
            group_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Item::create(
        &mut ctx,
        Item {
            name: "g1_b".to_string(),
            score: 200,
            group_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Item::create(
        &mut ctx,
        Item {
            name: "g2_a".to_string(),
            score: 50,
            group_id: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Item::create(
        &mut ctx,
        Item {
            name: "g2_b".to_string(),
            score: 75,
            group_id: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let results: Vec<((Item, Item), i64)> = Item::objects()
        .self_pairs()
        .annotate(|lf, _rf| {
            // Pair-expr partition + ordering:
            //   RANK() OVER (
            //     PARTITION BY l.group_id * 1   ← resets rank per group
            //     ORDER BY l.score * 1 DESC     ← highest score → rank 1
            //   )
            // Both expressions use `* 1` so the ExprNode path (not the
            // bare-column path) is exercised while the semantic result is
            // identical to a bare field reference.
            Rank::new()
                .partition_by_pair_expr(
                    PairSide::Left,
                    lf.group_id().as_expr() * Expr::literal(1i32),
                )
                .order_by_pair_expr_desc(PairSide::Left, lf.score().as_expr() * Expr::literal(1i32))
                .alias("rank")
        })
        .fetch_all(&mut ctx)
        .await
        .unwrap();

    assert!(!results.is_empty(), "expected at least one pair");

    // Within group 1, g1_b (score = 200) is the highest scorer → rank = 1.
    let g1_b_pairs: Vec<_> = results
        .iter()
        .filter(|((l, _r), _rank)| l.name == "g1_b")
        .collect();
    assert!(
        !g1_b_pairs.is_empty(),
        "expected at least one pair with left='g1_b'"
    );
    for ((l, _r), rank) in &g1_b_pairs {
        assert_eq!(l.name, "g1_b");
        assert_eq!(
            *rank, 1,
            "g1_b has highest score in group 1; expected rank=1, got rank={rank}"
        );
    }

    // Within group 2, g2_b (score = 75) is the highest scorer → rank = 1.
    let g2_b_pairs: Vec<_> = results
        .iter()
        .filter(|((l, _r), _rank)| l.name == "g2_b")
        .collect();
    assert!(
        !g2_b_pairs.is_empty(),
        "expected at least one pair with left='g2_b'"
    );
    for ((l, _r), rank) in &g2_b_pairs {
        assert_eq!(l.name, "g2_b");
        assert_eq!(
            *rank, 1,
            "g2_b has highest score in group 2; expected rank=1, got rank={rank}"
        );
    }
}

// ── Disallowed-expression rejection at fetch time ────────────────────────────
//
// `array_length(col, 1)` emits a BARE column reference
// (`array_length(tags, 1)`), which is ambiguous in a self-join where both `l`
// and `r` expose a `tags` column. The pair-window allow-list gate must reject
// such an expression — but only at fetch time, via `DjogiError::Validation`.
// The builder methods themselves never panic and never return an error; they
// always record the term and let the joined-annotation safety gate catch it.
//
// Each test builds `lf.tags().len()` (an `ExprNode::ArrayLength` node, which is
// DENIED by `is_allowed_window_expr_node`), feeds it to one of the three
// `*_pair_expr` builders, and asserts the terminal `.fetch_all()` returns
// `Err(DjogiError::Validation(_))`.

/// `partition_by_pair_expr` with an `array_length` expression is rejected with
/// `DjogiError::Validation` at fetch time (the bare column is ambiguous in a
/// self-join).
#[djogi::djogi_test(sync_models = [Item])]
async fn partition_by_pair_expr_rejects_array_length_at_fetch_time(mut ctx: djogi::DjogiContext) {
    Item::create(
        &mut ctx,
        Item {
            name: "alpha".to_string(),
            score: 10,
            group_id: 1,
            tags: vec!["a".to_string(), "b".to_string()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result: Result<PairRankRows, djogi::DjogiError> = Item::objects()
        .self_pairs()
        .annotate(|lf, _rf| {
            RowNumber::new()
                .partition_by_pair_expr(PairSide::Left, lf.tags().len())
                .alias("rn")
        })
        .fetch_all(&mut ctx)
        .await;

    assert!(
        matches!(result, Err(djogi::DjogiError::Validation(_))),
        "partition_by_pair_expr with array_length must be rejected at fetch time \
         with DjogiError::Validation, got: {result:?}"
    );
}

/// `order_by_pair_expr_asc` with an `array_length` expression is rejected with
/// `DjogiError::Validation` at fetch time.
#[djogi::djogi_test(sync_models = [Item])]
async fn order_by_pair_expr_asc_rejects_array_length_at_fetch_time(mut ctx: djogi::DjogiContext) {
    Item::create(
        &mut ctx,
        Item {
            name: "alpha".to_string(),
            score: 10,
            group_id: 1,
            tags: vec!["a".to_string(), "b".to_string()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result: Result<PairRankRows, djogi::DjogiError> = Item::objects()
        .self_pairs()
        .annotate(|lf, _rf| {
            RowNumber::new()
                .order_by_pair_expr_asc(PairSide::Left, lf.tags().len())
                .alias("rn")
        })
        .fetch_all(&mut ctx)
        .await;

    assert!(
        matches!(result, Err(djogi::DjogiError::Validation(_))),
        "order_by_pair_expr_asc with array_length must be rejected at fetch time \
         with DjogiError::Validation, got: {result:?}"
    );
}

/// `order_by_pair_expr_desc` with an `array_length` expression is rejected with
/// `DjogiError::Validation` at fetch time.
#[djogi::djogi_test(sync_models = [Item])]
async fn order_by_pair_expr_desc_rejects_array_length_at_fetch_time(mut ctx: djogi::DjogiContext) {
    Item::create(
        &mut ctx,
        Item {
            name: "alpha".to_string(),
            score: 10,
            group_id: 1,
            tags: vec!["a".to_string(), "b".to_string()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result: Result<PairRankRows, djogi::DjogiError> = Item::objects()
        .self_pairs()
        .annotate(|lf, _rf| {
            RowNumber::new()
                .order_by_pair_expr_desc(PairSide::Left, lf.tags().len())
                .alias("rn")
        })
        .fetch_all(&mut ctx)
        .await;

    assert!(
        matches!(result, Err(djogi::DjogiError::Validation(_))),
        "order_by_pair_expr_desc with array_length must be rejected at fetch time \
         with DjogiError::Validation, got: {result:?}"
    );
}

/// A limit set before `self_pairs()` applies to each side, so two of the
/// three items form two ordered pairs.
#[djogi::djogi_test(sync_models = [Item])]
async fn self_pairs_reads_the_selected_rows(mut ctx: djogi::DjogiContext) {
    for (name, score) in [("alpha", 10), ("beta", 20), ("gamma", 30)] {
        Item::create(
            &mut ctx,
            Item {
                name: name.to_string(),
                score,
                group_id: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let top_two = || Item::objects().order_by(|f| f.score().desc()).limit(2);

    let mut names: Vec<(String, String)> = top_two()
        .self_pairs()
        .fetch_all(&mut ctx)
        .await
        .unwrap()
        .into_iter()
        .map(|(l, r)| (l.name, r.name))
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            ("beta".to_string(), "gamma".to_string()),
            ("gamma".to_string(), "beta".to_string()),
        ]
    );

    let count = top_two().self_pairs().count(&mut ctx).await.unwrap();
    assert_eq!(count, 2);

    let ranked: PairRankRows = top_two()
        .self_pairs()
        .annotate(|lf, _rf| {
            RowNumber::new()
                .order_by_pair_expr_desc(PairSide::Left, lf.score().as_expr() * Expr::literal(1i32))
                .alias("rn")
        })
        .fetch_all(&mut ctx)
        .await
        .unwrap();
    assert_eq!(ranked.len(), 2);
}
