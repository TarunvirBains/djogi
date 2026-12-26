//! The outbox worker publishes only rows stamped with at least the current
//! payload version.
//!
//! Every framework writer stamps an outbox row with
//! `djogi::outbox::PAYLOAD_VERSION`; rows with a lower version — written
//! before the version existed, or by an older writer — carry payloads of
//! unknown provenance. These tests seed such rows in every worker state
//! through the framework's typed test support and drive the worker
//! primitives a relay uses: no unverified payload reaches a publisher
//! through a claim, a retry or stale-lease recovery, and the remediation
//! functions list, dispose of or release them as documented. Each test runs
//! on its own database.

use djogi::outbox::worker::{self, OutboxRow};
use djogi::outbox::{PAYLOAD_VERSION, PublishError, Publisher};
use djogi::prelude::*;
use djogi::testing::{
    OutboxSeedForTest, clear_outbox_for_test, insert_outbox_row_for_test, outbox_rows_for_test,
};
use std::sync::Mutex;
use time::{Duration, OffsetDateTime};

const OUTBOX: &str = "gate_events_outbox";

#[model(table = "gate_events", pk = HeerId, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct GateEvent {
    pub label: String,
}

/// A model without events, for the release refusal.
#[model(table = "gate_plain", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct GatePlain {
    pub label: String,
}

/// A proxy of `GateEvent`: it maps the events table, whose outbox belongs
/// to the table's storage owner.
#[model(table = "gate_events", pk = HeerId, proxy_for = GateEvent)]
#[derive(Debug, Clone)]
pub struct GateEventView {
    pub label: String,
}

/// A payload an earlier release could have written with a decrypted value
/// in it.
fn legacy_payload() -> serde_json::Value {
    serde_json::json!({ "label": "legacy", "token": "legacy-plaintext-canary" })
}

/// An unverified (`payload_version = 0`) outbox row in `state`.
fn legacy_seed<'a>(
    row_id: &'a i64,
    state: &'a str,
    retry_count: i32,
    leased_until: Option<OffsetDateTime>,
) -> OutboxSeedForTest<'a> {
    OutboxSeedForTest {
        row_id,
        action: "save",
        payload: legacy_payload(),
        state,
        payload_version: 0,
        retry_count,
        leased_until,
    }
}

/// Seed one unverified row of `GateEvent`'s outbox in `state`.
async fn seed_legacy(
    ctx: &mut DjogiContext,
    state: &str,
    retry_count: i32,
    leased_until: Option<OffsetDateTime>,
) -> HeerId {
    let row_id: i64 = 4_242;
    insert_outbox_row_for_test::<GateEvent>(
        ctx,
        legacy_seed(&row_id, state, retry_count, leased_until),
    )
    .await
    .expect("seed a legacy outbox row")
}

async fn state_of(ctx: &mut DjogiContext, id: HeerId) -> String {
    outbox_rows_for_test(ctx, OUTBOX)
        .await
        .expect("read outbox rows")
        .into_iter()
        .find(|row| row.id == id)
        .map(|row| row.state)
        .unwrap_or_else(|| "<deleted>".to_owned())
}

/// Records every row a relay hands it.
#[derive(Default)]
struct RecordingPublisher {
    published: Mutex<Vec<(HeerId, String)>>,
}

#[async_trait::async_trait]
impl Publisher for RecordingPublisher {
    async fn publish(&self, row: &OutboxRow) -> Result<(), PublishError> {
        self.published
            .lock()
            .expect("publisher log")
            .push((row.id, row.payload.to_string()));
        Ok(())
    }
}

/// One relay iteration — claim, publish, mark — as the reference relay
/// runs it.
async fn relay_once(ctx: &mut DjogiContext, publisher: &RecordingPublisher) {
    let rows = worker::claim_pending(ctx, OUTBOX, 100, Duration::minutes(5))
        .await
        .expect("claim");
    for row in rows {
        assert!(row.payload_version >= PAYLOAD_VERSION);
        publisher.publish(&row).await.expect("publish");
        worker::mark_published(ctx, OUTBOX, row.id)
            .await
            .expect("mark published");
    }
}

/// A table with the outbox's state columns but none of its payload
/// columns.
#[model(table = "lookalike_jobs", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct LookalikeJob {
    pub state: String,
    pub leased_until: Option<OffsetDateTime>,
    pub payload_version: i16,
}

