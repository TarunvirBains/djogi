// Every terminal that reads or writes a model's table applies the tenant of
// the attached auth context before its statement runs.
//
// Each case opens its own transaction, attaches an auth context, runs one
// terminal as the transaction's first statement and asserts the context
// recorded the tenant. Two unit tests fail when a statement is added
// without the setup: `query::tenant_setup_tests` for the library and
// `every_generated_statement_follows_tenant_setup` for generated methods.

use djogi::auth::AuthContext;
use djogi::prelude::*;
use futures::StreamExt;

#[model(
    table = "tenant_setup_items",
    pk = HeerId,
    tenant_key = "org_id",
    tree_edge = "parent_id"
)]
#[derive(Debug, Clone)]
pub struct Item {
    #[field(expose(public))]
    pub org_id: String,
    #[field(expose(public))]
    pub rank: i32,
    pub parent_id: Option<ForeignKey<Item>>,
}

/// Carries no tenant key; statements on it can still read `Item`.
#[model(table = "tenant_setup_labels", pk = HeerId, idempotency_key = "name")]
#[derive(Debug, Clone)]
pub struct Label {
    #[field(expose(public), unique)]
    pub name: String,
}

fn auth(tenant: &str) -> AuthContext {
    AuthContext::new(HeerId::from_i64(1).expect("user id")).with_tenant(tenant)
}

fn some_id() -> HeerId {
    HeerId::from_i64(1).expect("item id")
}

fn item() -> Item {
    Item {
        org_id: "org_a".into(),
        ..Default::default()
    }
}

/// Run each terminal as the first statement of its own transaction and
/// assert it applied the tenant. A terminal that finds no row where it
/// needs one (`fetch_one`) returns an error after its statement ran, so
/// only the tenant is asserted.
macro_rules! assert_each_applies_tenant {
    ($ctx:ident, $($name:literal => |$tx:ident| $call:expr;)+) => {$({
        let mut transaction = $ctx.begin().await.expect("begin");
        transaction.set_auth(auth("org_a"));
        {
            let $tx = &mut transaction;
            let _ = $call.await;
        }
        assert_eq!(
            transaction.applied_tenant_id(),
            Some("org_a"),
            "{} ran without applying the tenant",
            $name,
        );
        transaction.rollback().await.expect("rollback");
    })+};
}

#[djogi::djogi_test(sync_models = [Item, Label])]
async fn read_terminals_apply_the_tenant(mut ctx: djogi::DjogiContext) {
    assert_each_applies_tenant!(ctx,
        "fetch_all" => |tx| Item::objects().fetch_all(tx);
        "fetch_one" => |tx| Item::objects().fetch_one(tx);
        "first" => |tx| Item::objects().first(tx);
        "count" => |tx| Item::objects().count(tx);
        "exists" => |tx| Item::objects().exists(tx);
        "in_bulk" => |tx| Item::objects().in_bulk(tx, vec![some_id()]);
        "fetch_all_prefetched" => |tx| Item::objects().fetch_all_prefetched(tx);
        "fetch_all_joined" => |tx| Item::objects()
            .select_related(ItemRelated::parent())
            .fetch_all_joined(tx);
        "stream" => |tx| async {
            let mut rows = Item::objects().stream(tx).await.expect("stream");
            while rows.next().await.is_some() {}
        };
        "aggregate" => |tx| Item::objects().aggregate(|f| f.rank().sum()).fetch_one(tx);
        "annotate" => |tx| Item::objects().annotate(|f| f.rank().sum()).fetch_all(tx);
        "group_by" => |tx| Item::objects()
            .group_by(|f| f.rank())
            .annotate(|f| f.id().count())
            .fetch_all(tx);
        "self_pairs fetch_all" => |tx| Item::objects().self_pairs().fetch_all(tx);
        "self_pairs count" => |tx| Item::objects().self_pairs().count(tx);
        "self_pairs annotate" => |tx| Item::objects()
            .self_pairs()
            .annotate(|left, _| {
                RowNumber::new()
                    .partition_by_pair(PairSide::Left, left.id())
                    .alias("pair_row")
            })
            .fetch_all(tx);
        "union fetch_all" => |tx| Item::objects().union(Item::objects()).fetch_all(tx);
        "union first" => |tx| Item::objects().union(Item::objects()).first(tx);
        "union count" => |tx| Item::objects().union(Item::objects()).count(tx);
        "tree_descendants fetch_all" => |tx| Item::tree_descendants(some_id())
            .expect("tree edge")
            .fetch_all(tx);
        "tree_descendants fetch_all_with_paths" => |tx| Item::tree_descendants(some_id())
            .expect("tree edge")
            .fetch_all_with_paths(tx);
        "tree_ancestors first" => |tx| Item::tree_ancestors(some_id())
            .expect("tree edge")
            .first(tx);
        "tree_ancestors count" => |tx| Item::tree_ancestors(some_id())
            .expect("tree edge")
            .count(tx);
        "full_ancestors exists" => |tx| Item::full_ancestors(some_id()).exists(tx);
        "cte" => |tx| Item::objects()
            .with("ranked", Item::objects())
            .and_then(|q| q.from_cte("ranked"))
            .expect("cte")
            .fetch_all(tx);
        "join_lateral" => |tx| Label::objects()
            .join_lateral(Item::objects().limit(1))
            .fetch_all(tx);
        "visage fetch_all" => |tx| ItemPublic::filter(|f| f.rank().gt(0)).fetch_all(tx);
        "visage fetch_one" => |tx| ItemPublic::filter(|f| f.rank().gt(0)).fetch_one(tx);
        "visage first" => |tx| ItemPublic::filter(|f| f.rank().gt(0)).first(tx);
        "visage count" => |tx| ItemPublic::filter(|f| f.rank().gt(0)).count(tx);
        "visage exists" => |tx| ItemPublic::filter(|f| f.rank().gt(0)).exists(tx);
    );
}

