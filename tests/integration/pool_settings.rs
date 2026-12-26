//! Where a pool's settings come from. The wait timeout and the connection
//! headroom have no default: every way to build a pool asks for them, and the
//! error for a missing one names the exact lines to add.
//!
//! Some of these tests change the environment, and building a pool reads it, so
//! every test here is `#[serial]`.

use std::time::Duration;

use djogi::DjogiError;
use djogi::config::DatabaseConfig;
use djogi::pg::limits::OnOversize;
use djogi::pg::pool::{
    DEFAULT_MAX_SIZE, DjogiPool, ENV_DATABASE_CONNECTION_HEADROOM, ENV_DATABASE_MAX_CONNECTIONS,
    ENV_DATABASE_ON_OVERSIZE, ENV_DATABASE_WAIT_TIMEOUT_MS, PoolSettings,
};
use djogi::testing::{pool_settings, setup_test_db, teardown_test_db};
use serial_test::serial;

/// Nothing listens there.
const NO_SERVER: &str = "postgres://nobody@127.0.0.1:1/nothing";
const WAIT: Duration = Duration::from_millis(50);

/// Sets the pool variables for one test and restores them afterwards.
struct Environment(Vec<(&'static str, Option<String>)>);

impl Environment {
    fn with(values: &[(&'static str, &str)]) -> Self {
        let names = [
            ENV_DATABASE_WAIT_TIMEOUT_MS,
            ENV_DATABASE_CONNECTION_HEADROOM,
            ENV_DATABASE_MAX_CONNECTIONS,
            ENV_DATABASE_ON_OVERSIZE,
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
        on_oversize: None,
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
        assert_eq!(settings.on_oversize, OnOversize::Error);

        file.max_connections = Some(25);
        file.on_oversize = Some(OnOversize::Clamp);
        let settings = PoolSettings::from_env_or_config(&file).expect("from the file");
        assert_eq!(settings.max_size, 25);
        assert_eq!(settings.on_oversize, OnOversize::Clamp);
    }
    let _environment = Environment::with(&[
        (ENV_DATABASE_WAIT_TIMEOUT_MS, "900"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "6"),
        (ENV_DATABASE_MAX_CONNECTIONS, " 42 "),
        (ENV_DATABASE_ON_OVERSIZE, "warn"),
    ]);
    let settings = PoolSettings::from_env_or_config(&file).expect("from the environment");
    assert_eq!(settings.wait_timeout, Duration::from_millis(900));
    assert_eq!(settings.connection_headroom, 6);
    assert_eq!(settings.max_size, 42);
    assert_eq!(settings.on_oversize, OnOversize::Warn);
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
        (ENV_DATABASE_ON_OVERSIZE, "truncate"),
        (ENV_DATABASE_WAIT_TIMEOUT_MS, ""),
        (ENV_DATABASE_CONNECTION_HEADROOM, " "),
        (ENV_DATABASE_MAX_CONNECTIONS, ""),
        (ENV_DATABASE_ON_OVERSIZE, " "),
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

#[tokio::test]
#[serial]
async fn the_builder_refuses_unusable_values_without_connecting() {
    let refused = |wait, headroom, size: usize, min| async move {
        let builder = DjogiPool::builder(NO_SERVER, wait, headroom)
            .max_size(size)
            .require_min_size(min);
        message(builder.build().await)
    };
    assert!(
        refused(Duration::ZERO, 2, 5, 1)
            .await
            .contains("above zero")
    );
    assert!(
        refused(Duration::MAX, 2, 5, 1)
            .await
            .contains("wait timeout")
    );
    for headroom in [0, 1] {
        let message = refused(WAIT, headroom, 5, 1).await;
        assert!(message.contains("keep at least 2"), "{message}");
    }
    assert!(refused(WAIT, 2, 0, 1).await.contains(">= 1"));
    assert!(refused(WAIT, 2, 262_144, 1).await.contains("262143"));
    assert!(refused(WAIT, 2, 1, 2).await.contains("needs at least 2"));
}

#[tokio::test]
#[serial]
async fn connect_takes_its_size_and_policy_from_the_environment() {
    let _environment = Environment::with(&[
        (ENV_DATABASE_MAX_CONNECTIONS, "3"),
        (ENV_DATABASE_ON_OVERSIZE, "warn"),
    ]);
    let pool = DjogiPool::connect(NO_SERVER, WAIT, 2).await.expect("built");
    assert_eq!(pool.status().max_size, 3);

    let builder = DjogiPool::builder(NO_SERVER, WAIT, 2).on_oversize(OnOversize::Warn);
    let pool = builder.build().await.expect("built");
    assert_eq!(
        pool.status().max_size,
        5,
        "the builder ignores the environment"
    );
    drop(_environment);

    let _environment = Environment::with(&[(ENV_DATABASE_MAX_CONNECTIONS, "0")]);
    let message = message(DjogiPool::connect(NO_SERVER, WAIT, 2).await);
    assert!(message.contains(ENV_DATABASE_MAX_CONNECTIONS), "{message}");
}

#[tokio::test]
#[serial]
async fn from_database_config_uses_every_setting() {
    let mut file = config(Some(50), Some(2));
    file.max_connections = Some(4);
    file.on_oversize = Some(OnOversize::Warn);
    let _environment = Environment::with(&[]);
    let pool = DjogiPool::from_database_config(&file).await.expect("built");
    assert_eq!(pool.status().max_size, 4);
}

/// With the default policy an unreachable server fails the build, not the
/// first query.
#[tokio::test]
#[serial]
async fn an_unreachable_server_fails_the_build() {
    let outcome = DjogiPool::builder(NO_SERVER, WAIT, 2).build().await;
    let error = outcome.expect_err("no server");
    assert!(
        matches!(
            error,
            DjogiError::PoolTimeout {
                phase: "limits",
                waited: WAIT,
                ..
            }
        ),
        "{error:?}"
    );
}

#[allow(clippy::result_large_err)] // `Jail` returns `figment::Error`
#[test]
#[serial]
fn the_test_harness_needs_the_settings() {
    figment::Jail::expect_with(|jail| {
        jail.create_file("Djogi.toml", "[database]\n")?;
        let _environment = Environment::with(&[]);
        let message = message(pool_settings());
        assert!(message.contains("`wait_timeout_ms = 5000`"), "{message}");
        assert!(message.contains("`connection_headroom = 5`"), "{message}");

        jail.create_file(
            "Djogi.toml",
            "[database]\nwait_timeout_ms = 300\nconnection_headroom = 3\n\
             max_connections = 7\non_oversize = \"clamp\"\n",
        )?;
        let settings = pool_settings().expect("from the file");
        assert_eq!(settings.wait_timeout, Duration::from_millis(300));
        assert_eq!(settings.connection_headroom, 3);
        assert_eq!(settings.max_size, 7);
        assert_eq!(settings.on_oversize, OnOversize::Clamp);
        Ok(())
    });
}

/// Needs a server, unlike the tests above.
#[tokio::test]
#[serial]
async fn the_test_harness_uses_the_configured_size_and_policy() {
    let required = [
        (ENV_DATABASE_WAIT_TIMEOUT_MS, "30000"),
        (ENV_DATABASE_CONNECTION_HEADROOM, "5"),
    ];
    {
        let mut values = required.to_vec();
        values.push((ENV_DATABASE_MAX_CONNECTIONS, "3"));
        let _environment = Environment::with(&values);
        let (cleanup, ctx) = setup_test_db().await.expect("test database");
        let size = ctx.share_pool().expect("a pool").status().max_size;
        drop(ctx);
        teardown_test_db(cleanup).await;
        assert_eq!(size, 3);
    }
    let mut values = required.to_vec();
    values.push((ENV_DATABASE_MAX_CONNECTIONS, "200000"));
    let _environment = Environment::with(&values);
    let error = setup_test_db().await.err().expect("refused").to_string();
    assert!(error.contains("max_size 200000 does not fit"), "{error}");
}
