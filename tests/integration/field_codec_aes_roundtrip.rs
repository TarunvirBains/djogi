// AES-256-GCM encrypted-at-rest field codec acceptance (issues #371, #514).
//
// # What this file pins
//
// 1. **Column type override.** A model field annotated
//    `#[field(protected(codec = "aes256_gcm_v1"))]` projects to a `BYTEA`
//    column — NOT `TEXT`/`VARCHAR` — because the codec's `Encoded` type is
//    `Vec<u8>` regardless of the decoded Rust type (`String`). Verified at the
//    projection layer via `project_from_inventory()` (no DB).
// 2. **Every insert path encrypts.** `create`, `create_with_id`,
//    `create_or_find`, `get_or_create` / `update_or_create`, `bulk_create`
//    and `bulk_upsert` all write ciphertext and read the plaintext back, for
//    non-null, nullable (`Some` and `None`) and `Tracked<_>` fields.
// 3. **The stored bytes are ciphertext.** Each `*Stored` model below is a
//    proxy over the same table that declares the encrypted columns as plain
//    `Vec<u8>` (no codec), so a typed `get` returns exactly the bytes Postgres
//    holds. `assert_ciphertext` checks them against the documented layout
//    (`version | key_index | nonce | ciphertext + tag`, `len = plaintext + 30`)
//    and proves the plaintext appears nowhere in the stored value.
// 4. **Encrypted fields never reach the outbox.** Payloads of an `events`
//    model omit encrypted columns on every action, and a model whose
//    `Serialize` renames keys is refused rather than risking a plaintext copy.
//
// # Environment requirement
//
// Pool startup validates the field-codec key ring, so
// **`DJOGI_FIELD_CODEC_KEY_0` must hold 64 lowercase hex characters before
// this binary runs** — the `#[djogi_test]` harness builds its pool before any
// test body executes, so a test cannot install the key itself. CI exports it
// for this test step; locally:
//
// ```text
// DJOGI_FIELD_CODEC_KEY_0=0000000000000000000000000000000000000000000000000000000000000001 \
//     cargo test -p djogi --features aes-codec --test field_codec_aes_roundtrip
// ```
//
// The ring is read once per process and never mutated here, so these tests
// run in parallel.
//
// # No raw SQL
//
// Every value is written and read through the typed surface (`Model::create`
// and friends, `Model::get`, querysets, the `*Stored` proxies, and the
// framework-owned outbox reader), so this file lives under
// `tests/integration/`, the raw-free integration target.

#![cfg(feature = "aes-codec")]

use djogi::migrate::projection::{BucketKey, project_from_inventory};
use djogi::prelude::*;
use djogi::types::{DateTime, HeerId};

/// The AES-GCM blob overhead: version byte + key-index byte + 12-byte nonce +
/// 16-byte authentication tag.
const CIPHERTEXT_OVERHEAD: usize = 30;

fn sentinel_id() -> HeerId {
    <HeerId as PrimaryKey>::sentinel()
}

/// Shortest plaintext `assert_ciphertext` accepts. The nonce, ciphertext and
/// tag are pseudorandom, so a short plaintext can occur in them by chance — a
/// one-byte value does in roughly one blob in nine. With 8 or more bytes the
/// chance is below 2^-59 per blob, so the "plaintext absent" check cannot flake.
const MIN_CHECKED_PLAINTEXT_LEN: usize = 8;

/// Assert `stored` is an `aes256_gcm_v1` blob for `plaintext`, not the
/// plaintext itself: the documented length and version byte hold, and the
/// plaintext bytes occur nowhere in the stored value.
fn assert_ciphertext(stored: &[u8], plaintext: &str) {
    assert!(
        plaintext.len() >= MIN_CHECKED_PLAINTEXT_LEN,
        "use a plaintext of at least {MIN_CHECKED_PLAINTEXT_LEN} bytes so the absence \
         check cannot match random ciphertext by chance: {plaintext:?}",
    );
    assert_eq!(
        stored.len(),
        plaintext.len() + CIPHERTEXT_OVERHEAD,
        "stored value must be an AES-GCM blob (plaintext + {CIPHERTEXT_OVERHEAD} bytes)",
    );
    assert_eq!(stored[0], 0x01, "aes256_gcm_v1 version byte");
    let needle = plaintext.as_bytes();
    assert!(
        !stored.windows(needle.len()).any(|w| w == needle),
        "stored bytes must not contain the plaintext {plaintext:?}",
    );
}

