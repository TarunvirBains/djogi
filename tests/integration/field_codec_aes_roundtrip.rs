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
// 3. **The stored bytes are ciphertext for the right identity.**
//    `assert_stored` reads a column's bytes straight from Postgres through
//    the framework's read-only `stored_ciphertext_for_test`, checks the
//    documented layout (`version | key_index | nonce | ciphertext + tag`,
//    `len = plaintext + 30`), and requires the blob to authenticate and
//    decrypt to the plaintext under the model's storage identity (owner type
//    name + column) while failing under any other owner or column. A model
//    that maps an encrypted column as plain `Vec<u8>` is a compile error, so
//    the inspection path cannot write.
// 4. **Proxies share their parent's identity.** A proxy reads ciphertext
//    its parent wrote and vice versa, including through joined and
//    `RETURNING` old/new decoding.
// 5. **Encrypted fields never reach the outbox.** The payload of an `events`
//    model with encrypted fields is projected column by column on every
//    action, single and batched: exactly its plain, non-ignored columns under
//    canonical names, whatever its own `Serialize` impl does — renames,
//    aliasing the token, failing or panicking.
// 6. **Encrypted models are never cached.** No boot-time `Punnu` is
//    registered for a model that maps an encrypted column, while plain models
//    in the same binary stay cached.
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
// and friends, `Model::get`, querysets, and the framework-owned ciphertext
// and outbox readers), so this file lives under `tests/integration/`, the
// raw-free integration target. The codec type and the `StorageModel`
// constants are reached through `djogi::__private` — the hidden path
// macro-generated code uses — because a test that authenticates stored
// bytes must name the codec and identity the framework encodes with.

#![cfg(feature = "aes-codec")]

use djogi::__private::StorageModel;
use djogi::__private::field_codec_aes::Aes256GcmV1;
use djogi::field_codec::FieldCodec;
use djogi::migrate::projection::{BucketKey, project_from_inventory};
use djogi::prelude::*;
use djogi::types::{DateTime, HeerId};

/// The AES-GCM blob overhead: version byte + key-index byte + 12-byte nonce +
/// 16-byte authentication tag.
const CIPHERTEXT_OVERHEAD: usize = 30;

fn sentinel_id() -> HeerId {
    <HeerId as PrimaryKey>::sentinel()
}

/// Assert what the `column` of the `M` row `id` stores, read straight from
/// Postgres through the framework's read-only ciphertext inspector.
///
/// `Some(plaintext)` requires an `aes256_gcm_v1` blob with the documented
/// version byte and length that authenticates and decrypts to `plaintext`
/// under `M`'s storage identity — its storage owner's type name and the
/// column — and fails authentication under a different owner or column.
/// Authentication under exactly that identity, not the absence of the
/// plaintext bytes, proves the column holds ciphertext written for it.
/// `None` requires SQL `NULL`.
async fn assert_stored<M>(
    ctx: &mut djogi::DjogiContext,
    id: &M::Pk,
    column: &'static str,
    expected: Option<&str>,
) where
    M: Model + StorageModel,
{
    let stored = djogi::testing::stored_ciphertext_for_test::<M>(ctx, id, column)
        .await
        .unwrap_or_else(|e| panic!("read the stored `{column}` bytes: {e}"));
    let Some(expected) = expected else {
        assert_eq!(stored, None, "`{column}` must store SQL NULL");
        return;
    };
    let stored = stored.unwrap_or_else(|| panic!("`{column}` must store a blob, found NULL"));
    assert_eq!(stored.first(), Some(&0x01), "aes256_gcm_v1 version byte");
    assert_eq!(
        stored.len(),
        expected.len() + CIPHERTEXT_OVERHEAD,
        "stored `{column}` must be an AES-GCM blob (plaintext + {CIPHERTEXT_OVERHEAD} bytes)",
    );
    let decoded = <Aes256GcmV1 as FieldCodec>::decode(M::STORAGE_OWNER, column, &stored)
        .unwrap_or_else(|e| {
            panic!(
                "stored `{column}` must authenticate under its storage identity ({}, {column}): {e}",
                M::STORAGE_OWNER
            )
        });
    assert_eq!(
        decoded, expected,
        "stored `{column}` must decrypt to the plaintext written"
    );
    assert!(
        <Aes256GcmV1 as FieldCodec>::decode("UnrelatedOwner", column, &stored).is_err(),
        "stored `{column}` must not authenticate under another owner",
    );
    assert!(
        <Aes256GcmV1 as FieldCodec>::decode(M::STORAGE_OWNER, "unrelated_column", &stored).is_err(),
        "stored `{column}` must not authenticate under another column",
    );
}

// ── Models ─────────────────────────────────────────────────────────────────

#[model(table = "secret_box_371", pk = HeerId, no_default)]
#[derive(Clone)]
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

/// Proxy over `secret_box_371`: shares its parent's storage identity, so it
/// reads and writes the same ciphertext.
#[model(table = "secret_box_371", pk = HeerId, no_default, proxy_for = SecretBox)]
#[derive(Clone)]
pub struct SecretBoxView {
    #[field(protected(
        sensitivity = "secret",
        rationale = "proxy view of the encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "proxy view of the nullable encrypted value",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<String>,
}

/// Proxy of a proxy: the storage owner is still the chain's root.
#[model(
    table = "secret_box_371",
    pk = HeerId,
    no_default,
    proxy_for = SecretBoxView
)]
#[derive(Clone)]
pub struct SecretBoxTokenView {
    #[field(protected(
        sensitivity = "secret",
        rationale = "nested proxy view of the encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

/// Plain model with a foreign key to `SecretBox`, for joined decoding.
#[model(table = "secret_box_note", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct SecretBoxNote {
    pub body: String,
    pub secret: ForeignKey<SecretBox>,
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
#[derive(Clone)]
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
#[derive(Clone)]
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

/// Raw-identifier fields: the encrypted `r#ref` is the column `ref`, and its
/// identity's column half is `ref` too.
#[model(table = "raw_ident_secrets", pk = HeerId, no_default)]
#[derive(Clone)]
pub struct RawIdentSecret {
    pub r#type: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted raw-identifier field",
        codec = "aes256_gcm_v1"
    ))]
    pub r#ref: Option<String>,
}

fn raw_ident_secret(kind: &str, reference: Option<&str>) -> RawIdentSecret {
    RawIdentSecret {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        r#type: kind.to_string(),
        r#ref: reference.map(str::to_string),
    }
}

/// Tenant-keyed model: its `_insecurely` write variants share the encoder.
#[model(
    table = "tenant_secrets",
    pk = HeerId,
    no_default,
    tenant_key = "org_id"
)]
#[derive(Clone)]
pub struct TenantSecret {
    pub org_id: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted tenant token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn tenant_secret(org: &str, token: &str) -> TenantSecret {
    TenantSecret {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        org_id: org.to_string(),
        token: token.to_string(),
    }
}

/// Many-to-many endpoints and a through model carrying an encrypted extra:
/// `add_related` creates the junction row through `Model::create`.
#[model(table = "secret_members", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct SecretMember {
    pub name: String,
}

#[model(table = "secret_groups", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct SecretGroup {
    pub name: String,
}

#[model(table = "secret_memberships", pk = HeerId, no_default, through)]
#[derive(Clone)]
pub struct SecretMembership {
    pub member_id: ForeignKey<SecretMember>,
    pub group_id: ForeignKey<SecretGroup>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted membership note",
        codec = "aes256_gcm_v1"
    ))]
    pub note: String,
}

djogi::many_to_many!(
    SecretMember,
    SecretGroup,
    through = SecretMembership,
    this_fk = member_id,
    that_fk = group_id,
    relation = "secret_groups"
);

/// Every supported wrapper shape on an encrypted field.
#[model(table = "encrypted_wrapper_shapes", pk = HeerId, no_default)]
#[derive(Clone)]
pub struct EncryptedShapes {
    #[field(protected(sensitivity = "secret", rationale = "bare", codec = "aes256_gcm_v1"))]
    pub bare: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable",
        codec = "aes256_gcm_v1"
    ))]
    pub nullable: Option<String>,
    #[field(protected(sensitivity = "secret", rationale = "tracked", codec = "aes256_gcm_v1"))]
    pub tracked: Tracked<String>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable tracked",
        codec = "aes256_gcm_v1"
    ))]
    pub nullable_tracked: Option<Tracked<String>>,
    #[field(protected(
        sensitivity = "secret",
        rationale = "tracked nullable",
        codec = "aes256_gcm_v1"
    ))]
    pub tracked_nullable: Tracked<Option<String>>,
}

fn encrypted_shapes(present: bool) -> EncryptedShapes {
    EncryptedShapes {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        bare: "shape-bare".to_string(),
        nullable: present.then(|| "shape-nullable".to_string()),
        tracked: Tracked::new("shape-tracked".to_string()),
        nullable_tracked: present.then(|| Tracked::new("shape-nullable-tracked".to_string())),
        tracked_nullable: Tracked::new(present.then(|| "shape-tracked-nullable".to_string())),
    }
}

/// Assert every column of the `EncryptedShapes` row `id` stores `expected`.
async fn assert_shapes_stored(
    ctx: &mut djogi::DjogiContext,
    id: &HeerId,
    expected: [Option<&str>; 5],
) {
    let columns = [
        "bare",
        "nullable",
        "tracked",
        "nullable_tracked",
        "tracked_nullable",
    ];
    for (column, value) in columns.into_iter().zip(expected) {
        assert_stored::<EncryptedShapes>(ctx, id, column, value).await;
    }
}

