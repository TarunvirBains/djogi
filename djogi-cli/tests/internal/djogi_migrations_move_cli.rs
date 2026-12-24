//! Applying a model move in a binary that links the models.
//!
//! Once a named app has an applied migration, `apply` compares it with the
//! tables the linked models give it, so the recorded snapshot of the app a model
//! joins then decides whether the move applies. The first migration of a new app
//! is not compared. The unit tests of `djogi-cli` link no models, and there the
//! snapshot itself scopes the comparison, so these tests have a binary of their
//! own. It links the models as they are after the move.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use djogi::DjogiEnum;
use djogi::migrate::{
    AppLifecycle, AppliedSchema, BucketKey, Classification, ComposeError, ComposeRequest,
    InventoryDescriptorProvider, LOCK_FILE_NAME, LedgerStatus, VerifySeverity,
    acquire_workspace_lock, bucket_dir, compose, load_pending, load_snapshot, pending_json_path,
    project_from_inventory, read_workspace_dir, read_workspace_file_to_string,
    remove_workspace_dir_all, remove_workspace_file, replace_db_in_url, save_snapshot,
    select_all_ledger_rows, snapshot_path, up_filename, verify_bucket, workspace_path_exists,
    write_workspace_file,
};
use djogi::prelude::*;
use djogi::testing::cli::{current_database, temp_workspace, write_minimal_djogi_toml};
use djogi::testing::outbox_rows_for_test;

djogi::apps! {
    #[app(database = "main")]
    pub struct Billing;

    #[app(database = "main")]
    pub struct Catalog;

    // An app with no tables of its own until a model moves into it.
    #[app(database = "main")]
    pub struct Archive;

    // An app whose only model, `Receipt`, has moved out of it.
    #[app(database = "main")]
    pub struct OldBilling;
}

/// The labels of the apps above.
const APPS: [&str; 4] = ["billing", "catalog", "archive", "oldbilling"];

#[model(table = "authors", app = Catalog, moved_from_app = Billing)]
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
}

#[derive(DjogiEnum, Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize)]
#[djogi_enum(name = "editor_standing", rename_all = "snake_case")]
pub enum EditorStanding {
    #[default]
    Active,
    Retired,
}

#[model(table = "editors", app = Catalog, moved_from_app = Billing, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct Editor {
    #[field(index)]
    pub name: String,
    pub standing: EditorStanding,
}

#[model(table = "drafts", app = Archive, moved_from_app = Billing)]
#[derive(Debug, Clone)]
pub struct Draft {
    pub title: String,
}

#[model(table = "memos", app = Catalog, moved_from_app = Billing, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct Memo {
    #[field(index)]
    pub subject: String,
}

#[derive(DjogiEnum, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[djogi_enum(name = "translator_fluency", rename_all = "snake_case")]
pub enum TranslatorFluency {
    #[default]
    Working,
    Native,
}

#[model(table = "translators", app = Catalog, moved_from_app = Billing)]
#[derive(Debug, Clone)]
pub struct Translator {
    pub fluency: TranslatorFluency,
}

#[model(table = "receipts", app = Billing, moved_from_app = OldBilling)]
#[derive(Debug, Clone)]
pub struct Receipt {
    pub total: i64,
}

#[model(table = "books", app = Catalog)]
#[derive(Debug, Clone)]
pub struct Book {
    pub title: String,
}

#[model(table = "invoices", app = Billing)]
#[derive(Debug, Clone)]
pub struct Invoice {
    pub total: i64,
}

fn bucket(app: &str) -> BucketKey {
    BucketKey {
        database: "main".to_string(),
        app: app.to_string(),
    }
}

/// The apps of the linked models, as `compose` takes them.
fn app_lifecycles() -> [AppLifecycle; 4] {
    APPS.map(|label| AppLifecycle {
        label: label.to_string(),
        database: "main".to_string(),
        renamed_from: None,
        tombstone: false,
    })
}

/// Cut `tables` and their indexes out of `from` and paste them into `to`, with
/// a copy of the enum types their columns use. The entries are pasted as they
/// are: the `app` they still name is how `compose` sees that the model moved.
fn carry(from: &mut AppliedSchema, to: &mut AppliedSchema, tables: &[&str]) {
    for name in tables {
        let table = from.models.remove(*name).expect("a table to cut");
        for column in &table.columns {
            if let Some(kind) = from.enums.get(&column.sql_type) {
                to.enums.insert(column.sql_type.clone(), kind.clone());
            }
        }
        to.models.insert((*name).to_string(), table);
    }
    let (cut, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut from.indexes)
        .into_iter()
        .partition(|index| tables.contains(&index.table.as_str()));
    from.indexes = kept;
    to.indexes.extend(cut);
}

