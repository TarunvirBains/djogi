// DjogiPool live integration tests.
//
// These tests need a reachable Postgres at `DATABASE_URL` because the
// invariants under test are deadpool lifecycle behaviours that only
// materialise once a real socket is open:
//
// - `post_connect` fires exactly once per physical connection and not
//   on the per-checkout reuse path.
// - `max_size(N)` actually saturates at N: an `(N+1)`-th concurrent
//   checkout times out via the configured wait deadline and surfaces
//   `DjogiError::PoolTimeout { phase: "wait" }`.
// - `with_client` returns the connection to the pool on `Ok`, detaches
//   on `Err`, and detaches on panic — proven by checking the deadpool
//   `Status::size` counter before and after each scenario.
// - `from_database_config` walks env > `[database].max_connections` >
//   builder default and the chosen size lands as the pool's `max_size`.
//
// The unit-test layer in `djogi/src/pg/pool.rs` covers builder
// type-system shape, `PoolTimeout` classification, `max_size(0)`
// rejection, and the env-resolution chain — none of which need a live
// Postgres. This file owns the rest.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use djogi::pg::pool::{DjogiPool, ENV_DATABASE_MAX_CONNECTIONS};
use djogi::{DjogiContext, DjogiError};
use futures::FutureExt;
use djogi::testing::{TestDbCleanup, setup_test_db, teardown_test_db};
use tokio::sync::{Mutex, MutexGuard, oneshot};

/// Process-global async lock for tests that mutate the
/// `DJOGI_DATABASE_MAX_CONNECTIONS` env var.
///
/// `cargo test --tests` runs integration tests in this binary
/// concurrently by default. The env-driven tests below would race each
/// other (one test's mutation observed by the other, or one test's
/// cleanup observed before the other reads) without serialization. We
/// use `tokio::sync::Mutex` (not `std::sync::Mutex`)
/// because the test body holds the guard across `.await` points —
/// `std::sync::MutexGuard` is `!Send` and clippy rightly rejects
/// holding it across an await.
///
/// The guard does not need to wrap any state — its sole job is to
/// serialize entry. Each test pairs the lock with [`EnvGuard`] which
/// restores the prior env value on drop, so a panic mid-test cannot
/// poison the rest of the process.
async fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().await
}

/// RAII guard around an env-var mutation. Records the prior value at
/// construction; restores it (or removes the variable) on drop, even
/// if the test panics.
struct EnvGuard {
    name: &'static str,
    prior: Option<String>,
}

impl EnvGuard {
    fn set(name: &'static str, value: &str) -> Self {
        // Safety: process-global mutation; the surrounding test holds
        // `env_lock()` so no other env-mutating test runs concurrently.
        let prior = std::env::var(name).ok();
        unsafe { std::env::set_var(name, value) };
        Self { name, prior }
    }

    fn unset(name: &'static str) -> Self {
        let prior = std::env::var(name).ok();
        unsafe { std::env::remove_var(name) };
        Self { name, prior }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // Safety: same as `set`/`unset` above — caller holds
        // `env_lock()`.
        unsafe {
            match self.prior.take() {
                Some(v) => std::env::set_var(self.name, v),
                None => std::env::remove_var(self.name),
            }
        }
    }
}

/// Helper: provision a per-test Postgres database via the standard
/// `#[djogi_test]` harness and return the per-test URL alongside the
/// cleanup token. The original `DjogiContext` (and its internal pool)
/// is dropped — the tests build their own pool against the same
/// per-test DB so they can exercise builder knobs without contention
/// with the harness's default pool.
async fn provision_test_db() -> (TestDbCleanup, String) {
    let (cleanup, ctx) = setup_test_db()
        .await
        .expect("setup_test_db must succeed against DATABASE_URL");
    let url = cleanup
        .test_url()
        .expect("cleanup token should yield a per-test URL");
    drop(ctx);
    (cleanup, url)
}

/// Standard "healthy checkout" probe: borrow a raw client via
/// `with_client` and run `SELECT 1`. Encapsulates the `Box::pin` +
/// closure-shape boilerplate so the tests above only need to spell the
/// pool reference. Tests that need to exercise the closure body
/// directly (panic, error, custom SQL) keep the inline form.
async fn select_one_via_with_client(pool: &DjogiPool) -> Result<(), DjogiError> {
    pool.raw_with_client(|client| {
        Box::pin(async move {
            let _ = client
                .query_one("SELECT 1", &[])
                .await
                .map_err(djogi::DjogiError::from)?;
            Ok::<_, DjogiError>(())
        })
    })
    .await
}