/// A claim is one statement: on a table it cannot claim from, it writes
/// nothing — not even the quarantine of unverified rows.
#[djogi::djogi_test(sync_models = [LookalikeJob])]
async fn a_claim_on_a_table_without_the_outbox_columns_writes_nothing(mut ctx: DjogiContext) {
    let job = LookalikeJob::create(
        &mut ctx,
        LookalikeJob {
            state: "pending".to_owned(),
            leased_until: None,
            payload_version: 0,
            ..Default::default()
        },
    )
    .await
    .expect("seed a pending job");
    let claimed = worker::claim_pending(&mut ctx, "lookalike_jobs", 10, Duration::minutes(5)).await;
    assert!(
        claimed.is_err(),
        "a claim cannot run on a table without the outbox columns"
    );
    let after = LookalikeJob::get(&mut ctx, job.id)
        .await
        .expect("the job is still there");
    assert_eq!(after.state, "pending", "the failed claim rewrote the row");
}

#[djogi::djogi_test(sync_models = [GateEvent])]
async fn unverified_payloads_never_reach_a_publisher(mut ctx: DjogiContext) {
    let now = OffsetDateTime::now_utc();
    let legacy_pending = seed_legacy(&mut ctx, "pending", 0, None).await;
    let legacy_retry = seed_legacy(&mut ctx, "pending", 2, Some(now - Duration::seconds(5))).await;
    let legacy_leased =
        seed_legacy(&mut ctx, "processing", 0, Some(now + Duration::minutes(5))).await;
    let legacy_stale = seed_legacy(&mut ctx, "processing", 0, Some(now - Duration::hours(1))).await;
    let legacy_failed = seed_legacy(&mut ctx, "failed", 10, None).await;
    let legacy_published = seed_legacy(&mut ctx, "published", 0, None).await;

    let verified = GateEvent::create(
        &mut ctx,
        GateEvent {
            label: "verified".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("create");

    let publisher = RecordingPublisher::default();
    relay_once(&mut ctx, &publisher).await;

    // The claim quarantined both unverified pending rows — the fresh one
    // and the one waiting out a retry backoff — instead of publishing them.
    assert_eq!(state_of(&mut ctx, legacy_pending).await, "quarantined");
    assert_eq!(state_of(&mut ctx, legacy_retry).await, "quarantined");
    // An older relay's live lease is left alone until it expires; terminal
    // rows are never touched by the worker.
    assert_eq!(state_of(&mut ctx, legacy_leased).await, "processing");
    assert_eq!(state_of(&mut ctx, legacy_failed).await, "failed");
    assert_eq!(state_of(&mut ctx, legacy_published).await, "published");

    // Stale-lease recovery quarantines the expired unverified lease rather
    // than returning it to `pending`.
    let moved = worker::recover_stale(&mut ctx, OUTBOX, Duration::seconds(1))
        .await
        .expect("recover_stale");
    assert_eq!(moved, 1);
    assert_eq!(state_of(&mut ctx, legacy_stale).await, "quarantined");
    relay_once(&mut ctx, &publisher).await;

    let published = publisher.published.lock().expect("publisher log").clone();
    assert_eq!(published.len(), 1, "only the verified event was published");
    assert!(
        published
            .iter()
            .all(|(_, payload)| !payload.contains("legacy-plaintext-canary")),
        "no unverified payload reached the publisher"
    );
    let outbox = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox");
    let verified_row = outbox
        .iter()
        .find(|row| row.row_id == verified.id.as_i64().to_string())
        .expect("the verified event");
    assert_eq!(verified_row.payload_version, PAYLOAD_VERSION);
    assert_eq!(verified_row.state, "published");
    assert_eq!(published[0].0, verified_row.id);
}

#[djogi::djogi_test(sync_models = [GateEvent])]
async fn a_retried_unverified_row_is_quarantined_not_republished(mut ctx: DjogiContext) {
    // An older relay claimed this row and then recorded a retryable
    // failure, returning it to `pending` — the claim gate still applies.
    let legacy = seed_legacy(&mut ctx, "processing", 0, Some(OffsetDateTime::now_utc())).await;
    worker::mark_failed(
        &mut ctx,
        OUTBOX,
        legacy,
        &PublishError::Transient {
            reason: "broker unavailable",
        },
    )
    .await
    .expect("mark failed");
    assert_eq!(state_of(&mut ctx, legacy).await, "pending");
    let claimed = worker::claim_pending(&mut ctx, OUTBOX, 100, Duration::minutes(5))
        .await
        .expect("claim");
    assert!(claimed.is_empty());
    assert_eq!(state_of(&mut ctx, legacy).await, "quarantined");
}

#[djogi::djogi_test(sync_models = [GateEvent])]
async fn remediation_lists_quarantined_rows_and_purges_unverified_ones(mut ctx: DjogiContext) {
    let now = OffsetDateTime::now_utc();
    let pending = seed_legacy(&mut ctx, "pending", 0, None).await;
    let leased = seed_legacy(&mut ctx, "processing", 0, Some(now + Duration::minutes(5))).await;
    seed_legacy(&mut ctx, "failed", 10, None).await;
    seed_legacy(&mut ctx, "published", 0, None).await;
    let verified = GateEvent::create(
        &mut ctx,
        GateEvent {
            label: "kept".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("create");

    // The operator's quarantine also takes an older relay's live lease out
    // of circulation.
    let quarantined = worker::quarantine_unverified::<GateEvent>(&mut ctx)
        .await
        .expect("quarantine");
    assert_eq!(quarantined, 2);
    let listed = worker::quarantined_rows::<GateEvent>(&mut ctx, 10)
        .await
        .expect("list");
    let mut listed_ids: Vec<i64> = listed.iter().map(|row| row.id.as_i64()).collect();
    listed_ids.sort_unstable();
    let mut expected = vec![pending.as_i64(), leased.as_i64()];
    expected.sort_unstable();
    assert_eq!(listed_ids, expected);
    assert!(
        listed
            .iter()
            .all(|row| row.row_id == "4242" && row.payload_version == 0)
    );
    let text = format!("{listed:?}");
    assert!(
        !text.contains("legacy-plaintext-canary"),
        "the quarantine listing carries a payload"
    );

    // Disposal removes every unverified row in every state.
    let purged = worker::purge_unverified::<GateEvent>(&mut ctx)
        .await
        .expect("purge");
    assert_eq!(purged, 4);
    let remaining = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].row_id, verified.id.as_i64().to_string());
    assert_eq!(remaining[0].payload_version, PAYLOAD_VERSION);
}

/// The remediation functions name an outbox by the events model that owns
/// it. A proxy — whose table's outbox belongs to its storage owner — and a
/// model without events are refused before any SQL runs: the proxy's table
/// does have an outbox, which keeps its unverified row.
#[djogi::djogi_test(sync_models = [GateEvent, GatePlain])]
async fn remediation_refuses_a_proxy_or_a_model_without_events(mut ctx: DjogiContext) {
    let legacy = seed_legacy(&mut ctx, "pending", 0, None).await;
    let proxy_refusals = [
        worker::quarantine_unverified::<GateEventView>(&mut ctx)
            .await
            .err(),
        worker::quarantined_rows::<GateEventView>(&mut ctx, 10)
            .await
            .err(),
        worker::purge_unverified::<GateEventView>(&mut ctx)
            .await
            .err(),
    ];
    for refused in proxy_refusals {
        assert!(
            matches!(&refused, Some(DjogiError::Validation(msg))
                if msg.contains("storage owner `GateEvent`")),
            "{refused:?}"
        );
    }
    let no_events_refusals = [
        worker::quarantine_unverified::<GatePlain>(&mut ctx)
            .await
            .err(),
        worker::quarantined_rows::<GatePlain>(&mut ctx, 10)
            .await
            .err(),
        worker::purge_unverified::<GatePlain>(&mut ctx).await.err(),
    ];
    for refused in no_events_refusals {
        assert!(
            matches!(&refused, Some(DjogiError::Validation(msg)) if msg.contains("declares no events")),
            "{refused:?}"
        );
    }
    assert_eq!(state_of(&mut ctx, legacy).await, "pending");
}

/// The seeding helper names its outbox by the events model that owns it,
/// and the helpers that take a table name keep refusing anything but a
/// plain identifier — here a schema-qualified spelling of a real outbox.
#[djogi::djogi_test(sync_models = [GateEvent, GatePlain])]
async fn testing_helpers_refuse_what_they_cannot_target(mut ctx: DjogiContext) {
    let legacy = seed_legacy(&mut ctx, "pending", 0, None).await;
    let row_id: i64 = 4_243;
    let refusals = [
        (
            insert_outbox_row_for_test::<GatePlain>(
                &mut ctx,
                legacy_seed(&row_id, "pending", 0, None),
            )
            .await,
            "declares no events",
        ),
        (
            insert_outbox_row_for_test::<GateEventView>(
                &mut ctx,
                legacy_seed(&row_id, "pending", 0, None),
            )
            .await,
            "storage owner `GateEvent`",
        ),
    ];
    for (refused, reason) in refusals {
        assert!(
            matches!(&refused, Err(DjogiError::Validation(msg)) if msg.contains(reason)),
            "{refused:?}"
        );
    }
    let rows = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox");
    assert_eq!(rows.len(), 1, "a refused seed wrote a row");

    let qualified = outbox_rows_for_test(&mut ctx, "public.gate_events_outbox").await;
    assert!(
        matches!(&qualified, Err(DjogiError::Db(_))),
        "{qualified:?}"
    );
    let cleared = clear_outbox_for_test(&mut ctx, "public.gate_events_outbox").await;
    assert!(matches!(&cleared, Err(DjogiError::Db(_))), "{cleared:?}");
    assert_eq!(
        state_of(&mut ctx, legacy).await,
        "pending",
        "the refused clear deleted the row"
    );
}

#[djogi::djogi_test(sync_models = [GateEvent, GatePlain])]
async fn a_plain_events_model_can_release_its_quarantined_rows(mut ctx: DjogiContext) {
    // A legacy payload of the current shape: only columns the model
    // publishes.
    let legacy = seed_quarantined::<GateEvent>(
        &mut ctx,
        serde_json::json!({ "id": "4242", "label": "legacy" }),
    )
    .await;

    let released = worker::release_quarantined_insecurely::<GateEvent>(&mut ctx)
        .await
        .expect("release");
    assert_eq!(released, 1);
    let claimed = worker::claim_pending(&mut ctx, OUTBOX, 100, Duration::minutes(5))
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, legacy);
    assert_eq!(claimed[0].payload_version, PAYLOAD_VERSION);

    let refused = worker::release_quarantined_insecurely::<GatePlain>(&mut ctx).await;
    assert!(
        matches!(&refused, Err(DjogiError::Validation(msg)) if msg.contains("declares no events")),
        "{refused:?}"
    );
}

/// A plain `events` model with a column it never publishes.
#[model(table = "gate_noted", pk = HeerId, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct GateNoted {
    pub label: String,
    #[field(outbox = "ignore", rationale = "operator-only note")]
    pub note: String,
}

