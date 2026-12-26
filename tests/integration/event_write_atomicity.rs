//! Writes of a `#[model(events)]` model commit atomically.
//!
//! The mutation, its outbox row, its notification and the statements its
//! lifecycle hooks issue run in one framework-owned scope — a transaction
//! of its own on a pool-backed context, a savepoint inside an enclosing
//! transaction — so a failure anywhere after the mutation leaves neither the
//! mutation nor its event behind, and a caller that catches the error and
//! commits its own transaction commits only the writes that succeeded.
//!
//! Failures are injected through typed facilities only: the model's label
//! serializer fails the event payload for one marker and produces a payload
//! the database rejects (`JSONB` cannot hold `U+0000`) for another, and its
//! hooks refuse, panic or park for further markers. Each test runs on its
//! own database.

use djogi::prelude::*;
use futures::FutureExt;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Mutex;
use tokio::sync::oneshot;

/// The event payload fails to build (the serializer errors).
const FAIL_PROJECTION: &str = "fail-projection";
/// The event payload builds, but the database rejects the outbox insert.
const FAIL_OUTBOX_INSERT: &str = "fail-outbox-insert";
/// `after_create` refuses the write.
const FAIL_AFTER_CREATE: &str = "fail-after-create";
/// `after_save` refuses the write.
const FAIL_AFTER_SAVE: &str = "fail-after-save";
/// `after_delete` refuses the write.
const FAIL_AFTER_DELETE: &str = "fail-after-delete";
/// `after_create` panics.
const PANIC_AFTER_CREATE: &str = "panic-after-create";
/// `after_create` signals the write is under way, then never completes.
const STALL_AFTER_CREATE: &str = "stall-after-create";
/// `after_create` runs a statement that fails and handles its error,
/// which aborts the transaction the write runs in.
const CATCH_DB_ERROR_AFTER_CREATE: &str = "catch-db-error-after-create";
/// `after_create` runs a statement that fails inside a nested `atomic()`
/// and handles the error that `atomic()` returns.
const CONTAIN_DB_ERROR_AFTER_CREATE: &str = "contain-db-error-after-create";

fn probe_label<S: serde::Serializer>(label: &str, serializer: S) -> Result<S::Ok, S::Error> {
    if label.starts_with(FAIL_PROJECTION) {
        Err(serde::ser::Error::custom("payload projection refused"))
    } else if label.starts_with(FAIL_OUTBOX_INSERT) {
        serializer.serialize_str("nul\u{0}byte")
    } else {
        serializer.serialize_str(label)
    }
}

#[model(table = "atomic_events", pk = HeerId, events, hooks)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct AtomicEvent {
    #[serde(serialize_with = "probe_label")]
    pub label: String,
    pub note: Tracked<String>,
}

/// A plain model whose unique key lets a hook run a statement that fails.
#[model(table = "atomic_keys", pk = HeerId)]
#[derive(Debug, Clone)]
pub struct AtomicKey {
    #[field(unique)]
    pub key: String,
}

fn atomic_key(key: &str) -> AtomicKey {
    AtomicKey {
        key: key.to_owned(),
        ..Default::default()
    }
}

fn is_unique_violation(result: &Result<(), DjogiError>) -> bool {
    matches!(result, Err(DjogiError::Db(e)) if e.code().map(|c| c.code()) == Some("23505"))
}

/// On-commit callbacks that ran, by the label of the row whose hook
/// registered them. Labels are unique per test, so parallel tests in this
/// binary never share a key.
static COMMITTED: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

fn committed(label: &str) -> usize {
    COMMITTED
        .lock()
        .expect("callback ledger")
        .as_ref()
        .and_then(|ledger| ledger.get(label).copied())
        .unwrap_or(0)
}

fn register_commit_callback(ctx: &mut DjogiContext, label: &str) {
    let label = label.to_owned();
    ctx.on_commit(move || async move {
        let mut ledger = COMMITTED.lock().expect("callback ledger");
        *ledger
            .get_or_insert_with(HashMap::new)
            .entry(label)
            .or_insert(0) += 1;
        Ok(())
    });
}

fn refuse(hook: &str) -> DjogiError {
    DjogiError::Validation(format!("{hook} refused the write"))
}

