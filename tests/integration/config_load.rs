//! Loading a `Djogi.toml` from the current directory.
//!
//! `figment::Jail` changes the current directory of the whole process, and the
//! test harness looks for `Djogi.toml` from there. Beside `#[djogi_test]` tests
//! such a test would make them read, or lose, its file, so these have a binary of
//! their own.

use djogi::DjogiConfig;

#[test]
#[allow(clippy::result_large_err)] // figment::Jail returns this error type.
fn loaded_cli_config_reads_package_and_bin_values() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/test"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000

            [cli]
            package = "my-workspace-bin"
            bin = "my-djogi"
            "#,
        )?;
        let cfg = DjogiConfig::load().expect("load");
        assert_eq!(cfg.cli.package, "my-workspace-bin");
        assert_eq!(cfg.cli.bin, "my-djogi");
        Ok(())
    });
}

/// Loading a TOML that omits `[database].max_connections` keeps
/// `None` rather than silently substituting a non-zero default
/// the `from_database_config` path must be able to fall through to
/// the builder default.
#[test]
#[allow(clippy::result_large_err)] // Jail returns figment::Error
fn loaded_config_without_max_connections_is_none() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/test"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000
            "#,
        )?;
        // No DATABASE_URL or DJOGI_DATABASE_MAX_CONNECTIONS in jail.
        let cfg = DjogiConfig::load().expect("load should succeed");
        assert!(
            cfg.database.max_connections.is_none(),
            "TOML without max_connections must remain None"
        );
        Ok(())
    });
}

#[test]
#[allow(clippy::result_large_err)] // Jail returns figment::Error
fn loaded_config_reads_three_database_urls_from_toml() {
    figment::Jail::expect_with(|jail| {
        // Empty process env values are treated as unset, so this
        // test pins the TOML surface without inheriting a developer
        // shell's CRUD_LOG_URL / EVENT_LOG_URL.
        jail.set_env("CRUD_LOG_URL", "");
        jail.set_env("EVENT_LOG_URL", "");
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/app"
            crud_log_url = "postgres://localhost/crud_log"
            event_log_url = "postgres://localhost/event_log"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000
            "#,
        )?;

        let cfg = DjogiConfig::load().expect("load should succeed");
        assert_eq!(
            cfg.database.crud_log_url.as_deref(),
            Some("postgres://localhost/crud_log")
        );
        assert_eq!(
            cfg.database.event_log_url.as_deref(),
            Some("postgres://localhost/event_log")
        );
        Ok(())
    });
}

#[test]
#[allow(clippy::result_large_err)] // Jail returns figment::Error
fn unprefixed_log_url_env_vars_override_toml() {
    figment::Jail::expect_with(|jail| {
        jail.set_env("CRUD_LOG_URL", "postgres://localhost/env_crud_log");
        jail.set_env("EVENT_LOG_URL", "postgres://localhost/env_event_log");
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/app"
            crud_log_url = "postgres://localhost/toml_crud_log"
            event_log_url = "postgres://localhost/toml_event_log"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000
            "#,
        )?;

        let cfg = DjogiConfig::load().expect("load should succeed");
        assert_eq!(
            cfg.database.crud_log_url.as_deref(),
            Some("postgres://localhost/env_crud_log")
        );
        assert_eq!(
            cfg.database.event_log_url.as_deref(),
            Some("postgres://localhost/env_event_log")
        );
        Ok(())
    });
}

#[test]
#[allow(clippy::result_large_err)] // Jail returns figment::Error
fn load_rejects_out_of_range_pk_flip_threshold() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/test"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000

            [migrate]
            pk_flip_long_tx_threshold_secs = 4000000000
            "#,
        )?;
        let result = DjogiConfig::load();
        assert!(
            result.is_err(),
            "load must reject pk_flip_long_tx_threshold_secs > i32::MAX"
        );
        Ok(())
    });
}

#[test]
#[allow(clippy::result_large_err)] // Jail returns figment::Error
fn load_from_workspace_rejects_out_of_range_threshold() {
    figment::Jail::expect_with(|jail| {
        jail.create_file(
            "Djogi.toml",
            r#"
            [database]
            url = "postgres://localhost/test"
            dev_mode = false

            [server]
            host = "0.0.0.0"
            port = 8000

            [migrate]
            pk_flip_long_tx_threshold_secs = 4000000000
            "#,
        )?;
        let workspace = std::env::current_dir().unwrap();
        let result = DjogiConfig::load_from_workspace(&workspace);
        assert!(
            result.is_err(),
            "load_from_workspace must reject pk_flip_long_tx_threshold_secs > i32::MAX"
        );
        Ok(())
    });
}