/// The operator's hand edit of two committed snapshot files: that of the app a
/// model leaves first, then that of the app it joins.
fn edit_snapshot_pair(
    work: &Path,
    from: &str,
    to: &str,
    edit: impl FnOnce(&mut AppliedSchema, &mut AppliedSchema),
) {
    let [from_path, to_path] = [from, to].map(|app| snapshot_path(work, &bucket(app)));
    let mut left = load_snapshot(&from_path).expect("snapshot of the app it leaves");
    let mut joined = load_snapshot(&to_path).expect("snapshot of the app it joins");
    edit(&mut left, &mut joined);
    save_snapshot(&left, &from_path).expect("write the snapshot of the app it leaves");
    save_snapshot(&joined, &to_path).expect("write the snapshot of the app it joins");
}

/// [`edit_snapshot_pair`] for a move from `billing` to `catalog`.
fn edit_snapshots(work: &Path, edit: impl FnOnce(&mut AppliedSchema, &mut AppliedSchema)) {
    edit_snapshot_pair(work, "billing", "catalog", edit);
}

/// Delete `table` and its indexes from `billing`'s snapshot, by hand.
fn delete_from_billing_snapshot(work: &Path, table: &str) {
    edit_snapshots(work, |billing, _| {
        billing.models.remove(table);
        billing.indexes.retain(|index| index.table != table);
    });
}

/// Run `djogi migrations <args>` as the linked binary does. `apply` reads
/// `DATABASE_URL` ahead of `Djogi.toml`, so it names the per-test database for
/// the duration of the command.
async fn migrations(work: &Path, url: &str, args: &[&str]) -> ExitCode {
    struct Restore(String);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: every test in this binary is `#[serial]`.
            unsafe { std::env::set_var("DATABASE_URL", &self.0) };
        }
    }

    let mut command: Vec<String> = ["djogi", "migrations"].map(String::from).to_vec();
    command.extend(args.iter().map(|arg| arg.to_string()));
    command.extend(["--workspace".to_string(), work.display().to_string()]);
    let restore = Restore(std::env::var("DATABASE_URL").expect("DATABASE_URL"));
    // SAFETY: every test in this binary is `#[serial]`.
    unsafe { std::env::set_var("DATABASE_URL", url) };
    let exit = tokio::task::spawn_blocking(move || {
        djogi_cli::run_with_provider(command, &InventoryDescriptorProvider::new())
    })
    .await
    .expect("command thread");
    drop(restore);
    exit
}

async fn apply(work: &Path, url: &str) -> ExitCode {
    migrations(work, url, &["apply", "--single-node-dev"]).await
}

/// Create and apply every app as the code was before `tables` moved: the
/// linked models, with `tables` still in the app their `moved_from_app` names
/// and without that annotation. `tables[0]` is the moved model's own table.
async fn applied_before_the_move(ctx: &mut DjogiContext, tables: &[&str]) -> (PathBuf, String) {
    let mut models = project_from_inventory().expect("project the linked models");
    let destination = models
        .iter()
        .find(|(_, schema)| schema.models.contains_key(tables[0]))
        .map(|(bucket, _)| bucket.clone())
        .expect("the app the tables moved into");
    let mut moved_into = models.remove(&destination).expect("destination models");
    let origin = moved_into.models[tables[0]]
        .moved_from_app
        .clone()
        .expect("`moved_from_app` on the moved table");
    let left = models
        .get_mut(&bucket(&origin))
        .expect("the app the tables left");
    carry(&mut moved_into, left, tables);
    for name in tables {
        let table = left.models.get_mut(*name).expect("carried table");
        table.app = Some(origin.clone());
        table.moved_from_app = None;
    }
    let in_use: BTreeSet<String> = moved_into
        .models
        .values()
        .flat_map(|table| table.columns.iter().map(|column| column.sql_type.clone()))
        .collect();
    moved_into.enums.retain(|name, _| in_use.contains(name));
    models.insert(destination, moved_into);

    let work = temp_workspace("model-move");
    let url = replace_db_in_url(
        &std::env::var("DATABASE_URL").expect("DATABASE_URL"),
        &current_database(ctx).await,
    )
    .expect("per-test database URL");
    write_minimal_djogi_toml(&work, &url);
    let guard = acquire_workspace_lock(&work.join(LOCK_FILE_NAME), Duration::from_secs(5))
        .expect("lock workspace");
    compose(ComposeRequest {
        workspace_root: &work,
        models: &models,
        snapshots: &BTreeMap::new(),
        apps: &app_lifecycles(),
        name: "create",
        allow_destructive: false,
        force_overwrite: false,
        now: time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000),
        _guard: &guard,
        pk_flip_join_table_option: None,
        skip_phase_zero_auto_emit: false,
    })
    .expect("compose the apps before the move");
    drop(guard);
    assert_eq!(apply(&work, &url).await, ExitCode::SUCCESS, "create");
    (work, url)
}