/// Signals, by label, that a stalled write reached its `after_create` hook
/// — its row and outbox row already written — and is parked there.
static STALLED: Mutex<Option<HashMap<String, oneshot::Sender<()>>>> = Mutex::new(None);

fn stall_signal(label: &str) -> oneshot::Receiver<()> {
    let (signal, parked) = oneshot::channel();
    STALLED
        .lock()
        .expect("stall ledger")
        .get_or_insert_with(HashMap::new)
        .insert(label.to_owned(), signal);
    parked
}

impl djogi::hooks::ModelHooks for AtomicEvent {
    async fn after_create(&self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        register_commit_callback(ctx, &self.label);
        if self.label.starts_with(FAIL_AFTER_CREATE) {
            return Err(refuse("after_create"));
        }
        if self.label.starts_with(PANIC_AFTER_CREATE) {
            panic!("after_create panicked");
        }
        if self.label.starts_with(CATCH_DB_ERROR_AFTER_CREATE) {
            AtomicKey::create(ctx, atomic_key(&self.label)).await?;
            let duplicate = AtomicKey::create(ctx, atomic_key(&self.label))
                .await
                .map(|_| ());
            assert!(is_unique_violation(&duplicate), "{duplicate:?}");
            return Ok(());
        }
        if self.label.starts_with(CONTAIN_DB_ERROR_AFTER_CREATE) {
            AtomicKey::create(ctx, atomic_key(&self.label)).await?;
            let duplicate = atomic_key(&self.label);
            let contained = djogi::transaction::atomic(&mut *ctx, |tx| {
                Box::pin(async move { AtomicKey::create(tx, duplicate).await.map(|_| ()) })
            })
            .await;
            assert!(is_unique_violation(&contained), "{contained:?}");
            return Ok(());
        }
        if self.label.starts_with(STALL_AFTER_CREATE) {
            let signal = STALLED
                .lock()
                .expect("stall ledger")
                .as_mut()
                .and_then(|signals| signals.remove(&self.label));
            if let Some(signal) = signal {
                // A test that stopped waiting dropped the receiver; the
                // write parks either way.
                signal.send(()).ok();
            }
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn after_save(&self, ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        register_commit_callback(ctx, &self.label);
        if self.label.starts_with(FAIL_AFTER_SAVE) {
            return Err(refuse("after_save"));
        }
        Ok(())
    }

    async fn after_delete(&self, _ctx: &mut DjogiContext) -> Result<(), DjogiError> {
        if self.label.starts_with(FAIL_AFTER_DELETE) {
            return Err(refuse("after_delete"));
        }
        Ok(())
    }
}

fn event(label: &str) -> AtomicEvent {
    AtomicEvent {
        label: label.to_owned(),
        note: Tracked::new("initial".to_owned()),
        ..Default::default()
    }
}

async fn stored_labels(ctx: &mut DjogiContext) -> Vec<String> {
    let mut labels: Vec<String> = AtomicEvent::objects()
        .fetch_all(ctx)
        .await
        .expect("read rows")
        .into_iter()
        .map(|row| row.label)
        .collect();
    labels.sort();
    labels
}

/// `(action, payload label)` of every outbox row, in insertion order.
async fn outbox_events(ctx: &mut DjogiContext) -> Vec<(String, String)> {
    djogi::testing::outbox_rows_for_test(ctx, "atomic_events_outbox")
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
            (row.action, label)
        })
        .collect()
}