#[djogi::djogi_test(sync_models = [Item])]
async fn write_terminals_apply_the_tenant(mut ctx: djogi::DjogiContext) {
    assert_each_applies_tenant!(ctx,
        "create" => |tx| Item::create(tx, item());
        "bulk_create" => |tx| Item::bulk_create(tx, vec![item()]);
        "get" => |tx| Item::get(tx, some_id());
        "update" => |tx| Item::objects().update(|f| f.rank().set(2)).execute(tx);
        "delete" => |tx| Item::objects().delete(tx);
    );
}

fn label() -> Label {
    Label {
        name: "a".into(),
        ..Default::default()
    }
}

/// The methods generated for a model without a tenant key.
#[djogi::djogi_test(sync_models = [Label])]
async fn generated_methods_of_an_untenanted_model_apply_the_tenant(mut ctx: djogi::DjogiContext) {
    assert_each_applies_tenant!(ctx,
        "get" => |tx| Label::get(tx, some_id());
        "refresh_from_db" => |tx| async { label().refresh_from_db(tx).await };
        "relation fetch" => |tx| async { ForeignKey::<Label>::new(some_id()).fetch(tx).await };
        "create" => |tx| Label::create(tx, label());
        "create_with_id" => |tx| Label::create_with_id(tx, some_id(), label());
        "create_or_find" => |tx| Label::create_or_find(tx, label());
        "save" => |tx| async { label().save(tx).await };
        "update_returning_pair" => |tx| label().update_returning_pair(tx);
        "delete" => |tx| label().delete(tx);
        "delete_returning" => |tx| label().delete_returning(tx);
        "bulk_create" => |tx| Label::bulk_create(tx, vec![label()]);
        "bulk_upsert" => |tx| Label::bulk_upsert(tx, vec![label()], &["name"]);
        "bulk_update" => |tx| {
            Label::bulk_update(tx, vec![some_id()], |f| f.name().set("b".to_string()))
        };
    );
}

/// The root model of a statement need not be the tenant-keyed one: a
/// subquery on a tenant-keyed table is filtered by the same setting.
#[djogi::djogi_test(sync_models = [Item, Label])]
async fn a_query_on_an_untenanted_model_applies_the_tenant(mut ctx: djogi::DjogiContext) {
    assert_each_applies_tenant!(ctx,
        "filter with a subquery" => |tx| Label::objects()
            .filter_expr(|_| djogi::expr::Exists::new(Item::objects()).as_expr())
            .fetch_all(tx);
        "aggregate" => |tx| Label::objects().aggregate(|f| f.id().count()).fetch_one(tx);
        "visage count" => |tx| LabelPublic::filter(|f| f.name().eq("a".to_string())).count(tx);
    );

    // A changed or removed tenant takes effect before the next statement.
    let mut tx = ctx.begin().await.expect("begin");
    tx.set_auth(auth("org_a"));
    Label::objects().count(&mut tx).await.expect("first count");
    tx.set_auth(auth("org_b"));
    Label::objects().count(&mut tx).await.expect("second count");
    assert_eq!(tx.applied_tenant_id(), Some("org_b"));
    tx.set_auth(AuthContext::new(HeerId::from_i64(1).expect("user id")));
    Label::objects().count(&mut tx).await.expect("third count");
    assert_eq!(tx.applied_tenant_id(), None);
    tx.rollback().await.expect("rollback");
}

/// Without an auth context a tenant set by hand stays in effect.
#[djogi::djogi_test(sync_models = [Item])]
async fn a_tenant_set_by_hand_survives_without_auth(mut ctx: djogi::DjogiContext) {
    let mut tx = ctx.begin().await.expect("begin");
    tx.set_tenant("org_manual").await.expect("set tenant");
    Item::objects()
        .aggregate(|f| f.rank().count())
        .fetch_one(&mut tx)
        .await
        .expect("aggregate");
    assert_eq!(tx.applied_tenant_id(), Some("org_manual"));
    tx.rollback().await.expect("rollback");
}
