> [Back to Guides](./index.md) · [Back to README](../../README.md)

# Transactional Outbox

The `#[model(events)]` attribute opts a model into the transactional
outbox pattern. Every write of the model through its methods and
querysets — `create`, `save`, `delete`, the bulk methods, queryset
updates and deletes — writes one companion outbox row per changed row in
the same transaction, so downstream publishers can read the outbox table
and guarantee "event emitted iff DB change committed". The set-based
writes that cannot return a row to build an event from refuse a model
that publishes events (see [Semantics](#semantics)).

## Opt in

```rust
use djogi::prelude::*;

#[model(table = "notifications", events)]
#[derive(Debug, Clone, Serialize)] // the event payload is the serialised row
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

### Proxies follow their table's owner

The outbox belongs to the table, so its event policy belongs to the
table's storage owner: the root model of a `proxy_for` chain. A
[proxy](./proxy.md) cannot declare `events`, nor `outbox = "ignore"` on a
field — both are compile errors, since the owner's declarations decide
what every event of the table carries. A proxy maps its own subset of the
columns and so cannot build the owner's event; when the owner publishes
events, every write through the proxy — `create`, `save`, `delete`, the
bulk methods and their `_insecurely` variants, queryset `update` /
`delete` — fails with `DjogiError::ProxyEventWrite` before any SQL, hook
or tenant statement, also for empty input, and `INSERT ... SELECT` /
`MERGE` into the proxy fail with `DjogiError::EventWriteUnsupported` naming
the owner. Reading through the proxy is unaffected. Write the rows through
the owner. A proxy of an owner without events writes as before.

## Companion table

Each events-model gets a framework-owned `<table>_outbox` companion table from
the descriptor projection. `#[djogi::djogi_test(sync_models = [...])]`,
`djogi::testing::sync_models`, and the migration pipeline synthesize the table
whenever `ModelDescriptor::has_outbox` is true. Do not hand-write this table in
ordinary integration tests.

The projected shape is:

```sql
CREATE TABLE notifications_outbox (
    id              BIGINT PRIMARY KEY DEFAULT heerid_next(),
    row_id          BIGINT NOT NULL,    -- matches the source table PK type
    action          TEXT NOT NULL
                    CHECK (action IN ('create', 'save', 'delete')),
    payload         JSONB NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    state           TEXT NOT NULL DEFAULT 'pending'
                    CHECK (state IN ('pending', 'processing', 'published', 'failed',
                                     'quarantined')),
    leased_until    TIMESTAMPTZ,
    retry_count     INTEGER NOT NULL DEFAULT 0,
    failed_reason   TEXT,
    payload_version SMALLINT NOT NULL DEFAULT 0
);
CREATE INDEX ON notifications_outbox (state, created_at)
    WHERE state = 'pending';
```

`payload_version` records which payload format wrote the row; see
[Payload versions](#payload-versions).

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
- Raw SQL never publishes events: a statement run through `raw_execute`
  or another escape hatch, or directly on an underlying
  `tokio_postgres::Client`, changes rows without writing an outbox row.
  Inside `atomic()` such a statement commits or rolls back with the
  transaction, but publishes nothing.
- Backfill statements in a migration rewrite rows with a SQL `UPDATE`
  and publish no events either.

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

A hook that runs a statement which fails, and handles the error, leaves
the write's transaction aborted — PostgreSQL ends a transaction at its
first failed statement. The write then fails with SQLSTATE `25P02` and
commits nothing; inside an enclosing transaction the write's savepoint
cannot be released, so that transaction fails as well. A hook that must
carry on after a statement that may fail runs it inside a nested
`atomic()` (see [transactions](./transactions.md#a-failed-statement-aborts-the-transaction)).

A failed `save` does not rehydrate the caller's value: it is replaced by
the stored row only once the whole write commits, and the dirty flags of
its `Tracked` fields are cleared only then, so a retry sends the same
changes again. The one exception is a `before_save` hook, which receives
the caller's value itself: a change it makes stays on the value even when
the write then fails, so a hook that is not idempotent (one that increments
a counter, say) runs again on the retry. On-commit callbacks a hook
registers follow the write: on a pool-backed context they run when the
write's own transaction commits; inside a transaction they wait for the
enclosing commit, and a write that rolls back discards them.

## Consumer pattern

With the `outbox` feature, `djogi::outbox::worker` provides the consumer
side, and the reference `djogi-outbox-relay` binary
(`cargo build -p djogi --features outbox --bin djogi-outbox-relay`) runs
it in a loop for a list of outbox tables. Besides `DATABASE_URL` and
`OUTBOX_TABLES` it needs `DJOGI_DATABASE_WAIT_TIMEOUT_MS` and
`DJOGI_DATABASE_CONNECTION_HEADROOM`, which have no default, and it reads
`DJOGI_DATABASE_MAX_CONNECTIONS` (default 5, at least 2: a batch holds one
connection while the publisher uses another) and `DJOGI_DATABASE_ON_OVERSIZE`.
It does not read `Djogi.toml`. See the [Connection Pool guide](./pool.md).

```rust
use djogi::outbox::worker;
use djogi::outbox::Publisher as _;

djogi::transaction::atomic(&mut ctx, |tx| Box::pin(async move {
    // Leases up to 100 pending rows (FOR UPDATE SKIP LOCKED, so several
    // relays can share a table).
    for row in worker::claim_pending(tx, "notifications_outbox", 100, lease).await? {
        match publisher.publish(&row).await {
            Ok(()) => worker::mark_published(tx, "notifications_outbox", row.id).await?,
            // Retries a transient failure, fails a permanent one.
            Err(failure) => worker::mark_failed(tx, "notifications_outbox", row.id, &failure).await?,
        }
    }
    Ok::<_, DjogiError>(())
})).await?;

// Return rows whose relay crashed mid-lease, outside the claim scope.
worker::recover_stale(&mut ctx, "notifications_outbox", stale_threshold).await?;
```

A `Publisher` delivers one `OutboxRow` to a downstream transport; the
built-in `NotifyPublisher` sends the payload with `pg_notify` on a channel
of your choosing. A publisher reports failure with a `PublishError`:
`Transient { reason }` (retried) or `Permanent { reason }` (failed
terminally), whose `reason` is a `&'static str`, or `Provider(error)`
(retried) wrapping a provider's own error. `mark_failed` records only the
class and static reason in `failed_reason`, and a `Provider` error formats
as `provider error` — a provider's text, which can quote the payload it
was handed, never reaches the table or a log line through them.

Outbox tables are framework-owned, not models: read and change them
through these primitives rather than a hand-declared model.

### Built-in publisher

`djogi::outbox::publishers::NotifyPublisher` (feature `outbox`) is the only
publisher that is included. It delivers rows with Postgres `NOTIFY` and is what the
reference `djogi-outbox-relay` binary uses. To deliver rows elsewhere (Kafka,
Redis, NATS, a webhook, …), implement the `djogi::outbox::Publisher` trait in
your application.

## Payload versions

Every row a framework writer inserts carries
`djogi::outbox::PAYLOAD_VERSION` in `payload_version` (currently `1`: the
payload described under [Payload policy](#payload-policy)). A row with a
lower version — one written before the column existed, which the
migration adding it gives `0`, or one an older release's writer inserts —
has a payload of unknown provenance: before version 1, a model's payload
was its serialized row, and an encrypted field's decrypted value could
reach it.

Such a row is *unverified*; a row whose version is at least the current
`PAYLOAD_VERSION` is a *current-version* row. The version is the payload
format a row is stamped with, not a record of who wrote the payload:
framework writers stamp it on insert, and `release_quarantined_insecurely`
re-stamps the reviewed rows it releases. It does not verify the payload's
content. The worker never hands an unverified row to a publisher:

- `claim_pending` claims only current-version rows — the filter that keeps
  an unverified payload from a publisher — and, in the same statement,
  moves every unverified `pending` row (including one waiting out a retry
  backoff) to the `quarantined` state, where an operator can see it;
- `recover_stale` returns an expired current-version lease to `pending`
  but moves an expired unverified one to `quarantined`;
- a retry (`mark_failed`) returns a row to `pending`, where the claim
  gate applies again.

`OutboxRow` can only be built by `claim_pending`, so the rows the relay
hands a `Publisher` — including one you write — are current-version rows.
That holds for the relay's path, not for every call: a claimed row is
`Clone` with public fields, so code holding one can change them, and any
code may call `Publisher::publish` with a row it holds. An `OutboxRow`'s
`Debug` output shows the payload's size, never its content.

Quarantined rows wait for an operator. The remediation functions name an
outbox by the events model that owns its table, never by a table name, so
they run from an application binary that links the models — the relay
knows only table names. Each refuses a proxy (the outbox belongs to the
table's storage owner) and a model without events with
`DjogiError::Validation`, before any SQL:

| Function | Effect |
|---|---|
| `worker::quarantine_unverified::<M>(ctx)` | Moves every unverified `pending` **and** `processing` row of `M`'s outbox to `quarantined`; returns the count. |
| `worker::quarantined_rows::<M>(ctx, limit)` | Lists the quarantined rows of `M`'s outbox — id, `row_id`, action, version, time — **without** their payloads. |
| `worker::purge_unverified::<M>(ctx)` | Deletes every unverified row of `M`'s outbox in any state, `published` and `failed` included; returns the count. |
| `worker::release_quarantined_insecurely::<M>(ctx)` | Re-stamps the quarantined rows of `M`'s table with the current version and re-queues them, once every quarantined payload is a JSON object keyed only by columns `M` publishes today. Refused for a proxy (the outbox belongs to the table's storage owner), for a model without events, for a table with a column encrypted at rest, and — with no row changed — when any payload carries another key or is not an object. Logged at `warn` with the caller's location. |

A claim and stale recovery quarantine rows without logging them or
counting them separately, so nothing announces a new quarantined row. Monitor each events
model's outbox with `worker::quarantined_rows::<M>(ctx, limit)` — from a
scheduled job or a health check of an application binary — and treat a
non-empty result as work for an operator: a row there means an older
writer or relay is still running, or a payload from before the upgrade has
not been remediated.

### Upgrading an existing outbox

Payload versions arrive with a migration that adds `payload_version` to
every outbox table (existing rows read `0`) and admits the `quarantined`
state. Stored payloads are not rewritten by it — an earlier release could
have put a decrypted value into any of them — so treat the upgrade as a
remediation:

1. **Pause** every writer of the events models and every relay, so no old
   writer adds unverified rows and no old relay publishes them.
2. **Migrate**: `djogi migrations compose`, review, and
   `djogi migrations apply`. The change is additive.
3. **Quarantine** with the new release, from an application binary that
   links the models — not from the standalone relay: run
   `worker::quarantine_unverified::<M>(&mut ctx)` for every events model
   that owns its table. Count what remains unverified in each state. An
   outbox whose model the application no longer declares is dropped, with
   the model's table, by the migration that removes the model.
4. **Remediate each table.**
   - For a model that **stores a field encrypted at rest**, never publish
     the old payloads. Rebuild what can be rebuilt from the source rows —
     for an event whose row still exists, read it with `M::get` and emit a
     fresh event for its current state with
     `djogi::outbox::emit_event(tx, &row, OutboxAction::Save)` inside
     `atomic()`, using `quarantined_rows::<M>` to find the `row_id`s — and
     then dispose of every old row with `purge_unverified::<M>`, which also
     removes the old `published` and `failed` rows that keep a copy of the
     payload at rest. A historical event whose row is gone (a delete)
     cannot be rebuilt.
   - For a model **without** encrypted fields, the old payloads have the
     current shape. Review them, then either release them with
     `release_quarantined_insecurely::<M>` — called on the table's storage
     owner, not a proxy — or purge them. The release checks every
     quarantined payload first and refuses, changing nothing, when one is
     not a JSON object keyed by columns the model publishes today: a key
     naming a column the model no longer declares (an earlier release may
     have encrypted it), a column since marked `outbox = "ignore"`, or a key
     a serde rename produced. Rebuild or purge those rows instead, and purge
     as well when a column now holds data you treat as sensitive.
5. **Inspect everything the old payloads reached**: `failed_reason`
   values, exported or restored caches, backups of the outbox tables,
   logs that recorded payloads, and every downstream subscriber's
   storage. Purging the outbox does not reach those copies.
6. **Rotate** application credentials that could have appeared in an
   exposed payload.
7. **Resume** with the new writers and the new relay only. Do not roll
   back to an earlier writer or relay: an earlier relay publishes without
   the version gate, and an earlier writer's rows are quarantined.

## Payload policy

Both outbox emitters — `emit_event` for single-row writes and
`emit_events_batch` for the bulk and queryset writes — build each payload
through the model's `djogi::outbox::EventPayload` impl, which
`#[model(events)]` generates for a storage owner with a primary key (a
keyless `pk = None` model has no `Model` impl, so it builds no payload), so
every action shares one shape. Generated
events owners use the generated projection. Generated proxies and models
without `events` do not qualify — a hand-written impl for one of them does
not compile, and one for an events owner conflicts with the generated impl —
and both emitters refuse a proxy or a model without events, as the
descriptor of the type they are given describes it, before building a
payload. Hand-implementing Djogi's macro-support traits for a type
`#[model]` did not generate is outside the supported surface, as is using
raw SQL to bypass these checks.

For a model with no field encrypted at rest, the payload is the row
serialized to JSON minus any `#[field(outbox = "ignore")]` columns.
`serde::Serialize` must be derived on the model, and serde attributes such as
`rename_all` shape the keys. The emitter tolerates non-object serde shapes
(tuple structs, enums) and leaves them unfiltered — only
`serde_json::Value::Object` payloads have the exclude filter applied.

### The generated payload omits encrypted-at-rest fields

Fields that use an at-rest codec
(`#[field(protected(codec = "aes256_gcm_v1"))]`, see
[Encrypted at Rest](./encrypted-at-rest.md)) are never in the payload the
generated projection builds — on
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
