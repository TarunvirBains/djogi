// A `none()` queryset has no rows wherever it is used: streamed,
// aggregated, grouped, or as part of another statement.

use djogi::prelude::*;
use futures::StreamExt;

#[model(table = "none_queryset_items", pk = HeerId, tree_edge = "parent_id")]
#[derive(Debug, Clone)]
pub struct Item {
    pub rank: i32,
    pub parent_id: Option<ForeignKey<Item>>,
}

async fn seed(ctx: &mut DjogiContext) -> Item {
    let root = Item::create(
        ctx,
        Item {
            rank: 1,
            ..Default::default()
        },
    )
    .await
    .expect("root");
    Item::create(
        ctx,
        Item {
            rank: 2,
            parent_id: Some(ForeignKey::new(root.id)),
            ..Default::default()
        },
    )
    .await
    .expect("child");
    root
}

#[djogi::djogi_test(sync_models = [Item])]
async fn a_none_queryset_streams_and_folds_no_rows(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    let mut tx = ctx.begin().await.expect("begin");
    let streamed = Item::objects()
        .none()
        .stream(&mut tx)
        .await
        .expect("stream")
        .count()
        .await;
    assert_eq!(streamed, 0, "stream");
    tx.rollback().await.expect("rollback");

    let counted: i64 = Item::objects()
        .none()
        .aggregate(|f| f.id().count())
        .fetch_one(&mut ctx)
        .await
        .expect("aggregate");
    assert_eq!(counted, 0, "aggregate");

    let groups = Item::objects()
        .none()
        .group_by(|f| f.rank())
        .annotate(|f| f.id().count())
        .fetch_all(&mut ctx)
        .await
        .expect("group_by");
    assert!(groups.is_empty(), "group_by: {groups:?}");
}

#[djogi::djogi_test(sync_models = [Item])]
async fn a_none_queryset_inside_another_statement_has_no_rows(mut ctx: DjogiContext) {
    seed(&mut ctx).await;

    let matched = Item::objects()
        .filter_expr(|_| djogi::expr::Exists::new(Item::objects().none()).as_expr())
        .count(&mut ctx)
        .await
        .expect("exists filter");
    assert_eq!(matched, 0, "Exists");

    let outer_none = Item::objects()
        .none()
        .join_lateral(Item::objects().limit(1))
        .fetch_all(&mut ctx)
        .await
        .expect("lateral outer");
    assert!(outer_none.is_empty(), "lateral outer: {outer_none:?}");

    let inner_none = Item::objects()
        .left_join_lateral(Item::objects().none())
        .fetch_all(&mut ctx)
        .await
        .expect("lateral inner");
    assert_eq!(inner_none.len(), 2);
    assert!(inner_none.iter().all(|(_, inner)| inner.is_none()));
}

#[djogi::djogi_test(sync_models = [Item])]
async fn a_tree_query_on_a_none_queryset_reaches_nothing(mut ctx: DjogiContext) {
    let root = seed(&mut ctx).await;
    let walk = || {
        Item::objects()
            .none()
            .tree_descendants(ItemRelated::parent(), root.id)
    };
    assert!(walk().fetch_all(&mut ctx).await.expect("rows").is_empty());
    let paths = walk().fetch_all_with_paths(&mut ctx).await.expect("paths");
    assert!(paths.is_empty());
    assert!(walk().first(&mut ctx).await.expect("first").is_none());
    assert_eq!(walk().count(&mut ctx).await.expect("count"), 0);
    assert!(!walk().exists(&mut ctx).await.expect("exists"));
    let up = Item::objects()
        .none()
        .tree_ancestors(ItemRelated::parent(), root.id)
        .count(&mut ctx)
        .await
        .expect("ancestors");
    assert_eq!(up, 0);
}