/// The names of the files in `app`'s migration folder. An app has no folder
/// until something is composed for it.
fn folder_files(work: &Path, app: &str) -> BTreeSet<String> {
    let folder = bucket_dir(work, &bucket(app));
    if !workspace_path_exists(work, &folder) {
        return BTreeSet::new();
    }
    read_workspace_dir(work, folder)
        .expect("app folder")
        .map(|entry| entry.expect("folder entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// The up files composed so far for `app`, by name.
fn composed(work: &Path, app: &str) -> BTreeSet<String> {
    folder_files(work, app)
        .into_iter()
        .filter(|name| name.ends_with(".sdjql") && !name.ends_with(".down.sdjql"))
        .collect()
}

/// An app's migration folder and snapshot file as they are before a `compose`,
/// as version control holds them.
struct Committed {
    app: &'static str,
    files: BTreeSet<String>,
    snapshot: String,
}

/// The committed state of both apps of a move from `billing` to `catalog`.
fn committed_state(work: &Path) -> [Committed; 2] {
    ["billing", "catalog"].map(|app| Committed {
        app,
        files: folder_files(work, app),
        snapshot: read_workspace_file_to_string(work, snapshot_path(work, &bucket(app)))
            .expect("recorded snapshot"),
    })
}

/// Undo a `compose` none of whose migrations is applied: delete the three files
/// and the pending file of each migration it wrote, and put both snapshot files
/// back as they were before it.
fn undo_compose(work: &Path, committed: &[Committed; 2]) {
    for Committed {
        app,
        files,
        snapshot,
    } in committed
    {
        let written: Vec<String> = folder_files(work, app).difference(files).cloned().collect();
        if !written.is_empty() {
            let pending = pending_json_path(work, &bucket(app));
            let version = load_pending(&pending).expect("pending file").version;
            assert!(
                written.len() == 3 && written.iter().all(|name| name.starts_with(&version)),
                "the three files of the pending migration of {app}: {written:?}"
            );
            for name in &written {
                remove_workspace_file(work, bucket_dir(work, &bucket(app)).join(name))
                    .expect("delete a migration file");
            }
            remove_workspace_file(work, &pending).expect("delete the pending file");
        }
        write_workspace_file(work, snapshot_path(work, &bucket(app)), snapshot.as_bytes())
            .expect("put the snapshot file back");
        assert_eq!(&folder_files(work, app), files);
    }
}

/// The version in `app`'s pending file: that of its latest composed migration.
fn pending_version(work: &Path, app: &str) -> String {
    load_pending(&pending_json_path(work, &bucket(app)))
        .expect("pending file")
        .version
}

/// Whether the ledger records `app`'s migration `version` as applied.
async fn ledger_records_applied(ctx: &mut DjogiContext, app: &str, version: &str) -> bool {
    select_all_ledger_rows(ctx)
        .await
        .expect("read ledger")
        .iter()
        .any(|row| {
            row.version == version && row.app_label == app && row.status == LedgerStatus::Applied
        })
}

/// The errors `verify` reports for `app`'s recorded snapshot against the
/// database.
async fn database_errors(ctx: &mut DjogiContext, work: &Path, app: &str) -> Vec<String> {
    let snapshot = load_snapshot(&snapshot_path(work, &bucket(app))).expect("recorded snapshot");
    verify_bucket(
        ctx,
        &bucket(app),
        &snapshot,
        &djogi::config::PolicyConfig::default(),
        false,
        true,
    )
    .await
    .expect("verify runs")
    .diagnostics
    .into_iter()
    .filter(|diagnostic| diagnostic.severity == VerifySeverity::Error)
    .map(|diagnostic| format!("{} {}", diagnostic.code, diagnostic.message))
    .collect()
}

/// Each app's recorded snapshot matches the database, columns and indexes
/// included.
async fn assert_database_matches_snapshots(ctx: &mut DjogiContext, work: &Path, apps: &[&str]) {
    for app in apps {
        let errors = database_errors(ctx, work, app).await;
        assert!(errors.is_empty(), "{app}: {errors:?}");
    }
}

/// Whether the recorded snapshot of `app` lists `table`.
fn snapshot_lists(work: &Path, app: &str, table: &str) -> bool {
    load_snapshot(&snapshot_path(work, &bucket(app)))
        .expect("recorded snapshot")
        .models
        .contains_key(table)
}

fn remove_workspace(work: &Path) {
    let temp = std::env::temp_dir().canonicalize().expect("temp directory");
    remove_workspace_dir_all(&temp, work).expect("remove the workspace");
}

/// The up SQL of the one migration composed for `app` since `before`.
fn composed_since(work: &Path, app: &str, before: &BTreeSet<String>) -> String {
    let new: Vec<String> = composed(work, app).difference(before).cloned().collect();
    assert_eq!(new.len(), 1, "one new migration for {app}: {new:?}");
    read_workspace_file_to_string(work, bucket_dir(work, &bucket(app)).join(&new[0]))
        .expect("up file")
}

/// Why `compose` refuses the linked models against the recorded snapshots: the
/// library call the command makes, with the refusal as a value.
fn compose_error(work: &Path) -> ComposeError {
    let models = project_from_inventory().expect("project the linked models");
    let snapshots: BTreeMap<BucketKey, AppliedSchema> = APPS
        .into_iter()
        .map(|app| (bucket(app), snapshot_path(work, &bucket(app))))
        .filter(|(_, path)| workspace_path_exists(work, path))
        .map(|(bucket, path)| (bucket, load_snapshot(&path).expect("recorded snapshot")))
        .collect();
    let guard = acquire_workspace_lock(&work.join(LOCK_FILE_NAME), Duration::from_secs(5))
        .expect("lock workspace");
    compose(ComposeRequest {
        workspace_root: work,
        models: &models,
        snapshots: &snapshots,
        apps: &app_lifecycles(),
        name: "refused",
        allow_destructive: false,
        force_overwrite: false,
        now: time::OffsetDateTime::now_utc(),
        _guard: &guard,
        pk_flip_join_table_option: None,
        skip_phase_zero_auto_emit: false,
    })
    .expect_err("`compose` refuses")
}

/// Compose an uncarried move of `translators`, a table with an enum column, and
/// see `apply` refuse it. The snapshot returned is the old app's as it was
/// before that `compose`: the committed file.
async fn refused_enum_move(ctx: &mut DjogiContext) -> (PathBuf, String, AppliedSchema) {
    let (work, url) = applied_before_the_move(ctx, &["translators"]).await;
    Translator::create(
        ctx,
        Translator {
            fluency: TranslatorFluency::Native,
            ..Default::default()
        },
    )
    .await
    .expect("create a translator");
    let committed =
        load_snapshot(&snapshot_path(&work, &bucket("billing"))).expect("billing snapshot");
    assert!(committed.models.contains_key("translators"));

    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "move"]).await,
        ExitCode::SUCCESS,
        "compose the move"
    );
    assert!(
        !snapshot_lists(&work, "billing", "translators"),
        "`compose` rewrote the old app's snapshot without the table"
    );
    assert_eq!(
        apply(&work, &url).await,
        ExitCode::from(2),
        "apply the move"
    );
    let errors = database_errors(ctx, &work, "catalog").await;
    assert!(
        errors.len() == 1 && errors[0].starts_with("D602") && errors[0].contains("translators"),
        "{errors:?}"
    );
    (work, url, committed)
}