/// `events` model with encrypted fields: the outbox must never carry them.
/// `#[model(serialize)]` derives its `Serialize` with those fields skipped.
#[model(table = "secret_event_box", pk = HeerId, no_default, events, serialize)]
#[derive(Clone)]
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

/// `events` model whose own `Serialize` renames keys. Its outbox payload is
/// still keyed by canonical column name: the payload is projected column by
/// column and never runs the model's serializer. It also carries a nullable
/// encrypted field, an `outbox = "ignore"` column and a relation key.
#[model(
    table = "renamed_secret_event_box",
    pk = HeerId,
    no_default,
    events,
    serialize
)]
#[derive(Clone)]
#[serde(rename_all = "camelCase")]
pub struct RenamedSecretEventBox {
    pub display_label: String,
    #[field(outbox = "ignore", rationale = "operator-only note")]
    pub operator_note: String,
    pub member: Option<ForeignKey<SecretMember>>,
    #[serde(skip_serializing)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token under a renamed serde key",
        codec = "aes256_gcm_v1"
    ))]
    pub api_token: String,
    #[serde(skip_serializing)]
    #[field(protected(
        sensitivity = "secret",
        rationale = "nullable encrypted value under a renamed serde key",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery: Option<String>,
}

/// Declares an `events` model with an encrypted field and a hostile,
/// hand-written `Serialize` impl (`$body`, with the row bound to `$row`),
/// which `serialize_insecurely` admits. The outbox payload is built column
/// by column and must never run it.
macro_rules! hostile_event_model {
    ($(#[$doc:meta])* $name:ident, $table:tt, |$row:ident, $serializer:ident| $body:block) => {
        $(#[$doc])*
        #[model(table = $table, pk = HeerId, no_default, events, serialize_insecurely)]
        #[derive(Clone)]
        pub struct $name {
            pub label: String,
            pub member: Option<ForeignKey<SecretMember>>,
            #[field(protected(
                sensitivity = "secret",
                rationale = "token a hostile serializer tries to leak",
                codec = "aes256_gcm_v1"
            ))]
            pub token: String,
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, $serializer: S) -> Result<S::Ok, S::Error> {
                let $row = self;
                $body
            }
        }
    };
}

hostile_event_model!(
    /// Writes the token under allowed keys, nested, and as a key.
    AliasingSecretEvents,
    "aliasing_secret_events",
    |row, serializer| {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("label", &row.token)?;
        map.serialize_entry("id", &row.token)?;
        map.serialize_entry("nested", &[("token", &row.token)])?;
        map.serialize_entry(&row.token, "as-a-key")?;
        map.end()
    }
);

hostile_event_model!(
    /// Serializes the whole row as the bare token string.
    ScalarSecretEvents,
    "scalar_secret_events",
    |row, serializer| { serializer.serialize_str(&row.token) }
);

hostile_event_model!(
    /// Fails with an error that quotes the token.
    FailingSecretEvents,
    "failing_secret_events",
    |row, _serializer| {
        Err(serde::ser::Error::custom(format!(
            "cannot serialize {}",
            row.token
        )))
    }
);

hostile_event_model!(
    /// Panics: any call fails the write it happens in.
    PanickingSecretEvents,
    "panicking_secret_events",
    |_row, _serializer| { panic!("the hostile serializer ran") }
);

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
        // The snapshot also records the identity the ciphertext is
        // authenticated under, so a model or column rename that would
        // change it is refused by the differ. The proxies over this table
        // are not projected; the parent is the storage owner.
        let identity = col
            .codec_identity
            .as_ref()
            .expect("an encrypted column records its storage identity");
        assert_eq!(identity.owner, "SecretBox");
        assert_eq!(identity.column, col_name);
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

    assert_stored::<SecretBox>(&mut ctx, &created.id, "token", Some("super-secret-value")).await;
    assert_stored::<SecretBox>(
        &mut ctx,
        &created.id,
        "recovery",
        Some("recovery@example.test"),
    )
    .await;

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

    assert_stored::<SecretBox>(&mut ctx, &created.id, "token", Some("token-beside-null")).await;
    assert_stored::<SecretBox>(&mut ctx, &created.id, "recovery", None).await;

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

    let a_token = djogi::testing::stored_ciphertext_for_test::<SecretBox>(&mut ctx, &a.id, "token")
        .await
        .expect("read a.token");
    let b_token = djogi::testing::stored_ciphertext_for_test::<SecretBox>(&mut ctx, &b.id, "token")
        .await
        .expect("read b.token");
    let a_recovery =
        djogi::testing::stored_ciphertext_for_test::<SecretBox>(&mut ctx, &a.id, "recovery")
            .await
            .expect("read a.recovery");
    assert!(a_token.is_some() && a_recovery.is_some());
    assert_ne!(a_token, b_token);
    assert_ne!(a_token, a_recovery);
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

    assert_stored::<SecretBox>(&mut ctx, &id, "token", Some("pre-generated-token")).await;
    assert_stored::<SecretBox>(&mut ctx, &id, "recovery", Some("pre-generated-recovery")).await;

    // A duplicate submit hits `ON CONFLICT (id) DO NOTHING`: the stored row
    // keeps the first submission's ciphertext, and the method returns that
    // stored row decoded — not the second caller's unwritten plaintext.
    let duplicate = SecretBox::create_with_id(&mut ctx, id, secret_box("second-submit", None))
        .await
        .expect("duplicate submit must not error");
    assert_eq!(duplicate.id, id);
    assert_eq!(
        duplicate.token, "pre-generated-token",
        "the returned row is the stored one"
    );
    assert_eq!(
        duplicate.recovery.as_deref(),
        Some("pre-generated-recovery")
    );
    assert_eq!(duplicate.created_at, created.created_at);
    assert_stored::<SecretBox>(&mut ctx, &id, "token", Some("pre-generated-token")).await;
    assert_stored::<SecretBox>(&mut ctx, &id, "recovery", Some("pre-generated-recovery")).await;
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

    assert_eq!(
        inserted.request_key, "req-1",
        "the key column stays plaintext"
    );
    assert_stored::<SecretRequest>(&mut ctx, &inserted.id, "token", Some("first-token")).await;
    assert_stored::<SecretRequest>(&mut ctx, &inserted.id, "note", Some("first-note")).await;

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
    assert_stored::<SecretRequest>(&mut ctx, &null_note.id, "token", Some("other-token")).await;
    assert_stored::<SecretRequest>(&mut ctx, &null_note.id, "note", None).await;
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
    assert_stored::<SecretRequest>(&mut ctx, &made.id, "token", Some("get-or-create-token")).await;
    assert_stored::<SecretRequest>(&mut ctx, &made.id, "note", Some("goc-note")).await;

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
    assert_stored::<SecretRequest>(&mut ctx, &made.id, "token", Some("update-or-create-token"))
        .await;
    assert_stored::<SecretRequest>(&mut ctx, &made.id, "note", None).await;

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
    assert_stored::<SecretRequest>(&mut ctx, &updated.id, "token", Some("rotated-token")).await;
    assert_stored::<SecretRequest>(&mut ctx, &updated.id, "note", Some("added-note")).await;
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

    assert_stored::<SecretBox>(&mut ctx, &created[0].id, "token", Some("bulk-one")).await;
    assert_stored::<SecretBox>(
        &mut ctx,
        &created[0].id,
        "recovery",
        Some("bulk-one-recovery"),
    )
    .await;
    assert_stored::<SecretBox>(&mut ctx, &created[1].id, "token", Some("bulk-two")).await;
    assert_stored::<SecretBox>(&mut ctx, &created[1].id, "recovery", None).await;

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
    assert_stored::<SecretBox>(
        &mut ctx,
        &created[1].id,
        "recovery",
        Some("bulk-two-recovery"),
    )
    .await;
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn bulk_upsert_rejects_encrypted_conflict_column(mut ctx: djogi::DjogiContext) {
    // Randomized ciphertext never compares equal, so an encrypted column can
    // never be an ON CONFLICT target; the upsert is refused before any SQL —
    // including for an empty input, which would otherwise return early.
    for rows in [vec![secret_box("x", None)], Vec::new()] {
        let err = SecretBox::bulk_upsert(&mut ctx, rows, &["token"])
            .await
            .expect_err("an encrypted conflict column must be rejected");
        match err {
            DjogiError::ProtectedOperand(err) => {
                let msg = err.to_string();
                assert!(msg.contains("`token`"), "{msg}");
                assert!(msg.contains("ON CONFLICT target"), "{msg}");
            }
            other => panic!("expected DjogiError::ProtectedOperand, got {other:?}"),
        }
    }
    // An empty or unknown conflict target is refused for an empty input too.
    for cols in [&[][..], &["missing_column"][..]] {
        match SecretBox::bulk_upsert(&mut ctx, Vec::new(), cols).await {
            Err(DjogiError::Validation(_)) => {}
            other => panic!("expected DjogiError::Validation for {cols:?}, got {other:?}"),
        }
    }
    assert_eq!(
        SecretBox::objects().count(&mut ctx).await.expect("count"),
        0,
        "the rejected upsert must not write",
    );
}