fn pair(action: &str, label: &str) -> (String, String) {
    (action.to_owned(), label.to_owned())
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn pool_create_with_a_failing_payload_writes_nothing(mut ctx: DjogiContext) {
    let label = format!("{FAIL_PROJECTION}:pool-create");
    let err = AtomicEvent::create(&mut ctx, event(&label))
        .await
        .expect_err("a payload that fails to build fails the create");
    assert!(matches!(err, DjogiError::Serde(_)), "{err}");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn pool_create_with_a_rejected_outbox_insert_writes_nothing(mut ctx: DjogiContext) {
    let label = format!("{FAIL_OUTBOX_INSERT}:pool-create");
    let err = AtomicEvent::create(&mut ctx, event(&label))
        .await
        .expect_err("a rejected outbox insert fails the create");
    assert!(matches!(err, DjogiError::Db(_)), "{err}");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn pool_create_refused_by_its_after_hook_writes_nothing(mut ctx: DjogiContext) {
    let label = format!("{FAIL_AFTER_CREATE}:pool");
    let err = AtomicEvent::create(&mut ctx, event(&label))
        .await
        .expect_err("after_create refuses");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(committed(&label), 0, "a rolled-back write runs no callback");
}

async fn stored_keys(ctx: &mut DjogiContext) -> usize {
    AtomicKey::objects()
        .fetch_all(ctx)
        .await
        .expect("read keys")
        .len()
}

fn assert_aborted<T: std::fmt::Debug>(result: Result<T, DjogiError>) {
    match result {
        Err(DjogiError::Db(e)) => assert_eq!(e.code().map(|c| c.code()), Some("25P02"), "{e}"),
        other => panic!("expected the aborted transaction's error, got {other:?}"),
    }
}

/// A hook that handles a failed statement leaves the write's transaction
/// aborted, so PostgreSQL would turn its `COMMIT` into a rollback: the
/// write fails with the server's error and its callbacks never run.
#[djogi::djogi_test(sync_models = [AtomicEvent, AtomicKey])]
async fn pool_create_whose_hook_handles_a_database_error_commits_nothing(mut ctx: DjogiContext) {
    let label = format!("{CATCH_DB_ERROR_AFTER_CREATE}:pool");
    assert_aborted(AtomicEvent::create(&mut ctx, event(&label)).await);
    assert_eq!(committed(&label), 0, "a rolled-back write runs no callback");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(stored_keys(&mut ctx).await, 0);
}

/// Inside an enclosing transaction the write's savepoint cannot be
/// released once its hook handled a failed statement, so the enclosing
/// transaction fails as well and commits nothing.
#[djogi::djogi_test(sync_models = [AtomicEvent, AtomicKey])]
async fn a_write_inside_a_transaction_whose_hook_handles_a_database_error_commits_nothing(
    mut ctx: DjogiContext,
) {
    let label = format!("{CATCH_DB_ERROR_AFTER_CREATE}:in-transaction");
    let marker = label.clone();
    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("in-transaction-before")).await?;
            // The write's savepoint cannot be released in the aborted
            // transaction: the release fails with the server's `25P02`.
            assert_aborted(AtomicEvent::create(tx, event(&marker)).await);
            Ok::<_, DjogiError>(())
        })
    })
    .await;
    assert!(
        matches!(result, Err(DjogiError::TransactionPoisoned { .. })),
        "{result:?}"
    );
    assert_eq!(committed(&label), 0);
    assert_eq!(committed("in-transaction-before"), 0);
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(stored_keys(&mut ctx).await, 0);
}