/// A move of `memos` and its outbox table forced through without the carried
/// entries, with one row in each table: composed, not applied. Also returns the
/// committed state from before that `compose`.
async fn forced_uncarried_move(ctx: &mut DjogiContext) -> (PathBuf, String, [Committed; 2], Memo) {
    let (work, url) = applied_before_the_move(ctx, &["memos", "memos_outbox"]).await;
    let memo = Memo::create(
        ctx,
        Memo {
            subject: "quarterly figures".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create a memo");
    let events = outbox_rows_for_test(ctx, "memos_outbox")
        .await
        .expect("read the outbox");
    assert_eq!(events.len(), 1, "creating a memo records one event");

    let committed = committed_state(&work);
    assert_eq!(
        migrations(
            &work,
            &url,
            &["compose", "--name", "forced", "--allow-destructive"]
        )
        .await,
        ExitCode::SUCCESS,
        "compose with --allow-destructive"
    );
    (work, url, committed, memo)
}

/// `compose` again, which must write no further migration.
async fn assert_nothing_to_compose(work: &Path, url: &str) {
    let files = || APPS.map(|app| composed(work, app));
    let before = files();
    assert_eq!(
        migrations(work, url, &["compose", "--name", "check"]).await,
        ExitCode::SUCCESS,
        "compose again"
    );
    assert_eq!(files(), before, "nothing is left to compose");
}

/// Compose the move out of `from` into `to` and apply it. The database then
/// matches the recorded snapshots and nothing is left to compose.
async fn compose_and_apply_the_move(
    ctx: &mut DjogiContext,
    work: &Path,
    url: &str,
    from: &str,
    to: &str,
) {
    let [from_before, to_before] = [from, to].map(|app| composed(work, app).len());
    assert_eq!(
        migrations(work, url, &["compose", "--name", "move"]).await,
        ExitCode::SUCCESS,
        "compose the move"
    );
    assert_eq!(
        composed(work, from).len(),
        from_before,
        "nothing for the app the model left"
    );
    assert_eq!(composed(work, to).len(), to_before + 1, "one move");
    let moved = pending_version(work, to);
    assert_eq!(apply(work, url).await, ExitCode::SUCCESS, "apply the move");
    assert!(ledger_records_applied(ctx, to, &moved).await, "{moved}");
    assert_database_matches_snapshots(ctx, work, &[from, to]).await;
    assert_nothing_to_compose(work, url).await;
}

#[djogi::djogi_test]
#[serial_test::serial]
async fn a_model_move_applies_once_its_snapshot_entries_are_carried(mut ctx: DjogiContext) {
    let (work, url) = applied_before_the_move(&mut ctx, &["authors"]).await;
    let author = Author::create(
        &mut ctx,
        Author {
            name: "Ursula".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create an author");

    edit_snapshots(&work, |billing, catalog| {
        carry(billing, catalog, &["authors"])
    });
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "catalog").await;

    let authors = Author::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the authors");
    assert_eq!(authors.len(), 1);
    assert_eq!(
        (authors[0].id, authors[0].name.as_str()),
        (author.id, "Ursula")
    );
    remove_workspace(&work);
}

/// The two halves of the edit answer for two different failures: `apply`
/// refuses a move into an app that has an applied migration while that app's
/// snapshot does not list the table, and `compose` repeats the move while the
/// old app's snapshot still does (#652).
#[djogi::djogi_test]
#[serial_test::serial]
async fn a_model_move_needs_both_halves_of_the_snapshot_edit(mut ctx: DjogiContext) {
    let (work, url) = applied_before_the_move(&mut ctx, &["authors"]).await;
    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "move-authors"]).await,
        ExitCode::SUCCESS,
        "compose the move"
    );
    let moved = pending_version(&work, "catalog");
    assert_eq!(
        apply(&work, &url).await,
        ExitCode::from(2),
        "the snapshot of `catalog` does not list the table"
    );
    let rows = select_all_ledger_rows(&mut ctx).await.expect("read ledger");
    assert!(
        !rows.iter().any(|row| row.version == moved),
        "the refusal comes before anything is recorded"
    );

    // Pasted but not cut: the move applies, and the next compose repeats it.
    edit_snapshots(&work, |billing, catalog| {
        carry(&mut billing.clone(), catalog, &["authors"])
    });
    assert_eq!(
        apply(&work, &url).await,
        ExitCode::SUCCESS,
        "apply the move"
    );
    assert!(
        ledger_records_applied(&mut ctx, "catalog", &moved).await,
        "{moved}"
    );
    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "again"]).await,
        ExitCode::SUCCESS,
        "compose again"
    );
    let repeated = pending_version(&work, "catalog");
    assert_ne!(repeated, moved);
    let up_sql = read_workspace_file_to_string(
        &work,
        bucket_dir(&work, &bucket("catalog")).join(up_filename(&repeated)),
    )
    .expect("the repeated migration");
    assert!(
        up_sql.contains("MoveModelBetweenApps authors (billing -> catalog)"),
        "{up_sql}"
    );

    // Cutting the entry from the old app's snapshot stops the repeat.
    edit_snapshots(&work, |billing, catalog| {
        carry(billing, &mut catalog.clone(), &["authors"])
    });
    assert_nothing_to_compose(&work, &url).await;
    remove_workspace(&work);
}