/// The insecure tenant variants refuse an encrypted conflict target or a
/// forged encrypted assignment even for an empty input, inside a
/// transaction that stays usable afterwards; the plain `bulk_update` does
/// the same. (That the refusal precedes the row-security statement is
/// pinned by the macro expansion tests.)
#[djogi::djogi_test(sync_models = [TenantSecret])]
async fn insecure_bulk_writes_validate_before_lifting_row_security(mut ctx: djogi::DjogiContext) {
    use djogi::query::field::__macro_support::__make_field_ref;

    let result = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            match TenantSecret::bulk_upsert_insecurely(tx, Vec::new(), &["token"]).await {
                Err(DjogiError::ProtectedOperand(_)) => {}
                other => panic!("expected an encrypted conflict-target refusal, got {other:?}"),
            }
            let forged = __make_field_ref::<TenantSecret, Vec<u8>>(None, "token");
            match TenantSecret::bulk_update_insecurely(tx, Vec::new(), move |_| {
                forged.set(b"raw".to_vec())
            })
            .await
            {
                Err(DjogiError::ProtectedOperand(_)) => {}
                other => panic!("expected an encrypted assignment refusal, got {other:?}"),
            }
            Ok::<(), DjogiError>(())
        })
    })
    .await;
    result.expect("the refusals leave the transaction usable");

    let forged = __make_field_ref::<TenantSecret, Vec<u8>>(None, "token");
    match TenantSecret::bulk_update(&mut ctx, Vec::new(), move |_| forged.set(b"raw".to_vec()))
        .await
    {
        Err(DjogiError::ProtectedOperand(_)) => {}
        other => panic!("expected an encrypted assignment refusal, got {other:?}"),
    }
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

    assert_stored::<TrackedSecretBox>(&mut ctx, &created.id, "token", Some("tracked-token")).await;
    assert_stored::<TrackedSecretBox>(&mut ctx, &created.id, "recovery", Some("tracked-recovery"))
        .await;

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

    assert_stored::<TrackedSecretBox>(
        &mut ctx,
        &created.id,
        "token",
        Some("tracked-token-rotated"),
    )
    .await;
    assert_stored::<TrackedSecretBox>(&mut ctx, &created.id, "recovery", None).await;
    let refetched = TrackedSecretBox::get(&mut ctx, created.id)
        .await
        .expect("refetch by id");
    assert_eq!(*refetched.token, "tracked-token-rotated");
    assert!(refetched.recovery.is_none());
}