// ── Models ─────────────────────────────────────────────────────────────────

#[model(table = "secret_box_371", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct SecretBox {
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted-at-rest test token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted recovery value",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<String>,
}

/// At-rest view of `secret_box_371`: the encrypted columns as raw `BYTEA`.
#[model(table = "secret_box_371", pk = HeerId, no_default, proxy_for = SecretBox)]
#[derive(Debug, Clone)]
pub struct SecretBoxStored {
    pub token: Vec<u8>,
    pub recovery: Option<Vec<u8>>,
}

fn secret_box(token: &str, recovery: Option<&str>) -> SecretBox {
    SecretBox {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        token: token.to_string(),
        recovery: recovery.map(str::to_string),
    }
}

/// Idempotency-keyed model: the plaintext `request_key` drives
/// `create_or_find`, `get_or_create` and `update_or_create` lookups.
#[model(
    table = "secret_request",
    pk = HeerId,
    no_default,
    idempotency_key = "request_key"
)]
#[derive(Debug, Clone)]
pub struct SecretRequest {
    #[field(unique)]
    pub request_key: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted request token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted request note",
        codec = "aes256_gcm_v1"
    ))]
    pub note: Option<String>,
}

/// At-rest view of `secret_request`.
#[model(
    table = "secret_request",
    pk = HeerId,
    no_default,
    proxy_for = SecretRequest
)]
#[derive(Debug, Clone)]
pub struct SecretRequestStored {
    pub request_key: String,
    pub token: Vec<u8>,
    pub note: Option<Vec<u8>>,
}

fn secret_request(key: &str, token: &str, note: Option<&str>) -> SecretRequest {
    SecretRequest {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        request_key: key.to_string(),
        token: token.to_string(),
        note: note.map(str::to_string),
    }
}

/// Dirty-tracked encrypted fields: `Tracked<String>` and
/// `Option<Tracked<String>>`.
#[model(table = "tracked_secret_box", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct TrackedSecretBox {
    #[field(protected(
        sensitivity = "secret",
        rationale = "dirty-tracked encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: Tracked<String>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable dirty-tracked encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<Tracked<String>>,
}

/// At-rest view of `tracked_secret_box`.
#[model(
    table = "tracked_secret_box",
    pk = HeerId,
    no_default,
    proxy_for = TrackedSecretBox
)]
#[derive(Debug, Clone)]
pub struct TrackedSecretBoxStored {
    pub token: Vec<u8>,
    pub recovery: Option<Vec<u8>>,
}

/// `events` model with encrypted fields: the outbox must never carry them.
#[model(table = "secret_event_box", pk = HeerId, no_default, events)]
#[derive(Debug, Clone, serde::Serialize)]
pub struct SecretEventBox {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token on an events model",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted value on an events model",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<String>,
}

fn secret_event(label: &str, token: &str, recovery: Option<&str>) -> SecretEventBox {
    SecretEventBox {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: label.to_string(),
        token: token.to_string(),
        recovery: recovery.map(str::to_string),
    }
}

/// `events` model whose `Serialize` renames keys, so the outbox cannot prove
/// the encrypted column is absent from its payload.
#[model(table = "renamed_secret_event_box", pk = HeerId, no_default, events)]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamedSecretEventBox {
    pub display_label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token under a renamed serde key",
        codec = "aes256_gcm_v1"
    ))]
    pub api_token: String,
}

