//! Which writes of a `#[model(events)]` model publish which events.
//!
//! Every write publishes exactly one event per row it changed, built from
//! the row the database returned — never from the caller's copy — and none
//! for a row it did not change. Each test runs on its own database.

use djogi::cache::Cacheable;
use djogi::prelude::*;
use djogi::query::MergeWhenCondition;

#[model(table = "coverage_events", pk = HeerId, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct CoverageEvent {
    pub label: String,
}

/// A plain model, the source of the set-based writes into an events model.
#[model(table = "coverage_sources", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct CoverageSource {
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

async fn seed(ctx: &mut DjogiContext, labels: &[&str]) -> Vec<CoverageEvent> {
    let mut rows = Vec::with_capacity(labels.len());
    for label in labels {
        rows.push(
            CoverageEvent::create(ctx, event(label))
                .await
                .expect("create"),
        );
    }
    djogi::testing::clear_outbox_for_test(ctx, "coverage_events_outbox")
        .await
        .expect("clear the seeding events");
    rows
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn queryset_update_publishes_one_save_event_per_changed_row(mut ctx: DjogiContext) {
    let rows = seed(&mut ctx, &["update-a", "update-b", "update-untouched"]).await;
    let changed = CoverageEvent::objects()
        .filter(|f| {
            f.label()
                .in_(["update-a".to_owned(), "update-b".to_owned()])
        })
        .update(|f| f.label().set("updated".to_owned()))
        .execute(&mut ctx)
        .await
        .expect("update");
    assert_eq!(changed, 2);
    let mut events = outbox_events(&mut ctx).await;
    events.sort();
    let mut expected = vec![
        entry("save", rows[0].id, "updated"),
        entry("save", rows[1].id, "updated"),
    ];
    expected.sort();
    assert_eq!(
        events, expected,
        "one event per changed row, with its new values"
    );

    // The generated `bulk_update` runs the same terminal.
    djogi::testing::clear_outbox_for_test(&mut ctx, "coverage_events_outbox")
        .await
        .expect("clear");
    let changed = CoverageEvent::bulk_update(&mut ctx, vec![rows[2].id], |f| {
        f.label().set("bulk-updated".to_owned())
    })
    .await
    .expect("bulk_update");
    assert_eq!(changed, 1);
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![entry("save", rows[2].id, "bulk-updated")]
    );

    // An update that changes nothing publishes nothing.
    let changed = CoverageEvent::objects()
        .filter(|f| f.label().eq("no-such-row".to_owned()))
        .update(|f| f.label().set("never".to_owned()))
        .execute(&mut ctx)
        .await
        .expect("empty update");
    assert_eq!(changed, 0);
    let changed = CoverageEvent::objects()
        .none()
        .update(|f| f.label().set("never".to_owned()))
        .execute(&mut ctx)
        .await
        .expect("none() update");
    assert_eq!(changed, 0);
    assert_eq!(outbox_events(&mut ctx).await.len(), 1);
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn queryset_deletes_publish_one_delete_event_per_deleted_row(mut ctx: DjogiContext) {
    let rows = seed(&mut ctx, &["delete-a", "delete-b", "delete-c"]).await;
    let deleted = CoverageEvent::objects()
        .filter(|f| f.label().eq("delete-a".to_owned()))
        .delete(&mut ctx)
        .await
        .expect("delete");
    assert_eq!(deleted, 1);
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![entry("delete", rows[0].id, "delete-a")]
    );

    let snapshots = CoverageEvent::objects()
        .filter(|f| f.label().eq("delete-b".to_owned()))
        .delete_returning(&mut ctx)
        .await
        .expect("delete_returning");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            entry("delete", rows[0].id, "delete-a"),
            entry("delete", rows[1].id, "delete-b")
        ]
    );

    let none = CoverageEvent::objects()
        .none()
        .delete(&mut ctx)
        .await
        .expect("none() delete");
    assert_eq!(none, 0);
    let missing = CoverageEvent::objects()
        .filter(|f| f.label().eq("no-such-row".to_owned()))
        .delete(&mut ctx)
        .await
        .expect("empty delete");
    assert_eq!(missing, 0);
    assert_eq!(outbox_events(&mut ctx).await.len(), 2);
}

fn assert_event_write_refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, operation: &str) {
    match result {
        Err(DjogiError::EventWriteUnsupported {
            model,
            operation: refused,
            ..
        }) => {
            assert!(model.ends_with("CoverageEvent"), "{model}");
            assert_eq!(refused, operation);
        }
        other => panic!("expected EventWriteUnsupported for {operation}, got {other:?}"),
    }
}