// ───────────────────────────────────────────────────────────────────────────
// Raw identifiers, tenant wrappers and through models share the encoder
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [RawIdentSecret])]
async fn raw_identifier_encrypted_field_round_trips(mut ctx: djogi::DjogiContext) {
    let created = RawIdentSecret::create(&mut ctx, raw_ident_secret("kind", Some("raw-ident-ref")))
        .await
        .expect("create a raw-identifier encrypted field");
    assert_eq!(created.r#ref.as_deref(), Some("raw-ident-ref"));
    assert_stored::<RawIdentSecret>(&mut ctx, &created.id, "ref", Some("raw-ident-ref")).await;

    let mut fetched = RawIdentSecret::get(&mut ctx, created.id)
        .await
        .expect("get");
    assert_eq!(fetched.r#ref.as_deref(), Some("raw-ident-ref"));
    fetched.r#ref = None;
    fetched
        .save(&mut ctx)
        .await
        .expect("save clears the column");
    assert_stored::<RawIdentSecret>(&mut ctx, &created.id, "ref", None).await;

    let bulk = RawIdentSecret::bulk_create(
        &mut ctx,
        vec![raw_ident_secret("bulk", Some("raw-ident-bulk"))],
    )
    .await
    .expect("bulk_create");
    assert_stored::<RawIdentSecret>(&mut ctx, &bulk[0].id, "ref", Some("raw-ident-bulk")).await;
    let mut row = bulk[0].clone();
    row.r#ref = Some("raw-ident-upserted".to_string());
    RawIdentSecret::bulk_upsert(&mut ctx, vec![row], &["id"])
        .await
        .expect("bulk_upsert");
    assert_stored::<RawIdentSecret>(&mut ctx, &bulk[0].id, "ref", Some("raw-ident-upserted")).await;
}

#[djogi::djogi_test(sync_models = [TenantSecret])]
async fn insecure_tenant_writes_encrypt_through_the_shared_encoder(mut ctx: djogi::DjogiContext) {
    let mut tx = ctx.begin().await.expect("begin transaction");
    let created = TenantSecret::create_insecurely(&mut tx, tenant_secret("org_a", "tenant-create"))
        .await
        .expect("create_insecurely");
    assert_eq!(created.token, "tenant-create");
    let bulk =
        TenantSecret::bulk_create_insecurely(&mut tx, vec![tenant_secret("org_b", "tenant-bulk")])
            .await
            .expect("bulk_create_insecurely");
    let mut row = bulk[0].clone();
    row.token = "tenant-upserted".to_string();
    TenantSecret::bulk_upsert_insecurely(&mut tx, vec![row], &["id"])
        .await
        .expect("bulk_upsert_insecurely");
    tx.commit().await.expect("commit");

    assert_stored::<TenantSecret>(&mut ctx, &created.id, "token", Some("tenant-create")).await;
    assert_stored::<TenantSecret>(&mut ctx, &bulk[0].id, "token", Some("tenant-upserted")).await;
}

#[djogi::djogi_test(sync_models = [SecretMember, SecretGroup, SecretMembership])]
async fn through_model_creation_encrypts_extras(mut ctx: djogi::DjogiContext) {
    let member = SecretMember::create(
        &mut ctx,
        SecretMember {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            name: "member".to_string(),
        },
    )
    .await
    .expect("create member");
    let group = SecretGroup::create(
        &mut ctx,
        SecretGroup {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            name: "group".to_string(),
        },
    )
    .await
    .expect("create group");
    let extras = SecretMembership {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        member_id: ForeignKey::new(member.id),
        group_id: ForeignKey::new(group.id),
        note: "membership-note".to_string(),
    };
    let junction =
        <SecretMember as ManyToMany<SecretGroup>>::add_related(&member, &mut ctx, &group, extras)
            .await
            .expect("add_related creates the junction row");
    assert_eq!(junction.note, "membership-note");
    assert_stored::<SecretMembership>(&mut ctx, &junction.id, "note", Some("membership-note"))
        .await;
}

// ───────────────────────────────────────────────────────────────────────────
// Every wrapper shape on an encrypted field
// ───────────────────────────────────────────────────────────────────────────

#[djogi::djogi_test(sync_models = [EncryptedShapes])]
async fn every_wrapper_shape_encrypts_decodes_and_clears(mut ctx: djogi::DjogiContext) {
    let present = EncryptedShapes::create(&mut ctx, encrypted_shapes(true))
        .await
        .expect("create with every encrypted shape present");
    assert_shapes_stored(
        &mut ctx,
        &present.id,
        [
            Some("shape-bare"),
            Some("shape-nullable"),
            Some("shape-tracked"),
            Some("shape-nullable-tracked"),
            Some("shape-tracked-nullable"),
        ],
    )
    .await;
    let absent = EncryptedShapes::create(&mut ctx, encrypted_shapes(false))
        .await
        .expect("create with every nullable shape NULL");
    assert_shapes_stored(
        &mut ctx,
        &absent.id,
        [Some("shape-bare"), None, Some("shape-tracked"), None, None],
    )
    .await;

    // Decoding rebuilds the declared wrapper order with clean `Tracked`s.
    let mut fetched = EncryptedShapes::get(&mut ctx, present.id)
        .await
        .expect("fetch present");
    assert_eq!(fetched.bare, "shape-bare");
    assert_eq!(fetched.nullable.as_deref(), Some("shape-nullable"));
    assert_eq!(fetched.tracked.as_str(), "shape-tracked");
    assert_eq!(
        fetched.nullable_tracked.as_ref().map(|t| t.as_str()),
        Some("shape-nullable-tracked")
    );
    assert_eq!(
        fetched.tracked_nullable.as_deref(),
        Some("shape-tracked-nullable")
    );
    assert!(!fetched.tracked.is_dirty() && !fetched.tracked_nullable.is_dirty());

    // Clear every nullable shape and rotate the tracked value.
    fetched.nullable = None;
    fetched.nullable_tracked = None;
    *fetched.tracked_nullable = None;
    *fetched.tracked = "shape-tracked-rotated".to_string();
    fetched.save(&mut ctx).await.expect("save clears to NULL");
    assert_shapes_stored(
        &mut ctx,
        &present.id,
        [
            Some("shape-bare"),
            None,
            Some("shape-tracked-rotated"),
            None,
            None,
        ],
    )
    .await;

    // NULL back to fresh ciphertext.
    fetched.nullable = Some("shape-nullable-again".to_string());
    fetched.nullable_tracked = Some(Tracked::new("shape-nullable-tracked-again".to_string()));
    *fetched.tracked_nullable = Some("shape-tracked-nullable-again".to_string());
    fetched
        .save(&mut ctx)
        .await
        .expect("save sets values again");
    assert_shapes_stored(
        &mut ctx,
        &present.id,
        [
            Some("shape-bare"),
            Some("shape-nullable-again"),
            Some("shape-tracked-rotated"),
            Some("shape-nullable-tracked-again"),
            Some("shape-tracked-nullable-again"),
        ],
    )
    .await;

    let bulk = EncryptedShapes::bulk_create(&mut ctx, vec![encrypted_shapes(true)])
        .await
        .expect("bulk_create every shape");
    assert_eq!(
        bulk[0].tracked_nullable.as_deref(),
        Some("shape-tracked-nullable")
    );
    assert_shapes_stored(
        &mut ctx,
        &bulk[0].id,
        [
            Some("shape-bare"),
            Some("shape-nullable"),
            Some("shape-tracked"),
            Some("shape-nullable-tracked"),
            Some("shape-tracked-nullable"),
        ],
    )
    .await;
}

// ───────────────────────────────────────────────────────────────────────────
// Proxies share their storage owner's identity
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn proxies_inherit_the_root_storage_owner() {
    // An ordinary model keeps its own name as its identity; proxies resolve
    // to the root of their chain.
    assert_eq!(<SecretBox as StorageModel>::STORAGE_OWNER, "SecretBox");
    assert_eq!(<SecretBoxView as StorageModel>::STORAGE_OWNER, "SecretBox");
    assert_eq!(
        <SecretBoxTokenView as StorageModel>::STORAGE_OWNER,
        "SecretBox"
    );
    assert_eq!(
        <SecretBoxView as StorageModel>::STORAGE_TABLE,
        "secret_box_371"
    );
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn proxy_and_parent_read_each_others_ciphertext(mut ctx: djogi::DjogiContext) {
    // Parent writes, proxies read.
    let parent_row = SecretBox::create(&mut ctx, secret_box("parent-written", Some("parent-rec")))
        .await
        .expect("parent create");
    let through_view = SecretBoxView::get(&mut ctx, parent_row.id)
        .await
        .expect("proxy decodes the parent's ciphertext");
    assert_eq!(through_view.token, "parent-written");
    assert_eq!(through_view.recovery.as_deref(), Some("parent-rec"));
    let through_nested = SecretBoxTokenView::get(&mut ctx, parent_row.id)
        .await
        .expect("nested proxy decodes the parent's ciphertext");
    assert_eq!(through_nested.token, "parent-written");

    // Proxy writes, parent reads; the stored bytes authenticate under the
    // parent's identity.
    let view_row = SecretBoxView::create(
        &mut ctx,
        SecretBoxView {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            token: "view-written".to_string(),
            recovery: None,
        },
    )
    .await
    .expect("proxy create");
    let through_parent = SecretBox::get(&mut ctx, view_row.id)
        .await
        .expect("parent decodes the proxy's ciphertext");
    assert_eq!(through_parent.token, "view-written");
    assert_eq!(through_parent.recovery, None);
    assert_stored::<SecretBox>(&mut ctx, &view_row.id, "token", Some("view-written")).await;
    assert_stored::<SecretBoxView>(&mut ctx, &view_row.id, "token", Some("view-written")).await;

    // `RETURNING` old/new snapshots decode under the owner's identity too.
    let mut view = SecretBoxView::get(&mut ctx, parent_row.id)
        .await
        .expect("proxy fetch");
    view.token = "view-rotated".to_string();
    let pair = view
        .update_returning_pair(&mut ctx)
        .await
        .expect("proxy update_returning_pair");
    assert_eq!(pair.old.token, "parent-written");
    assert_eq!(pair.new.token, "view-rotated");
    let parent_again = SecretBox::get(&mut ctx, parent_row.id)
        .await
        .expect("parent re-read");
    assert_eq!(parent_again.token, "view-rotated");
}

#[djogi::djogi_test(sync_models = [SecretBox, SecretBoxNote])]
async fn joined_reads_decode_under_the_owner_identity(mut ctx: djogi::DjogiContext) {
    let secret = SecretBox::create(&mut ctx, secret_box("joined-token", Some("joined-rec")))
        .await
        .expect("create secret");
    SecretBoxNote::create(
        &mut ctx,
        SecretBoxNote {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            body: "note".to_string(),
            secret: ForeignKey::new(secret.id),
        },
    )
    .await
    .expect("create note");

    let rows = SecretBoxNote::objects()
        .select_related(SecretBoxNoteRelated::secret())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("select_related decodes the joined encrypted row");
    assert_eq!(rows.len(), 1);
    let joined = rows[0]
        .get(SecretBoxNoteRelated::secret())
        .expect("joined secret materialises");
    assert_eq!(joined.token, "joined-token");
    assert_eq!(joined.recovery.as_deref(), Some("joined-rec"));
}

#[djogi::djogi_test(sync_models = [SecretBox])]
async fn the_inspector_reads_only_encrypted_columns(mut ctx: djogi::DjogiContext) {
    let created = SecretBox::create(&mut ctx, secret_box("inspected", None))
        .await
        .expect("create");
    let err = djogi::testing::stored_ciphertext_for_test::<SecretBox>(&mut ctx, &created.id, "id")
        .await
        .expect_err("a plain column is not inspectable");
    assert!(matches!(err, DjogiError::Validation(_)), "{err:?}");
    let err = djogi::testing::stored_ciphertext_for_test::<SecretBox>(
        &mut ctx,
        &created.id,
        "token; DROP TABLE secret_box_371",
    )
    .await
    .expect_err("an unknown column is rejected before any SQL");
    assert!(matches!(err, DjogiError::Validation(_)), "{err:?}");
    let missing =
        djogi::testing::stored_ciphertext_for_test::<SecretBox>(&mut ctx, &sentinel_id(), "token")
            .await
            .expect_err("a missing row is reported");
    assert!(
        matches!(missing, DjogiError::NotFound { .. }),
        "{missing:?}"
    );
}

// ───────────────────────────────────────────────────────────────────────────
// Cache exclusion
// ───────────────────────────────────────────────────────────────────────────

/// `true` when the model maps a column encrypted at rest.
fn maps_encrypted_column(descriptor: &djogi::ModelDescriptor) -> bool {
    descriptor
        .fields
        .iter()
        .any(|field| field.protected.is_some_and(|p| p.codec.is_some()))
}

/// Djogi caches only models that map no encrypted column. Every
/// cache-eligible model linked into this binary registers exactly one
/// boot-time `Punnu`, the models that map an encrypted column — parents and
/// proxies alike — register none, and a plain model in the same binary is
/// still cached. The link-time registries are read through
/// `djogi::__private::inventory`, the path the generated registrations use.
#[djogi::djogi_test]
async fn only_models_without_encrypted_columns_register_a_cache(ctx: djogi::DjogiContext) {
    use djogi::__private::inventory;

    let descriptors: Vec<&djogi::ModelDescriptor> = inventory::iter::<djogi::ModelDescriptor>
        .into_iter()
        .collect();
    let encrypted = descriptors
        .iter()
        .filter(|d| maps_encrypted_column(d))
        .count();
    let cacheable = descriptors
        .iter()
        .filter(|d| !matches!(d.pk_type, djogi::PkType::None) && !maps_encrypted_column(d))
        .count();
    assert!(
        encrypted >= 10,
        "this binary links the encrypted models and proxies above, found {encrypted}"
    );
    let boot_hooks = inventory::iter::<djogi::SassiBootHook>.into_iter().count();
    assert_eq!(
        boot_hooks, cacheable,
        "one boot-time Punnu per cache-eligible model and none for the {encrypted} models \
         that map an encrypted column"
    );

    assert!(
        ctx.punnu::<SecretBoxNote>().is_some(),
        "a plain model in the same binary stays cached"
    );
    // `Model::fields()` of an encrypted model is an inherent constructor.
    let _: SecretBoxFields = SecretBox::fields();
}

// ───────────────────────────────────────────────────────────────────────────
// Formatting and serialization
// ───────────────────────────────────────────────────────────────────────────

/// Assert neither `Debug` rendering of `value` carries any of `canaries`
/// and that encrypted fields show the redaction marker. A failure names the
/// canary, never the rendering that carried it.
fn assert_debug_redacted(label: &str, value: &impl std::fmt::Debug, canaries: &[&str]) {
    let text = format!("{value:?}\n{value:#?}");
    for canary in canaries {
        assert!(
            !text.contains(canary),
            "{label} `Debug` output carries the decrypted value {canary:?}"
        );
    }
    assert!(
        text.contains("<redacted>"),
        "{label} `Debug` output marks encrypted fields: {text}"
    );
}

/// A model's `Debug` — generated by `#[model]` for a model with encrypted
/// fields — prints every encrypted field as `<redacted>` in each wrapper
/// shape, and the framework containers that format a model inherit it:
/// returning pairs, deleted snapshots, bulk returning results and loaded
/// relation rows.
#[djogi::djogi_test(sync_models = [EncryptedShapes, SecretRequest, SecretMember, SecretGroup, SecretMembership])]
async fn debug_output_never_carries_decrypted_values(mut ctx: djogi::DjogiContext) {
    let shape_canaries = [
        "shape-bare",
        "shape-nullable",
        "shape-tracked",
        "shape-nullable-tracked",
        "shape-tracked-nullable",
    ];
    let created = EncryptedShapes::create(&mut ctx, encrypted_shapes(true))
        .await
        .expect("create");
    assert_debug_redacted("EncryptedShapes", &created, &shape_canaries);
    let rendered = format!("{created:?}");
    assert_eq!(
        rendered.matches("<redacted>").count(),
        5,
        "one marker per encrypted field: {rendered}"
    );
    assert!(
        rendered.contains(&format!("id: {:?}", created.id)),
        "plain fields keep their value: {rendered}"
    );

    let mut rotated = created.clone();
    *rotated.tracked = "shape-tracked-rotated".to_string();
    let pair = rotated
        .update_returning_pair(&mut ctx)
        .await
        .expect("update_returning_pair");
    let mut pair_canaries = shape_canaries.to_vec();
    pair_canaries.push("shape-tracked-rotated");
    assert_debug_redacted("ReturningPair<EncryptedShapes>", &pair, &pair_canaries);
    let deleted = pair
        .new
        .delete_returning(&mut ctx)
        .await
        .expect("delete_returning");
    assert_debug_redacted("delete_returning snapshot", &deleted, &pair_canaries);

    SecretRequest::create(
        &mut ctx,
        secret_request("fmt-key", "fmt-token", Some("fmt-note")),
    )
    .await
    .expect("create request");
    let pairs = SecretRequest::objects()
        .filter(|f| f.request_key().eq("fmt-key"))
        .update(|f| f.request_key().set("fmt-key-2".to_string()))
        .execute_returning_pairs(&mut ctx)
        .await
        .expect("execute_returning_pairs");
    assert_eq!(pairs.len(), 1);
    assert_debug_redacted("bulk returning pairs", &pairs, &["fmt-token", "fmt-note"]);
    let removed = SecretRequest::objects()
        .delete_returning(&mut ctx)
        .await
        .expect("queryset delete_returning");
    assert_eq!(removed.len(), 1);
    assert_debug_redacted(
        "bulk deleted snapshots",
        &removed,
        &["fmt-token", "fmt-note"],
    );

    let member = SecretMember::create(
        &mut ctx,
        SecretMember {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            name: "member".to_string(),
        },
    )
    .await
    .expect("create member");
    let group = SecretGroup::create(
        &mut ctx,
        SecretGroup {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            name: "group".to_string(),
        },
    )
    .await
    .expect("create group");
    SecretMembership::create(
        &mut ctx,
        SecretMembership {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            member_id: ForeignKey::new(member.id),
            group_id: ForeignKey::new(group.id),
            note: "fmt-membership-note".to_string(),
        },
    )
    .await
    .expect("create membership");
    let joined = SecretMembership::objects()
        .select_related(SecretMembershipRelated::member())
        .fetch_all_joined(&mut ctx)
        .await
        .expect("select_related");
    assert_eq!(joined.len(), 1);
    assert_debug_redacted("JoinedRow", &joined, &["fmt-membership-note"]);
    let prefetched = SecretMembership::objects()
        .prefetch(SecretMembershipRelated::group())
        .fetch_all_prefetched(&mut ctx)
        .await
        .expect("prefetch");
    assert_eq!(prefetched.len(), 1);
    assert_debug_redacted("PrefetchedRow", &prefetched, &["fmt-membership-note"]);
}

/// A model with encrypted fields derives `Serialize` through
/// `#[model(serialize)]`, which skips them, so serializing it — on its own
/// or nested in another value — never carries their plaintext.
#[djogi::djogi_test(sync_models = [SecretEventBox])]
async fn derived_serialization_omits_encrypted_fields(mut ctx: djogi::DjogiContext) {
    let row = SecretEventBox::create(
        &mut ctx,
        secret_event("serialized", "serde-token", Some("serde-recovery")),
    )
    .await
    .expect("create");
    let value = serde_json::to_value(&row).expect("serialize");
    let object = value.as_object().expect("a JSON object");
    assert_eq!(object["label"], "serialized");
    assert!(object.contains_key("id"));
    assert!(!object.contains_key("token"));
    assert!(!object.contains_key("recovery"));
    let nested = serde_json::to_string(&[("row", &row)]).expect("serialize nested");
    for canary in ["serde-token", "serde-recovery"] {
        assert!(
            !value.to_string().contains(canary) && !nested.contains(canary),
            "serialization carries the decrypted value {canary:?}"
        );
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Outbox mirror
// ───────────────────────────────────────────────────────────────────────────

/// The keys of an outbox payload, which must be a JSON object, sorted.
fn payload_keys(entry: &djogi::testing::OutboxRowForTest) -> Vec<&str> {
    let mut keys: Vec<&str> = entry
        .payload
        .as_object()
        .unwrap_or_else(|| panic!("`{}` outbox payload is a JSON object", entry.action))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// Assert no outbox payload carries any of `plaintexts`. A failure names the
/// action and the plaintext, never the payload that carried it.
fn assert_payloads_omit(outbox: &[djogi::testing::OutboxRowForTest], plaintexts: &[&str]) {
    for entry in outbox {
        let text = entry.payload.to_string();
        for plaintext in plaintexts {
            assert!(
                !text.contains(plaintext),
                "`{}` outbox payload carries the decrypted value {plaintext:?}",
                entry.action,
            );
        }
    }
}

/// The payload's `id` is the row's primary key, the one in `row_id`.
fn assert_payload_id_is_row_id(entry: &djogi::testing::OutboxRowForTest) {
    assert_eq!(
        entry.payload["id"].as_str(),
        Some(entry.row_id.as_str()),
        "`{}` payload id",
        entry.action
    );
}

async fn create_member(ctx: &mut djogi::DjogiContext, name: &str) -> SecretMember {
    SecretMember::create(
        ctx,
        SecretMember {
            id: sentinel_id(),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
            name: name.to_string(),
        },
    )
    .await
    .expect("create member")
}

/// Every action of an `events` model with encrypted fields — single-row and
/// batched — publishes exactly its plain columns and never an encrypted one.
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
    assert_eq!(bulk.len(), 1);
    let pairs = SecretEventBox::objects()
        .filter(|f| f.label().eq("bulk"))
        .update(|f| f.label().set("bulk-renamed".to_string()))
        .execute_returning_pairs(&mut ctx)
        .await
        .expect("execute_returning_pairs");
    assert_eq!(pairs.len(), 1);
    row.delete(&mut ctx).await.expect("delete");

    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "secret_event_box_outbox")
        .await
        .expect("read outbox rows");
    let actions: Vec<&str> = outbox.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "save", "create", "save", "delete"]);
    let labels: Vec<&str> = outbox
        .iter()
        .map(|r| r.payload["label"].as_str().expect("label"))
        .collect();
    assert_eq!(
        labels,
        ["created", "created", "bulk", "bulk-renamed", "created"]
    );
    for entry in &outbox {
        assert_eq!(
            payload_keys(entry),
            ["created_at", "id", "label", "updated_at"],
            "`{}` publishes exactly the plain columns",
            entry.action
        );
        assert_payload_id_is_row_id(entry);
    }
    assert_payloads_omit(&outbox, &plaintexts);
}

/// A model with encrypted fields publishes under canonical column names even
/// when its own `Serialize` renames keys: the payload is projected column by
/// column. Ignored columns and nullable encrypted values (present or absent)
/// stay out; a relation contributes its key.
#[djogi::djogi_test(sync_models = [SecretMember, RenamedSecretEventBox])]
async fn outbox_payloads_use_canonical_column_names(mut ctx: djogi::DjogiContext) {
    let member = create_member(&mut ctx, "renamed-member").await;
    let renamed = |label: &str, recovery: Option<&str>| RenamedSecretEventBox {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        display_label: label.to_string(),
        operator_note: "operator-only-note".to_string(),
        member: Some(ForeignKey::new(member.id)),
        api_token: "renamed-plaintext-token".to_string(),
        recovery: recovery.map(str::to_string),
    };
    let row = RenamedSecretEventBox::create(&mut ctx, renamed("renamed", Some("renamed-recovery")))
        .await
        .expect("create");
    // The model's own serialization renames its keys.
    let own = serde_json::to_value(&row).expect("serialize");
    assert!(own.get("displayLabel").is_some(), "{own}");
    RenamedSecretEventBox::bulk_create(&mut ctx, vec![renamed("renamed-bulk", None)])
        .await
        .expect("bulk_create");
    row.delete(&mut ctx).await.expect("delete");

    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "renamed_secret_event_box_outbox")
        .await
        .expect("read outbox rows");
    let actions: Vec<&str> = outbox.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["create", "create", "delete"]);
    let member_key = serde_json::to_value(member.id).expect("serialize key");
    for entry in &outbox {
        assert_eq!(
            payload_keys(entry),
            ["created_at", "display_label", "id", "member", "updated_at"],
            "`{}` publishes canonical column names only",
            entry.action
        );
        assert_eq!(entry.payload["member"], member_key, "relation key");
        assert_payload_id_is_row_id(entry);
    }
    assert_payloads_omit(
        &outbox,
        &[
            "renamed-plaintext-token",
            "renamed-recovery",
            "operator-only-note",
        ],
    );
}