/// A hook that runs the statement that may fail inside a nested
/// `atomic()` keeps the write's transaction healthy: the savepoint rolls
/// back, the hook handles the error, and the write commits.
#[djogi::djogi_test(sync_models = [AtomicEvent, AtomicKey])]
async fn a_hook_that_contains_its_failed_statement_in_a_savepoint_commits(mut ctx: DjogiContext) {
    let label = format!("{CONTAIN_DB_ERROR_AFTER_CREATE}:pool");
    AtomicEvent::create(&mut ctx, event(&label))
        .await
        .expect("the contained failure leaves the write committable");
    assert_eq!(committed(&label), 1);
    assert_eq!(stored_labels(&mut ctx).await, vec![label.clone()]);
    assert_eq!(outbox_events(&mut ctx).await, vec![pair("create", &label)]);
    assert_eq!(stored_keys(&mut ctx).await, 1);
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn caught_failure_inside_a_transaction_keeps_only_the_successful_writes(
    mut ctx: DjogiContext,
) {
    let failing = format!("{FAIL_PROJECTION}:caught");
    djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("caught-before")).await?;
            let refused = AtomicEvent::create(tx, event(&failing)).await;
            assert!(
                matches!(refused, Err(DjogiError::Serde(_))),
                "the failing create surfaces its error"
            );
            let refused_insert =
                AtomicEvent::create(tx, event(&format!("{FAIL_OUTBOX_INSERT}:caught"))).await;
            assert!(
                matches!(refused_insert, Err(DjogiError::Db(_))),
                "a rejected outbox insert rolls back to the write's savepoint \
                 and leaves the transaction usable"
            );
            AtomicEvent::create(tx, event("caught-after")).await?;
            Ok::<_, DjogiError>(())
        })
    })
    .await
    .expect("the transaction commits the writes that succeeded");

    assert_eq!(
        stored_labels(&mut ctx).await,
        vec!["caught-after".to_owned(), "caught-before".to_owned()]
    );
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            pair("create", "caught-before"),
            pair("create", "caught-after")
        ]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn rolled_back_transaction_discards_writes_events_and_callbacks(mut ctx: DjogiContext) {
    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("outer-rollback")).await?;
            Err::<(), _>(DjogiError::Validation("caller rolls back".into()))
        })
    })
    .await;
    assert!(result.is_err());
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(committed("outer-rollback"), 0);
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn callbacks_follow_the_outcome_of_their_write(mut ctx: DjogiContext) {
    // Pool-backed: the write's own transaction commits and runs the
    // callback its hook queued before `create` returns.
    AtomicEvent::create(&mut ctx, event("callback-pool"))
        .await
        .expect("create");
    assert_eq!(committed("callback-pool"), 1);

    // Inside a transaction: a successful write's callback waits for the
    // enclosing commit; a failed write's callback is discarded with its
    // savepoint.
    let refused = format!("{FAIL_AFTER_CREATE}:callback");
    let refused_in_tx = refused.clone();
    djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("callback-nested")).await?;
            assert_eq!(committed("callback-nested"), 0, "not before the commit");
            let failed = AtomicEvent::create(tx, event(&refused_in_tx)).await;
            assert!(failed.is_err());
            Ok::<_, DjogiError>(())
        })
    })
    .await
    .expect("commit");
    assert_eq!(committed("callback-nested"), 1);
    assert_eq!(committed(&refused), 0);
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn failed_save_leaves_the_callers_value_and_dirty_flags(mut ctx: DjogiContext) {
    let mut row = AtomicEvent::create(&mut ctx, event("save-original"))
        .await
        .expect("create");
    let created_at = row.created_at;
    let updated_at = row.updated_at;

    *row.note = "changed".to_owned();
    row.label = format!("{FAIL_PROJECTION}:save");
    assert!(row.note.is_dirty());
    let err = row
        .save(&mut ctx)
        .await
        .expect_err("the save's payload fails");
    assert!(matches!(err, DjogiError::Serde(_)), "{err}");

    // Nothing was rehydrated: the caller still holds its own changes, still
    // marked dirty, so a retry sends them again.
    assert_eq!(row.label, format!("{FAIL_PROJECTION}:save"));
    assert_eq!(*row.note, "changed");
    assert!(row.note.is_dirty());
    assert_eq!(row.updated_at, updated_at);
    assert_eq!(row.created_at, created_at);

    let stored = AtomicEvent::get(&mut ctx, row.id).await.expect("get");
    assert_eq!(stored.label, "save-original");
    assert_eq!(*stored.note, "initial");

    // The retry succeeds and only then rehydrates and cleans the value.
    row.label = "save-retried".to_owned();
    row.save(&mut ctx).await.expect("retry");
    assert!(!row.note.is_dirty());
    assert!(row.updated_at > updated_at);
    let stored = AtomicEvent::get(&mut ctx, row.id).await.expect("get");
    assert_eq!(stored.label, "save-retried");
    assert_eq!(*stored.note, "changed");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            pair("create", "save-original"),
            pair("save", "save-retried")
        ]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn save_refused_by_its_after_hook_writes_nothing(mut ctx: DjogiContext) {
    let mut row = AtomicEvent::create(&mut ctx, event("save-hook-original"))
        .await
        .expect("create");
    let refused = format!("{FAIL_AFTER_SAVE}:save");
    row.label = refused.clone();
    let err = row.save(&mut ctx).await.expect_err("after_save refuses");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    let stored = AtomicEvent::get(&mut ctx, row.id).await.expect("get");
    assert_eq!(stored.label, "save-hook-original");
    assert_eq!(committed(&refused), 0);
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![pair("create", "save-hook-original")]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn update_returning_pair_refused_by_its_after_hook_writes_nothing(mut ctx: DjogiContext) {
    let mut row = AtomicEvent::create(&mut ctx, event("pair-original"))
        .await
        .expect("create");
    let id = row.id;
    row.label = format!("{FAIL_AFTER_SAVE}:pair");
    let err = row
        .update_returning_pair(&mut ctx)
        .await
        .expect_err("after_save refuses");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    let stored = AtomicEvent::get(&mut ctx, id).await.expect("get");
    assert_eq!(stored.label, "pair-original");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![pair("create", "pair-original")]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn delete_refused_by_its_after_hook_keeps_the_row(mut ctx: DjogiContext) {
    let label = format!("{FAIL_AFTER_DELETE}:delete");
    let row = AtomicEvent::create(&mut ctx, event(&label))
        .await
        .expect("create");
    let id = row.id;
    let err = row
        .delete(&mut ctx)
        .await
        .expect_err("after_delete refuses");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    let stored = AtomicEvent::get(&mut ctx, id)
        .await
        .expect("the row is still there");
    assert_eq!(stored.label, label);
    assert_eq!(outbox_events(&mut ctx).await, vec![pair("create", &label)]);

    let err = stored
        .delete_returning(&mut ctx)
        .await
        .expect_err("after_delete refuses delete_returning too");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    AtomicEvent::get(&mut ctx, id)
        .await
        .expect("the row is still there");
    assert_eq!(outbox_events(&mut ctx).await, vec![pair("create", &label)]);
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn bulk_create_with_a_failing_row_writes_no_row(mut ctx: DjogiContext) {
    let err = AtomicEvent::bulk_create(
        &mut ctx,
        vec![
            event("bulk-first"),
            event(&format!("{FAIL_OUTBOX_INSERT}:bulk")),
            event("bulk-last"),
        ],
    )
    .await
    .expect_err("one rejected event fails the batch");
    assert!(matches!(err, DjogiError::Db(_)), "{err}");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());

    let ids = <HeerId as djogi::primary_key::PrimaryKeyDbGen>::generate_many(&mut ctx, 2)
        .await
        .expect("allocate ids");
    let mut rows = vec![
        event("upsert-first"),
        event(&format!("{FAIL_PROJECTION}:upsert")),
    ];
    for (row, id) in rows.iter_mut().zip(ids) {
        row.id = id;
    }
    let err = AtomicEvent::bulk_upsert(&mut ctx, rows, &["id"])
        .await
        .expect_err("one failing payload fails the upsert");
    assert!(matches!(err, DjogiError::Serde(_)), "{err}");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn queryset_update_with_a_failing_payload_changes_nothing(mut ctx: DjogiContext) {
    AtomicEvent::create(&mut ctx, event("queryset-original"))
        .await
        .expect("create");
    let err = AtomicEvent::objects()
        .update(|f| f.label().set(format!("{FAIL_PROJECTION}:queryset")))
        .execute(&mut ctx)
        .await
        .expect_err("the changed row's payload fails");
    assert!(matches!(err, DjogiError::Serde(_)), "{err}");
    assert_eq!(
        stored_labels(&mut ctx).await,
        vec!["queryset-original".to_owned()]
    );
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![pair("create", "queryset-original")]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn panicking_pool_write_writes_nothing(mut ctx: DjogiContext) {
    let label = format!("{PANIC_AFTER_CREATE}:pool");
    let outcome = AssertUnwindSafe(AtomicEvent::create(&mut ctx, event(&label)))
        .catch_unwind()
        .await;
    assert!(outcome.is_err(), "the hook's panic reaches the caller");
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(committed(&label), 0, "a rolled-back write runs no callback");

    AtomicEvent::create(&mut ctx, event("after-pool-panic"))
        .await
        .expect("the context stays usable after the panic");
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![pair("create", "after-pool-panic")]
    );
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn panicking_write_inside_a_transaction_rolls_back_to_its_savepoint(mut ctx: DjogiContext) {
    let label = format!("{PANIC_AFTER_CREATE}:tx");
    let panicking = label.clone();
    djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("panic-before")).await?;
            let outcome = AssertUnwindSafe(AtomicEvent::create(tx, event(&panicking)))
                .catch_unwind()
                .await;
            assert!(outcome.is_err(), "the hook's panic reaches the caller");
            AtomicEvent::create(tx, event("panic-after")).await?;
            Ok::<_, DjogiError>(())
        })
    })
    .await
    .expect("the transaction commits the writes around the caught panic");

    assert_eq!(
        stored_labels(&mut ctx).await,
        vec!["panic-after".to_owned(), "panic-before".to_owned()]
    );
    assert_eq!(
        outbox_events(&mut ctx).await,
        vec![
            pair("create", "panic-before"),
            pair("create", "panic-after")
        ]
    );
    assert_eq!(
        committed(&label),
        0,
        "the panicked write's callback is discarded"
    );
}