/// The documented edit carries more than the table: its indexes, its `_outbox`
/// table and a copy of the enum types its columns use.
#[djogi::djogi_test]
#[serial_test::serial]
async fn a_moved_model_keeps_its_indexes_outbox_and_enum_type(mut ctx: DjogiContext) {
    const TABLES: [&str; 2] = ["editors", "editors_outbox"];
    let (work, url) = applied_before_the_move(&mut ctx, &TABLES).await;
    let editor = Editor::create(
        &mut ctx,
        Editor {
            name: "Toni".to_string(),
            standing: EditorStanding::Retired,
            ..Default::default()
        },
    )
    .await
    .expect("create an editor");

    edit_snapshots(&work, |billing, catalog| carry(billing, catalog, &TABLES));
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "catalog").await;

    let editors = Editor::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the editors");
    assert_eq!(editors.len(), 1);
    assert_eq!(
        (editors[0].id, editors[0].standing),
        (editor.id, EditorStanding::Retired)
    );
    remove_workspace(&work);
}

/// A new app has no snapshot to paste into: the guide makes it from a copy of
/// the old app's, listing only what moved.
#[djogi::djogi_test]
#[serial_test::serial]
async fn a_model_moves_into_a_new_app_once_its_snapshot_is_made(mut ctx: DjogiContext) {
    let (work, url) = applied_before_the_move(&mut ctx, &["drafts"]).await;
    let draft = Draft::create(
        &mut ctx,
        Draft {
            title: "Lows".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("create a draft");
    let billing_path = snapshot_path(&work, &bucket("billing"));
    let archive_path = snapshot_path(&work, &bucket("archive"));
    assert!(!workspace_path_exists(&work, &archive_path));

    let mut billing = load_snapshot(&billing_path).expect("billing snapshot");
    let mut archive = billing.clone();
    archive.models.clear();
    archive.indexes.clear();
    archive.enums.clear();
    carry(&mut billing, &mut archive, &["drafts"]);
    save_snapshot(&billing, &billing_path).expect("write billing snapshot");
    save_snapshot(&archive, &archive_path).expect("write archive snapshot");
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "archive").await;

    let drafts = Draft::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the drafts");
    assert_eq!(drafts.len(), 1);
    assert_eq!((drafts[0].id, drafts[0].title.as_str()), (draft.id, "Lows"));
    remove_workspace(&work);
}

/// Records today's behaviour of #665, so that this test and the guide change
/// with the fix: without the carried entries `compose` refuses as destructive,
/// and allowing that would drop the outbox table and the indexes in the old app
/// and create them again in the new one, the outbox table empty. `compose` needs
/// the linked models, so only a binary that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn compose_refuses_an_uncarried_move_of_a_table_with_an_outbox_as_destructive(
    mut ctx: DjogiContext,
) {
    let (work, url) = applied_before_the_move(&mut ctx, &["memos", "memos_outbox"]).await;
    let before = ["billing", "catalog"].map(|app| composed(&work, app));

    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "move"]).await,
        ExitCode::from(2),
        "compose the move"
    );
    let refusal = compose_error(&work);
    assert!(
        matches!(
            &refusal,
            ComposeError::DestructiveRequiresAllowDestructive {
                bucket,
                classification: Classification::Destructive,
            } if bucket.app == "billing"
        ),
        "{refusal}"
    );
    assert_eq!(
        ["billing", "catalog"].map(|app| composed(&work, app)),
        before,
        "no migration for either app"
    );

    // Composed only, never applied: applying these would lose the recorded events.
    assert_eq!(
        migrations(
            &work,
            &url,
            &["compose", "--name", "move", "--allow-destructive"]
        )
        .await,
        ExitCode::SUCCESS,
        "compose with --allow-destructive"
    );
    let old_app = composed_since(&work, "billing", &before[0]);
    assert!(old_app.contains("DROP TABLE \"memos_outbox\""), "{old_app}");
    let new_app = composed_since(&work, "catalog", &before[1]);
    assert!(
        new_app.contains("CREATE TABLE \"memos_outbox\""),
        "{new_app}"
    );
    // The table's own index and the outbox table's go the same way.
    for index in ["memos_subject_idx", "memos_outbox_pending_idx"] {
        assert!(
            old_app.contains(&format!("DROP INDEX \"{index}\"")),
            "{old_app}"
        );
        assert!(
            new_app.contains(&format!("CREATE INDEX \"{index}\"")),
            "{new_app}"
        );
    }
    remove_workspace(&work);
}