fn global_key() -> BucketKey {
    BucketKey {
        database: "main".to_string(),
        app: String::new(),
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Column type override (no DB access in the body)
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn aes_codec_field_projects_to_bytea_column(_ctx: djogi::DjogiContext) {
    // `project_from_inventory()` is synchronous and safe inside an async body.
    let projected = project_from_inventory()
        .expect("project_from_inventory must succeed for the SecretBox model");
    let global = projected
        .get(&global_key())
        .expect("global bucket is always present");
    let table = global
        .models
        .get("secret_box_371")
        .expect("secret_box_371 table must be projected");

    for col_name in ["token", "recovery"] {
        let col = table
            .columns
            .iter()
            .find(|c| c.name == col_name)
            .unwrap_or_else(|| panic!("column `{col_name}` must be projected"));
        assert_eq!(
            col.sql_type, "BYTEA",
            "encrypted field `{col_name}` must project to BYTEA (codec Encoded = Vec<u8>), \
             not the decoded String type; got `{}`",
            col.sql_type,
        );
        // The codec snapshot field must record the codec on both encrypted
        // columns so the differ can classify codec transitions.
        assert_eq!(
            col.codec.as_deref(),
            Some("aes256_gcm_v1"),
            "encrypted field `{col_name}` must record its codec id in the snapshot",
        );
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Model::create
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn create_stores_ciphertext_and_round_trips(mut ctx: djogi::DjogiContext) {
    let created = SecretBox::create(
        &mut ctx,
        secret_box("super-secret-value", Some("recovery@example.test")),
    )
    .await
    .expect("create with encrypted fields must succeed");
    // `RETURNING` rows decode through the codec as well.
    assert_eq!(created.token, "super-secret-value");
    assert_eq!(created.recovery.as_deref(), Some("recovery@example.test"));

    let stored = SecretBoxStored::get(&mut ctx, created.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "super-secret-value");
    assert_ciphertext(
        stored
            .recovery
            .as_deref()
            .expect("Some(recovery) must be stored as a ciphertext blob"),
        "recovery@example.test",
    );

    let fetched = SecretBox::get(&mut ctx, created.id)
        .await
        .expect("fetch by id must succeed");
    assert_eq!(
        fetched.token, "super-secret-value",
        "decrypted token must equal the plaintext written",
    );
    assert_eq!(
        fetched.recovery.as_deref(),
        Some("recovery@example.test"),
        "nullable encrypted field must round-trip its Some(value)",
    );
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn create_stores_null_for_none(mut ctx: djogi::DjogiContext) {
    let created = SecretBox::create(&mut ctx, secret_box("token-beside-null", None))
        .await
        .expect("create with None recovery must succeed");

    let stored = SecretBoxStored::get(&mut ctx, created.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "token-beside-null");
    assert_eq!(stored.recovery, None, "None must be stored as SQL NULL");

    let fetched = SecretBox::get(&mut ctx, created.id)
        .await
        .expect("fetch by id must succeed");
    assert_eq!(
        fetched.token, "token-beside-null",
        "non-null encrypted token round-trips"
    );
    assert_eq!(
        fetched.recovery, None,
        "None recovery must stay NULL and decode back to None",
    );
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn equal_plaintexts_store_distinct_ciphertexts(mut ctx: djogi::DjogiContext) {
    // A fresh nonce per encryption: the same plaintext never produces the
    // same stored bytes, across rows and across columns.
    let a = SecretBox::create(&mut ctx, secret_box("same", Some("same")))
        .await
        .expect("create a");
    let b = SecretBox::create(&mut ctx, secret_box("same", Some("same")))
        .await
        .expect("create b");

    let stored_a = SecretBoxStored::get(&mut ctx, a.id).await.expect("read a");
    let stored_b = SecretBoxStored::get(&mut ctx, b.id).await.expect("read b");
    assert_ne!(stored_a.token, stored_b.token);
    assert_ne!(Some(stored_a.token.clone()), stored_a.recovery);
}

// ───────────────────────────────────────────────────────────────────────────
// create_with_id (form pre-generated id)
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn create_with_id_stores_ciphertext_and_round_trips(mut ctx: djogi::DjogiContext) {
    let id = <HeerId as PrimaryKeyDbGen>::generate(&mut ctx)
        .await
        .expect("pre-generate an id");

    let created = SecretBox::create_with_id(
        &mut ctx,
        id,
        secret_box("pre-generated-token", Some("pre-generated-recovery")),
    )
    .await
    .expect("create_with_id with encrypted fields must succeed");
    assert_eq!(created.id, id);
    assert_eq!(created.token, "pre-generated-token");
    assert_eq!(created.recovery.as_deref(), Some("pre-generated-recovery"));

    let stored = SecretBoxStored::get(&mut ctx, id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "pre-generated-token");
    assert_ciphertext(
        stored.recovery.as_deref().expect("recovery stored"),
        "pre-generated-recovery",
    );

    // A duplicate submit hits `ON CONFLICT (id) DO NOTHING`: the stored row
    // keeps the first submission's ciphertext.
    let duplicate = SecretBox::create_with_id(&mut ctx, id, secret_box("second-submit", None))
        .await
        .expect("duplicate submit must not error");
    assert_eq!(duplicate.id, id);
    let fetched = SecretBox::get(&mut ctx, id).await.expect("fetch by id");
    assert_eq!(fetched.token, "pre-generated-token");
    assert_eq!(fetched.recovery.as_deref(), Some("pre-generated-recovery"));
}

// ───────────────────────────────────────────────────────────────────────────
// create_or_find / get_or_create / update_or_create
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretRequest])]
async fn create_or_find_stores_ciphertext_and_finds_existing_row(mut ctx: djogi::DjogiContext) {
    let (inserted, created) = SecretRequest::create_or_find(
        &mut ctx,
        secret_request("req-1", "first-token", Some("first-note")),
    )
    .await
    .expect("create_or_find insert branch must succeed");
    assert!(created, "first call inserts");
    assert_eq!(inserted.token, "first-token");
    assert_eq!(inserted.note.as_deref(), Some("first-note"));

    let stored = SecretRequestStored::get(&mut ctx, inserted.id)
        .await
        .expect("at-rest view must read the row");
    assert_eq!(
        stored.request_key, "req-1",
        "the key column stays plaintext"
    );
    assert_ciphertext(&stored.token, "first-token");
    assert_ciphertext(stored.note.as_deref().expect("note stored"), "first-note");

    // A repeated key finds the existing row and decrypts its original values.
    let (existing, created) =
        SecretRequest::create_or_find(&mut ctx, secret_request("req-1", "second-token", None))
            .await
            .expect("create_or_find find branch must succeed");
    assert!(!created, "repeated key finds the existing row");
    assert_eq!(existing.id, inserted.id);
    assert_eq!(existing.token, "first-token");
    assert_eq!(existing.note.as_deref(), Some("first-note"));

    // A new key with a None note stores SQL NULL.
    let (null_note, created) =
        SecretRequest::create_or_find(&mut ctx, secret_request("req-2", "other-token", None))
            .await
            .expect("create_or_find with None must succeed");
    assert!(created);
    assert_eq!(null_note.note, None);
    let stored = SecretRequestStored::get(&mut ctx, null_note.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "other-token");
    assert_eq!(stored.note, None);
}

#[djogi::djogi_test(sync_models = [SecretRequest])]
async fn get_or_create_and_update_or_create_encrypt_through_create(mut ctx: djogi::DjogiContext) {
    // get_or_create: missing → create branch.
    let (made, created) = SecretRequest::objects()
        .filter(|f| f.request_key().eq("goc".to_string()))
        .get_or_create(&mut ctx, || {
            secret_request("goc", "get-or-create-token", Some("goc-note"))
        })
        .await
        .expect("get_or_create must succeed");
    assert!(created);
    assert_eq!(made.token, "get-or-create-token");
    let stored = SecretRequestStored::get(&mut ctx, made.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "get-or-create-token");
    assert_ciphertext(stored.note.as_deref().expect("note stored"), "goc-note");

    // get_or_create: present → decrypted existing row, factory not used.
    let (found, created) = SecretRequest::objects()
        .filter(|f| f.request_key().eq("goc".to_string()))
        .get_or_create(&mut ctx, || secret_request("goc", "unused", None))
        .await
        .expect("get_or_create find branch must succeed");
    assert!(!created);
    assert_eq!(found.token, "get-or-create-token");

    // update_or_create: missing → create branch.
    let (made, created) = SecretRequest::objects()
        .filter(|f| f.request_key().eq("uoc".to_string()))
        .update_or_create(
            &mut ctx,
            || secret_request("uoc", "update-or-create-token", None),
            |row| row.token = "never-applied".to_string(),
        )
        .await
        .expect("update_or_create create branch must succeed");
    assert!(created);
    assert_eq!(made.token, "update-or-create-token");
    assert_eq!(made.note, None);
    let stored = SecretRequestStored::get(&mut ctx, made.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "update-or-create-token");
    assert_eq!(stored.note, None);

    // update_or_create: present → the updater's values are re-encrypted by save.
    let (updated, created) = SecretRequest::objects()
        .filter(|f| f.request_key().eq("uoc".to_string()))
        .update_or_create(
            &mut ctx,
            || secret_request("uoc", "unused", None),
            |row| {
                row.token = "rotated-token".to_string();
                row.note = Some("added-note".to_string());
            },
        )
        .await
        .expect("update_or_create update branch must succeed");
    assert!(!created);
    assert_eq!(updated.token, "rotated-token");
    let stored = SecretRequestStored::get(&mut ctx, updated.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored.token, "rotated-token");
    assert_ciphertext(stored.note.as_deref().expect("note stored"), "added-note");
}

// ───────────────────────────────────────────────────────────────────────────
// bulk_create / bulk_upsert
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn bulk_create_and_bulk_upsert_store_ciphertext(mut ctx: djogi::DjogiContext) {
    let created = SecretBox::bulk_create(
        &mut ctx,
        vec![
            secret_box("bulk-one", Some("bulk-one-recovery")),
            secret_box("bulk-two", None),
        ],
    )
    .await
    .expect("bulk_create with encrypted fields must succeed");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].token, "bulk-one");
    assert_eq!(created[1].recovery, None);

    let one = SecretBoxStored::get(&mut ctx, created[0].id)
        .await
        .expect("read one");
    assert_ciphertext(&one.token, "bulk-one");
    assert_ciphertext(
        one.recovery.as_deref().expect("recovery stored"),
        "bulk-one-recovery",
    );
    let two = SecretBoxStored::get(&mut ctx, created[1].id)
        .await
        .expect("read two");
    assert_ciphertext(&two.token, "bulk-two");
    assert_eq!(two.recovery, None);

    // Upsert on the primary key rewrites both rows with fresh ciphertext.
    let mut rows = created.clone();
    rows[0].token = "bulk-one-rotated".to_string();
    rows[1].recovery = Some("bulk-two-recovery".to_string());
    let upserted = SecretBox::bulk_upsert(&mut ctx, rows, &["id"])
        .await
        .expect("bulk_upsert with encrypted fields must succeed");
    assert_eq!(upserted.len(), 2);

    let one = SecretBox::get(&mut ctx, created[0].id)
        .await
        .expect("fetch one");
    assert_eq!(one.token, "bulk-one-rotated");
    let two_stored = SecretBoxStored::get(&mut ctx, created[1].id)
        .await
        .expect("read two");
    assert_ciphertext(
        two_stored.recovery.as_deref().expect("recovery stored"),
        "bulk-two-recovery",
    );
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn bulk_upsert_rejects_encrypted_conflict_column(mut ctx: djogi::DjogiContext) {
    // Randomized ciphertext never compares equal, so an encrypted column can
    // never be an ON CONFLICT target; the upsert is refused before any SQL.
    let err = SecretBox::bulk_upsert(&mut ctx, vec![secret_box("x", None)], &["token"])
        .await
        .expect_err("an encrypted conflict column must be rejected");
    match err {
        DjogiError::Validation(msg) => {
            assert!(msg.contains("'token'"), "{msg}");
            assert!(msg.contains("encrypted at rest"), "{msg}");
        }
        other => panic!("expected DjogiError::Validation, got {other:?}"),
    }
    assert_eq!(
        SecretBox::objects().count(&mut ctx).await.expect("count"),
        0,
        "the rejected upsert must not write",
    );
}

// ───────────────────────────────────────────────────────────────────────────
// Tracked<_> encrypted fields
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [TrackedSecretBox])]
async fn tracked_encrypted_fields_encrypt_on_create_and_dirty_save(mut ctx: djogi::DjogiContext) {
    let created = TrackedSecretBox::create(
        &mut ctx,
        TrackedSecretBox {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            token: Tracked::new("tracked-token".to_string()),
            recovery: Some(Tracked::new("tracked-recovery".to_string())),
        },
    )
    .await
    .expect("create with Tracked encrypted fields must succeed");
    assert_eq!(*created.token, "tracked-token");

    let stored_before = TrackedSecretBoxStored::get(&mut ctx, created.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored_before.token, "tracked-token");
    assert_ciphertext(
        stored_before.recovery.as_deref().expect("recovery stored"),
        "tracked-recovery",
    );

    let mut fetched = TrackedSecretBox::get(&mut ctx, created.id)
        .await
        .expect("fetch by id");
    assert_eq!(*fetched.token, "tracked-token");
    assert_eq!(
        fetched.recovery.as_ref().map(|r| r.as_str()),
        Some("tracked-recovery")
    );

    *fetched.token = "tracked-token-rotated".to_string();
    fetched.recovery = None;
    fetched.save(&mut ctx).await.expect("save dirty fields");

    let stored_after = TrackedSecretBoxStored::get(&mut ctx, created.id)
        .await
        .expect("at-rest view must read the row");
    assert_ciphertext(&stored_after.token, "tracked-token-rotated");
    assert_eq!(stored_after.recovery, None);
    let refetched = TrackedSecretBox::get(&mut ctx, created.id)
        .await
        .expect("refetch by id");
    assert_eq!(*refetched.token, "tracked-token-rotated");
    assert!(refetched.recovery.is_none());
}

