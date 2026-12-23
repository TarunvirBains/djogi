// Live-Postgres checks for typed window-only
// annotations and derived-table filtering.

use djogi::prelude::*;

#[model(table = "window_elephants", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct WindowElephant {
    pub herd_id: i64,
    pub score: i64,
    pub label: String,
}

/// Another model with a `ranked` column, whose field handle orders by that
/// name.
#[model(table = "window_rank_labels", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct RankLabel {
    pub ranked: i64,
}

/// A model whose column name is 62 bytes long: a pair side renders it as a
/// 64-byte alias, which PostgreSQL truncates to 63.
#[model(table = "long_named_elephants", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct LongNamedElephant {
    pub a_column_name_long_enough_that_its_pair_alias_gets_truncated_x: String,
}

/// What PostgreSQL keeps of the `l_` alias of `LongNamedElephant`'s column.
const TRUNCATED_L: &str = "l_a_column_name_long_enough_that_its_pair_alias_gets_truncated_";

fn elephant(herd_id: i64, score: i64, label: &str) -> WindowElephant {
    WindowElephant {
        id: djogi::HeerId::from_i64(0).expect("HeerId sentinel"),
        created_at: djogi::DateTime::UNIX_EPOCH,
        updated_at: djogi::DateTime::UNIX_EPOCH,
        herd_id,
        score,
        label: label.to_owned(),
    }
}

async fn seed_elephants(ctx: &mut djogi::DjogiContext, rows: &[(i64, i64, &str)]) {
    for (herd_id, score, label) in rows {
        WindowElephant::create(ctx, elephant(*herd_id, *score, label))
            .await
            .expect("create window elephant");
    }
}

#[djogi::djogi_test(sync_models = [WindowElephant])]
async fn row_number_qualify_returns_top_three_per_herd(mut ctx: djogi::DjogiContext) {
    seed_elephants(
        &mut ctx,
        &[
            (1, 100, "a1"),
            (1, 90, "a2"),
            (1, 80, "a3"),
            (1, 70, "a4"),
            (2, 50, "b1"),
            (2, 40, "b2"),
            (2, 30, "b3"),
            (2, 20, "b4"),
        ],
    )
    .await;

    let mut rows: Vec<(WindowElephant, i64)> = WindowElephant::objects()
        .annotate(|e| {
            RowNumber::new()
                .partition_by(e.herd_id())
                .order_by(e.score().desc())
                .alias("rank")
        })
        .qualify(|w| w.lte(3))
        .fetch_all(&mut ctx)
        .await
        .expect("row_number qualify query must execute");

    rows.sort_by_key(|(elephant, rank)| (elephant.herd_id, *rank));

    assert_eq!(rows.len(), 6, "expected top three rows per herd");
    for herd_id in [1_i64, 2_i64] {
        let ranks: Vec<i64> = rows
            .iter()
            .filter(|(elephant, _)| elephant.herd_id == herd_id)
            .map(|(_, rank)| *rank)
            .collect();
        assert_eq!(ranks, vec![1, 2, 3], "herd {herd_id} ranks");
    }
}

#[djogi::djogi_test(sync_models = [WindowElephant])]
async fn rank_and_dense_rank_handle_ties_differently(mut ctx: djogi::DjogiContext) {
    seed_elephants(
        &mut ctx,
        &[(9, 100, "tie-a"), (9, 100, "tie-b"), (9, 90, "next")],
    )
    .await;

    let mut ranks: Vec<(WindowElephant, i64)> = WindowElephant::objects()
        .annotate(|e| {
            Rank::new()
                .partition_by(e.herd_id())
                .order_by(e.score().desc())
                .alias("rank")
        })
        .fetch_all(&mut ctx)
        .await
        .expect("rank query must execute");
    ranks.sort_by_key(|(elephant, rank)| (-elephant.score, *rank, elephant.label.clone()));
    let rank_values: Vec<i64> = ranks.iter().map(|(_, rank)| *rank).collect();

    let mut dense_ranks: Vec<(WindowElephant, i64)> = WindowElephant::objects()
        .annotate(|e| {
            DenseRank::new()
                .partition_by(e.herd_id())
                .order_by(e.score().desc())
                .alias("dense_rank")
        })
        .fetch_all(&mut ctx)
        .await
        .expect("dense_rank query must execute");
    dense_ranks.sort_by_key(|(elephant, rank)| (-elephant.score, *rank, elephant.label.clone()));
    let dense_rank_values: Vec<i64> = dense_ranks.iter().map(|(_, rank)| *rank).collect();

    assert_eq!(rank_values, vec![1, 1, 3]);
    assert_eq!(dense_rank_values, vec![1, 1, 2]);
}