/// Run every outbox-emitting action against one hostile-serializer model and
/// check each payload is the canonical projection: exactly its plain
/// columns, the relation key and the right label — never the token, which
/// the model's `Serialize` impl would alias, nest, key, fail with or panic
/// on.
macro_rules! assert_hostile_events_publish_the_projection {
    ($ctx:expr, $model:ident, $outbox:literal) => {{
        let ctx: &mut djogi::DjogiContext = $ctx;
        const TOKEN: &str = "hostile-canary-token";
        let member = create_member(ctx, "hostile-member").await;
        let mut row = $model::create(
            ctx,
            $model {
                id: sentinel_id(),
                created_at: DateTime::UNIX_EPOCH,
                updated_at: DateTime::UNIX_EPOCH,
                label: "hostile".to_string(),
                member: Some(ForeignKey::new(member.id)),
                token: TOKEN.to_string(),
            },
        )
        .await
        .expect("create");
        row.label = "hostile-saved".to_string();
        row.save(ctx).await.expect("save");
        let pair = row
            .update_returning_pair(ctx)
            .await
            .expect("update_returning_pair");
        assert_eq!(pair.new.token, TOKEN);
        let pairs = $model::objects()
            .update(|f| f.label().set("hostile-bulk".to_string()))
            .execute_returning_pairs(ctx)
            .await
            .expect("execute_returning_pairs");
        let [bulk] = <[_; 1]>::try_from(pairs).expect("one updated row");
        bulk.new.delete(ctx).await.expect("delete");

        let outbox = djogi::testing::outbox_rows_for_test(ctx, $outbox)
            .await
            .expect("read outbox rows");
        let actions: Vec<&str> = outbox.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(actions, ["create", "save", "save", "save", "delete"]);
        let labels: Vec<&str> = outbox
            .iter()
            .map(|r| r.payload["label"].as_str().expect("label"))
            .collect();
        assert_eq!(
            labels,
            [
                "hostile",
                "hostile-saved",
                "hostile-saved",
                "hostile-bulk",
                "hostile-bulk"
            ]
        );
        let member_key = serde_json::to_value(member.id).expect("serialize key");
        for entry in &outbox {
            assert_eq!(
                payload_keys(entry),
                ["created_at", "id", "label", "member", "updated_at"],
                "`{}` publishes the canonical projection",
                entry.action
            );
            assert_eq!(entry.payload["member"], member_key, "relation key");
            assert_payload_id_is_row_id(entry);
        }
        assert_payloads_omit(&outbox, &[TOKEN]);
    }};
}