/// Records today's behaviour of #666, so that this test and the guide change
/// with the fix: `compose` itself takes an uncarried table with an enum column
/// out of the old app's snapshot, `apply` refuses the move, and the next
/// `compose` plans to create the table that exists. `apply` refuses because the
/// new app already has an applied migration; the first migration of a new app is
/// not checked. The refusals also need a binary that links the models; the
/// standalone `djogi` applies the move.
#[djogi::djogi_test]
#[serial_test::serial]
async fn compose_unlists_an_uncarried_enum_table_then_plans_to_create_it(mut ctx: DjogiContext) {
    let (work, url, _) = refused_enum_move(&mut ctx).await;

    let before = composed(&work, "catalog");
    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "later"]).await,
        ExitCode::SUCCESS,
        "compose again"
    );
    let planned = composed_since(&work, "catalog", &before);
    assert!(
        planned.contains("CREATE TABLE \"translators\"")
            && !planned.contains("MoveModelBetweenApps"),
        "a create, not the move: {planned}"
    );
    assert_eq!(apply(&work, &url).await, ExitCode::from(2), "still refused");
    let translators = Translator::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("the table it plans to create exists");
    assert_eq!(translators.len(), 1);
    remove_workspace(&work);
}

/// Records today's behaviour of #665, so that this test and the guide change
/// with the fix: after an applied move, deleting only the table and its indexes
/// from the old app's snapshot leaves the outbox entry, and `compose` refuses
/// as destructive until that is deleted too. `compose` needs the linked models,
/// so only a binary that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn compose_refuses_while_the_old_snapshot_lists_the_outbox_of_a_moved_table(
    mut ctx: DjogiContext,
) {
    const TABLES: [&str; 2] = ["memos", "memos_outbox"];
    let (work, url) = applied_before_the_move(&mut ctx, &TABLES).await;
    let billing_path = snapshot_path(&work, &bucket("billing"));
    let uncut = load_snapshot(&billing_path).expect("billing snapshot");
    edit_snapshots(&work, |billing, catalog| carry(billing, catalog, &TABLES));
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "catalog").await;

    // The move is applied, and the old app's snapshot lists the entries again.
    save_snapshot(&uncut, &billing_path).expect("write billing snapshot");
    delete_from_billing_snapshot(&work, "memos");
    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "after"]).await,
        ExitCode::from(2),
        "only the table and its indexes are deleted"
    );
    let refusal = compose_error(&work);
    assert!(
        matches!(
            &refusal,
            ComposeError::DestructiveRequiresAllowDestructive {
                bucket,
                classification: Classification::Destructive,
            } if bucket.app == "billing"
        ),
        "{refusal}"
    );

    delete_from_billing_snapshot(&work, "memos_outbox");
    let nothing = compose_error(&work);
    assert!(
        matches!(nothing, ComposeError::NothingToCompose),
        "{nothing}"
    );
    assert_nothing_to_compose(&work, &url).await;
    remove_workspace(&work);
}

