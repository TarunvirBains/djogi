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

/// Each of its hooks works as tenant 2000 and then puts the caller's auth
/// context back.
#[model(table = "policy_reads_hooked", pk = Serial, tenant_key = "org_id", hooks)]
#[derive(Debug, Clone)]
pub struct HookedItem {
    pub org_id: i64,
    pub amount: i64,
}

async fn work_as_another_tenant(ctx: &mut DjogiContext) -> Result<(), DjogiError> {
    let Some(callers) = ctx.auth().cloned() else {
        return Ok(());
    };
    ctx.set_auth(auth("2000"));
    HookedItem::objects().count(ctx).await?;
    ctx.set_auth(callers);
    Ok(())
}

impl djogi::hooks::ModelHooks for HookedItem {
    async fn before_create(&mut self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
    async fn after_create(&self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
    async fn before_save(&mut self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
    async fn after_save(&self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
    async fn before_delete(&mut self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
    async fn after_delete(&self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        work_as_another_tenant(ctx).await
    }
}

/// One row per tenant, under a policy that limits reads and writes alike.
/// Returns tenant 1000's row and tenant 2000's row.
async fn seed_hooked(ctx: &mut DjogiContext) -> (HookedItem, HookedItem) {
    let mut rows = Vec::new();
    for org_id in [1000, 2000] {
        let row = HookedItem {
            org_id,
            amount: 1,
            ..Default::default()
        };
        rows.push(HookedItem::create(ctx, row).await.expect("seed hooked item"));
    }
    ensure_restricted_role(ctx).await;
    for sql in [
        "ALTER TABLE policy_reads_hooked ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE policy_reads_hooked FORCE ROW LEVEL SECURITY",
        "CREATE POLICY policy_reads_hooked_iso ON policy_reads_hooked \
         USING (org_id = NULLIF(current_setting('app.tenant_id', true), '')::bigint)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON policy_reads_hooked TO djogi_rls_test_user",
        "GRANT USAGE ON SEQUENCE policy_reads_hooked_id_seq TO djogi_rls_test_user",
    ] {
        ctx.raw_execute(sql, &[]).await.expect("policy");
    }
    let others = rows.pop().expect("tenant 2000 row");
    let own = rows.pop().expect("tenant 1000 row");
    (own, others)
}

async fn applied_setting(tx: &mut DjogiContext) -> String {
    tx.raw_scalar::<String>("SELECT current_setting('app.tenant_id', true)", &[])
        .await
        .expect("read the setting")
}

/// Every stored row, read by the table's owner without a tenant.
async fn stored(ctx: &mut DjogiContext) -> Vec<(i64, i64)> {
    let mut rows: Vec<(i64, i64)> = HookedItem::objects()
        .fetch_all(ctx)
        .await
        .expect("read rows")
        .into_iter()
        .map(|row| (row.org_id, row.amount))
        .collect();
    rows.sort_unstable();
    rows
}

#[djogi::djogi_test(sync_models = [HookedItem])]
async fn create_writes_as_the_callers_tenant_after_its_hooks(mut ctx: DjogiContext) {
    seed_hooked(&mut ctx).await;
    let item = |org_id| HookedItem {
        org_id,
        amount: 7,
        ..Default::default()
    };

    let mut tx = restricted(&mut ctx, "1000").await;
    HookedItem::create(&mut tx, item(1000))
        .await
        .expect("the caller creates its own row");
    assert_eq!(applied_setting(&mut tx).await, "1000", "after after_create");
    let foreign = HookedItem::create(&mut tx, item(2000)).await;
    assert!(foreign.is_err(), "a row was created for another tenant");
    tx.rollback().await.expect("rollback");
}

#[djogi::djogi_test(sync_models = [HookedItem])]
async fn save_writes_as_the_callers_tenant_after_its_hooks(mut ctx: DjogiContext) {
    let (mut own, mut others) = seed_hooked(&mut ctx).await;
    let mut tx = restricted(&mut ctx, "1000").await;
    own.amount = 5;
    own.save(&mut tx).await.expect("the caller saves its own row");
    assert_eq!(applied_setting(&mut tx).await, "1000", "after after_save");
    others.amount = 9;
    let saved = others.save(&mut tx).await;
    assert!(saved.is_err(), "another tenant's row was saved");
    tx.commit().await.expect("commit");
    assert_eq!(stored(&mut ctx).await, [(1000, 5), (2000, 1)]);
}

#[djogi::djogi_test(sync_models = [HookedItem])]
async fn delete_writes_as_the_callers_tenant_after_its_hooks(mut ctx: DjogiContext) {
    let (own, others) = seed_hooked(&mut ctx).await;
    let mut tx = restricted(&mut ctx, "1000").await;
    own.delete(&mut tx).await.expect("the caller deletes its row");
    assert_eq!(applied_setting(&mut tx).await, "1000", "after after_delete");
    // The row is not visible, so the statement deletes nothing.
    others.delete(&mut tx).await.expect("delete");
    tx.commit().await.expect("commit");
    assert_eq!(stored(&mut ctx).await, [(2000, 1)]);
}

#[djogi::djogi_test(sync_models = [HookedItem])]
async fn update_returning_pair_writes_as_the_callers_tenant(mut ctx: DjogiContext) {
    let (mut own, mut others) = seed_hooked(&mut ctx).await;
    let mut tx = restricted(&mut ctx, "1000").await;
    own.amount = 5;
    let pair = own
        .update_returning_pair(&mut tx)
        .await
        .expect("the caller updates its own row");
    assert_eq!((pair.old.amount, pair.new.amount), (1, 5));
    assert_eq!(applied_setting(&mut tx).await, "1000", "after after_save");
    others.amount = 9;
    let updated = others.update_returning_pair(&mut tx).await;
    assert!(
        matches!(updated, Err(DjogiError::NotFound { .. })),
        "{updated:?}"
    );
    tx.commit().await.expect("commit");
    assert_eq!(stored(&mut ctx).await, [(1000, 5), (2000, 1)]);
}

#[djogi::djogi_test(sync_models = [HookedItem])]
async fn delete_returning_writes_as_the_callers_tenant(mut ctx: DjogiContext) {
    let (own, others) = seed_hooked(&mut ctx).await;
    let mut tx = restricted(&mut ctx, "1000").await;
    own.delete_returning(&mut tx)
        .await
        .expect("the caller deletes its own row");
    assert_eq!(applied_setting(&mut tx).await, "1000", "after after_delete");
    let deleted = others.delete_returning(&mut tx).await;
    assert!(
        matches!(deleted, Err(DjogiError::NotFound { .. })),
        "{deleted:?}"
    );
    tx.commit().await.expect("commit");
    assert_eq!(stored(&mut ctx).await, [(2000, 1)]);
}

#[model(table = "policy_reads_club", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct PolicyClub {
    pub name: String,
}

#[model(table = "policy_reads_member", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct PolicyMember {
    pub name: String,
}

#[model(table = "policy_reads_membership", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct PolicyMembership {
    pub club_id: ForeignKey<PolicyClub>,
    pub member_id: ForeignKey<PolicyMember>,
}

djogi::many_to_many!(
    PolicyClub,
    PolicyMember,
    through = PolicyMembership,
    this_fk = club_id,
    that_fk = member_id,
    relation = "members",
);

#[djogi::djogi_test(sync_models = [PolicyClub, PolicyMember, PolicyMembership])]
async fn many_to_many_skips_targets_a_row_policy_hides(mut ctx: DjogiContext) {
    let club = PolicyClub::create(
        &mut ctx,
        PolicyClub {
            name: "club".into(),
            ..Default::default()
        },
    )
    .await
    .expect("create club");
    for name in ["shown", "withheld"] {
        let member = PolicyMember {
            name: name.into(),
            ..Default::default()
        };
        let member = PolicyMember::create(&mut ctx, member)
            .await
            .expect("create member");
        let membership = PolicyMembership {
            id: <HeerId as PrimaryKey>::sentinel(),
            created_at: djogi::DateTime::UNIX_EPOCH,
            updated_at: djogi::DateTime::UNIX_EPOCH,
            club_id: ForeignKey::new(club.id),
            member_id: ForeignKey::new(member.id),
        };
        PolicyMembership::create(&mut ctx, membership)
            .await
            .expect("create membership");
    }
    ensure_restricted_role(&mut ctx).await;
    for sql in [
        "ALTER TABLE policy_reads_member ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY policy_reads_member_shown ON policy_reads_member \
         USING (name <> 'withheld')",
        "GRANT SELECT ON policy_reads_club, policy_reads_member, policy_reads_membership \
         TO djogi_rls_test_user",
    ] {
        ctx.raw_execute(sql, &[]).await.expect("policy");
    }
    let mut tx = ctx.begin().await.expect("begin");
    tx.raw_execute("SET LOCAL ROLE djogi_rls_test_user", &[])
        .await
        .expect("set role");
    let members = club.members(&mut tx).await.expect("members");
    let names: Vec<_> = members.iter().map(|member| member.name.as_str()).collect();
    assert_eq!(names, ["shown"]);
    tx.rollback().await.expect("rollback");
}