/// Seed one unverified row of `M`'s outbox already in quarantine.
async fn seed_quarantined<M: Model>(ctx: &mut DjogiContext, payload: serde_json::Value) -> HeerId {
    let row_id: i64 = 4_242;
    insert_outbox_row_for_test::<M>(
        ctx,
        OutboxSeedForTest {
            row_id: &row_id,
            action: "save",
            payload,
            state: "quarantined",
            payload_version: 0,
            retry_count: 0,
            leased_until: None,
        },
    )
    .await
    .expect("seed a quarantined outbox row")
}

/// A release re-queues only payloads whose every key is a column the model
/// publishes today. A key naming any other column — one the model no longer
/// has (an earlier release may have encrypted it), or one it excludes with
/// `outbox = "ignore"` — or a payload that is not an object leaves the
/// provenance unknown, so the whole release is refused and nothing changes.
#[djogi::djogi_test(sync_models = [GateNoted])]
async fn a_release_refuses_payloads_it_cannot_attribute_to_published_columns(
    mut ctx: DjogiContext,
) {
    const NOTED: &str = "gate_noted_outbox";
    for unattributable in [
        // A column the model does not declare.
        serde_json::json!({ "label": "legacy", "token": "legacy-plaintext-canary" }),
        // A column the model excludes from its payload.
        serde_json::json!({ "label": "legacy", "note": "operator-only" }),
        // Not a JSON object at all.
        serde_json::json!(["legacy-plaintext-canary"]),
        serde_json::json!("legacy-plaintext-canary"),
    ] {
        let releasable = seed_quarantined::<GateNoted>(
            &mut ctx,
            serde_json::json!({ "id": "4242", "label": "kept" }),
        )
        .await;
        let seeded = seed_quarantined::<GateNoted>(&mut ctx, unattributable.clone()).await;
        let refused = worker::release_quarantined_insecurely::<GateNoted>(&mut ctx).await;
        match &refused {
            Err(DjogiError::Validation(msg)) => {
                assert!(msg.contains("1 quarantined row"), "{unattributable}: {msg}");
                assert!(
                    !msg.contains("legacy-plaintext-canary"),
                    "the refusal quotes a payload"
                );
            }
            other => panic!("{unattributable}: expected a refusal, got {other:?}"),
        }
        let rows = outbox_rows_for_test(&mut ctx, NOTED).await.expect("outbox");
        for id in [releasable, seeded] {
            let row = rows.iter().find(|row| row.id == id).expect("seeded row");
            assert_eq!(
                (row.state.as_str(), row.payload_version),
                ("quarantined", 0),
                "{unattributable}: a refused release changed a row"
            );
        }
        assert_eq!(
            worker::purge_unverified::<GateNoted>(&mut ctx)
                .await
                .expect("purge"),
            2
        );
    }

    // Only payloads that are not objects — the release must classify them
    // without ever reading their keys, which PostgreSQL refuses to do for a
    // scalar or an array.
    for payload in [
        serde_json::json!(null),
        serde_json::json!(42),
        serde_json::json!(true),
        serde_json::json!("legacy-plaintext-canary"),
        serde_json::json!([["nested"], { "label": "inside an array" }]),
    ] {
        seed_quarantined::<GateNoted>(&mut ctx, payload).await;
    }
    let refused = worker::release_quarantined_insecurely::<GateNoted>(&mut ctx).await;
    assert!(
        matches!(&refused, Err(DjogiError::Validation(msg)) if msg.contains("5 quarantined rows")),
        "{refused:?}"
    );
    assert!(
        outbox_rows_for_test(&mut ctx, NOTED)
            .await
            .expect("outbox")
            .iter()
            .all(|row| row.state == "quarantined" && row.payload_version == 0),
        "a refused release changed a row"
    );
}