/// The hostile serializers do what they claim when they run; the outbox
/// never runs them.
#[djogi::djogi_test(sync_models = [
    SecretMember,
    AliasingSecretEvents,
    ScalarSecretEvents,
    FailingSecretEvents,
    PanickingSecretEvents,
])]
async fn outbox_payloads_ignore_hostile_model_serializers(mut ctx: djogi::DjogiContext) {
    const PROBE: &str = "hostile-probe-token";
    let probe_aliasing = AliasingSecretEvents {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: "probe".to_string(),
        member: None,
        token: PROBE.to_string(),
    };
    let aliased = serde_json::to_value(&probe_aliasing).expect("aliasing serializer");
    assert_eq!(aliased["label"], PROBE, "aliases the token into `label`");
    assert!(aliased.get(PROBE).is_some(), "writes the token as a key");
    let scalar = serde_json::to_value(ScalarSecretEvents {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: "probe".to_string(),
        member: None,
        token: PROBE.to_string(),
    })
    .expect("scalar serializer");
    assert_eq!(scalar, PROBE, "serializes as the bare token");
    let failing = FailingSecretEvents {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: "probe".to_string(),
        member: None,
        token: PROBE.to_string(),
    };
    assert!(serde_json::to_value(&failing).is_err(), "fails");
    let panicking = PanickingSecretEvents {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: "probe".to_string(),
        member: None,
        token: PROBE.to_string(),
    };
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        serde_json::to_value(&panicking)
    }));
    assert!(ran.is_err(), "panics");

    assert_hostile_events_publish_the_projection!(
        &mut ctx,
        AliasingSecretEvents,
        "aliasing_secret_events_outbox"
    );
    assert_hostile_events_publish_the_projection!(
        &mut ctx,
        ScalarSecretEvents,
        "scalar_secret_events_outbox"
    );
    assert_hostile_events_publish_the_projection!(
        &mut ctx,
        FailingSecretEvents,
        "failing_secret_events_outbox"
    );
    assert_hostile_events_publish_the_projection!(
        &mut ctx,
        PanickingSecretEvents,
        "panicking_secret_events_outbox"
    );
}

/// An `events` + `hooks` model with an encrypted field whose `after_create`
/// refuses the label [`REFUSED_LABEL`]: that create fails after the row, its
/// ciphertext and its outbox row were written.
#[model(table = "refused_secret_events", pk = HeerId, no_default, events, hooks)]
#[derive(Clone)]
pub struct RefusedSecretEvent {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "token of a write its hook refuses",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

const REFUSED_LABEL: &str = "refused";

impl djogi::hooks::ModelHooks for RefusedSecretEvent {
    async fn after_create(&self, _ctx: &mut djogi::DjogiContext) -> Result<(), DjogiError> {
        if self.label == REFUSED_LABEL {
            return Err(DjogiError::Validation("after_create refused".into()));
        }
        Ok(())
    }
}

fn refused_secret_event(label: &str, token: &str) -> RefusedSecretEvent {
    RefusedSecretEvent {
        id: sentinel_id(),
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        label: label.to_string(),
        token: token.to_string(),
    }
}

/// A failed write of an encrypted `events` model leaves neither its
/// ciphertext nor its event behind — on a pool-backed context, whose write
/// runs on its own transaction, and inside a transaction whose caller
/// catches the error and commits, where the write rolls back to its own
/// savepoint while the surrounding writes commit with their events.
#[djogi::djogi_test(sync_models = [RefusedSecretEvent])]
async fn failed_encrypted_event_writes_roll_back(mut ctx: djogi::DjogiContext) {
    let err = RefusedSecretEvent::create(&mut ctx, refused_secret_event(REFUSED_LABEL, "tok-pool"))
        .await
        .expect_err("after_create refuses the pool-backed write");
    assert!(matches!(err, DjogiError::Validation(_)), "{err}");
    assert_eq!(
        RefusedSecretEvent::objects()
            .count(&mut ctx)
            .await
            .expect("count"),
        0,
        "the refused row and its ciphertext were rolled back"
    );
    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "refused_secret_events_outbox")
        .await
        .expect("outbox rows");
    assert!(outbox.is_empty(), "the refused write left no event");

    let (kept_first, kept_last) = djogi::transaction::atomic(&mut ctx, |tx| {
        Box::pin(async move {
            let first =
                RefusedSecretEvent::create(tx, refused_secret_event("kept-first", "tok-first"))
                    .await?;
            let refused =
                RefusedSecretEvent::create(tx, refused_secret_event(REFUSED_LABEL, "tok-refused"))
                    .await;
            assert!(refused.is_err(), "the refused write surfaces its error");
            let last =
                RefusedSecretEvent::create(tx, refused_secret_event("kept-last", "tok-last"))
                    .await?;
            Ok::<_, DjogiError>((first.id, last.id))
        })
    })
    .await
    .expect("the caller commits the writes that succeeded");

    let mut labels: Vec<String> = RefusedSecretEvent::objects()
        .fetch_all(&mut ctx)
        .await
        .expect("rows")
        .into_iter()
        .map(|row| row.label)
        .collect();
    labels.sort();
    assert_eq!(labels, ["kept-first", "kept-last"]);
    assert_stored::<RefusedSecretEvent>(&mut ctx, &kept_first, "token", Some("tok-first")).await;
    assert_stored::<RefusedSecretEvent>(&mut ctx, &kept_last, "token", Some("tok-last")).await;

    let outbox = djogi::testing::outbox_rows_for_test(&mut ctx, "refused_secret_events_outbox")
        .await
        .expect("outbox rows");
    let events: Vec<(&str, &str)> = outbox
        .iter()
        .map(|entry| {
            (
                entry.action.as_str(),
                entry.payload["label"].as_str().unwrap_or("<missing>"),
            )
        })
        .collect();
    assert_eq!(
        events,
        [("create", "kept-first"), ("create", "kept-last")],
        "only the committed writes published events"
    );
    assert_payloads_omit(
        &outbox,
        &["tok-pool", "tok-first", "tok-refused", "tok-last"],
    );
}

/// The restricted handle of a nullable encrypted field filters on presence:
/// `is_null` / `is_not_null` through the root and SQL-only handles and the
/// filter builder's `NullLookup` setter match exactly the rows whose value
/// is absent or present, and a plain column of the same model keeps its
/// ordinary update surface without disturbing the encrypted columns.
#[djogi::djogi_test(sync_models = [SecretRequest])]
async fn encrypted_null_tests_and_plain_updates(mut ctx: djogi::DjogiContext) {
    let with_note = SecretRequest::create(&mut ctx, secret_request("k-1", "tok-1", Some("n-1")))
        .await
        .expect("create with note");
    let without_note = SecretRequest::create(&mut ctx, secret_request("k-2", "tok-2", None))
        .await
        .expect("create without note");

    let absent = SecretRequest::objects()
        .filter(|f| f.note().is_null())
        .fetch_all(&mut ctx)
        .await
        .expect("is_null filter");
    assert_eq!(
        absent.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![without_note.id]
    );

    let present = SecretRequest::objects()
        .filter(|f| f.note().is_not_null() & f.request_key().eq("k-1"))
        .fetch_all(&mut ctx)
        .await
        .expect("is_not_null filter");
    assert_eq!(present.len(), 1);
    assert_eq!(present[0].note.as_deref(), Some("n-1"));

    let excluded = SecretRequest::objects()
        .exclude(|f| f.note().is_not_null())
        .count(&mut ctx)
        .await
        .expect("exclude count");
    assert_eq!(excluded, 1);

    let via_sql_handle = SecretRequest::objects()
        .filter(|_| SecretRequestSqlFields::new().note().is_null())
        .count(&mut ctx)
        .await
        .expect("SQL-only handle count");
    assert_eq!(via_sql_handle, 1);

    let via_filter_builder = SecretRequest::objects()
        .filter_struct(SecretRequestFilter::new().note(NullLookup::IsNotNull))
        .fetch_all(&mut ctx)
        .await
        .expect("filter builder");
    assert_eq!(
        via_filter_builder.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![with_note.id]
    );

    // The filter builder's generated null checks, which every nullable
    // field gets, are null tests too.
    let builder_absent = SecretRequest::objects()
        .filter_struct(SecretRequestFilter::new().note_is_null())
        .fetch_all(&mut ctx)
        .await
        .expect("generated is-null check");
    assert_eq!(
        builder_absent.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![without_note.id]
    );
    let builder_present = SecretRequest::objects()
        .filter_struct(SecretRequestFilter::new().note_is_not_null())
        .count(&mut ctx)
        .await
        .expect("generated is-not-null check");
    assert_eq!(builder_present, 1);

    let updated = SecretRequest::objects()
        .filter(|f| f.note().is_null())
        .update(|f| f.request_key().set("k-2-renamed".to_string()))
        .execute(&mut ctx)
        .await
        .expect("plain-column update on an encrypted model");
    assert_eq!(updated, 1);

    let reloaded = SecretRequest::get(&mut ctx, without_note.id)
        .await
        .expect("reload");
    assert_eq!(reloaded.request_key, "k-2-renamed");
    assert_eq!(reloaded.token, "tok-2");
    assert_eq!(reloaded.note, None);
    assert_stored::<SecretRequest>(&mut ctx, &without_note.id, "token", Some("tok-2")).await;
}