// ---------------------------------------------------------------------------
// post_connect — fires once per physical connection
// ---------------------------------------------------------------------------

/// Open a pool with `max_size = 1` and a `post_connect` hook that
/// increments a counter. Run multiple sequential `with_client` calls.
/// Because `max_size = 1` constrains the pool to a single physical
/// connection, the same connection is reused across all checkouts and
/// the hook should fire **exactly once** — proving that `post_connect`
/// is not a per-checkout hook.
#[tokio::test]
async fn pool_post_connect_fires_once_per_physical_connection() {
    let (cleanup, url) = provision_test_db().await;
    let counter = Arc::new(AtomicUsize::new(0));

    let pool = {
        let counter = counter.clone();
        DjogiPool::builder(&url)
            .max_size(1)
            .post_connect(move |client| {
                let counter = counter.clone();
                Box::pin(async move {
                    // Real setup work — exercise the closure body so the
                    // test pins the round-trip from build → first
                    // checkout → hook → SQL.
                    client
                        .batch_execute("SET application_name = 'djogi-pool-test'")
                        .await
                        .map_err(djogi::DjogiError::from)?;
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .build()
            .await
            .expect("pool builds")
    };

    // Issue three sequential checkouts. With `max_size = 1` deadpool is
    // forced to reuse the same physical connection for all three.
    for _ in 0..3 {
        select_one_via_with_client(&pool)
            .await
            .expect("checkout succeeds");
    }

    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "post_connect must fire exactly once per physical connection, \
         not on every checkout"
    );

    teardown_test_db(cleanup).await;
}

/// A `post_connect` hook that returns `Err` aborts the originating
/// `pool.get()` (or `with_client` checkout). The lowering inside
/// `DjogiPoolBuilder::build` prepends a `post_connect:` prefix so
/// caller-side log lines / tracing spans can grep for the
/// failed-startup case explicitly.
///
/// To prove the **lowering** (not just that the hook ran), the hook's
/// own error message uses a sentinel string that does NOT itself
/// contain `post_connect`. The post-checkout error message must
/// nevertheless contain `post_connect:` — that is the lowering
/// contract. If a future refactor stops adding the prefix this test
/// will break.
#[tokio::test]
async fn pool_post_connect_error_aborts_checkout() {
    let (cleanup, url) = provision_test_db().await;

    // Sentinel chosen so it cannot accidentally satisfy the
    // `post_connect` prefix assertion below — any contains("post_connect")
    // hit must come from the lowering, not from the hook body.
    const HOOK_SENTINEL: &str = "djogi-pool-hook-failure-sentinel";

    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .post_connect(|_client| {
            Box::pin(async { Err(DjogiError::Validation(HOOK_SENTINEL.into())) })
        })
        .build()
        .await
        .expect("pool builds; physical connection happens lazily");

    let result = pool
        .raw_with_client(|client| {
            Box::pin(async move {
                let _ = client;
                Ok::<_, DjogiError>(())
            })
        })
        .await;

    let err = result.expect_err("post_connect Err must abort the checkout");
    let msg = format!("{err}");
    // The lowering adds `post_connect:`; the hook body's sentinel must
    // also be present so the prefix-assertion is non-tautological.
    assert!(
        msg.contains("post_connect"),
        "error message must carry the post_connect lowering prefix; got: {msg}"
    );
    assert!(
        msg.contains(HOOK_SENTINEL),
        "error message must preserve the hook's own message body; got: {msg}"
    );

    teardown_test_db(cleanup).await;
}

// ---------------------------------------------------------------------------
// max_size + timeout — saturation surfaces PoolTimeout
// ---------------------------------------------------------------------------

/// `.max_size(2)` blocks an attempted third concurrent checkout; with
/// `.timeout` set, the third request returns
/// `DjogiError::PoolTimeout { phase: "wait" }` after the deadline.
///
/// This is the v3 spec's PR-exit assertion ("`max_size(2)` blocks third
/// concurrent acquire" + "Timeout error mapping to `DjogiError::PoolTimeout`").
///
/// Synchronisation: each holder task signals via a `oneshot` channel
/// once `with_client` has handed it the client and the `SELECT 1` that
/// proves the connection is alive has completed. The third checkout
/// runs only after both signals have been received, so the test never
/// races on a sleep-based scheduling guess (CI hosts and slow
/// connection-create paths would otherwise let the third checkout slip
/// through before saturation).
#[tokio::test]
async fn pool_max_size_saturation_surfaces_pool_timeout() {
    let (cleanup, url) = provision_test_db().await;

    let pool = DjogiPool::builder(&url)
        .max_size(2)
        .timeout(Duration::from_millis(150))
        .build()
        .await
        .expect("pool builds");

    // Each holder has two channels: `ready_tx` reports back to the
    // test that its connection is in-hand, and `release_rx` blocks the
    // holder until the test allows it to exit. Without `release_rx`
    // the holder might exit before the third checkout starts and
    // contradict the saturation invariant.
    let (ready_a_tx, ready_a_rx) = oneshot::channel::<()>();
    let (ready_b_tx, ready_b_rx) = oneshot::channel::<()>();
    let (release_a_tx, release_a_rx) = oneshot::channel::<()>();
    let (release_b_tx, release_b_rx) = oneshot::channel::<()>();

    let p1 = pool.clone();
    let hold_a = tokio::spawn(async move {
        p1.raw_with_client(|client| {
            Box::pin(async move {
                let _ = client
                    .query_one("SELECT 1", &[])
                    .await
                    .map_err(djogi::DjogiError::from)?;
                let _ = ready_a_tx.send(());
                let _ = release_a_rx.await;
                Ok::<_, DjogiError>(())
            })
        })
        .await
    });
    let p2 = pool.clone();
    let hold_b = tokio::spawn(async move {
        p2.raw_with_client(|client| {
            Box::pin(async move {
                let _ = client
                    .query_one("SELECT 1", &[])
                    .await
                    .map_err(djogi::DjogiError::from)?;
                let _ = ready_b_tx.send(());
                let _ = release_b_rx.await;
                Ok::<_, DjogiError>(())
            })
        })
        .await
    });

    // Wait for both holders to confirm they own a checked-out client.
    // After both channels close the pool is provably saturated.
    ready_a_rx.await.expect("holder A reports ready");
    ready_b_rx.await.expect("holder B reports ready");

    let third = pool
        .raw_with_client(|client| {
            Box::pin(async move {
                let _ = client;
                Ok::<_, DjogiError>(())
            })
        })
        .await;

    let err = third.expect_err("third concurrent checkout must time out");
    match err {
        DjogiError::PoolTimeout { phase, .. } => assert_eq!(phase, "wait"),
        other => panic!("expected PoolTimeout(wait), got: {other:?}"),
    }

    // Release the holders so they can return their connections; we
    // need live connections to teardown.
    let _ = release_a_tx.send(());
    let _ = release_b_tx.send(());
    let _ = hold_a.await.expect("join holder a");
    let _ = hold_b.await.expect("join holder b");

    teardown_test_db(cleanup).await;
}

// ---------------------------------------------------------------------------
// with_client — clean exit returns, dirty exit detaches
// ---------------------------------------------------------------------------

/// On a clean exit the connection returns to the pool — the size after
/// the call equals 1 (one physical connection, currently idle).
#[tokio::test]
async fn pool_with_client_returns_connection_on_ok() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(2)
        .build()
        .await
        .expect("pool builds");

    select_one_via_with_client(&pool).await.expect("clean exit");

    let status = pool.status();
    assert_eq!(status.available, 1, "one connection should be idle");
    assert_eq!(status.size, 1, "exactly one physical connection in pool");

    teardown_test_db(cleanup).await;
}

/// On `Err` the guard detaches: the deadpool `Object::take` path fires,
/// the underlying client is dropped, and the pool's `size` counter
/// returns to zero. The next checkout creates a fresh connection.
#[tokio::test]
async fn pool_with_client_detaches_on_err() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(2)
        .build()
        .await
        .expect("pool builds");

    let result: Result<(), DjogiError> = pool
        .raw_with_client(|client| {
            Box::pin(async move {
                let _ = client
                    .query_one("SELECT 1", &[])
                    .await
                    .map_err(djogi::DjogiError::from)?;
                // Return Err — the guard must detach.
                Err(DjogiError::Validation("intentional dirty exit".into()))
            })
        })
        .await;

    assert!(result.is_err(), "closure returned Err");

    let status = pool.status();
    assert_eq!(
        status.size, 0,
        "Err path must detach the Object so the physical connection is closed; \
         pool.size should drop back to 0, got: {status:?}"
    );

    // Next checkout creates a fresh connection — this is the
    // recovery-path assertion. If detach were broken we'd hand back a
    // poisoned client.
    select_one_via_with_client(&pool)
        .await
        .expect("recovery checkout opens a fresh physical connection");

    teardown_test_db(cleanup).await;
}

/// On panic the unwind drops the guard while `committed = false`, which
/// detaches via `Object::take`. We use `tokio::spawn` + `JoinError` to
/// catch the panic without aborting the test process.
#[tokio::test]
async fn pool_with_client_detaches_on_panic() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(2)
        .build()
        .await
        .expect("pool builds");

    let p = pool.clone();
    let join = tokio::spawn(async move {
        p.raw_with_client(|client| {
            Box::pin(async move {
                let _ = client;
                panic!("intentional panic inside with_client closure");
                #[allow(unreachable_code)]
                Ok::<(), DjogiError>(())
            })
        })
        .await
    });

    let join_err = join.await.expect_err("task must panic");
    assert!(
        join_err.is_panic(),
        "the spawned task must report a panic, got: {join_err:?}"
    );

    let status = pool.status();
    assert_eq!(
        status.size, 0,
        "panic path must detach the Object so the physical connection is closed; \
         pool.size should drop back to 0, got: {status:?}"
    );

    teardown_test_db(cleanup).await;
}

