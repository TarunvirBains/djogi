// Pool behaviour when a whole server is full or restarts.
//
// These tests take every connection slot of the server and restart it, so they
// need one of their own: `scripts/pool-server-tests` starts it and sets the URL
// variable below. The target is not part of a plain `cargo test`.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use djogi::DjogiError;
use djogi::pg::pool::DjogiPool;
use tokio::task::JoinSet;
use tokio_postgres::{Client, NoTls};

const WAIT: Duration = Duration::from_secs(2);
/// The container `scripts/pool-server-tests` starts the server in.
const CONTAINER: &str = "djogi-pool-tests";
/// Enough for the server to start on a slow machine.
const RESTART_WAIT: Duration = Duration::from_secs(60);

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("run scripts/pool-server-tests ({name})"))
}

fn admin_url() -> String {
    setting("DJOGI_POOL_TEST_SERVER_URL")
}

async fn session(url: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, driver) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(driver);
    Ok(client)
}

/// The server allows 12 connections and reserves 3 of them.
#[tokio::test]
#[serial_test::serial]
async fn reserved_slots_do_not_count_and_a_full_server_refuses_with_a_transient_error() {
    let admin = session(&admin_url()).await.expect("connect");
    admin
        .batch_execute(
            "DROP ROLE IF EXISTS ordinary; CREATE ROLE ordinary LOGIN PASSWORD 'ordinary'",
        )
        .await
        .expect("role");
    drop(admin);
    let (_, address) = admin_url()
        .rsplit_once('@')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .expect("URL with credentials");
    // djogi-allow-secret: password of a role the test creates on its own throwaway server
    let url = format!("postgres://ordinary:ordinary@{address}");
    let build = |size, wait| DjogiPool::builder(&url, wait, 2).max_size(size).build();

    let refused = build(8, RESTART_WAIT).await.expect_err("refused");
    let message = refused.to_string();
    assert!(
        message.contains("max_connections 12 less 3 reserved"),
        "{message}"
    );
    drop(build(7, RESTART_WAIT).await.expect("12 - 3 reserved - 2 kept free"));

    let mut others = Vec::new();
    let refusal = loop {
        assert!(others.len() < 12, "the server accepts more than its limit");
        match session(&url).await {
            Ok(client) => others.push(client),
            Err(error) => break error,
        }
    };
    assert_eq!(refusal.code().map(|code| code.code()), Some("53300"));
    let error = build(1, WAIT)
        .await
        .expect_err("no slot is left to read the limits");
    assert!(error.is_transient(), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("after 2s: last failure: "), "{message}");
    assert!(message.contains("53300"), "{message}");

    let waiting = tokio::spawn(build(1, RESTART_WAIT));
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(others);
    waiting.await.expect("join").expect("slots are free again");
}

async fn docker(arguments: &[&str]) {
    let mut command = std::process::Command::new("docker");
    command.args(arguments).arg(CONTAINER);
    let status = tokio::task::spawn_blocking(move || command.status());
    assert!(status.await.expect("join").expect("docker").success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn a_pool_is_built_once_a_stopped_server_has_started() {
    docker(&["stop", "-t", "2"]).await;
    let build = DjogiPool::builder(admin_url(), RESTART_WAIT, 2).max_size(1);
    let build = tokio::spawn(build.build());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let waiting = !build.is_finished();
    docker(&["start"]).await;
    assert!(waiting, "gave up while the server was stopped");
    build.await.expect("join").expect("the server has started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn a_restart_loses_no_acknowledged_write_and_the_pool_recovers() {
    let pool = DjogiPool::builder(admin_url(), WAIT, 2)
        .max_size(5)
        .build()
        .await
        .expect("pool");
    let admin = session(&admin_url()).await.expect("connect");
    admin
        .batch_execute("DROP TABLE IF EXISTS writes; CREATE TABLE writes (id bigint PRIMARY KEY)")
        .await
        .expect("table");
    drop(admin);

    let next = Arc::new(AtomicI64::new(0));
    let restarted_at = Arc::new(AtomicI64::new(i64::MAX));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut writers = JoinSet::new();
    for _ in 0..20 {
        let (pool, next, restarted_at) =
            (pool.clone(), Arc::clone(&next), Arc::clone(&restarted_at));
        writers.spawn(async move {
            let (mut acknowledged, mut failed) = (Vec::new(), 0_usize);
            // Every writer goes on until a write that started after the restart
            // has succeeded.
            loop {
                assert!(Instant::now() < deadline, "the pool did not recover");
                let id = next.fetch_add(1, Ordering::SeqCst);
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
                        if id >= restarted_at.load(Ordering::SeqCst) {
                            return (acknowledged, failed);
                        }
                    }
                    Err(_) => {
                        failed += 1;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        });
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    docker(&["restart", "-t", "2"]).await;
    restarted_at.store(next.load(Ordering::SeqCst), Ordering::SeqCst);

    let (mut acknowledged, mut failed) = (Vec::new(), 0);
    for (ids, failures) in writers.join_all().await {
        acknowledged.extend(ids);
        failed += failures;
    }
    assert!(failed > 0, "the restart interrupted writes");
    let admin = session(&admin_url()).await.expect("connect");
    let stored: i64 = admin
        .query_one(
            "SELECT count(*) FROM writes WHERE id = ANY($1)",
            &[&acknowledged],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(usize::try_from(stored), Ok(acknowledged.len()));
    let status = pool.status();
    assert_eq!((status.available, status.waiting), (status.size, 0));
}