/// A plain model with a `Vec<u8>` column named like `SecretBox`'s encrypted
/// one: the same column name and SQL type (`BYTEA`), so a condition built
/// from its field would be valid SQL against `secret_box_371`.
#[model(table = "raw_token_probes", pk = HeerId, no_default)]
#[derive(Debug, Clone)]
pub struct RawTokenProbe {
    pub token: Vec<u8>,
}

fn assert_refused<T: std::fmt::Debug>(result: Result<T, DjogiError>, column: &str) {
    match result {
        Err(DjogiError::ProtectedOperand(err)) => {
            let text = err.to_string();
            assert!(text.contains(&format!("`{column}`")), "{text}");
        }
        other => panic!("expected a protected-operand refusal for `{column}`, got {other:?}"),
    }
}

/// Query values built outside the restricted handles — erased filter
/// clauses, hidden handle constructors, another model's fields — are
/// refused before any SQL runs, including on a `none()` queryset that would
/// otherwise return early, and an update leaves the stored value untouched.
#[djogi::djogi_test(sync_models = [SecretBox])]
async fn forged_operands_on_encrypted_columns_are_refused_before_sql(mut ctx: djogi::DjogiContext) {
    use djogi::query::field::__macro_support::__make_field_ref;

    let stored = SecretBox::create(&mut ctx, secret_box("tok-forged", None))
        .await
        .expect("create");

    let erased = djogi::FilterClause::from_lookup("token", Lookup::Eq(vec![1u8, 2, 3]));
    assert_refused(
        SecretBox::objects()
            .filter_struct(erased.clone().into_condition())
            .fetch_all(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        SecretBox::objects()
            .none()
            .filter_struct(erased.into_condition())
            .fetch_all(&mut ctx)
            .await,
        "token",
    );

    let foreign = RawTokenProbeFields
        .token()
        .explicit_pg_predicate()
        .eq(b"plain".to_vec());
    assert_refused(
        SecretBox::objects()
            .filter(|_| foreign)
            .count(&mut ctx)
            .await,
        "token",
    );

    let forged_order = __make_field_ref::<SecretBox, String>(None, "token");
    assert_refused(
        SecretBox::objects()
            .order_by(|_| forged_order.asc())
            .fetch_all(&mut ctx)
            .await,
        "token",
    );

    let forged_target = __make_field_ref::<SecretBox, Vec<u8>>(None, "token");
    assert_refused(
        SecretBox::objects()
            .update(|_| forged_target.set(b"raw bytes".to_vec()))
            .execute(&mut ctx)
            .await,
        "token",
    );
    assert_refused(
        SecretBox::objects()
            .none()
            .update(|_| forged_target.set(b"raw bytes".to_vec()))
            .execute(&mut ctx)
            .await,
        "token",
    );

    // Nothing reached the table: the stored value still authenticates and
    // decodes to the plaintext written.
    assert_stored::<SecretBox>(&mut ctx, &stored.id, "token", Some("tok-forged")).await;
    let reloaded = SecretBox::get(&mut ctx, stored.id).await.expect("reload");
    assert_eq!(reloaded.token, "tok-forged");
}

/// A string operand PostgreSQL would resolve to an encrypted column without
/// it matching the declared name — inside an expression, cast, commented,
/// Unicode-escaped with a `UESCAPE` clause or an escape PostgreSQL refuses
/// — is not a column name and is refused, as is a name no table in the
/// query declares, qualified or not, while a padded, quoted,
/// Unicode-escaped or qualified spelling of the encrypted column is refused
/// as that column. Each is refused before any SQL, a `none()` queryset
/// included, and the refusal never repeats the rejected text.
#[djogi::djogi_test(sync_models = [SecretBox])]
async fn string_operands_that_are_not_declared_columns_are_refused(mut ctx: djogi::DjogiContext) {
    use djogi::query::{Direction, NullsOrder, OrderExpr, ProtectedOperandError};

    #[track_caller]
    fn invalid<T: std::fmt::Debug>(result: Result<T, DjogiError>, rejected: &str) {
        match result {
            Err(DjogiError::ProtectedOperand(ProtectedOperandError::InvalidReference {
                ..
            })) => {}
            other => {
                panic!("expected an invalid-reference refusal for {rejected:?}, got {other:?}")
            }
        }
    }
    #[track_caller]
    fn encrypted<T: std::fmt::Debug>(result: Result<T, DjogiError>, spelling: &str) {
        match result {
            Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                column: "token",
                ..
            })) => {}
            other => panic!("expected {spelling:?} refused as `token`, got {other:?}"),
        }
    }
    #[track_caller]
    fn unknown<T: std::fmt::Debug>(result: Result<T, DjogiError>) {
        match result {
            Err(DjogiError::ProtectedOperand(
                ProtectedOperandError::UnknownColumn { .. }
                | ProtectedOperandError::UnresolvedColumn { .. },
            )) => {}
            other => panic!("expected an unknown-column refusal, got {other:?}"),
        }
    }

    SecretBox::create(&mut ctx, secret_box("tok-spelled", None))
        .await
        .expect("create");
    for spelling in [
        "lower(token)",
        "token::text",
        "(token)",
        "token -- trailing comment",
        "U&\"t!006Fken\" UESCAPE '!'",
        "U&\"t\\zzzzken\"",
        "U&\"\\D800token\"",
    ] {
        for qs in [SecretBox::objects(), SecretBox::objects().none()] {
            invalid(
                qs.clone()
                    .group_by_sets(|_| [spelling])
                    .annotate(|f| f.id().count())
                    .fetch_all(&mut ctx)
                    .await,
                spelling,
            );
            invalid(
                qs.grouping_sets(|_| vec![vec![spelling]])
                    .annotate(|f| f.id().count())
                    .fetch_all(&mut ctx)
                    .await,
                spelling,
            );
        }
        // The hidden ordering constructor refuses such a spelling outright.
        let constructed = std::panic::catch_unwind(|| {
            OrderExpr::__from_macro_column(spelling, Direction::Asc, NullsOrder::Default)
        });
        assert!(constructed.is_err(), "{spelling:?} built an ordering");
    }
    // Spelled as PostgreSQL reads a column name — padded, quoted,
    // Unicode-escaped, or qualified by the table or its schema — the
    // reference names `token` itself.
    for spelling in [
        "token ",
        "\ttoken\n",
        "\"token\"",
        "U&\"token\"",
        "u&\"t\\006Fken\"",
        "secret_box_371.U&\"tok\\+000065n\"",
        "secret_box_371.\"token\"",
        "public.secret_box_371.token",
        "secret_box_371 . token",
    ] {
        for qs in [SecretBox::objects(), SecretBox::objects().none()] {
            encrypted(
                qs.clone()
                    .group_by_sets(|_| [spelling])
                    .annotate(|f| f.id().count())
                    .fetch_all(&mut ctx)
                    .await,
                spelling,
            );
            encrypted(
                qs.grouping_sets(|_| vec![vec![spelling]])
                    .annotate(|f| f.id().count())
                    .fetch_all(&mut ctx)
                    .await,
                spelling,
            );
        }
        // The hidden ordering constructor still accepts only an unquoted
        // identifier.
        let constructed = std::panic::catch_unwind(|| {
            OrderExpr::__from_macro_column(spelling, Direction::Asc, NullsOrder::Default)
        });
        assert!(constructed.is_err(), "{spelling:?} built an ordering");
    }
    for name in [
        "no_such_column",
        "secret_box_371.no_such_column",
        "elsewhere.token",
        "\"TOKEN\"",
        "U&\"\\0054OKEN\"",
    ] {
        for qs in [SecretBox::objects(), SecretBox::objects().none()] {
            unknown(
                qs.group_by_sets(|_| [name])
                    .annotate(|f| f.id().count())
                    .fetch_all(&mut ctx)
                    .await,
            );
        }
    }
    let order =
        OrderExpr::__from_macro_column("no_such_column", Direction::Asc, NullsOrder::Default);
    for qs in [SecretBox::objects(), SecretBox::objects().none()] {
        unknown(qs.order_by(|_| order.clone()).fetch_all(&mut ctx).await);
    }
    // A declared plain column still groups.
    let grouped = SecretBox::objects()
        .group_by_sets(|_| ["id"])
        .annotate(|f| f.id().count())
        .fetch_all(&mut ctx)
        .await
        .expect("group by a declared column");
    assert_eq!(grouped.len(), 1);
}

