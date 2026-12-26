// Raw-identifier fields bind, decode and key their SQL columns under the
// unprefixed column name on every generated read and write path (issue
// #518).
//
// A Rust keyword used as a field name (`r#type`) is the SQL column `type`.
// Each test below drives one generated path — `create`, `get`, `save`,
// `create_with_id`, `create_or_find`, `bulk_create`, `bulk_upsert`,
// `delete_returning`, and a typed queryset filter — so a path that spells
// the column with the Rust `r#` prefix fails here with a SQL syntax error.
//
// The fields also cover a nullable column, a dirty-tracked column and a
// narrow integer column, so the raw-identifier name is exercised through the
// direct, widened and tracked bind paths.
//
// # No raw SQL
//
// Every value is written and read through the typed surface, so this file
// lives under `tests/integration/`.

use djogi::prelude::*;
use djogi::types::{DateTime, HeerId};

#[model(
    table = "raw_identifier_records",
    pk = HeerId,
    no_default,
    idempotency_key = "type"
)]
#[derive(Debug, Clone)]
pub struct RawIdentifierRecord {
    #[field(unique)]
    pub r#type: String,
    pub r#match: Option<i64>,
    pub r#ref: Tracked<String>,
    pub r#move: u8,
}

fn record(kind: &str, matched: Option<i64>, reference: &str, moves: u8) -> RawIdentifierRecord {
    RawIdentifierRecord {
        id: <HeerId as PrimaryKey>::sentinel(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        r#type: kind.to_string(),
        r#match: matched,
        r#ref: Tracked::new(reference.to_string()),
        r#move: moves,
    }
}

fn assert_record(
    actual: &RawIdentifierRecord,
    kind: &str,
    matched: Option<i64>,
    reference: &str,
    moves: u8,
) {
    assert_eq!(actual.r#type, kind, "`type` column");
    assert_eq!(actual.r#match, matched, "`match` column");
    assert_eq!(actual.r#ref.as_str(), reference, "`ref` column");
    assert_eq!(actual.r#move, moves, "`move` column");
}

#[djogi::djogi_test(sync_models = [RawIdentifierRecord])]
async fn create_get_and_save_use_unprefixed_columns(mut ctx: djogi::DjogiContext) {
    let created = RawIdentifierRecord::create(&mut ctx, record("alpha", Some(7), "first", 3))
        .await
        .expect("create must insert into the unprefixed columns");
    assert_record(&created, "alpha", Some(7), "first", 3);

    let mut fetched = RawIdentifierRecord::get(&mut ctx, created.id)
        .await
        .expect("get must select the unprefixed columns");
    assert_record(&fetched, "alpha", Some(7), "first", 3);

    // A dirty `Tracked` column, a cleared nullable column and a widened
    // column all reach the UPDATE's SET list.
    *fetched.r#ref = "second".to_string();
    fetched.r#match = None;
    fetched.r#move = 250;
    fetched
        .save(&mut ctx)
        .await
        .expect("save must update the unprefixed columns");
    assert_record(&fetched, "alpha", None, "second", 250);
    assert!(!fetched.r#ref.is_dirty(), "save rehydrates clean");

    let reread = RawIdentifierRecord::get(&mut ctx, created.id)
        .await
        .expect("re-read after save");
    assert_record(&reread, "alpha", None, "second", 250);
}

#[djogi::djogi_test(sync_models = [RawIdentifierRecord])]
async fn create_with_id_uses_unprefixed_columns(mut ctx: djogi::DjogiContext) {
    let id = <HeerId as PrimaryKeyDbGen>::generate(&mut ctx)
        .await
        .expect("pre-generate an id");
    let created =
        RawIdentifierRecord::create_with_id(&mut ctx, id, record("beta", Some(1), "pre", 9))
            .await
            .expect("create_with_id must insert into the unprefixed columns");
    assert_eq!(created.id, id);
    assert_record(&created, "beta", Some(1), "pre", 9);

    let fetched = RawIdentifierRecord::get(&mut ctx, id)
        .await
        .expect("fetch by id");
    assert_record(&fetched, "beta", Some(1), "pre", 9);
}

#[djogi::djogi_test(sync_models = [RawIdentifierRecord])]
async fn create_or_find_keys_on_the_unprefixed_column(mut ctx: djogi::DjogiContext) {
    let (inserted, was_inserted) =
        RawIdentifierRecord::create_or_find(&mut ctx, record("gamma", Some(2), "one", 1))
            .await
            .expect("create_or_find must insert");
    assert!(was_inserted);
    assert_record(&inserted, "gamma", Some(2), "one", 1);

    // Same idempotency key (`type`): the existing row is returned unchanged.
    let (found, was_inserted) =
        RawIdentifierRecord::create_or_find(&mut ctx, record("gamma", None, "two", 2))
            .await
            .expect("create_or_find must find the existing row by `type`");
    assert!(!was_inserted);
    assert_eq!(found.id, inserted.id);
    assert_record(&found, "gamma", Some(2), "one", 1);
}

#[djogi::djogi_test(sync_models = [RawIdentifierRecord])]
async fn bulk_create_and_bulk_upsert_use_unprefixed_columns(mut ctx: djogi::DjogiContext) {
    let created = RawIdentifierRecord::bulk_create(
        &mut ctx,
        vec![
            record("delta", Some(4), "d", 4),
            record("epsilon", None, "e", 5),
        ],
    )
    .await
    .expect("bulk_create must insert into the unprefixed columns");
    assert_eq!(created.len(), 2);
    assert_record(&created[0], "delta", Some(4), "d", 4);
    assert_record(&created[1], "epsilon", None, "e", 5);

    // Conflict on the `type` column updates every other column from
    // `EXCLUDED`, all spelled without the raw prefix.
    let mut update = record("delta", None, "d2", 40);
    update.id = created[0].id;
    let upserted = RawIdentifierRecord::bulk_upsert(&mut ctx, vec![update], &["type"])
        .await
        .expect("bulk_upsert must conflict on the unprefixed `type` column");
    assert_eq!(upserted.len(), 1);
    assert_eq!(upserted[0].id, created[0].id);
    assert_record(&upserted[0], "delta", None, "d2", 40);

    // The Rust spelling is not a column name.
    let err =
        RawIdentifierRecord::bulk_upsert(&mut ctx, vec![record("zeta", None, "z", 6)], &["r#type"])
            .await
            .expect_err("`r#type` is not a column of this table");
    assert!(
        matches!(err, djogi::DjogiError::Validation(_)),
        "unknown conflict column must be a validation error: {err:?}"
    );

    let by_descriptor = RawIdentifierRecord::bulk_upsert_by_descriptor(
        &mut ctx,
        vec![record("epsilon", Some(50), "e2", 55)],
    )
    .await
    .expect("bulk_upsert_by_descriptor keys on the `type` column");
    assert_eq!(by_descriptor[0].id, created[1].id);
    assert_record(&by_descriptor[0], "epsilon", Some(50), "e2", 55);
}

#[djogi::djogi_test(sync_models = [RawIdentifierRecord])]
async fn querysets_and_delete_returning_use_unprefixed_columns(mut ctx: djogi::DjogiContext) {
    RawIdentifierRecord::create(&mut ctx, record("eta", Some(3), "h", 8))
        .await
        .expect("create");
    let theta = RawIdentifierRecord::create(&mut ctx, record("theta", None, "t", 9))
        .await
        .expect("create");

    let found = RawIdentifierRecord::objects()
        .filter(|f| f.r#type().eq("theta".to_string()))
        .fetch_one(&mut ctx)
        .await
        .expect("filter on the `type` column");
    assert_eq!(found.id, theta.id);

    let deleted = theta
        .delete_returning(&mut ctx)
        .await
        .expect("delete_returning decodes the unprefixed old-row aliases");
    assert_record(&deleted, "theta", None, "t", 9);

    let remaining = RawIdentifierRecord::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("fetch_all");
    assert_eq!(remaining.len(), 1);
    assert_record(&remaining[0], "eta", Some(3), "h", 8);
}
