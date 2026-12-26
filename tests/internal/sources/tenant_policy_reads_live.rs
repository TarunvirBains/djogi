// Statements under a real row policy and a restricted role: the first
// statement of a transaction sees the caller's rows, and a statement after
// the auth context changed sees only the new tenant's.

use djogi::auth::AuthContext;
use djogi::prelude::*;

#[model(table = "policy_reads_item", pk = HeerId, tenant_key = "org_id")]
#[derive(Debug, Clone)]
pub struct PolicyItem {
    #[field(expose(public))]
    pub org_id: i64,
    #[field(expose(public))]
    pub amount: i64,
}

/// One row, shared by every tenant.
#[model(table = "policy_reads_shared", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct SharedRow {
    pub name: String,
}

/// Its table has the same policy, but the model declares no tenant key.
#[model(table = "policy_reads_unkeyed", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct UnkeyedItem {
    pub org_id: i64,
    pub title: String,
}

/// Tenant 1000 owns amounts 1 and 2; tenant 2000 owns 10.
async fn seed(ctx: &mut DjogiContext) {
    for (org_id, amount) in [(1000, 1), (1000, 2), (2000, 10)] {
        PolicyItem::create(
            ctx,
            PolicyItem {
                org_id,
                amount,
                ..Default::default()
            },
        )
        .await
        .expect("seed item");
    }
    SharedRow::create(
        ctx,
        SharedRow {
            name: "shared".into(),
            ..Default::default()
        },
    )
    .await
    .expect("seed shared row");
    for sql in [
        "ALTER TABLE policy_reads_item ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE policy_reads_item FORCE ROW LEVEL SECURITY",
        "CREATE POLICY policy_reads_iso ON policy_reads_item \
         USING (org_id = NULLIF(current_setting('app.tenant_id', true), '')::bigint)",
    ] {
        ctx.raw_execute(sql, &[]).await.expect("policy");
    }
    ensure_restricted_role(ctx).await;
    ctx.raw_execute(
        "GRANT SELECT ON policy_reads_item, policy_reads_shared TO djogi_rls_test_user",
        &[],
    )
    .await
    .expect("grant");
}

async fn ensure_restricted_role(ctx: &mut DjogiContext) {
    djogi::testing::ensure_test_role(ctx, "djogi_rls_test_user")
        .await
        .expect("create role");
    ctx.raw_execute("GRANT USAGE ON SCHEMA public TO djogi_rls_test_user", &[])
        .await
        .expect("grant");
}

fn auth(tenant: &str) -> AuthContext {
    AuthContext::new(HeerId::from_i64(1).expect("user id")).with_tenant(tenant)
}

async fn restricted(ctx: &mut DjogiContext, tenant: &str) -> DjogiContext {
    let mut tx = ctx.begin().await.expect("begin");
    tx.raw_execute("SET LOCAL ROLE djogi_rls_test_user", &[])
        .await
        .expect("set role");
    tx.set_auth(auth(tenant));
    tx
}

async fn row_count(tx: &mut DjogiContext) -> i64 {
    PolicyItem::objects()
        .aggregate(|f| f.id().count())
        .fetch_one(tx)
        .await
        .expect("aggregate")
}

#[djogi::djogi_test(sync_models = [PolicyItem, SharedRow])]
async fn an_aggregate_reads_the_current_tenants_rows(mut ctx: DjogiContext) {
    seed(&mut ctx).await;
    let mut tx = restricted(&mut ctx, "1000").await;
    assert_eq!(row_count(&mut tx).await, 2, "first statement");
    tx.set_auth(auth("2000"));
    assert_eq!(row_count(&mut tx).await, 1, "after the tenant changed");
    tx.set_auth(AuthContext::new(HeerId::from_i64(1).expect("user id")));
    assert_eq!(row_count(&mut tx).await, 0, "after the tenant was removed");
    tx.rollback().await.expect("rollback");
}

#[djogi::djogi_test(sync_models = [PolicyItem, SharedRow])]
async fn a_visage_reads_the_current_tenants_rows(mut ctx: DjogiContext) {
    seed(&mut ctx).await;
    let amounts = |rows: Vec<PolicyItemPublic>| {
        let mut amounts: Vec<i64> = rows.into_iter().map(|row| row.amount).collect();
        amounts.sort_unstable();
        amounts
    };
    let mut tx = restricted(&mut ctx, "1000").await;
    let rows = PolicyItemPublic::filter(|f| f.amount().gt(0))
        .fetch_all(&mut tx)
        .await
        .expect("visage read");
    assert_eq!(amounts(rows), [1, 2], "first statement");
    tx.set_auth(auth("2000"));
    let rows = PolicyItemPublic::filter(|f| f.amount().gt(0))
        .fetch_all(&mut tx)
        .await
        .expect("visage read");
    assert_eq!(amounts(rows), [10], "after the tenant changed");
    tx.rollback().await.expect("rollback");
}