/// `raw_with_client` is the public pool route for direct-driver COPY.
/// This pins a small binary `bytea` payload through Postgres' binary COPY
/// protocol and reads it back through the same borrowed client.
#[tokio::test]
async fn pool_raw_with_client_copy_from_stdin_round_trips_binary_payload() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");

    let returned = pool
        .raw_with_client(|client| {
            Box::pin(async move {
                client
                    .batch_execute(
                        "CREATE TEMP TABLE djogi_pool_copy_payloads (
                            id INTEGER PRIMARY KEY,
                            payload BYTEA NOT NULL
                        )",
                    )
                    .await
                    .map_err(djogi::DjogiError::from)?;

                let sink = client
                    .copy_in(
                        "COPY djogi_pool_copy_payloads (id, payload) \
                         FROM STDIN BINARY",
                    )
                    .await
                    .map_err(djogi::DjogiError::from)?;
                let writer = tokio_postgres::binary_copy::BinaryCopyInWriter::new(
                    sink,
                    &[
                        tokio_postgres::types::Type::INT4,
                        tokio_postgres::types::Type::BYTEA,
                    ],
                );
                tokio::pin!(writer);

                let payload: &[u8] = b"\x00djogi-pool-copy\xffpayload";
                writer
                    .as_mut()
                    .write(&[&7_i32, &payload])
                    .await
                    .map_err(djogi::DjogiError::from)?;
                writer
                    .as_mut()
                    .finish()
                    .await
                    .map_err(djogi::DjogiError::from)?;

                let row = client
                    .query_one(
                        "SELECT payload FROM djogi_pool_copy_payloads WHERE id = $1",
                        &[&7_i32],
                    )
                    .await
                    .map_err(djogi::DjogiError::from)?;
                row.try_get::<_, Vec<u8>>("payload")
                    .map_err(djogi::DjogiError::from)
            })
        })
        .await
        .expect("COPY round-trip succeeds");

    assert_eq!(returned, b"\x00djogi-pool-copy\xffpayload");

    teardown_test_db(cleanup).await;
}