#[djogi::djogi_test(sync_models = [CoverageEvent, CoverageSource])]
async fn set_based_copies_into_an_events_model_are_refused(mut ctx: DjogiContext) {
    CoverageSource::create(
        &mut ctx,
        CoverageSource {
            label: "copied".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("seed the source");

    let insert = CoverageSource::objects().insert_into::<CoverageEvent, _, _>(|t, s| {
        vec![t.label().copy_from(s.label().as_insert_source())]
    });
    assert_event_write_refused(insert.clone().execute(&mut ctx).await, "INSERT ... SELECT");
    assert_event_write_refused(
        insert.execute_returning(&mut ctx).await,
        "INSERT ... SELECT",
    );
    // Refused before the empty-source short-circuit as well.
    let none = CoverageSource::objects()
        .none()
        .insert_into::<CoverageEvent, _, _>(|t, s| {
            vec![t.label().copy_from(s.label().as_insert_source())]
        });
    assert_event_write_refused(none.execute(&mut ctx).await, "INSERT ... SELECT");

    let merge = CoverageSource::objects()
        .merge_into::<CoverageEvent, _, _>(|target, source| {
            target.label().merge_on_eq(source.label())
        })
        .when_not_matched_then_insert(
            None::<MergeWhenCondition<CoverageSource, CoverageEvent>>,
            vec![
                CoverageEvent::fields()
                    .label()
                    .merge_insert_from(CoverageSource::fields().label()),
            ],
        );
    assert_event_write_refused(merge.execute(&mut ctx).await, "MERGE");

    assert_eq!(
        CoverageEvent::objects()
            .count(&mut ctx)
            .await
            .expect("count"),
        0,
        "nothing was written"
    );
    assert!(outbox_events(&mut ctx).await.is_empty());
}

// ── Proxies of an events model ─────────────────────────────────────────────
//
// The outbox belongs to the table, so event policy is the storage owner's.
// A proxy maps its own columns and cannot build the owner's event, so every
// write through a proxy of `CoverageEvent` is refused before any SQL — also
// for empty input — and neither a row nor an event changes.

/// A proxy that maps every column of `CoverageEvent`.
#[model(table = "coverage_events", pk = HeerId, proxy_for = CoverageEvent)]
#[derive(Debug, Clone)]
pub struct CoverageEventView {
    pub label: String,
}

/// A proxy that maps none of `CoverageEvent`'s own columns.
#[model(table = "coverage_events", pk = HeerId, proxy_for = CoverageEvent)]
#[derive(Debug, Clone)]
pub struct CoverageEventStub {}

/// A proxy of a proxy: the policy is still the root owner's.
#[model(table = "coverage_events", pk = HeerId, proxy_for = CoverageEventView)]
#[derive(Debug, Clone)]
pub struct CoverageEventNestedView {
    pub label: String,
}

/// A tenant-keyed proxy, for the `_insecurely` writes.
#[model(
    table = "tenant_coverage_events",
    pk = HeerId,
    proxy_for = TenantCoverageEvent,
    tenant_key = "org"
)]
#[derive(Debug, Clone)]
pub struct TenantCoverageEventView {
    pub org: String,
    pub label: String,
}

#[track_caller]
fn assert_proxy_write_refused<T: std::fmt::Debug>(
    result: Result<T, DjogiError>,
    proxy: &str,
    owner: &str,
    operation: &str,
) {
    match result {
        Err(DjogiError::ProxyEventWrite {
            proxy: refused_proxy,
            owner: refused_owner,
            operation: refused,
            ..
        }) => {
            assert_eq!(
                (refused_proxy, refused_owner, refused),
                (proxy, owner, operation)
            );
        }
        other => panic!("expected ProxyEventWrite for {proxy}::{operation}, got {other:?}"),
    }
}