/// The apps guide's example: `Receipt` is the only model of the app it leaves.
/// Without the carried entries `compose` refuses, because the app's snapshot
/// still lists a table and no linked model is left for it; with them the move
/// composes and applies. `compose` needs the linked models, so only a binary
/// that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn a_move_that_empties_the_old_app_needs_the_carried_entries(mut ctx: DjogiContext) {
    let (work, url) = applied_before_the_move(&mut ctx, &["receipts"]).await;
    let receipt = Receipt::create(
        &mut ctx,
        Receipt {
            total: 7,
            ..Default::default()
        },
    )
    .await
    .expect("create a receipt");
    let before = APPS.map(|app| composed(&work, app));

    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "move"]).await,
        ExitCode::from(2),
        "compose without the carried entries"
    );
    let refusal = compose_error(&work);
    assert!(
        matches!(
            &refusal,
            ComposeError::LinkageDropWithoutModels { app_label, .. } if app_label == "oldbilling"
        ),
        "{refusal}"
    );
    assert_eq!(
        APPS.map(|app| composed(&work, app)),
        before,
        "no migration for any app"
    );

    edit_snapshot_pair(&work, "oldbilling", "billing", |left, joined| {
        carry(left, joined, &["receipts"])
    });
    compose_and_apply_the_move(&mut ctx, &work, &url, "oldbilling", "billing").await;
    let nothing = compose_error(&work);
    assert!(
        matches!(nothing, ComposeError::NothingToCompose),
        "{nothing}"
    );

    let receipts = Receipt::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the receipts");
    assert_eq!(receipts.len(), 1);
    assert_eq!((receipts[0].id, receipts[0].total), (receipt.id, 7));
    remove_workspace(&work);
}

/// The way out of #666 as it works today, so that this test and the guide change
/// with the fix: while nothing has been composed since the move was composed,
/// paste the table's entries from the old app's committed snapshot into the new
/// app's file, and `apply` runs the move. The refusal needs a binary that links
/// the models.
#[djogi::djogi_test]
#[serial_test::serial]
async fn pasting_the_committed_entries_lets_apply_run_a_refused_enum_move(mut ctx: DjogiContext) {
    let (work, url, committed) = refused_enum_move(&mut ctx).await;
    let moved = pending_version(&work, "catalog");

    edit_snapshots(&work, |_, catalog| {
        carry(&mut committed.clone(), catalog, &["translators"])
    });
    assert_eq!(
        apply(&work, &url).await,
        ExitCode::SUCCESS,
        "apply the move"
    );

    assert!(
        ledger_records_applied(&mut ctx, "catalog", &moved).await,
        "{moved}"
    );
    assert_database_matches_snapshots(&mut ctx, &work, &["billing", "catalog"]).await;
    assert_nothing_to_compose(&work, &url).await;
    let translators = Translator::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the translators");
    assert_eq!(translators.len(), 1);
    remove_workspace(&work);
}

