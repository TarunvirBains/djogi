> [Back to Guides](./index.md) · [Back to README](../../README.md)

# Transactional Outbox

Phase 4's `#[model(events)]` attribute opts a model into the
transactional outbox pattern. Every `create` / `save` / `delete`
issued through a `DjogiContext` writes a companion outbox row inside
the same transaction — so downstream publishers can read the outbox
table and guarantee "event emitted iff DB change committed".

## Opt in

```rust
use djogi::prelude::*;

#[derive(Model)]
#[model(table = "notifications", events)]
pub struct Notification {
    pub kind: String,
    #[field(outbox = "ignore")]
    pub internal_notes: Option<String>,
}
```

`#[model(events)]` flips `ModelDescriptor::has_outbox` on and makes
the macro emit outbox-writing SQL alongside every mutating CRUD
method.

`#[field(outbox = "ignore")]` strips the annotated column from the
outbox payload — useful for PII, internal scratch fields, or columns
whose values would be noise to downstream consumers.

## Companion table

Each events-model gets a framework-owned `<table>_outbox` companion table from
the descriptor projection. `#[djogi::djogi_test(sync_models = [...])]`,
`djogi::testing::sync_models`, and the migration pipeline synthesize the table
whenever `ModelDescriptor::has_outbox` is true. Do not hand-write this table in
ordinary integration tests.

The projected shape is:

```sql
CREATE TABLE notifications_outbox (
    id            BIGINT PRIMARY KEY DEFAULT heerid_next_desc(),
    row_id        BIGINT NOT NULL,    -- matches the source table PK type
    action        TEXT NOT NULL
                  CHECK (action IN ('create', 'save', 'delete')),
    payload       JSONB NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    state         TEXT NOT NULL DEFAULT 'pending'
                  CHECK (state IN ('pending', 'processing', 'published', 'failed')),
    leased_until  TIMESTAMPTZ,
    retry_count   INTEGER NOT NULL DEFAULT 0,
    failed_reason TEXT
);
CREATE INDEX ON notifications_outbox (state, created_at)
    WHERE state = 'pending';
```

The `row_id` SQL type follows the source model's primary key type. `HeerId`,
`HeerIdRecencyBiased`, and integer-backed keys use `BIGINT`; `RanjId` and
`RanjIdRecencyBiased` use `UUID`; custom primary keys use their declared
primary-key SQL type.

## Semantics

- `Notification::create(ctx, n)` → INSERT the row, INSERT the outbox
  row.
- `Notification::create_with_id(ctx, id, n)` → INSERT with
  `ON CONFLICT (id) DO NOTHING`; the insert publishes one `Create` event,
  a resubmission that hits the conflict publishes none (and returns the
  stored row). `create_or_find` likewise publishes only when it inserts.
- `n.save(ctx)` → UPDATE the row with RETURNING *, then INSERT an
  outbox row whose payload reflects the DB-rehydrated state (so
  trigger-mutated columns surface in the payload).
- `n.delete(ctx)` / `n.delete_returning(ctx)` → DELETE the row with
  RETURNING, then INSERT an outbox row carrying the row the database
  removed — never the caller's possibly stale copy, nor a `before_delete`
  hook's in-memory changes. A delete that matches no row (it was already
  gone) succeeds and publishes nothing.
- `bulk_create` / `bulk_upsert` — and their `_insecurely` variants —
  publish one `Create` / `Save` event per row the statement returned,
  written in batched `INSERT`s (and, with the `notify` feature, one
  notification statement for the whole batch).
- Queryset `update(...).execute(ctx)` / `bulk_update` publish one `Save`
  event per changed row, built from the row the `UPDATE` returned:
  for an events model the update returns every changed row (as
  `execute_returning_pairs` does) instead of only counting them, so the
  count it returns still matches the events it published. Queryset
  `delete(ctx)` / `delete_returning(ctx)` likewise publish one `Delete`
  event per deleted row's snapshot.
- `INSERT ... SELECT` (`insert_into`), `MERGE` (`merge_into`) and
  closure-table materialization compute and write their rows in SQL
  without returning a snapshot to build an event from, so they refuse a
  target that publishes events with `DjogiError::EventWriteUnsupported`
  — before any SQL, also for an empty source. Write those rows through
  the model's own methods (`bulk_create`, `bulk_upsert`, queryset
  `update`).
- Raw writes that bypass `DjogiContext` (e.g. running a statement
  directly against an underlying `tokio_postgres::Client`) skip the
  outbox path entirely. The outbox is tied to `DjogiContext`, not to
  the transaction. `ctx.raw_execute(...)` does NOT bypass — it routes
  through the same context plumbing.

