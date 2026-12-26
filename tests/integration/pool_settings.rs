//! Where a pool's settings come from. The wait timeout and the connection
//! headroom have no default: every way to build a pool asks for them, and the
//! error for a missing one names the exact lines to add.
//!
//! Some of these tests change the environment, and building a pool reads it, so
//! every test here is `#[serial]`.

use std::time::Duration;

use djogi::DjogiError;
use djogi::config::DatabaseConfig;
use djogi::pg::pool::{
    DEFAULT_MAX_SIZE, ENV_DATABASE_CONNECTION_HEADROOM, ENV_DATABASE_MAX_CONNECTIONS,
    ENV_DATABASE_WAIT_TIMEOUT_MS, PoolSettings,
};
use serial_test::serial;

/// Nothing listens there.
const NO_SERVER: &str = "postgres://nobody@127.0.0.1:1/nothing";

/// Sets the pool variables for one test and restores them afterwards.
struct Environment(Vec<(&'static str, Option<String>)>);

impl Environment {
    fn with(values: &[(&'static str, &str)]) -> Self {
        let names = [
            ENV_DATABASE_WAIT_TIMEOUT_MS,
            ENV_DATABASE_CONNECTION_HEADROOM,
            ENV_DATABASE_MAX_CONNECTIONS,
        ];
        let prior = names.map(|name| (name, std::env::var(name).ok())).to_vec();
        for name in names {
            // SAFETY: the tests that read or write the environment are serial.
            unsafe { std::env::remove_var(name) };
        }
        for (name, value) in values {
            // SAFETY: as above.
            unsafe { std::env::set_var(name, value) };
        }
        Self(prior)
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            // SAFETY: the test still holds the serial lock.
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

fn config(wait_timeout_ms: Option<u64>, connection_headroom: Option<u32>) -> DatabaseConfig {
    DatabaseConfig {
        url: NO_SERVER.to_owned(),
        crud_log_url: None,
        event_log_url: None,
        max_connections: None,
        wait_timeout_ms,
        connection_headroom,
        dev_mode: false,
    }
}

fn message<T>(result: Result<T, DjogiError>) -> String {
    match result {
        Err(DjogiError::Validation(message)) => message,
        Err(other) => panic!("not a validation error: {other:?}"),
        Ok(_) => panic!("accepted"),
    }
}

#[test]
#[serial]
fn missing_settings_name_the_lines_to_add() {
    let _environment = Environment::with(&[]);
    let both = message(PoolSettings::from_env_or_config(&config(None, None)));
    for line in [
        "`wait_timeout_ms = 5000`",
        "`connection_headroom = 5`",
        "`[database]` in Djogi.toml",
        "`DJOGI_DATABASE_WAIT_TIMEOUT_MS=5000`",
        "`DJOGI_DATABASE_CONNECTION_HEADROOM=5`",
    ] {
        assert!(both.contains(line), "{line} is missing from: {both}");
    }
    assert!(
        !both.contains('\n'),
        "one line, also in Debug output: {both}"
    );

    let headroom = message(PoolSettings::from_env_or_config(&config(Some(700), None)));
    assert!(headroom.contains("connection_headroom = 5"), "{headroom}");
    assert!(!headroom.contains("wait_timeout_ms"), "{headroom}");
    let wait = message(PoolSettings::from_env_or_config(&config(None, Some(5))));
    assert!(wait.contains("wait_timeout_ms = 5000"), "{wait}");
    assert!(!wait.contains("connection_headroom"), "{wait}");

    let environment_only = message(PoolSettings::from_env());
    assert!(
        !environment_only.contains("Djogi.toml"),
        "{environment_only}"
    );
}

#[test]
#[serial]
fn the_environment_wins_over_the_file() {
    let mut file = config(Some(700), Some(4));
    {
        let _environment = Environment::with(&[]);
        let settings = PoolSettings::from_env_or_config(&file).expect("from the file");
        assert_eq!(settings.wait_timeout, Duration::from_millis(700));
        assert_eq!(settings.connection_headroom, 4);
        assert_eq!(settings.max_size, DEFAULT_MAX_SIZE);

        file.max_connections = Some(25);
        let settings = PoolSettings::from_env_or_config(&file).expect("from the file");
        assert_eq!(settings.max_size, 25);
    }
    let _environment = Environment::with(&[
        (ENV_DATABASE_WAIT_TIMEOUT_MS, "900"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "6"),
        (ENV_DATABASE_MAX_CONNECTIONS, " 42 "),
    ]);
    let settings = PoolSettings::from_env_or_config(&file).expect("from the environment");
    assert_eq!(settings.wait_timeout, Duration::from_millis(900));
    assert_eq!(settings.connection_headroom, 6);
    assert_eq!(settings.max_size, 42);
    assert_eq!(PoolSettings::from_env().expect("environment"), settings);
}

#[test]
#[serial]
fn unusable_values_are_refused_where_they_are_set() {
    // Valid values in the file must not hide a mistake in the environment.
    let mut file = config(Some(700), Some(4));
    file.max_connections = Some(25);
    for (name, value) in [
        (ENV_DATABASE_WAIT_TIMEOUT_MS, "0"),
        (ENV_DATABASE_WAIT_TIMEOUT_MS, "5s"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "0"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "1"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "-3"),
        (ENV_DATABASE_MAX_CONNECTIONS, "0"),
        (ENV_DATABASE_MAX_CONNECTIONS, "-1"),
        (ENV_DATABASE_MAX_CONNECTIONS, "ten"),
        (ENV_DATABASE_WAIT_TIMEOUT_MS, ""),
        (ENV_DATABASE_CONNECTION_HEADROOM, " "),
        (ENV_DATABASE_MAX_CONNECTIONS, ""),
    ] {
        let _environment = Environment::with(&[(name, value)]);
        let message = message(PoolSettings::from_env_or_config(&file));
        assert!(message.starts_with(name), "{name}={value}: {message}");
    }
    let _environment = Environment::with(&[]);
    let zero = message(PoolSettings::from_env_or_config(&config(Some(0), Some(4))));
    assert!(zero.contains("wait_timeout_ms under [database]"), "{zero}");
    let one = message(PoolSettings::from_env_or_config(&config(
        Some(700),
        Some(1),
    )));
    assert!(one.contains("at least 2"), "{one}");
    file.max_connections = Some(0);
    let none = message(PoolSettings::from_env_or_config(&file));
    assert!(none.contains("max_connections under [database]"), "{none}");
}
