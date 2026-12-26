//! `djogi db seed` runs its seeds in the database the configuration names.

use std::path::Path;
use std::process::{Command, Output};

use djogi::migrate::{
    create_workspace_dir_all, remove_workspace_dir_all, replace_db_in_url, write_workspace_file,
};
use djogi::prelude::*;
use djogi::testing::cli::{current_database, temp_workspace, write_minimal_djogi_toml};

#[model(table = "seeded_countries", pk = Serial)]
#[derive(Debug, Clone)]
pub struct SeededCountry {
    pub name: String,
}

fn write_seed(workspace: &Path, database: &str) {
    let directory = workspace.join("seeds").join(database);
    create_workspace_dir_all(workspace, &directory).expect("seeds directory");
    write_workspace_file(
        workspace,
        directory.join("countries.sql"),
        b"INSERT INTO seeded_countries (name) VALUES ('Kenya');\n",
    )
    .expect("seed file");
}

/// The URL of the database this test runs in.
async fn test_database_url(ctx: &mut DjogiContext) -> String {
    replace_db_in_url(
        &std::env::var("DATABASE_URL").expect("DATABASE_URL"),
        &current_database(ctx).await,
    )
    .expect("per-test database URL")
}

fn seed(workspace: &Path, url: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_djogi"))
        .args(["db", "seed"])
        .args(arguments)
        .current_dir(workspace)
        .env("DATABASE_URL", url)
        .env_remove("CRUD_LOG_URL")
        .output()
        .expect("run djogi")
}

fn assert_success(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
}

#[djogi::djogi_test(sync_models = [SeededCountry])]
async fn seeds_run_in_the_database_of_the_configured_url(mut ctx: DjogiContext) {
    let workspace = temp_workspace("db-seed-main");
    let url = test_database_url(&mut ctx).await;
    write_minimal_djogi_toml(&workspace, &url);
    write_seed(&workspace, "main");

    assert_success(&seed(&workspace, &url, &[]));
    // `main` is the default, so naming it changes nothing: the seed is applied
    // once.
    assert_success(&seed(&workspace, &url, &["--database", "main"]));

    let rows = SeededCountry::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Kenya");
    remove_workspace_dir_all(&workspace, &workspace).expect("remove workspace");
}

#[djogi::djogi_test(sync_models = [SeededCountry])]
async fn log_database_seeds_run_in_the_configured_log_database(mut ctx: DjogiContext) {
    let workspace = temp_workspace("db-seed-crud-log");
    let log_url = test_database_url(&mut ctx).await;
    let app_url = replace_db_in_url(&log_url, "no_such_database").expect("application URL");
    write_workspace_file(
        &workspace,
        workspace.join("Djogi.toml"),
        format!("[database]\nurl = \"{app_url}\"\ncrud_log_url = \"{log_url}\"\n").as_bytes(),
    )
    .expect("Djogi.toml");
    write_seed(&workspace, "crud_log");

    assert_success(&seed(&workspace, &app_url, &["--database", "crud_log"]));

    let rows = SeededCountry::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    remove_workspace_dir_all(&workspace, &workspace).expect("remove workspace");
}

/// A URL that names a second server or database is refused as such, with and
/// without `--allow-non-localhost`, and nothing is connected to.
fn assert_ambiguous_url_refused(workspace: &Path, app_url: &str, database: &str) {
    for extra in [&[][..], &["--allow-non-localhost"][..]] {
        let mut arguments = vec!["--database", database];
        arguments.extend_from_slice(extra);
        let output = seed(workspace, app_url, &arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(
            stderr.contains("the database URL must name one server and one database"),
            "{arguments:?}: {stderr}"
        );
    }
}

/// Hosts under `.invalid` never resolve, so a run that did connect fails fast.
const AMBIGUOUS_URLS: [&str; 2] = [
    "postgres://one.invalid/app?dbname=other",
    "postgres://one.invalid,two.invalid/app",
];

#[test]
fn an_ambiguous_application_url_is_refused_before_the_localhost_gate() {
    let workspace = temp_workspace("db-seed-ambiguous-main");
    for url in AMBIGUOUS_URLS {
        write_minimal_djogi_toml(&workspace, url);
        assert_ambiguous_url_refused(&workspace, url, "main");
    }
    remove_workspace_dir_all(&workspace, &workspace).expect("remove workspace");
}

#[test]
fn an_ambiguous_log_url_is_refused_before_the_localhost_gate() {
    let workspace = temp_workspace("db-seed-ambiguous-crud-log");
    let app_url = "postgres://localhost/app";
    for url in AMBIGUOUS_URLS {
        write_workspace_file(
            &workspace,
            workspace.join("Djogi.toml"),
            format!("[database]\nurl = \"{app_url}\"\ncrud_log_url = \"{url}\"\n").as_bytes(),
        )
        .expect("Djogi.toml");
        assert_ambiguous_url_refused(&workspace, app_url, "crud_log");
    }
    remove_workspace_dir_all(&workspace, &workspace).expect("remove workspace");
}
