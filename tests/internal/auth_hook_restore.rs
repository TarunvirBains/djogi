use djogi::auth::AuthContext;
use djogi::prelude::*;

#[model(
    table = "tenant_hook_posts",
    pk = HeerId,
    tenant_key = "org_id",
    hooks
)]
#[derive(Debug, Clone)]
pub struct TenantHookPost {
    pub org_id: String,
    pub title: String,
}

impl djogi::hooks::ModelHooks for TenantHookPost {
    async fn before_save(
        &mut self,
        _ctx: &mut djogi::DjogiContext,
    ) -> Result<(), djogi::DjogiError> {
        Err(djogi::DjogiError::Validation(
            "before_save abort".to_string(),
        ))
    }

    async fn before_delete(
        &mut self,
        _ctx: &mut djogi::DjogiContext,
    ) -> Result<(), djogi::DjogiError> {
        Err(djogi::DjogiError::Validation(
            "before_delete abort".to_string(),
        ))
    }
}

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#473): no typed GUC-reading API; raw SQL reads current_setting('app.tenant_id')
// so the two test functions that call this helper can probe session state without a top-level use import
async fn current_tenant_guc(ctx: &mut djogi::DjogiContext) -> Option<String> {
    let rows = ctx
        .raw_rows("SELECT current_setting('app.tenant_id', true)", &[])
        .await
        .expect("query current tenant guc");
    rows.into_iter()
        .next()
        .expect("single row")
        .try_get::<usize, Option<String>>(0)
        .expect("decode current tenant guc")
}

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#473): no typed GUC-reading API; raw SQL probes current_setting('app.tenant_id')
// to verify tenant scope is restored after a hook error aborts the transaction
#[djogi::djogi_test(sync_models = [TenantHookPost])]
async fn update_returning_pair_hook_err_restores_pre_hook_tenant_scope(
    mut ctx: djogi::DjogiContext,
) {
    let mut tx = ctx.begin().await.expect("begin transaction");

    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_a"));
    let created = TenantHookPost::create(
        &mut tx,
        TenantHookPost {
            org_id: "org_a".to_string(),
            title: "original".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create tenant hook row");

    assert_eq!(tx.applied_tenant_id(), Some("org_a"));
    assert_eq!(current_tenant_guc(&mut tx).await.as_deref(), Some("org_a"));

    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_b"));

    let stale = TenantHookPost {
        id: created.id,
        org_id: "org_a".to_string(),
        title: "patched".to_string(),
        ..Default::default()
    };
    let res = stale.update_returning_pair(&mut tx).await;

    let Err(djogi::DjogiError::Validation(msg)) = res else {
        panic!("expected Err(DjogiError::Validation(_)), got {res:?}");
    };
    assert_eq!(msg, "before_save abort");
    assert_eq!(tx.applied_tenant_id(), Some("org_a"));
    assert_eq!(current_tenant_guc(&mut tx).await.as_deref(), Some("org_a"));

    tx.rollback().await.expect("rollback transaction");
}

#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#473): no typed GUC-reading API; raw SQL probes current_setting('app.tenant_id')
// to verify tenant scope is restored after a before_delete hook error aborts the transaction
#[djogi::djogi_test(sync_models = [TenantHookPost])]
async fn delete_returning_hook_err_restores_pre_hook_tenant_scope(mut ctx: djogi::DjogiContext) {
    let mut tx = ctx.begin().await.expect("begin transaction");

    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_a"));
    let created = TenantHookPost::create(
        &mut tx,
        TenantHookPost {
            org_id: "org_a".to_string(),
            title: "delete-me".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create tenant hook row");

    assert_eq!(tx.applied_tenant_id(), Some("org_a"));
    assert_eq!(current_tenant_guc(&mut tx).await.as_deref(), Some("org_a"));

    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_b"));

    let stale = TenantHookPost {
        id: created.id,
        org_id: "org_a".to_string(),
        title: "delete-me".to_string(),
        ..Default::default()
    };
    let res = stale.delete_returning(&mut tx).await;

    let Err(djogi::DjogiError::Validation(msg)) = res else {
        panic!("expected Err(DjogiError::Validation(_)), got {res:?}");
    };
    assert_eq!(msg, "before_delete abort");
    assert_eq!(tx.applied_tenant_id(), Some("org_a"));
    assert_eq!(current_tenant_guc(&mut tx).await.as_deref(), Some("org_a"));

    tx.rollback().await.expect("rollback transaction");
}

/// Carries no tenant key. Its hook runs under the tenant of the auth
/// context, and a failing hook puts the previous one back.
#[model(table = "untenanted_hook_notes", pk = HeerId, hooks)]
#[derive(Debug, Clone)]
pub struct UntenantedHookNote {
    #[field(unique)]
    pub title: String,
}

impl djogi::hooks::ModelHooks for UntenantedHookNote {
    async fn before_save(
        &mut self,
        ctx: &mut djogi::DjogiContext,
    ) -> Result<(), djogi::DjogiError> {
        assert_eq!(ctx.applied_tenant_id(), Some("org_b"));
        if self.title == "duplicate" {
            // Violates the unique constraint, which aborts the transaction.
            UntenantedHookNote::create(
                ctx,
                UntenantedHookNote {
                    title: "original".to_string(),
                    ..Default::default()
                },
            )
            .await?;
        }
        Err(djogi::DjogiError::Validation(
            "before_save abort".to_string(),
        ))
    }
}

/// A transaction that wrote a note as `org_a` and then switched to `org_b`.
async fn note_then_switch(
    ctx: &mut djogi::DjogiContext,
) -> (djogi::DjogiContext, UntenantedHookNote) {
    let mut tx = ctx.begin().await.expect("begin transaction");
    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_a"));
    let note = UntenantedHookNote::create(
        &mut tx,
        UntenantedHookNote {
            title: "original".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create note");
    tx.set_auth(AuthContext::new(HeerId::from_i64(1).unwrap()).with_tenant("org_b"));
    (tx, note)
}

#[djogi::djogi_test(sync_models = [UntenantedHookNote])]
async fn a_failing_hook_of_an_untenanted_model_restores_the_tenant(mut ctx: djogi::DjogiContext) {
    let (mut tx, mut note) = note_then_switch(&mut ctx).await;
    let error = note.save(&mut tx).await.expect_err("the hook refuses");
    assert!(
        matches!(&error, djogi::DjogiError::Validation(message) if message == "before_save abort"),
        "{error:?}"
    );
    assert_eq!(tx.applied_tenant_id(), Some("org_a"));
    assert_eq!(current_tenant_guc(&mut tx).await.as_deref(), Some("org_a"));
    tx.rollback().await.expect("rollback transaction");
}

/// The hook's statement failed, so the transaction is aborted and the tenant
/// cannot be put back. The caller still gets the hook's error.
#[djogi::djogi_test(sync_models = [UntenantedHookNote])]
async fn a_hook_that_aborts_the_transaction_reports_its_own_error(mut ctx: djogi::DjogiContext) {
    let (mut tx, mut note) = note_then_switch(&mut ctx).await;
    note.title = "duplicate".to_string();
    let error = note.save(&mut tx).await.expect_err("the hook fails");
    assert!(error.to_string().contains("23505"), "{error}");
    tx.rollback().await.expect("rollback transaction");
}