/// A proxy of `SecretBox` that maps none of its encrypted fields: only the
/// framework columns. Its table still holds `token`.
#[model(table = "secret_box_371", pk = HeerId, no_default, proxy_for = SecretBox)]
#[derive(Clone, Debug)]
pub struct SecretBoxStamp {}

/// The statement's `ORDER BY` reaches the select list before the input
/// columns, as PostgreSQL resolves a bare name: an annotation aliased
/// `token` on a proxy that maps no `token` orders by the annotation, though
/// the table beneath holds an encrypted column of that name — which the
/// filter, an input-only clause, still may not compare.
#[djogi::djogi_test(sync_models = [SecretBox])]
async fn an_annotation_alias_shadows_an_encrypted_input_column_in_order_by(
    mut ctx: djogi::DjogiContext,
) {
    use djogi::query::{Direction, NullsOrder, OrderExpr, ProtectedOperandError};
    for label in ["one", "two", "three"] {
        SecretBox::create(&mut ctx, secret_box(&format!("tok-{label}"), None))
            .await
            .expect("create");
    }
    let token = |direction| OrderExpr::__from_macro_column("token", direction, NullsOrder::Default);
    let ranks: Vec<i64> = SecretBoxStamp::objects()
        .order_by(move |_| token(Direction::Desc))
        .annotate(|f| {
            djogi::expr::Rank::new()
                .order_by(f.id().asc())
                .alias("token")
        })
        .fetch_all(&mut ctx)
        .await
        .expect("ORDER BY token names the annotation")
        .into_iter()
        .map(|(_, rank)| rank)
        .collect();
    assert_eq!(ranks, vec![3, 2, 1], "ordered by the rank, descending");
    // A filter is resolved against the input columns: `token` is the
    // encrypted column there.
    let refused = SecretBoxStamp::objects()
        .filter(|_| {
            djogi::query::field::__macro_support::__make_field_ref::<SecretBoxStamp, String>(
                None, "token",
            )
            .eq("x".to_string())
        })
        .annotate(|f| {
            djogi::expr::Rank::new()
                .order_by(f.id().asc())
                .alias("token")
        })
        .fetch_all(&mut ctx)
        .await;
    assert!(
        matches!(
            refused,
            Err(DjogiError::ProtectedOperand(
                ProtectedOperandError::EncryptedColumn {
                    column: "token",
                    ..
                }
            ))
        ),
        "{refused:?}"
    );
}

/// PostgreSQL's system columns are plain columns of every physical table,
/// encrypted columns beside them notwithstanding: a table holding one still
/// groups by `tableoid` or `ctid`, however spelt.
#[djogi::djogi_test(sync_models = [SecretBox])]
async fn system_columns_group_a_table_with_encrypted_columns(mut ctx: djogi::DjogiContext) {
    for label in ["one", "two"] {
        SecretBox::create(&mut ctx, secret_box(&format!("tok-{label}"), None))
            .await
            .expect("create");
    }
    for spelling in ["tableoid", "secret_box_371.tableoid", "U&\"t\\0061bleoid\""] {
        let grouped = SecretBox::objects()
            .group_by_sets(move |_| [spelling])
            .annotate(|f| f.id().count())
            .fetch_all(&mut ctx)
            .await
            .unwrap_or_else(|e| panic!("{spelling}: {e:?}"));
        let counts: Vec<i64> = grouped.into_iter().map(|(_, count)| count).collect();
        assert_eq!(counts, vec![2], "{spelling}: one table, one group");
    }
    let per_row = SecretBox::objects()
        .group_by_sets(|_| ["ctid"])
        .annotate(|f| f.id().count())
        .fetch_all(&mut ctx)
        .await
        .expect("group by ctid");
    assert_eq!(per_row.len(), 2, "each row its own group");
}

/// A database error formats its SQLSTATE and the SQLSTATE's class, never
/// the server's message or `DETAIL`, which quote row values; the detail
/// stays available through the explicit accessor.
#[djogi::djogi_test(sync_models = [SecretRequest])]
async fn database_errors_do_not_format_row_values(mut ctx: djogi::DjogiContext) {
    const KEY: &str = "duplicate-key-canary";
    SecretRequest::create(&mut ctx, secret_request(KEY, "tok-a", None))
        .await
        .expect("first create");
    let err = SecretRequest::create(&mut ctx, secret_request(KEY, "tok-b", None))
        .await
        .expect_err("a duplicate unique key must fail");
    let text = format!("{err} {err:?} {err:#?}");
    // A failure names the leak, never the text that carried it; the
    // SQLSTATE check below prints the text only once the key is absent.
    assert!(!text.contains(KEY), "the error formats the row's key value");
    assert!(
        !text.contains("duplicate key value"),
        "the error formats the server's message"
    );
    assert!(text.contains("23505"), "{text}");
    match &err {
        DjogiError::Db(db) => {
            assert_eq!(db.code().map(|c| c.code()), Some("23505"));
            assert!(
                db.detail().is_some_and(|detail| detail.contains(KEY)),
                "the detail stays readable on request"
            );
            assert!(std::error::Error::source(db).is_none());
        }
        other => panic!("expected DjogiError::Db, got {other:?}"),
    }
}

/// Quarantined outbox rows of a model that stores encrypted fields may
/// carry decrypted values written by an earlier release, so they can only
/// be rebuilt from the source rows or purged — never released.
#[cfg(feature = "outbox")]
#[djogi::djogi_test(sync_models = [SecretEventBox])]
async fn encrypted_models_never_release_quarantined_outbox_rows(mut ctx: djogi::DjogiContext) {
    let refused =
        djogi::outbox::worker::release_quarantined_insecurely::<SecretEventBox>(&mut ctx).await;
    assert!(
        matches!(&refused, Err(DjogiError::Validation(msg)) if msg.contains("encrypted at rest")),
        "{refused:?}"
    );
}

/// A proxy of `SecretEventBox` that maps only its plain column. It shares
/// the owner's table — and with it the owner's outbox.
#[cfg(feature = "outbox")]
#[model(
    table = "secret_event_box",
    pk = HeerId,
    no_default,
    proxy_for = SecretEventBox
)]
#[derive(Clone)]
pub struct SecretEventLabel {
    pub label: String,
}

/// Records every row a relay hands it.
#[cfg(feature = "outbox")]
#[derive(Default)]
struct RecordingPublisher {
    published: std::sync::Mutex<Vec<String>>,
}

#[cfg(feature = "outbox")]
#[async_trait::async_trait]
impl djogi::outbox::Publisher for RecordingPublisher {
    async fn publish(
        &self,
        row: &djogi::outbox::worker::OutboxRow,
    ) -> Result<(), djogi::outbox::PublishError> {
        self.published
            .lock()
            .expect("publisher log")
            .push(row.payload.to_string());
        Ok(())
    }
}

/// The outbox of an encrypted owner is released through nothing but the
/// owner itself — which refuses. A proxy that maps only the owner's plain
/// columns cannot restamp the owner's legacy rows, whose payloads can carry
/// the values the owner encrypts, as verified.
#[cfg(feature = "outbox")]
#[djogi::djogi_test(sync_models = [SecretEventBox])]
async fn a_plain_proxy_cannot_release_its_encrypted_owners_quarantined_rows(
    mut ctx: djogi::DjogiContext,
) {
    use djogi::outbox::Publisher as _;
    use djogi::outbox::worker;
    const OUTBOX: &str = "secret_event_box_outbox";
    const CANARY: &str = "legacy-decrypted-token-canary";
    let row_id: i64 = 4_242;
    let legacy = djogi::testing::insert_outbox_row_for_test::<SecretEventBox>(
        &mut ctx,
        djogi::testing::OutboxSeedForTest {
            row_id: &row_id,
            action: "save",
            // What an earlier release's whole-row serializer wrote.
            payload: serde_json::json!({ "label": "legacy", "token": CANARY }),
            state: "quarantined",
            payload_version: 0,
            retry_count: 0,
            leased_until: None,
        },
    )
    .await
    .expect("seed a legacy outbox row");

    let refused = worker::release_quarantined_insecurely::<SecretEventLabel>(&mut ctx).await;
    assert!(
        matches!(
            &refused,
            Err(DjogiError::Validation(msg)) if msg.contains("storage owner `SecretEventBox`")
        ),
        "{refused:?}"
    );

    // The row is still quarantined and unverified …
    let rows = djogi::testing::outbox_rows_for_test(&mut ctx, OUTBOX)
        .await
        .expect("outbox rows");
    let row = rows
        .iter()
        .find(|row| row.id == legacy)
        .expect("the legacy row");
    assert_eq!(row.state, "quarantined");
    assert_eq!(row.payload_version, 0);

    // … so a relay publishes nothing.
    let publisher = RecordingPublisher::default();
    let claimed = worker::claim_pending(&mut ctx, OUTBOX, 100, time::Duration::minutes(5))
        .await
        .expect("claim");
    for row in &claimed {
        publisher.publish(row).await.expect("publish");
    }
    assert!(claimed.is_empty());
    let published = publisher.published.lock().expect("publisher log");
    assert!(published.is_empty(), "{} publications", published.len());
}