/// The guide's way out of a skipped carry step while no migration of that
/// compose is applied, from its worst case: a forced compose of a table with an
/// index and an outbox table. Undone, carried and composed again, the move
/// applies and the recorded event is still there. `compose` needs the linked
/// models, so only a binary that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn undoing_a_forced_compose_before_carrying_the_entries_keeps_the_outbox_row(
    mut ctx: DjogiContext,
) {
    let (work, url, committed, memo) = forced_uncarried_move(&mut ctx).await;

    undo_compose(&work, &committed);
    edit_snapshots(&work, |billing, catalog| {
        carry(billing, catalog, &["memos", "memos_outbox"])
    });
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "catalog").await;
    let nothing = compose_error(&work);
    assert!(
        matches!(nothing, ComposeError::NothingToCompose),
        "{nothing}"
    );

    let events = outbox_rows_for_test(&mut ctx, "memos_outbox")
        .await
        .expect("read the outbox");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["subject"], memo.subject.as_str());
    let memos = Memo::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the memos");
    assert_eq!(memos.len(), 1);
    remove_workspace(&work);
}

/// Records today's behaviour of #665, so that this test and the guide change
/// with the fix: while the forced migrations are still pending, carrying the
/// entries removes the drift `apply` would refuse the old app's migration for.
/// `apply` then runs its `DROP TABLE` of the outbox table, losing the recorded
/// event, and refuses the new app's migration only afterwards. `compose` needs
/// the linked models, so only a binary that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn carrying_the_entries_after_a_forced_compose_lets_apply_drop_the_outbox_table(
    mut ctx: DjogiContext,
) {
    let (work, url, _, _) = forced_uncarried_move(&mut ctx).await;
    let [old_app, new_app] = ["billing", "catalog"].map(|app| pending_version(&work, app));

    edit_snapshots(&work, |billing, catalog| {
        carry(billing, catalog, &["memos", "memos_outbox"])
    });
    assert_eq!(
        apply(&work, &url).await,
        ExitCode::from(2),
        "apply the pending migrations"
    );

    assert!(
        ledger_records_applied(&mut ctx, "billing", &old_app).await,
        "the old app's migration ran"
    );
    let rows = select_all_ledger_rows(&mut ctx).await.expect("read ledger");
    assert!(
        !rows
            .iter()
            .any(|row| row.app_label == "catalog" && row.version == new_app),
        "the new app's migration was refused"
    );
    let errors = database_errors(&mut ctx, &work, "catalog").await;
    for gone in ["memos_outbox", "memos_subject_idx"] {
        assert!(
            errors
                .iter()
                .any(|error| error.contains(&format!("`{gone}` exists in snapshot but is missing"))),
            "{gone}: {errors:?}"
        );
    }
    let memos = Memo::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the memos");
    assert_eq!(memos.len(), 1, "the model's own table is not touched");
    remove_workspace(&work);
}

/// The same way out for the enum case (#666): `compose` has taken the table out
/// of the old app's snapshot, and putting that file back with the rest of the
/// undo lets the step be done. `compose` needs the linked models, so only a
/// binary that links them shows this.
#[djogi::djogi_test]
#[serial_test::serial]
async fn undoing_the_compose_that_unlisted_an_enum_table_lets_the_move_apply(
    mut ctx: DjogiContext,
) {
    let (work, url) = applied_before_the_move(&mut ctx, &["translators"]).await;
    Translator::create(
        &mut ctx,
        Translator {
            fluency: TranslatorFluency::Native,
            ..Default::default()
        },
    )
    .await
    .expect("create a translator");
    let committed = committed_state(&work);
    assert_eq!(
        migrations(&work, &url, &["compose", "--name", "move"]).await,
        ExitCode::SUCCESS,
        "compose without the carried entries"
    );
    assert!(
        !snapshot_lists(&work, "billing", "translators"),
        "`compose` rewrote the old app's snapshot without the table"
    );

    undo_compose(&work, &committed);
    edit_snapshots(&work, |billing, catalog| {
        carry(billing, catalog, &["translators"])
    });
    compose_and_apply_the_move(&mut ctx, &work, &url, "billing", "catalog").await;

    let translators = Translator::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("read the translators");
    assert_eq!(translators.len(), 1);
    remove_workspace(&work);
}