// ───────────────────────────────────────────────────────────────────────────
// Outbox mirror
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [SecretEventBox])]
async fn outbox_payloads_never_carry_encrypted_fields(mut ctx: djogi::DjogiContext) {
    let plaintexts = [
        "event-token",
        "event-recovery",
        "event-token-saved",
        "bulk-token",
        "bulk-recovery",
    ];

    let mut row = SecretEventBox::create(
        &mut ctx,
        secret_event("created", "event-token", Some("event-recovery")),
    )
    .await
    .expect("create on an events model with encrypted fields");
    row.token = "event-token-saved".to_string();
    row.save(&mut ctx).await.expect("save");
    let bulk = SecretEventBox::bulk_create(
        &mut ctx,
        vec![secret_event("bulk", "bulk-token", Some("bulk-recovery"))],
    )
    .await
    .expect("bulk_create");
    row.delete(&mut ctx).await.expect("delete");
    assert_eq!(bulk.len(), 1);

    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "secret_event_box_outbox")
        .await
        .expect("read outbox rows");
    let actions: Vec<&str> = outbox.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "save", "create", "delete"]);
    for entry in &outbox {
        let payload = entry
            .payload
            .as_object()
            .expect("outbox payload is a JSON object");
        assert!(payload.contains_key("label"), "{payload:?}");
        assert!(payload.contains_key("id"), "{payload:?}");
        for encrypted in ["token", "recovery"] {
            assert!(
                !payload.contains_key(encrypted),
                "`{}` outbox payload must omit encrypted `{encrypted}`: {payload:?}",
                entry.action,
            );
        }
        let text = entry.payload.to_string();
        for plaintext in plaintexts {
            assert!(
                !text.contains(plaintext),
                "`{}` outbox payload leaked {plaintext:?}: {text}",
                entry.action,
            );
        }
    }
}