### Every write commits with its events

A write to an events model runs several statements — the mutation, the
outbox insert, the `pg_notify` of the `notify` feature and whatever its
[lifecycle hooks](./hooks.md) issue — and builds each payload in Rust
between them. Djogi runs the whole write in a scope of its own:

- on a **pool-backed** context, a transaction of its own, committed
  before the method returns;
- on a **transaction-backed** context (inside `atomic()`), a savepoint,
  released into the enclosing transaction.

A failure anywhere after the mutation — a payload that fails to build,
an outbox insert the database rejects, a hook that returns `Err`, a
panic — rolls the scope back: the method returns the error, and neither
the row change, its outbox row nor its notification survive. Inside a
transaction the rollback stops at the write's savepoint, so a caller
that catches the error can still commit its other writes, each with
exactly its own events. Rollback of the enclosing `atomic()` scope removes
everything it contains.

A failed `save` leaves the caller's value untouched — its fields and the
dirty flags of its `Tracked` fields — so a retry sends the same changes;
the value is rehydrated from the database only once the whole write
commits. On-commit callbacks a hook registers follow the write: on a
pool-backed context they run when the write's own transaction commits;
inside a transaction they wait for the enclosing commit, and a write that
rolls back discards them.

## Consumer pattern

Publishers poll the outbox with `WHERE state = 'pending'`, ship
the rows to their destination (Kafka, SQS, webhook, etc.), and
`UPDATE ... SET state = 'published'` when done. Row locking via
`.skip_locked()` (see the [transactions guide](./transactions.md))
lets multiple publisher workers safely compete for the same table.

```rust
let batch: Vec<NotificationOutbox> = NotificationOutbox::objects()
    .filter(|f| f.state().eq("pending".to_string()))
    .order_by(|f| f.created_at().asc())
    .limit(100)
    .skip_locked()
    .fetch_all(ctx).await?;

for row in &batch {
    ship_to_kafka(&row.payload).await?;
}

NotificationOutbox::bulk_update(
    ctx,
    batch.iter().map(|r| r.id).collect(),
    |f| f.state().set("published".to_string()),
).await?;
```

### Built-in publisher

`djogi::outbox::publishers::NotifyPublisher` (feature `outbox`) is the only
publisher that ships. It delivers rows with Postgres `NOTIFY` and is what the
reference `djogi-outbox-relay` binary uses. To deliver rows elsewhere (Kafka,
Redis, NATS, a webhook, …), implement the `djogi::outbox::Publisher` trait in
your application.

## Payload policy

Both outbox emitters — the per-row writes and the batched `Save` rows of
`execute_returning_pairs` — build each payload through the model's
`djogi::outbox::EventPayload` impl, which `#[model(events)]` generates, so
every action shares one shape.

For a model with no field encrypted at rest, the payload is the row
serialized to JSON minus any `#[field(outbox = "ignore")]` columns.
`serde::Serialize` must be derived on the model, and serde attributes such as
`rename_all` shape the keys. The emitter tolerates non-object serde shapes
(tuple structs, enums) and leaves them unfiltered — only
`serde_json::Value::Object` payloads have the exclude filter applied.

### Encrypted-at-rest fields are never published

Fields that use an at-rest codec
(`#[field(protected(codec = "aes256_gcm_v1"))]`, see
[Encrypted at Rest](./encrypted-at-rest.md)) are never in the payload — on
`create`, `save`, `delete`, the bulk methods, and the `*_returning` variants
— without an `outbox = "ignore"` annotation. The primary table stores those
values as ciphertext; copying the decrypted value into the outbox would put
the secret back at rest in plaintext and hand it to every downstream
publisher. Consumers that need the value read the row through the typed API.

A model with an encrypted field never has its whole row serialized for the
outbox. Its payload is a JSON object built column by column from the
columns `#[model]` enumerated: every column that is neither encrypted nor
`outbox = "ignore"` — `id`, `created_at` and `updated_at` included — is
serialized on its own, through the field type's `Serialize` impl, under its
column name. A relation field contributes its key. The model's own
`Serialize` impl plays no part: serde renames do not change the payload
keys, and a hand-written impl that writes the decrypted value under another
key, nests it, emits it as a key, fails with it or panics is never called.
The model does not need to implement `Serialize` at all. A column whose type
has no `Serialize` impl is a compile error at its declaration — mark it
`outbox = "ignore"` or give the type an impl.
