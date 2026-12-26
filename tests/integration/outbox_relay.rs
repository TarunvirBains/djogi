//! The reference relay as a process: what it needs to start, and that it
//! delivers rows with the smallest pool it accepts.

use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use djogi::prelude::*;
use djogi::testing::{outbox_rows_for_test, setup_test_db, sync_models, teardown_test_db};

const OUTBOX: &str = "relay_events_outbox";

#[model(table = "relay_events", pk = HeerId, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct RelayEvent {
    pub label: String,
}

/// The relay for `url` with only the pool variables a test sets.
fn relay(url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_djogi-outbox-relay"));
    command
        .env("DATABASE_URL", url)
        .env("OUTBOX_TABLES", OUTBOX)
        .env("OUTBOX_POLL_MS", "50")
        .env_remove("DJOGI_DATABASE_WAIT_TIMEOUT_MS")
        .env_remove("DJOGI_DATABASE_CONNECTION_HEADROOM")
        .env_remove("DJOGI_DATABASE_MAX_CONNECTIONS")
        .env_remove("DJOGI_DATABASE_ON_OVERSIZE")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Ends the relay also when the test fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The output of a relay that must exit by itself.
fn exit(mut command: Command) -> Output {
    let mut child = command.spawn().expect("start the relay");
    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().expect("wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the relay kept running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("output")
}

#[test]
fn the_relay_names_the_settings_it_misses() {
    let output = exit(relay("postgres://djogi@127.0.0.1:1/unused"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`DJOGI_DATABASE_WAIT_TIMEOUT_MS=5000`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`DJOGI_DATABASE_CONNECTION_HEADROOM=5`"),
        "{stderr}"
    );
}

#[test]
fn the_relay_refuses_a_pool_of_one() {
    let mut command = relay("postgres://djogi@127.0.0.1:1/unused");
    command
        .env("DJOGI_DATABASE_WAIT_TIMEOUT_MS", "500")
        .env("DJOGI_DATABASE_CONNECTION_HEADROOM", "2")
        .env("DJOGI_DATABASE_MAX_CONNECTIONS", "1");
    let output = exit(command);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("needs at least 2"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_publishes_with_a_pool_of_two() {
    let (cleanup, mut ctx) = setup_test_db().await.expect("test database");
    sync_models(
        &mut ctx,
        &[<RelayEvent as djogi::model::Model>::descriptor()],
    )
    .await
    .expect("sync models");
    for label in ["first", "second", "third"] {
        let event = RelayEvent {
            label: label.to_owned(),
            ..Default::default()
        };
        RelayEvent::create(&mut ctx, event).await.expect("create");
    }

    let mut command = relay(&cleanup.test_url().expect("URL"));
    // Nothing here waits the timeout out; it has to cover connecting.
    command
        .env("DJOGI_DATABASE_WAIT_TIMEOUT_MS", "30000")
        .env("DJOGI_DATABASE_CONNECTION_HEADROOM", "2")
        .env("DJOGI_DATABASE_MAX_CONNECTIONS", "2");
    let running = Running(command.spawn().expect("start the relay"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let states = loop {
        let rows = outbox_rows_for_test(&mut ctx, OUTBOX).await.expect("rows");
        let states: Vec<String> = rows.into_iter().map(|row| row.state).collect();
        if states.iter().all(|state| state == "published") || Instant::now() > deadline {
            break states;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    drop(running);
    drop(ctx);
    teardown_test_db(cleanup).await;
    assert_eq!(states, vec!["published"; 3]);
}

/// The relay collects no `tracing` events, so a smaller pool must show on
/// stderr.
#[test]
fn the_relay_reports_a_clamped_pool() {
    use std::io::{BufRead as _, BufReader};

    let mut command = relay(&std::env::var("DATABASE_URL").expect("DATABASE_URL"));
    command
        .env("DJOGI_DATABASE_WAIT_TIMEOUT_MS", "30000")
        .env("DJOGI_DATABASE_CONNECTION_HEADROOM", "5")
        .env("DJOGI_DATABASE_MAX_CONNECTIONS", "200000")
        .env("DJOGI_DATABASE_ON_OVERSIZE", "clamp");
    let mut running = Running(command.spawn().expect("start the relay"));
    let stderr = running.0.stderr.take().expect("piped");
    let mut line = String::new();
    BufReader::new(stderr).read_line(&mut line).expect("read");
    assert!(line.contains("using max_size"), "{line}");
}
