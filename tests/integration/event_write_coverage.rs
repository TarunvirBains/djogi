//! Which writes of a `#[model(events)]` model publish which events.
//!
//! Every write publishes exactly one event per row it changed, built from
//! the row the database returned — never from the caller's copy — and none
//! for a row it did not change. Each test runs on its own database.

use djogi::prelude::*;

#[model(table = "coverage_events", pk = HeerId, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct CoverageEvent {
    pub label: String,
}

/// A tenant-keyed events model, for the `_insecurely` writes.
#[model(table = "tenant_coverage_events", pk = HeerId, events, tenant_key = "org")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct TenantCoverageEvent {
    pub org: String,
    pub label: String,
}

fn tenant_event(org: &str, label: &str) -> TenantCoverageEvent {
    TenantCoverageEvent {
        org: org.to_owned(),
        label: label.to_owned(),
        ..Default::default()
    }
}

fn event(label: &str) -> CoverageEvent {
    CoverageEvent {
        label: label.to_owned(),
        ..Default::default()
    }
}

/// `(action, row id, payload label)` of every outbox row, in insertion order.
async fn outbox_events(ctx: &mut DjogiContext) -> Vec<(String, String, String)> {
    djogi::testing::outbox_rows_for_test(ctx, "coverage_events_outbox")
        .await
        .expect("read outbox rows")
        .into_iter()
        .map(|row| {
            let label = row
                .payload
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("<missing>")
                .to_owned();
            (row.action, row.row_id, label)
        })
        .collect()
}

fn entry(action: &str, id: HeerId, label: &str) -> (String, String, String) {
    (action.to_owned(), id.as_i64().to_string(), label.to_owned())
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn delete_publishes_the_deleted_row_not_the_callers_copy(mut ctx: DjogiContext) {
    let mut row = CoverageEvent::create(&mut ctx, event("stored"))
        .await
        .expect("create");
    let id = row.id;
    // The caller's copy drifts from the database without being saved.
    row.label = "stale-copy".to_owned();
    row.delete(&mut ctx).await.expect("delete");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![entry("create", id, "stored"), entry("delete", id, "stored")],
        "the delete event carries the row the database removed"
    );
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn deleting_a_row_that_is_already_gone_publishes_nothing(mut ctx: DjogiContext) {
    let row = CoverageEvent::create(&mut ctx, event("once"))
        .await
        .expect("create");
    let id = row.id;
    let copy = row.clone();
    row.delete(&mut ctx).await.expect("first delete");
    copy.delete(&mut ctx)
        .await
        .expect("deleting a row that is already gone succeeds");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![entry("create", id, "once"), entry("delete", id, "once")],
        "only the delete that removed the row publishes"
    );
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn delete_returning_publishes_its_database_snapshot(mut ctx: DjogiContext) {
    let mut row = CoverageEvent::create(&mut ctx, event("snapshot"))
        .await
        .expect("create");
    let id = row.id;
    row.label = "stale-copy".to_owned();
    let deleted = row
        .delete_returning(&mut ctx)
        .await
        .expect("delete_returning");
    assert_eq!(deleted.label, "snapshot");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            entry("create", id, "snapshot"),
            entry("delete", id, "snapshot")
        ]
    );
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn create_with_id_returns_the_stored_row_and_publishes_once(mut ctx: DjogiContext) {
    let id = <HeerId as djogi::primary_key::PrimaryKeyDbGen>::generate(&mut ctx)
        .await
        .expect("pre-generate an id");
    let created = CoverageEvent::create_with_id(&mut ctx, id, event("first-submit"))
        .await
        .expect("insert");
    assert_eq!(created.id, id);
    assert_eq!(created.label, "first-submit");

    // A resubmission conflicts: nothing is written, and the method returns
    // the stored row rather than the second caller's unwritten fields.
    let duplicate = CoverageEvent::create_with_id(&mut ctx, id, event("second-submit"))
        .await
        .expect("a conflicting submit succeeds");
    assert_eq!(duplicate.id, id);
    assert_eq!(duplicate.label, "first-submit");
    assert_eq!(duplicate.created_at, created.created_at);
    assert_eq!(duplicate.updated_at, created.updated_at);

    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![entry("create", id, "first-submit")],
        "only the insert publishes"
    );
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn bulk_writes_publish_one_event_per_returned_row(mut ctx: DjogiContext) {
    let created = CoverageEvent::bulk_create(&mut ctx, vec![event("bulk-a"), event("bulk-b")])
        .await
        .expect("bulk_create");
    let mut upserted: Vec<CoverageEvent> = created.clone();
    for row in &mut upserted {
        row.label = format!("{}-upserted", row.label);
    }
    let upserted = CoverageEvent::bulk_upsert(&mut ctx, upserted, &["id"])
        .await
        .expect("bulk_upsert");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            entry("create", created[0].id, "bulk-a"),
            entry("create", created[1].id, "bulk-b"),
            entry("save", upserted[0].id, "bulk-a-upserted"),
            entry("save", upserted[1].id, "bulk-b-upserted"),
        ]
    );
}

#[djogi::djogi_test(sync_models = [TenantCoverageEvent])]
async fn insecure_bulk_writes_publish_like_their_ordinary_counterparts(mut ctx: DjogiContext) {
    let created = TenantCoverageEvent::bulk_create_insecurely(
        &mut ctx,
        vec![
            tenant_event("org_a", "insecure-a"),
            tenant_event("org_b", "insecure-b"),
        ],
    )
    .await
    .expect("bulk_create_insecurely");
    let mut changed = created[0].clone();
    changed.label = "insecure-upserted".to_owned();
    TenantCoverageEvent::bulk_upsert_insecurely(&mut ctx, vec![changed], &["id"])
        .await
        .expect("bulk_upsert_insecurely");

    let events: Vec<(String, String, String)> =
        djogi::testing::outbox_rows_for_test(&mut ctx, "tenant_coverage_events_outbox")
            .await
            .expect("read outbox rows")
            .into_iter()
            .map(|row| {
                let label = row.payload["label"]
                    .as_str()
                    .unwrap_or("<missing>")
                    .to_owned();
                (row.action, row.row_id, label)
            })
            .collect();
    assert_eq!(
        events,
        vec![
            entry("create", created[0].id, "insecure-a"),
            entry("create", created[1].id, "insecure-b"),
            entry("save", created[0].id, "insecure-upserted"),
        ]
    );
}