// ---------------------------------------------------------------------------
// from_database_config — wiring through the resolution chain
// ---------------------------------------------------------------------------

/// `from_database_config` honours `[database].max_connections` when env
/// is unset.
///
/// Serialised via [`env_lock`] so the env-var mutation cannot race with
/// the `from_database_config_env_overrides_toml` sibling. The
/// [`EnvGuard`] restores the prior value on drop, even if the test
/// panics.
#[serial_test::serial]
#[tokio::test]
async fn from_database_config_honours_toml_max_connections() {
    let _lock = env_lock().await;
    let _guard = EnvGuard::unset(ENV_DATABASE_MAX_CONNECTIONS);

    let (cleanup, url) = provision_test_db().await;

    let cfg = djogi::config::DatabaseConfig {
        url: url.clone(),
        crud_log_url: None,
        event_log_url: None,
        max_connections: Some(13),
        wait_timeout_ms: None,
        connection_headroom: None,
        dev_mode: false,
    };
    let pool = DjogiPool::from_database_config(&cfg)
        .await
        .expect("from_database_config builds");

    assert_eq!(
        pool.status().max_size,
        13,
        "[database].max_connections from config must reach the pool"
    );

    teardown_test_db(cleanup).await;
}

/// `DJOGI_DATABASE_MAX_CONNECTIONS` overrides the TOML field — env wins
/// in the resolution chain.
///
/// Serialised via [`env_lock`] so the env-var mutation cannot race with
/// the `from_database_config_honours_toml_max_connections` sibling. The
/// [`EnvGuard`] restores the prior value on drop so a panic mid-test
/// cannot leak the override into the rest of the process.
#[serial_test::serial]
#[tokio::test]
async fn from_database_config_env_overrides_toml() {
    let _lock = env_lock().await;
    let _guard = EnvGuard::set(ENV_DATABASE_MAX_CONNECTIONS, "21");

    let (cleanup, url) = provision_test_db().await;

    let cfg = djogi::config::DatabaseConfig {
        url: url.clone(),
        crud_log_url: None,
        event_log_url: None,
        max_connections: Some(13),
        wait_timeout_ms: None,
        connection_headroom: None,
        dev_mode: false,
    };
    let pool = DjogiPool::from_database_config(&cfg)
        .await
        .expect("from_database_config builds");

    assert_eq!(
        pool.status().max_size,
        21,
        "env var must beat [database].max_connections in resolution"
    );

    teardown_test_db(cleanup).await;
}

