// How a pool behaves against a real server: what a lost connection does to
// callers, and that no wait is unbounded.
//
// Each test uses its own database and its own login role, so the limits and
// the process-wide record of live pools are never shared between tests.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use djogi::DjogiError;
use djogi::pg::pool::{DjogiPool, DjogiPoolBuilder};
use djogi::testing::{setup_test_db, teardown_test_db};
use tokio::task::JoinSet;
use tokio_postgres::{Client, NoTls};

/// Long, because it never elapses in a passing test and runners can be slow.
const WAIT: Duration = Duration::from_secs(30);

/// For the tests that let it elapse. Connecting usually takes less, but not
/// always while other tests create databases: nothing may depend on it.
const SHORT_WAIT: Duration = Duration::from_secs(2);

const HEADROOM: u32 = 2;

/// No test may take longer: a hang is a failure, not a stuck job.
const DEADLINE: Duration = Duration::from_secs(120);

async fn session(url: &str) -> Client {
    let (client, driver) = tokio_postgres::connect(url, NoTls).await.expect("connect");
    tokio::spawn(driver);
    client
}

/// Runs `test` with the URL of a login role that may open `role_limit`
/// connections (`-1` for no limit) to a new database, and an administrator's
/// URL for the same database. [`second_role`] has the same limit.
async fn with_role<F, Fut>(role_limit: i32, test: F)
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (cleanup, ctx) = setup_test_db().await.expect("provision a test database");
    drop(ctx);
    let admin_url = cleanup.test_url().expect("test database URL");
    let role = format!("limited_{}", cleanup.db_name());
    let admin = session(&admin_url).await;
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'limited' CONNECTION LIMIT {role_limit}; \
             CREATE ROLE {role}_b LOGIN PASSWORD 'limited' CONNECTION LIMIT {role_limit}; \
             GRANT CREATE, USAGE ON SCHEMA public TO {role}"
        ))
        .await
        .expect("create the role");
    let (_, address) = admin_url.rsplit_once('@').expect("URL with credentials");
    let url = format!("postgres://{role}:limited@{address}");

    let mut running = JoinSet::new();
    running.spawn(test(url, admin_url.clone()));
    let outcome = tokio::time::timeout(DEADLINE, running.join_next()).await;
    running.shutdown().await;

    let dropped = admin
        .batch_execute(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE usename IN ('{role}', '{role}_b'); \
             DROP OWNED BY {role}; DROP ROLE {role}, {role}_b"
        ))
        .await;
    drop(admin);
    teardown_test_db(cleanup).await;
    if let Err(panic) = outcome.expect("no hang").expect("one task") {
        std::panic::resume_unwind(panic.into_panic());
    }
    dropped.expect("drop the role");
}

fn pool(url: &str, max_size: usize) -> DjogiPoolBuilder {
    DjogiPool::builder(url, WAIT, HEADROOM).max_size(max_size)
}

async fn run(pool: &DjogiPool, sql: &'static str) -> Result<(), DjogiError> {
    pool.raw_with_client(move |client| {
        Box::pin(async move { client.batch_execute(sql).await.map_err(DjogiError::from) })
    })
    .await
}