#[djogi::djogi_test(sync_models = [WindowElephant])]
async fn a_qualify_alias_naming_a_model_column_is_refused(mut ctx: djogi::DjogiContext) {
    seed_elephants(&mut ctx, &[(1, 100, "a1"), (1, 90, "a2")]).await;

    // The condition comes from a window function outside the annotation
    // tuple, aliased like the model's `score`: the outer `WHERE score <= $n`
    // would compare the column, not a window annotation, so the terminal
    // refuses it before any SQL.
    let refused = WindowElephant::objects()
        .annotate(|e| RowNumber::new().order_by(e.score().desc()).alias("rank"))
        .qualify(|_| {
            RowNumber::new()
                .order_by(WindowElephantFields.score().desc())
                .alias("score")
                .lte(1)
        })
        .fetch_all(&mut ctx)
        .await;
    match refused {
        Err(djogi::DjogiError::Validation(message)) => {
            assert!(message.contains("`score`"), "{message}");
        }
        other => panic!("expected the `score` qualify refused, got {other:?}"),
    }

    // Qualifying on the annotation itself runs.
    let top: Vec<(WindowElephant, i64)> = WindowElephant::objects()
        .annotate(|e| RowNumber::new().order_by(e.score().desc()).alias("rank"))
        .qualify(|rank| rank.lte(1))
        .fetch_all(&mut ctx)
        .await
        .expect("qualify on the annotation");
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].0.label, "a1");
}

/// The statement's `ORDER BY` may name an annotation's alias: PostgreSQL
/// resolves a bare `ORDER BY` name against the select list first. Here the
/// ordering comes from another model's `ranked` field, which the elephants'
/// table does not have.
#[djogi::djogi_test(sync_models = [WindowElephant])]
async fn ordering_by_an_annotation_alias_runs(mut ctx: djogi::DjogiContext) {
    seed_elephants(&mut ctx, &[(1, 30, "c"), (1, 10, "a"), (1, 20, "b")]).await;
    let ranked = <RankLabel as djogi::model::Model>::Fields::default()
        .ranked()
        .desc();
    let rows: Vec<(WindowElephant, i64)> = WindowElephant::objects()
        .order_by(move |_| ranked)
        .annotate(|e| Rank::new().order_by(e.score().asc()).alias("ranked"))
        .fetch_all(&mut ctx)
        .await
        .expect("ordering by the annotation's alias runs");
    let order: Vec<(String, i64)> = rows
        .into_iter()
        .map(|(elephant, rank)| (elephant.label, rank))
        .collect();
    assert_eq!(
        order,
        vec![
            ("c".to_string(), 3),
            ("b".to_string(), 2),
            ("a".to_string(), 1)
        ]
    );
}

/// A colliding qualify alias is refused whatever the input: an empty
/// `none()` queryset gets the same refusal, before its empty-input return,
/// on the ordinary and the pair annotation terminals.
#[djogi::djogi_test(sync_models = [WindowElephant])]
async fn a_colliding_qualify_alias_is_refused_on_empty_input(mut ctx: djogi::DjogiContext) {
    let colliding = || {
        RowNumber::new()
            .order_by(WindowElephantFields.score().desc())
            .alias("score")
            .lte(1)
    };
    let ordinary = WindowElephant::objects()
        .none()
        .annotate(|e| RowNumber::new().order_by(e.score().desc()).alias("rank"))
        .qualify(move |_| colliding())
        .fetch_all(&mut ctx)
        .await;
    match ordinary {
        Err(djogi::DjogiError::Validation(message)) => {
            assert!(message.contains("`score`"), "{message}");
        }
        other => panic!("expected the `score` qualify refused on none(), got {other:?}"),
    }
    let pair_colliding = || {
        RowNumber::new()
            .order_by(WindowElephantFields.score().desc())
            .alias("l_score")
            .lte(1)
    };
    let pair = WindowElephant::objects()
        .none()
        .self_pairs()
        .annotate(|_, _| RowNumber::new().alias("rank"))
        .qualify(move |_| pair_colliding())
        .fetch_all(&mut ctx)
        .await;
    match pair {
        Err(djogi::DjogiError::Validation(message)) => {
            assert!(message.contains("l_score"), "{message}");
        }
        other => panic!("expected the `l_score` qualify refused on none(), got {other:?}"),
    }
}

/// The pair terminal compares a qualify alias with the pair's column
/// aliases as PostgreSQL reads them, truncated to 63 bytes, before its
/// empty-input return.
#[djogi::djogi_test(sync_models = [LongNamedElephant])]
async fn a_qualify_alias_matching_a_truncated_pair_column_is_refused_on_empty_input(
    mut ctx: djogi::DjogiContext,
) {
    let refused = LongNamedElephant::objects()
        .none()
        .self_pairs()
        .annotate(|_, _| RowNumber::new().alias("rank"))
        .qualify(move |_| RowNumber::new().alias(TRUNCATED_L).lte(1))
        .fetch_all(&mut ctx)
        .await;
    match refused {
        Err(djogi::DjogiError::Validation(message)) => {
            assert!(message.contains(TRUNCATED_L), "{message}");
        }
        other => panic!("expected the truncated pair alias refused on none(), got {other:?}"),
    }
}