// ---------------------------------------------------------------------------
// Public-status accessor used by the assertions above
// ---------------------------------------------------------------------------

/// `DjogiPool::status` must surface the deadpool counters so tests can
/// assert pool-state invariants. Without it the `with_client` lifecycle
/// tests above could not distinguish detach from return-to-pool.
#[tokio::test]
async fn pool_status_exposes_deadpool_counters() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(4)
        .build()
        .await
        .expect("pool builds");

    let status = pool.status();
    assert_eq!(status.max_size, 4);
    // No checkouts yet — the pool is empty, not pre-filled.
    assert_eq!(status.size, 0);

    teardown_test_db(cleanup).await;
}

// ---------------------------------------------------------------------------
// Transaction-backed contexts — a cancelled commit
// ---------------------------------------------------------------------------

/// A commit cancelled while the server runs it never hands its session
/// back to the pool, whatever state the session then reaches: the next
/// transaction on a one-connection pool runs on a new backend.
#[tokio::test]
async fn a_cancelled_commit_never_returns_its_connection_to_the_pool() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");
    let ctx = DjogiContext::from_pool(pool.clone());

    let mut tx = ctx.begin().await.expect("begin");
    let first: i32 = tx
        .raw_scalar("SELECT pg_backend_pid()", &[])
        .await
        .expect("read the backend pid");
    assert!(
        tx.raw_execute("SELECT 1 / 0", &[]).await.is_err(),
        "the failing statement aborts the transaction"
    );
    assert!(
        tx.commit().now_or_never().is_none(),
        "the commit waits on the server, so this drops it mid-flight"
    );

    let mut next = ctx
        .begin()
        .await
        .expect("begin on the one-connection pool");
    let second: i32 = next
        .raw_scalar("SELECT pg_backend_pid()", &[])
        .await
        .expect("read the backend pid");
    assert_ne!(
        first, second,
        "the cancelled commit's session came back to the pool"
    );
    next.commit().await.expect("a new transaction commits");

    drop(ctx);
    drop(pool);
    teardown_test_db(cleanup).await;
}