#[djogi::djogi_test(sync_models = [GateEvent])]
async fn every_framework_writer_stamps_the_payload_version(mut ctx: DjogiContext) {
    let created = GateEvent::bulk_create(
        &mut ctx,
        vec![
            GateEvent {
                label: "bulk-a".to_owned(),
                ..Default::default()
            },
            GateEvent {
                label: "bulk-b".to_owned(),
                ..Default::default()
            },
        ],
    )
    .await
    .expect("bulk_create");
    created[0].clone().delete(&mut ctx).await.expect("delete");
    let outbox = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox");
    assert_eq!(outbox.len(), 3);
    assert!(
        outbox
            .iter()
            .all(|row| row.payload_version == PAYLOAD_VERSION),
        "single and batched writers stamp every row"
    );
}

/// A provider error whose text quotes the payload it was handed.
#[derive(Debug)]
struct EchoingProviderError(String);

impl std::fmt::Display for EchoingProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "broker rejected {}", self.0)
    }
}

impl std::error::Error for EchoingProviderError {}

#[djogi::djogi_test(sync_models = [GateEvent])]
async fn failed_publishes_record_no_provider_text(mut ctx: DjogiContext) {
    GateEvent::create(
        &mut ctx,
        GateEvent {
            label: "fails-to-publish".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("create");
    let rows = worker::claim_pending(&mut ctx, OUTBOX, 10, Duration::minutes(5))
        .await
        .expect("claim");
    let row = rows.into_iter().next().expect("the verified event");
    let failure = PublishError::Provider(Box::new(EchoingProviderError(row.payload.to_string())));
    let logged = format!("{failure} {failure:?}");
    assert!(
        !logged.contains("fails-to-publish"),
        "the publish failure formats the provider's text"
    );
    worker::mark_failed(&mut ctx, OUTBOX, row.id, &failure)
        .await
        .expect("mark failed");

    let stored = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox")
        .into_iter()
        .find(|stored| stored.id == row.id)
        .expect("the failed row");
    assert_eq!(stored.state, "pending", "a provider failure is retried");
    assert_eq!(stored.failed_reason.as_deref(), Some("provider error"));

    // A permanent failure fails the row with its static reason.
    let verified = GateEvent::create(
        &mut ctx,
        GateEvent {
            label: "permanently-refused".to_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("create");
    let claimed = worker::claim_pending(&mut ctx, OUTBOX, 10, Duration::minutes(5))
        .await
        .expect("claim");
    let row = claimed
        .into_iter()
        .find(|claimed| claimed.row_id == verified.id.as_i64().to_string())
        .expect("the second verified event");
    worker::mark_failed(
        &mut ctx,
        OUTBOX,
        row.id,
        &PublishError::Permanent {
            reason: "payload too large",
        },
    )
    .await
    .expect("mark failed");
    let stored = outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox")
        .into_iter()
        .find(|stored| stored.id == row.id)
        .expect("the failed row");
    assert_eq!(stored.state, "failed");
    assert_eq!(
        stored.failed_reason.as_deref(),
        Some("permanent: payload too large")
    );
}
