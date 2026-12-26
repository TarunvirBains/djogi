// How a pool behaves at the connection limits of a real server: what `build`
// refuses and what it waits for, what a refused or lost connection does to
// callers, and that no wait is unbounded.
//
// Each test uses its own database and its own login role, so the limits and
// the process-wide record of live pools are never shared between tests.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use djogi::DjogiError;
use djogi::pg::limits::{OnOversize, connection_report};
use djogi::pg::pool::{DjogiPool, DjogiPoolBuilder};
use djogi::testing::{pool_settings, setup_test_db, teardown_test_db};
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

fn second_role(url: &str) -> String {
    url.replacen(":limited@", "_b:limited@", 1)
}

async fn limit_database(admin_url: &str, limit: u32) {
    let admin = session(admin_url).await;
    admin
        .batch_execute(&format!(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I CONNECTION LIMIT {limit}', \
             current_database()); END $$"
        ))
        .await
        .expect("limit the database");
}

fn pool(url: &str, max_size: usize) -> DjogiPoolBuilder {
    DjogiPool::builder(url, WAIT, HEADROOM).max_size(max_size)
}

async fn refused(builder: DjogiPoolBuilder) -> String {
    match builder.build().await {
        Ok(_) => panic!("the pool was built"),
        Err(error) => error.to_string(),
    }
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

#[tokio::test]
async fn a_pool_larger_than_the_role_limit_is_refused() {
    with_role(10, |url, _| async move {
        let message = refused(pool(&url, 9)).await;
        assert!(
            message.contains("max_size 9 does not fit: 8 connections are left"),
            "{message}"
        );
        assert!(message.contains("role limit 10"), "{message}");
        assert!(
            message.contains("DJOGI_DATABASE_MAX_CONNECTIONS"),
            "{message}"
        );
        pool(&url, 8)
            .build()
            .await
            .expect("8 of 10 with 2 kept free");
    })
    .await;
}

#[tokio::test]
async fn a_pool_larger_than_the_database_limit_is_refused() {
    with_role(-1, |url, admin_url| async move {
        limit_database(&admin_url, 6).await;
        let message = refused(pool(&url, 5)).await;
        assert!(message.contains("database limit 6"), "{message}");
        // A superuser is exempt from the limit.
        pool(&admin_url, 5).build().await.expect("superuser pool");
    })
    .await;
}

#[tokio::test]
async fn live_pools_share_the_budget_until_their_last_clone_is_dropped() {
    with_role(10, |url, _| async move {
        let first = pool(&url, 5).build().await.expect("5 of 8");
        let clone = first.clone();
        drop(first);
        let message = refused(pool(&url, 4)).await;
        assert!(message.contains("3 connections are left"), "{message}");
        assert!(message.contains("hold 5, 5 of them"), "{message}");
        drop(clone);
        pool(&url, 8).build().await.expect("the whole budget again");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_builds_never_exceed_the_budget() {
    with_role(10, |url, _| async move {
        let mut builds = JoinSet::new();
        for _ in 0..20 {
            let builder = pool(&url, 3);
            builds.spawn(async move { builder.build().await });
        }
        let pools: Vec<_> = builds.join_all().await.into_iter().flatten().collect();
        assert_eq!(pools.len(), 2, "two pools of 3 fit into 8");
    })
    .await;
}

#[tokio::test]
async fn limits_are_read_again_once_no_pool_is_left() {
    with_role(10, |url, admin_url| async move {
        let admin = session(&admin_url).await;
        let raise = "DO $$ BEGIN EXECUTE format('ALTER ROLE %I CONNECTION LIMIT 20', \
                     'limited_' || current_database()); END $$";
        let live = pool(&url, 1).build().await.expect("first pool");
        admin.batch_execute(raise).await.expect("raise the limit");
        assert!(refused(pool(&url, 10)).await.contains("role limit 10"));
        let report = connection_report(&live).await.expect("report");
        assert_eq!(report.limits.role, Some(20), "the report asks the server");
        assert!(report.role_sessions >= 1);
        drop(live);
        pool(&url, 10).build().await.expect("the raised limit");
    })
    .await;
}

#[tokio::test]
async fn clamp_uses_the_room_left_and_refuses_below_the_minimum() {
    with_role(10, |url, _| async move {
        let clamp = |size| pool(&url, size).on_oversize(OnOversize::Clamp);
        let _first = pool(&url, 5).build().await.expect("5 of 8");
        let message = refused(clamp(9).require_min_size(4)).await;
        assert!(message.contains("needs at least 4"), "{message}");
        let second = clamp(9).build().await.expect("clamped");
        assert_eq!(second.status().max_size, 3);
        let warning = second.limit_warning().expect("not silent");
        assert!(warning.contains("using max_size 3"), "{warning}");
        let message = refused(clamp(1)).await;
        assert!(message.contains("needs at least 1"), "{message}");
        // A minimum of zero must not let clamping build a pool of no connections.
        let message = refused(clamp(1).require_min_size(0)).await;
        assert!(message.contains("needs at least 1"), "{message}");
    })
    .await;
}

#[tokio::test]
async fn warn_builds_the_requested_size() {
    with_role(4, |url, _| async move {
        let pool = pool(&url, 9).on_oversize(OnOversize::Warn);
        let pool = pool.build().await.expect("built");
        assert_eq!(pool.status().max_size, 9);
        assert_eq!(
            pool.connection_limits().map(|limits| limits.usable()),
            Some(4)
        );
        let warning = pool.limit_warning().expect("not silent");
        assert!(warning.contains("max_size 9 does not fit"), "{warning}");
        run(&pool, "SELECT 1").await.expect("usable");
    })
    .await;
}

#[tokio::test]
async fn pools_of_all_roles_share_the_database_limit() {
    with_role(-1, |url, admin_url| async move {
        limit_database(&admin_url, 10).await;
        let first = pool(&url, 5).build().await.expect("5 of 8");
        let message = refused(pool(&second_role(&url), 4)).await;
        assert!(message.contains("3 connections are left"), "{message}");
        assert!(message.contains("hold 5, 0 of them"), "{message}");
        // The database limit does not bind a superuser, but its sessions count.
        let message = refused(pool(&admin_url, 4)).await;
        assert!(message.contains("may use only 10"), "{message}");
        let second = pool(&second_role(&url), 3).build().await;
        drop(first);
        second.expect("3 of 3");
        pool(&admin_url, 20).build().await.expect("no other pool");
    })
    .await;
}

#[tokio::test]
async fn a_role_limit_counts_only_the_pools_of_that_role() {
    with_role(10, |url, _| async move {
        let _first = pool(&url, 8).build().await.expect("8 of 8");
        assert!(refused(pool(&url, 1)).await.contains("0 connections"));
        let second = pool(&second_role(&url), 8).build().await;
        second.expect("the other role has a limit of its own");
    })
    .await;
}

#[tokio::test]
async fn an_audit_pool_counts_while_it_is_alive() {
    with_role(10, |url, _| async move {
        // Keeps the record alive, so that the audit pool's share must be given
        // back.
        let _application = pool(&url, 1).build().await.expect("1 of 8");
        let mut settings = pool_settings().expect("pool settings");
        settings.connection_headroom = HEADROOM;
        settings.max_size = 5;
        let audit = djogi::migrate::build_audit_pool(&url, settings).await;
        let audit = audit.expect("5 of 7");
        assert!(refused(pool(&url, 3)).await.contains("hold 6"));
        drop(audit);
        pool(&url, 7).build().await.expect("7 of 7");
    })
    .await;
}

/// A pool that does not enforce the budget keeps the record alive, but not
/// another pool's headroom.
#[tokio::test]
async fn the_headroom_is_forgotten_with_the_last_enforcing_pool() {
    with_role(10, |url, _| async move {
        let with = |headroom| DjogiPool::builder(&url, WAIT, headroom).max_size(1);
        let warn = with(9).on_oversize(OnOversize::Warn).build().await;
        let _unchecked = warn.expect("warn");
        let first = with(2).build().await.expect("first pool");
        let second = with(2).build().await.expect("second pool");
        drop(first);
        let message = refused(with(3)).await;
        assert!(message.contains("differs from the 2"), "{message}");
        drop(second);
        with(3).build().await.expect("no enforcing pool is left");
    })
    .await;
}

#[tokio::test]
async fn headroom_must_leave_a_connection_and_agree_between_pools() {
    with_role(10, |url, _| async move {
        let with = |headroom| DjogiPool::builder(&url, WAIT, headroom).max_size(1);
        let message = refused(with(10)).await;
        assert!(
            message.contains("connection headroom 10 leaves no connection"),
            "{message}"
        );
        let _live = with(2).build().await.expect("first pool");
        let message = refused(with(3)).await;
        assert!(
            message.contains("headroom 3 differs from the 2"),
            "{message}"
        );
    })
    .await;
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

/// The other sessions stand for another instance of the application.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_connection_is_transient_and_the_pool_recovers() {
    with_role(4, |url, _| async move {
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(session(&url).await);
        }
        let pool = pool(&url, 2).build().await.expect("pool");
        let both = || async {
            tokio::join!(
                run(&pool, "SELECT pg_sleep(0.3)"),
                run(&pool, "SELECT pg_sleep(0.3)")
            )
        };
        let (a, b) = both().await;
        let error = a.and(b).expect_err("only one more connection is allowed");
        assert!(error.is_transient(), "{error:?}");
        match &error {
            DjogiError::Db(error) => {
                assert_eq!(error.code().map(|code| code.code()), Some("53300"));
            }
            other => panic!("{other:?}"),
        }

        drop(others);
        let recovered = Instant::now() + WAIT;
        loop {
            match both().await {
                (Ok(()), Ok(())) => break,
                _ if Instant::now() < recovered => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                (a, b) => panic!("not recovered: {a:?} {b:?}"),
            }
        }
        let status = pool.status();
        assert_eq!((status.size, status.available, status.waiting), (2, 2, 0));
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

/// Stands in front of the real server. Until `open` is set it closes every
/// connection at once, as a port does whose server is still starting.
struct Gate {
    url: String,
    open: Arc<AtomicBool>,
    refused: Arc<AtomicU32>,
}

impl Gate {
    async fn closed(url: &str) -> Self {
        let config: tokio_postgres::Config = url.parse().expect("URL");
        let host = match config.get_hosts().first() {
            Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
            other => panic!("the tests connect over TCP, not {other:?}"),
        };
        let server = (host, config.get_ports().first().copied().unwrap_or(5432));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (before, after) = url.rsplit_once('@').expect("URL with credentials");
        let (_, database) = after.split_once('/').expect("URL with a database");
        let gate = Self {
            url: format!("{before}@{address}/{database}"),
            open: Arc::default(),
            refused: Arc::default(),
        };
        let (open, refused) = (Arc::clone(&gate.open), Arc::clone(&gate.refused));
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if !open.load(Ordering::SeqCst) {
                    refused.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                let server = server.clone();
                tokio::spawn(async move {
                    let mut upstream = tokio::net::TcpStream::connect(server)
                        .await
                        .expect("the real server");
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        gate
    }
}

#[tokio::test]
async fn building_waits_for_a_server_that_starts() {
    with_role(10, |url, _| async move {
        let gate = Gate::closed(&url).await;
        let build = tokio::spawn(pool(&gate.url, 3).build());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!build.is_finished(), "gave up before the wait was over");
        gate.open.store(true, Ordering::SeqCst);
        let pool = build.await.expect("join").expect("the server is up");
        assert_eq!(pool.connection_limits().and_then(|l| l.role), Some(10));
        run(&pool, "SELECT 1").await.expect("usable");
    })
    .await;
}

#[tokio::test]
async fn building_waits_for_a_free_slot() {
    with_role(4, |url, _| async move {
        let mut others = Vec::new();
        for _ in 0..4 {
            others.push(session(&url).await);
        }
        let build = tokio::spawn(pool(&url, 2).build());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!build.is_finished(), "gave up before the wait was over");
        drop(others);
        build.await.expect("join").expect("a slot is free");
    })
    .await;
}

#[tokio::test]
async fn errors_that_waiting_cannot_fix_are_returned_at_once() {
    with_role(10, |url, _| async move {
        let started = Instant::now();
        let (address, _) = url.rsplit_once('/').expect("URL with a database");
        for (url, sqlstate) in [
            (url.replacen(":limited@", ":wrong@", 1), "28P01"),
            (format!("{address}/no_such_database"), "3D000"),
        ] {
            match pool(&url, 1).build().await {
                Err(DjogiError::Db(error)) => {
                    assert_eq!(error.code().map(|code| code.code()), Some(sqlstate));
                }
                other => panic!("{other:?}"),
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 1024]).await;
                // No PostgreSQL message has a length of zero.
                let _ = socket.write_all(&[b'R', 0, 0, 0, 0]).await;
            }
        });
        for url in [
            format!("postgres://nobody@{address}/not_postgres"),
            format!("{url}?sslmode=require"),
        ] {
            let outcome = pool(&url, 1).build().await;
            assert!(matches!(outcome, Err(DjogiError::Db(_))), "{outcome:?}");
        }
        assert!(started.elapsed() < WAIT, "{:?}", started.elapsed());
    })
    .await;
}

/// Whichever of the two reads the limits first, there is one attempt at a time,
/// each pool keeps to its own wait, and both know why it failed.
#[tokio::test]
async fn pools_that_wait_for_one_server_share_the_attempts() {
    with_role(10, |url, _| async move {
        for short_first in [true, false] {
            let gate = Gate::closed(&url).await;
            let started = Instant::now();
            let build = |wait| {
                let builder = DjogiPool::builder(&gate.url, wait, HEADROOM).max_size(1);
                tokio::spawn(builder.build())
            };
            let pause = tokio::time::sleep(Duration::from_millis(100));
            let (short, long) = if short_first {
                let short = build(SHORT_WAIT);
                pause.await;
                (short, build(WAIT))
            } else {
                let long = build(WAIT);
                pause.await;
                (build(SHORT_WAIT), long)
            };
            match short.await.expect("join") {
                Err(DjogiError::PoolTimeout {
                    phase: "limits",
                    waited,
                    last_failure: Some(_),
                    ..
                }) => assert_eq!(waited, SHORT_WAIT),
                other => panic!("{other:?}"),
            }
            // One attempt every 250 ms, and one more when the other pool takes
            // over.
            let attempts = u128::from(gate.refused.load(Ordering::SeqCst));
            let most = started.elapsed().as_millis() / 250 + 2;
            assert!((2..=most).contains(&attempts), "{attempts} of {most}");
            gate.open.store(true, Ordering::SeqCst);
            long.await.expect("join").expect("the server is up");
        }
    })
    .await;
}

#[tokio::test]
async fn an_unavailable_server_is_named_when_the_wait_is_over() {
    with_role(10, |url, _| async move {
        let gate = Gate::closed(&url).await;
        let builder = || DjogiPool::builder(&gate.url, SHORT_WAIT, HEADROOM).max_size(1);
        let message = refused(builder()).await;
        let expected = "pool timeout (limits) after 2s: last failure: ";
        assert!(message.starts_with(expected), "{message}");

        let started = Instant::now();
        let pool = builder().on_oversize(OnOversize::Warn).build().await;
        let pool = pool.expect("warn continues without the limits");
        assert!(started.elapsed() >= SHORT_WAIT, "waited for the server");
        assert_eq!(pool.connection_limits(), None);
        let warning = pool.limit_warning().expect("not silent");
        assert!(warning.contains("could not be read"), "{warning}");
        assert!(warning.contains(expected), "{warning}");
        gate.open.store(true, Ordering::SeqCst);
        usable(&pool).await;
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
        assert_eq!(
            refused(builder()).await,
            "pool timeout (limits) after 2s: no answer"
        );
        let pool = builder().on_oversize(OnOversize::Warn).build().await;
        let pool = pool.expect("warn builds without the limits");
        assert_eq!(pool.connection_limits(), None);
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