/// The rows and events of `coverage_events` are exactly as `seeded` left
/// them.
async fn assert_untouched(ctx: &mut DjogiContext, seeded: &CoverageEvent) {
    let rows = CoverageEvent::objects()
        .fetch_all(ctx)
        .await
        .expect("read the owner's rows");
    assert_eq!(rows.len(), 1, "a refused write added or removed a row");
    assert_eq!(rows[0].id, seeded.id);
    assert_eq!(rows[0].label, seeded.label, "a refused write changed a row");
    assert!(
        outbox_events(ctx).await.is_empty(),
        "a refused write published an event"
    );
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn single_row_writes_through_a_proxy_of_an_events_model_are_refused(mut ctx: DjogiContext) {
    let seeded = seed(&mut ctx, &["owned"]).await.remove(0);
    let view = CoverageEventView::get(&mut ctx, seeded.id)
        .await
        .expect("a proxy reads the owner's rows");
    #[track_caller]
    fn refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, operation: &str) {
        assert_proxy_write_refused(result, "CoverageEventView", "CoverageEvent", operation)
    }

    refused(
        CoverageEventView::create(
            &mut ctx,
            CoverageEventView {
                label: "via-proxy".to_owned(),
                ..Default::default()
            },
        )
        .await
        .map(drop),
        "create",
    );
    refused(
        CoverageEventView::create_with_id(
            &mut ctx,
            HeerId::from_i64(4_242).expect("id"),
            CoverageEventView::default(),
        )
        .await
        .map(drop),
        "create_with_id",
    );
    let mut changed = view.clone();
    changed.label = "renamed-via-proxy".to_owned();
    refused(changed.save(&mut ctx).await, "save");
    refused(view.clone().delete(&mut ctx).await, "delete");
    refused(
        view.clone().delete_returning(&mut ctx).await.map(drop),
        "delete_returning",
    );
    refused(
        changed.update_returning_pair(&mut ctx).await.map(drop),
        "update_returning_pair",
    );
    // A partial proxy and a proxy of a proxy are refused the same way.
    let stub = CoverageEventStub::get(&mut ctx, seeded.id)
        .await
        .expect("read through a partial proxy");
    assert_proxy_write_refused(
        stub.delete(&mut ctx).await,
        "CoverageEventStub",
        "CoverageEvent",
        "delete",
    );
    assert_proxy_write_refused(
        CoverageEventNestedView::create(&mut ctx, CoverageEventNestedView::default())
            .await
            .map(drop),
        "CoverageEventNestedView",
        "CoverageEvent",
        "create",
    );

    assert_untouched(&mut ctx, &seeded).await;
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn bulk_writes_through_a_proxy_of_an_events_model_are_refused(mut ctx: DjogiContext) {
    let seeded = seed(&mut ctx, &["owned"]).await.remove(0);
    let view = CoverageEventView::get(&mut ctx, seeded.id)
        .await
        .expect("read through the proxy");
    #[track_caller]
    fn refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, operation: &str) {
        assert_proxy_write_refused(result, "CoverageEventView", "CoverageEvent", operation)
    }

    for rows in [vec![CoverageEventView::default()], Vec::new()] {
        refused(
            CoverageEventView::bulk_create(&mut ctx, rows.clone())
                .await
                .map(drop),
            "bulk_create",
        );
    }
    for rows in [vec![view.clone()], Vec::new()] {
        refused(
            CoverageEventView::bulk_upsert(&mut ctx, rows, &["id"])
                .await
                .map(drop),
            "bulk_upsert",
        );
    }
    for ids in [vec![seeded.id], Vec::new()] {
        refused(
            CoverageEventView::bulk_update(&mut ctx, ids, |f| {
                f.label().set("bulk-via-proxy".to_owned())
            })
            .await,
            "bulk_update",
        );
    }
    assert_untouched(&mut ctx, &seeded).await;
}

#[djogi::djogi_test(sync_models = [CoverageEvent])]
async fn queryset_writes_through_a_proxy_of_an_events_model_are_refused(mut ctx: DjogiContext) {
    let seeded = seed(&mut ctx, &["owned"]).await.remove(0);
    #[track_caller]
    fn refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, operation: &str) {
        assert_proxy_write_refused(result, "CoverageEventView", "CoverageEvent", operation)
    }
    // Every terminal is refused for a matching queryset and for `none()`,
    // so an empty statement cannot hide the refusal.
    for qs in [
        CoverageEventView::objects(),
        CoverageEventView::objects().none(),
    ] {
        refused(
            qs.clone()
                .update(|f| f.label().set("via-proxy".to_owned()))
                .execute(&mut ctx)
                .await,
            "queryset update",
        );
        refused(
            qs.clone()
                .update(|f| f.label().set("via-proxy".to_owned()))
                .execute_returning_pairs(&mut ctx)
                .await
                .map(drop),
            "execute_returning_pairs",
        );
        refused(qs.clone().delete(&mut ctx).await, "queryset delete");
        refused(
            qs.delete_returning(&mut ctx).await.map(drop),
            "delete_returning",
        );
    }
    assert_untouched(&mut ctx, &seeded).await;
}