/// Runs `test` on a fresh database through a pool of one connection, so it
/// can tell whether a cancelled write's connection was detached
/// (`pool.status().size` drops to `0`) rather than returned to the pool.
async fn with_single_connection_pool<F, Fut>(test: F)
where
    F: FnOnce(djogi::pg::pool::DjogiPool, DjogiContext) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (cleanup, mut setup_ctx) = djogi::testing::setup_test_db()
        .await
        .expect("provision a test database");
    djogi::testing::sync_models(
        &mut setup_ctx,
        &[<AtomicEvent as djogi::model::Model>::descriptor()],
    )
    .await
    .expect("sync models");
    let url = cleanup.test_url().expect("the test database URL");
    drop(setup_ctx);
    let pool = djogi::testing::pool_settings()
        .expect("pool settings")
        .builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("single-connection pool");
    let ctx = DjogiContext::from_pool(pool.clone());
    let outcome = AssertUnwindSafe(test(pool, ctx)).catch_unwind().await;
    djogi::testing::teardown_test_db(cleanup).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn cancelled_pool_write_detaches_its_connection() {
    with_single_connection_pool(|pool, mut ctx| async move {
        let label = format!("{STALL_AFTER_CREATE}:pool");
        let parked = stall_signal(&label);
        {
            let write = AtomicEvent::create(&mut ctx, event(&label));
            tokio::pin!(write);
            tokio::select! {
                result = &mut write => panic!("the stalled write completed: {result:?}"),
                signal = parked => signal.expect("the write parks in its hook"),
            }
            // Dropping `write` here cancels it mid-transaction.
        }
        let status = pool.status();
        assert_eq!(
            status.size, 0,
            "the cancelled write's connection is detached, not pooled: {status:?}"
        );
        assert!(stored_labels(&mut ctx).await.is_empty());
        assert!(outbox_events(&mut ctx).await.is_empty());
        assert_eq!(committed(&label), 0, "a cancelled write runs no callback");

        AtomicEvent::create(&mut ctx, event("after-pool-cancel"))
            .await
            .expect("the context stays usable after the cancellation");
        assert_eq!(
            stored_labels(&mut ctx).await,
            vec!["after-pool-cancel".to_owned()]
        );
        assert_eq!(
            outbox_events(&mut ctx).await,
            vec![pair("create", "after-pool-cancel")]
        );
    })
    .await;
}