/// The statement's root model has no tenant key; the table its subquery
/// reads does.
#[djogi::djogi_test(sync_models = [PolicyItem, SharedRow])]
async fn a_subquery_reads_the_current_tenants_rows(mut ctx: DjogiContext) {
    seed(&mut ctx).await;
    let large_item_exists = || {
        SharedRow::objects().filter_expr(|_| {
            djogi::expr::Exists::new(PolicyItem::objects().filter(|f| f.amount().eq(10))).as_expr()
        })
    };
    let mut tx = restricted(&mut ctx, "2000").await;
    let visible = large_item_exists().count(&mut tx).await.expect("count");
    assert_eq!(visible, 1, "the caller's own row, in the first statement");
    tx.set_auth(auth("1000"));
    let visible = large_item_exists().count(&mut tx).await.expect("count");
    assert_eq!(visible, 0, "the previous tenant's row");
    tx.rollback().await.expect("rollback");
}

/// One row of `policy_reads_unkeyed`, owned by tenant 1000.
async fn seed_unkeyed(ctx: &mut DjogiContext) -> UnkeyedItem {
    let row = UnkeyedItem::create(
        ctx,
        UnkeyedItem {
            org_id: 1000,
            title: "first".into(),
            ..Default::default()
        },
    )
    .await
    .expect("seed unkeyed item");
    ensure_restricted_role(ctx).await;
    for sql in [
        "ALTER TABLE policy_reads_unkeyed ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE policy_reads_unkeyed FORCE ROW LEVEL SECURITY",
        "CREATE POLICY policy_reads_unkeyed_iso ON policy_reads_unkeyed \
         USING (org_id = NULLIF(current_setting('app.tenant_id', true), '')::bigint)",
        "GRANT SELECT, UPDATE, DELETE ON policy_reads_unkeyed TO djogi_rls_test_user",
    ] {
        ctx.raw_execute(sql, &[]).await.expect("policy");
    }
    row
}

/// A restricted transaction that has read the row as its owner and then
/// switched to tenant 2000.
async fn switched_away_from(ctx: &mut DjogiContext, row: &UnkeyedItem) -> DjogiContext {
    let mut tx = restricted(ctx, "1000").await;
    tx.set_tenant("1000").await.expect("set tenant");
    UnkeyedItem::get(&mut tx, row.id)
        .await
        .expect("the owner reads its row");
    tx.set_auth(auth("2000"));
    tx
}

#[djogi::djogi_test(sync_models = [UnkeyedItem])]
async fn get_on_an_unkeyed_model_follows_the_tenant(mut ctx: DjogiContext) {
    let row = seed_unkeyed(&mut ctx).await;
    let mut tx = switched_away_from(&mut ctx, &row).await;
    let read = UnkeyedItem::get(&mut tx, row.id).await;
    assert!(matches!(read, Err(DjogiError::NotFound { .. })), "{read:?}");
    tx.rollback().await.expect("rollback");
}

#[djogi::djogi_test(sync_models = [UnkeyedItem])]
async fn refresh_and_relation_fetch_follow_the_tenant(mut ctx: DjogiContext) {
    let row = seed_unkeyed(&mut ctx).await;
    let mut tx = switched_away_from(&mut ctx, &row).await;
    let refreshed = row.refresh_from_db(&mut tx).await;
    assert!(
        matches!(refreshed, Err(DjogiError::NotFound { .. })),
        "{refreshed:?}"
    );
    tx.rollback().await.expect("rollback");

    let mut tx = switched_away_from(&mut ctx, &row).await;
    let fetched = ForeignKey::<UnkeyedItem>::new(row.id).fetch(&mut tx).await;
    assert!(
        matches!(fetched, Err(DjogiError::NotFound { .. })),
        "{fetched:?}"
    );
    tx.rollback().await.expect("rollback");
}

#[djogi::djogi_test(sync_models = [UnkeyedItem])]
async fn save_on_an_unkeyed_model_follows_the_tenant(mut ctx: DjogiContext) {
    let row = seed_unkeyed(&mut ctx).await;
    let mut tx = switched_away_from(&mut ctx, &row).await;
    let mut changed = row.clone();
    changed.title = "overwritten".into();
    let saved = changed.save(&mut tx).await;
    assert!(saved.is_err(), "the previous tenant's row was saved");
    tx.commit().await.expect("commit");
    let stored = UnkeyedItem::get(&mut ctx, row.id).await.expect("stored");
    assert_eq!(stored.title, "first");
}

#[djogi::djogi_test(sync_models = [UnkeyedItem])]
async fn delete_on_an_unkeyed_model_follows_the_tenant(mut ctx: DjogiContext) {
    let row = seed_unkeyed(&mut ctx).await;
    let mut tx = switched_away_from(&mut ctx, &row).await;
    // The row is not visible, so the statement deletes nothing.
    row.clone().delete(&mut tx).await.expect("delete");
    tx.commit().await.expect("commit");
    UnkeyedItem::get(&mut ctx, row.id)
        .await
        .expect("the previous tenant's row is still there");
}