#[djogi::djogi_test(sync_models = [CoverageEvent, CoverageSource])]
async fn set_based_copies_into_a_proxy_of_an_events_model_are_refused(mut ctx: DjogiContext) {
    let seeded = seed(&mut ctx, &["owned"]).await.remove(0);
    CoverageSource::create(
        &mut ctx,
        CoverageSource {
            label: "copied".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("seed the source");

    // The statements write the owner's table, so the refusal names it.
    let insert = CoverageSource::objects().insert_into::<CoverageEventView, _, _>(|t, s| {
        vec![t.label().copy_from(s.label().as_insert_source())]
    });
    assert_event_write_refused(insert.clone().execute(&mut ctx).await, "INSERT ... SELECT");
    assert_event_write_refused(
        insert.execute_returning(&mut ctx).await,
        "INSERT ... SELECT",
    );
    let merge = CoverageSource::objects()
        .merge_into::<CoverageEventView, _, _>(|target, source| {
            target.label().merge_on_eq(source.label())
        })
        .when_not_matched_then_insert(
            None::<MergeWhenCondition<CoverageSource, CoverageEventView>>,
            vec![
                CoverageEventView::fields()
                    .label()
                    .merge_insert_from(CoverageSource::fields().label()),
            ],
        );
    assert_event_write_refused(merge.execute(&mut ctx).await, "MERGE");
    assert_untouched(&mut ctx, &seeded).await;
}

#[djogi::djogi_test(sync_models = [TenantCoverageEvent])]
async fn insecure_writes_through_a_proxy_of_an_events_model_are_refused(mut ctx: DjogiContext) {
    let seeded =
        TenantCoverageEvent::bulk_create_insecurely(&mut ctx, vec![tenant_event("org_a", "owned")])
            .await
            .expect("seed")
            .remove(0);
    djogi::testing::clear_outbox_for_test(&mut ctx, "tenant_coverage_events_outbox")
        .await
        .expect("clear the seeding event");
    let view = TenantCoverageEventView::get_insecurely(&mut ctx, seeded.id)
        .await
        .expect("read through the proxy");
    #[track_caller]
    fn refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, operation: &str) {
        assert_proxy_write_refused(
            result,
            "TenantCoverageEventView",
            "TenantCoverageEvent",
            operation,
        )
    }

    refused(
        TenantCoverageEventView::create_insecurely(&mut ctx, view.clone())
            .await
            .map(drop),
        "create_insecurely",
    );
    let mut changed = view.clone();
    changed.label = "renamed-via-proxy".to_owned();
    refused(changed.save_insecurely(&mut ctx).await, "save_insecurely");
    refused(
        view.clone().delete_insecurely(&mut ctx).await,
        "delete_insecurely",
    );
    refused(
        view.clone()
            .delete_returning_insecurely(&mut ctx)
            .await
            .map(drop),
        "delete_returning_insecurely",
    );
    refused(
        changed
            .update_returning_pair_insecurely(&mut ctx)
            .await
            .map(drop),
        "update_returning_pair_insecurely",
    );
    for rows in [vec![view.clone()], Vec::new()] {
        refused(
            TenantCoverageEventView::bulk_create_insecurely(&mut ctx, rows.clone())
                .await
                .map(drop),
            "bulk_create_insecurely",
        );
        refused(
            TenantCoverageEventView::bulk_upsert_insecurely(&mut ctx, rows, &["id"])
                .await
                .map(drop),
            "bulk_upsert_insecurely",
        );
    }
    for ids in [vec![seeded.id], Vec::new()] {
        refused(
            TenantCoverageEventView::bulk_update_insecurely(&mut ctx, ids, |f| {
                f.label().set("bulk-via-proxy".to_owned())
            })
            .await,
            "bulk_update_insecurely",
        );
    }

    let rows = TenantCoverageEvent::objects_insecurely()
        .fetch_all(&mut ctx)
        .await
        .expect("read the owner's rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "owned");
    assert!(
        djogi::testing::outbox_rows_for_test(&mut ctx, "tenant_coverage_events_outbox")
            .await
            .expect("outbox")
            .is_empty(),
        "a refused write published an event"
    );
}