#[djogi::djogi_test(sync_models = [AtomicEvent])]
async fn cancelled_write_inside_a_transaction_poisons_it(mut ctx: DjogiContext) {
    let label = format!("{STALL_AFTER_CREATE}:tx");
    let parked = stall_signal(&label);
    let stalled = label.clone();
    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            AtomicEvent::create(tx, event("stall-before")).await?;
            {
                let write = AtomicEvent::create(tx, event(&stalled));
                tokio::pin!(write);
                tokio::select! {
                    result = &mut write => panic!("the stalled write completed: {result:?}"),
                    signal = parked => signal.expect("the write parks in its hook"),
                }
            }
            let after = AtomicEvent::create(tx, event("stall-after")).await;
            assert!(
                matches!(after, Err(DjogiError::TransactionPoisoned { .. })),
                "work after a cancelled write fails: {after:?}"
            );
            Ok::<_, DjogiError>(())
        })
    })
    .await;
    assert!(
        matches!(result, Err(DjogiError::TransactionPoisoned { .. })),
        "a transaction with a cancelled write does not commit: {result:?}"
    );
    assert!(stored_labels(&mut ctx).await.is_empty());
    assert!(outbox_events(&mut ctx).await.is_empty());
    assert_eq!(committed(&label), 0);
}