/// A transaction that commits hands its connection back to the pool.
#[tokio::test]
async fn a_committed_transaction_returns_its_connection_to_the_pool() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");
    let ctx = DjogiContext::from_pool(pool.clone());

    let tx = ctx.begin().await.expect("begin");
    tx.commit().await.expect("an empty transaction commits");

    let status = pool.status();
    assert_eq!(
        status.size, 1,
        "the committed connection must stay open, got: {status:?}"
    );
    assert_eq!(
        status.available, 1,
        "the committed connection must be back in the pool, got: {status:?}"
    );

    drop(ctx);
    drop(pool);
    teardown_test_db(cleanup).await;
}

/// A `COMMIT` that fails at the server with anything but an aborted
/// transaction's error — here a deferred unique key checked at commit —
/// leaves the session's state unknown to the caller, so the connection is
/// closed.
#[tokio::test]
async fn a_commit_that_fails_at_the_server_closes_its_connection() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");
    let mut ctx = DjogiContext::from_pool(pool.clone());
    ctx.raw_ddl("CREATE TABLE deferred_keys (k integer UNIQUE DEFERRABLE INITIALLY DEFERRED)")
        .await
        .expect("create a table with a deferred key");

    let mut tx = ctx.begin().await.expect("begin");
    tx.raw_execute("INSERT INTO deferred_keys VALUES (1), (1)", &[])
        .await
        .expect("the duplicate key is checked only at commit");
    match tx.commit().await {
        Err(DjogiError::Db(e)) => {
            assert_eq!(e.code().map(|c| c.code()), Some("23505"), "{e}");
        }
        other => panic!("expected the deferred unique violation, got {other:?}"),
    }

    let status = pool.status();
    assert_eq!(
        status.size, 0,
        "a commit that failed at the server must close its connection, got: {status:?}"
    );

    drop(ctx);
    drop(pool);
    teardown_test_db(cleanup).await;
}

/// The commit of a transaction a handled statement failure aborted rolls
/// it back and reports the server's `25P02`. The rollback leaves the
/// session clean, so the connection goes back to the pool.
#[tokio::test]
async fn an_aborted_transaction_returns_its_rolled_back_connection_to_the_pool() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");
    let ctx = DjogiContext::from_pool(pool.clone());

    let mut tx = ctx.begin().await.expect("begin");
    assert!(
        tx.raw_execute("SELECT 1 / 0", &[]).await.is_err(),
        "the failing statement aborts the transaction"
    );
    match tx.commit().await {
        Err(DjogiError::Db(e)) => {
            assert_eq!(e.code().map(|c| c.code()), Some("25P02"), "{e}");
        }
        other => panic!("expected the aborted transaction's error, got {other:?}"),
    }

    let status = pool.status();
    assert_eq!(
        status.size, 1,
        "the rolled-back connection must stay open, got: {status:?}"
    );
    assert_eq!(
        status.available, 1,
        "the rolled-back connection must be back in the pool, got: {status:?}"
    );

    drop(ctx);
    drop(pool);
    teardown_test_db(cleanup).await;
}

/// Inside `atomic()` the same holds: a closure that handles a failed
/// statement gets the aborted transaction's `25P02`, and the rolled-back
/// connection goes back to the pool instead of being closed.
#[tokio::test]
async fn an_aborted_atomic_scope_returns_its_rolled_back_connection_to_the_pool() {
    let (cleanup, url) = provision_test_db().await;
    let pool = DjogiPool::builder(&url)
        .max_size(1)
        .build()
        .await
        .expect("pool builds");
    let mut ctx = DjogiContext::from_pool(pool.clone());

    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            assert!(
                tx.raw_execute("SELECT 1 / 0", &[]).await.is_err(),
                "the failing statement aborts the transaction"
            );
            Ok::<_, DjogiError>(())
        })
    })
    .await;
    match result {
        Err(DjogiError::Db(e)) => {
            assert_eq!(e.code().map(|c| c.code()), Some("25P02"), "{e}");
        }
        other => panic!("expected the aborted transaction's error, got {other:?}"),
    }

    let status = pool.status();
    assert_eq!(
        status.size, 1,
        "the rolled-back connection must stay open, got: {status:?}"
    );
    assert_eq!(
        status.available, 1,
        "the rolled-back connection must be back in the pool, got: {status:?}"
    );

    drop(ctx);
    drop(pool);
    teardown_test_db(cleanup).await;
}