/// Run a query on a pool with a short wait, which may need several attempts.
async fn usable(pool: &DjogiPool) {
    let deadline = Instant::now() + WAIT;
    while let Err(error) = run(pool, "SELECT 1").await {
        assert!(Instant::now() < deadline, "not usable: {error:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversubscribed_pool_serves_every_task() {
    with_role(10, |url, _| async move {
        let pool = pool(&url, 5).build().await.expect("pool");
        let mut tasks = JoinSet::new();
        for _ in 0..200 {
            let pool = pool.clone();
            tasks.spawn(async move { run(&pool, "SELECT pg_sleep(0.01)").await });
        }
        for outcome in tasks.join_all().await {
            outcome.expect("served within the wait timeout");
        }
        let status = pool.status();
        assert_eq!((status.size, status.available, status.waiting), (5, 5, 0));
    })
    .await;
}

#[tokio::test]
async fn asking_a_full_pool_from_within_a_checkout_ends_in_a_timeout() {
    with_role(10, |url, _| async move {
        // The second pool finds the limits already read.
        let _patient = pool(&url, 1).build().await.expect("pool");
        let pool = DjogiPool::builder(&url, SHORT_WAIT, HEADROOM).max_size(1);
        let pool = pool.build().await.expect("pool");
        usable(&pool).await;
        let inner = pool.clone();
        let outcome = pool
            .raw_with_client(|_| Box::pin(async move { run(&inner, "SELECT 1").await }))
            .await;
        assert!(
            matches!(outcome, Err(DjogiError::PoolTimeout { phase: "wait", .. })),
            "{outcome:?}"
        );
        usable(&pool).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ended_sessions_lose_no_acknowledged_write_and_are_replaced() {
    with_role(10, |url, admin_url| async move {
        let pool = pool(&url, 5).build().await.expect("pool");
        run(&pool, "CREATE TABLE writes (id bigint PRIMARY KEY)")
            .await
            .expect("table");
        let next = Arc::new(AtomicI64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU32::new(0));
        let failed = Arc::new(AtomicU32::new(0));
        let mut writers = JoinSet::new();
        for _ in 0..10 {
            let (pool, next, stop) = (pool.clone(), Arc::clone(&next), Arc::clone(&stop));
            let (written, failed) = (Arc::clone(&written), Arc::clone(&failed));
            writers.spawn(async move {
                let mut acknowledged = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let id = next.fetch_add(1, Ordering::Relaxed);
                    let write = pool.raw_with_client(move |client| {
                        Box::pin(async move {
                            client
                                .execute("INSERT INTO writes VALUES ($1)", &[&id])
                                .await
                                .map_err(DjogiError::from)
                        })
                    });
                    match write.await {
                        Ok(_) => {
                            acknowledged.push(id);
                            written.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                acknowledged
            });
        }
        let admin = session(&admin_url).await;
        // End the sessions while writes succeed, at least five times and until
        // that has interrupted a write.
        let mut rounds = 0;
        while rounds < 5 || failed.load(Ordering::Relaxed) == 0 {
            let before = written.load(Ordering::Relaxed);
            while written.load(Ordering::Relaxed) == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            admin
                .batch_execute(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                     WHERE usename = 'limited_' || current_database()",
                )
                .await
                .expect("end the pool's sessions");
            rounds += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let acknowledged: Vec<i64> = writers.join_all().await.into_iter().flatten().collect();
        let stored: i64 = admin
            .query_one(
                "SELECT count(*) FROM writes WHERE id = ANY($1)",
                &[&acknowledged],
            )
            .await
            .expect("count")
            .get(0);
        assert_eq!(usize::try_from(stored), Ok(acknowledged.len()));
        run(&pool, "SELECT 1").await.expect("usable afterwards");
        let status = pool.status();
        assert_eq!(status.available, status.size);
        assert_eq!(status.waiting, 0);
    })
    .await;
}

/// Accepts connections and never answers.
async fn silent_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            open.push(socket);
        }
    });
    format!("postgres://silent@{address}/silent")
}

#[tokio::test]
async fn a_server_that_never_answers_cannot_hang_the_pool() {
    let url = silent_server().await;
    let builder = || DjogiPool::builder(&url, SHORT_WAIT, HEADROOM);
    let checks = async {
        let pool = builder().build().await;
        let pool = pool.expect("building does not connect");
        let outcome = run(&pool, "SELECT 1").await;
        assert!(
            matches!(
                outcome,
                Err(DjogiError::PoolTimeout {
                    phase: "create",
                    ..
                })
            ),
            "{outcome:?}"
        );
    };
    tokio::time::timeout(WAIT, checks).await.expect("bounded");
}

#[tokio::test]
async fn a_post_connect_hook_that_never_returns_cannot_hang_a_checkout() {
    with_role(10, |url, _| async move {
        // The second pool finds the limits already read.
        let _patient = pool(&url, 1).build().await.expect("pool");
        let pool = DjogiPool::builder(&url, SHORT_WAIT, HEADROOM)
            .post_connect(|_| Box::pin(std::future::pending()))
            .build()
            .await
            .expect("building does not run the hook");
        let checkout = async {
            loop {
                match run(&pool, "SELECT 1").await {
                    Err(DjogiError::PoolTimeout { phase: "create", .. }) => {}
                    outcome => break outcome,
                }
            }
        };
        let outcome = tokio::time::timeout(WAIT, checkout).await;
        assert!(
            matches!(
                outcome,
                Ok(Err(DjogiError::PoolTimeout {
                    phase: "post_connect",
                    ..
                }))
            ),
            "{outcome:?}"
        );
    })
    .await;
}