#[djogi::djogi_test(sync_models = [RenamedSecretEventBox])]
async fn outbox_refuses_payload_keys_that_name_no_column(mut ctx: djogi::DjogiContext) {
    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            RenamedSecretEventBox::create(
                tx,
                RenamedSecretEventBox {
                    id: sentinel_id(),
                    created_at: DateTime::UNIX_EPOCH,
                    updated_at: DateTime::UNIX_EPOCH,
                    display_label: "renamed".to_string(),
                    api_token: "renamed-plaintext-token".to_string(),
                },
            )
            .await
        })
    })
    .await;
    match result {
        Err(DjogiError::Validation(msg)) => {
            assert!(msg.contains("`RenamedSecretEventBox`"), "{msg}");
            assert!(
                !msg.contains("renamed-plaintext-token"),
                "the refusal must not echo the plaintext: {msg}"
            );
        }
        other => panic!("expected DjogiError::Validation, got {other:?}"),
    }

    // The refusal rolled the surrounding transaction back: no row, no outbox
    // entry, and therefore no plaintext copy anywhere.
    assert_eq!(
        RenamedSecretEventBox::objects()
            .count(&mut ctx)
            .await
            .expect("count"),
        0,
    );
    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "renamed_secret_event_box_outbox")
        .await
        .expect("read outbox rows");
    assert!(outbox.is_empty(), "{outbox:?}");
}
