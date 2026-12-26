//! Commands that connect use the configured pool settings, and name the ones
//! that are missing; the other commands need none.

use std::path::PathBuf;
use std::process::{Command, Output};

const NO_SERVER: &str = "postgres://nobody@127.0.0.1:1/nothing";

struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str, database: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djogi_{name}_{}", std::process::id()));
        std::fs::create_dir_all(path.join("migrations")).expect("workspace");
        std::fs::write(path.join("Djogi.toml"), format!("[database]\n{database}"))
            .expect("Djogi.toml");
        Self(path)
    }

    /// Runs `djogi` here without the pool variables of the test environment.
    fn djogi(&self, arguments: &[&str]) -> Output {
        let mut command = self.command(arguments);
        let output = command.env("DATABASE_URL", NO_SERVER).output();
        output.expect("run djogi")
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_djogi"));
        command
            .args(arguments)
            .current_dir(&self.0)
            .env_remove("DJOGI_DATABASE_WAIT_TIMEOUT_MS")
            .env_remove("DJOGI_DATABASE_CONNECTION_HEADROOM")
            .env_remove("DJOGI_DATABASE_MAX_CONNECTIONS")
            .env_remove("DJOGI_DATABASE_ON_OVERSIZE");
        command
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn commands_that_connect_name_the_lines_to_add() {
    let workspace = Workspace::new("pool_settings_missing", "");
    for arguments in [
        &["migrations", "status"][..],
        &["live", "show", "1"],
        &["analyze"],
        &["verify"],
        &["db", "seed"],
        &["db", "cleanup-test-dbs", "--dry-run"],
    ] {
        let output = workspace.djogi(arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        for line in [
            "`wait_timeout_ms = 5000`",
            "`connection_headroom = 5`",
            "`DJOGI_DATABASE_WAIT_TIMEOUT_MS=5000`",
            "`DJOGI_DATABASE_CONNECTION_HEADROOM=5`",
        ] {
            assert!(stderr.contains(line), "{arguments:?}: {stderr}");
        }
        assert!(!stderr.contains("unreachable"), "{arguments:?}: {stderr}");
    }
}

#[test]
fn a_command_that_does_not_connect_needs_no_settings() {
    let workspace = Workspace::new("pool_settings_unused", "");
    let output = workspace.djogi(&["schema"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("wait_timeout_ms"), "{stderr}");
}

#[test]
fn settings_in_the_file_are_enough() {
    let workspace = Workspace::new(
        "pool_settings_file",
        "wait_timeout_ms = 200\nconnection_headroom = 5\n",
    );
    let output = workspace.djogi(&["migrations", "status"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("pool timeout (limits) after 200ms"),
        "{stderr}"
    );
}

/// Needs the server in `DATABASE_URL`, unlike the tests above.
#[test]
fn the_configured_size_and_policy_reach_a_command() {
    let workspace = Workspace::new(
        "pool_settings_size",
        "wait_timeout_ms = 30000\nconnection_headroom = 5\nmax_connections = 200000\n",
    );
    let stderr = |variables: &[(&str, &str)]| {
        let mut command = workspace.command(&["migrations", "status"]);
        let output = command.envs(variables.iter().copied()).output();
        let output = output.expect("run djogi");
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let (code, message) = stderr(&[]);
    assert_eq!(code, Some(1), "{message}");
    assert!(
        message.contains("max_size 200000 does not fit"),
        "{message}"
    );

    let (code, message) = stderr(&[("DJOGI_DATABASE_MAX_CONNECTIONS", "150000")]);
    assert_eq!(code, Some(1), "{message}");
    assert!(
        message.contains("max_size 150000 does not fit"),
        "{message}"
    );

    // The command goes on, and says so.
    for (policy, note) in [("clamp", "using max_size"), ("warn", "does not fit")] {
        let (_, message) = stderr(&[("DJOGI_DATABASE_ON_OVERSIZE", policy)]);
        assert!(
            message.contains("djogi: warning: pool max_size"),
            "{message}"
        );
        assert!(message.contains(note), "{message}");
        assert!(!message.contains("Lower max_size"), "{message}");
    }
}

#[test]
fn the_live_daemon_refuses_a_configured_pool_of_one() {
    let workspace = Workspace::new(
        "pool_settings_daemon",
        "wait_timeout_ms = 200\nconnection_headroom = 5\nmax_connections = 1\n",
    );
    let output = workspace.djogi(&["live", "daemon"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("needs at least 2"), "{stderr}");
}
