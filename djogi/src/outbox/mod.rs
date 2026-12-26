//! Transactional outbox — (write side) + (worker side).
//! Models annotated with `#[model(events)]` emit one outbox row into
//! `{table}_outbox` on every successful `create`, `save`, `delete`,
//! `update_returning_pair`, or `delete_returning` performed through a
//! [`DjogiContext`]. Every such write runs in a framework-owned scope, so the
//! outbox row commits or rolls back atomically with the primary write — no
//! separate "event publisher" fan-out is required at the write side. A
//! downstream poller / CDC consumer drains `{table}_outbox` asynchronously.
//! # PG18 OLD/NEW RETURNING and the outbox
//! `Model::update_returning_pair` and `QuerySet::execute_returning_pairs`
//! expose both the pre- and post-update row snapshots to the **caller**, but
//! the outbox **still emits a single `Save` row** with the DB-returned
//! post-image (`pair.new`) as the payload, after `outbox_exclude` filtering.
//! This matches the `save()` outbox contract — no diff-shaped `{ old, new }`
//! payload is emitted in v1.
//! Rationale: the existing outbox schema (`action` + single `payload` column)
//! cannot represent a diff without a breaking schema change. Downstream
//! consumers that currently process `Save` payloads would break if the payload
//! shape changed silently. A diff-outbox schema requires a separate plan
//! (migration, new action type, worker shape change, and publisher review).
//! `Model::delete` and `Model::delete_returning` emit a single `Delete` row
//! whose payload is the row the `DELETE` returned — the database's snapshot,
//! never the caller's consumed `self` — and none when no row matched.
//! # Module layout
//! - `mod.rs` (this file) — write side: `emit_event`, `OutboxAction`, payload shaping.
//!   All exports are unchanged.
//! - `worker` — claim-pending, mark-published/failed, recover-stale, and the
//!   quarantine of rows whose payload version is unverified. Feature-gated on
//!   the `outbox` cargo feature.
//! - `publisher` — `Publisher` trait + `PublishError` enum. Feature-gated on `outbox`.
//! - `publishers` — concrete publisher implementations. `NotifyPublisher` is the
//!   only built-in publisher; implement `Publisher` for other transports.
//! # Why this lives here (not inside the macro body)
//! The macro emits a **one-line call** into this module after every
//! successful CRUD:
//! ```ignore
//! if Self::descriptor().has_outbox {
//!     ::djogi::outbox::emit_event(ctx, &row, ::djogi::outbox::OutboxAction::Create).await?;
//! }
//! ```
//! Keeping the payload shaping + dispatch out of the macro has three
//! benefits:
//! 1. **Easier to audit.** Reviewers read plain Rust rather than a
//!    `quote! { ... }` block to understand payload exclusion, bind
//!    layout, and error flow.
//! 2. **One place to evolve.** Changes to payload shaping and dispatch
//!    land here without touching the macro.
//! 3. **Unit-testable.** `emit_event` is a plain async function; its
//!    payload-shaping helper is testable without bringing up a proc-macro
//!    harness.
//! # Atomicity
//! A write to an events model runs several statements — the mutation, the
//! outbox insert, the transactional notification, and whatever its
//! lifecycle hooks issue — and builds each payload in Rust between them.
//! The generated write methods therefore run the whole write in a
//! framework-owned scope: a transaction of its own when the context is
//! pool-backed, a savepoint when it already holds a transaction. A failure
//! after the mutation — a payload that fails to build, an outbox insert
//! the database rejects, a hook error, a panic — rolls the scope back, so
//! no primary write survives without its event and no event without its
//! write, even when the caller catches the error and commits its own
//! transaction. Rollback of an enclosing `atomic()` scope removes both the
//! primary row and its outbox companion — the "transactional" in
//! *transactional outbox* is Postgres' own ACID guarantee, not a
//! framework-level two-phase dance.
//!
//! [`emit_event`] and [`emit_events_batch`] themselves open no scope:
//! application code that calls them directly — to re-emit an event for an
//! existing row, for example — runs them inside
//! [`atomic`](crate::transaction::atomic) so the outbox row and its
//! notification commit together.
//! # Payload construction
//! Every payload comes from the row's [`EventPayload`] impl, which
//! `#[model(events)]` generates for a storage owner with a primary key;
//! [`emit_event`] and
//! [`emit_events_batch`] both call it, so single-row and batched
//! events share one shape. Generated events owners use the generated
//! projection, which omits encrypted columns. Generated proxies and
//! models without events do not qualify: a hand-written impl for one of
//! them does not compile, and one for an events owner conflicts with the
//! generated impl. Both emitters refuse a proxy or a model without events,
//! as the descriptor and storage record of the type they are given
//! describe it, before building any payload. Hand-implementing Djogi's
//! macro-support traits for a type `#[model]` did not generate is outside
//! the supported surface, as is using raw SQL to bypass these checks.
//!
//! - **A model with no field encrypted at rest** serializes the whole row
//!   via `serde_json::to_value` and then walks `T::descriptor().fields` to
//!   strip keys whose [`FieldDescriptor::outbox_exclude`] flag is set. The
//!   exclusion is key-based (not index-based) so that even if serde's field
//!   order drifts, the filter stays correct.
//! - **A model with a field encrypted at rest**
//!   (`#[field(protected(codec = "..."))]`) never serializes the whole row.
//!   Its payload is built column by column from the fields the macro
//!   enumerated: each column that is neither encrypted nor
//!   `outbox = "ignore"` is serialized on its own, through the field type's
//!   `Serialize` impl, under its canonical column name, and encrypted
//!   columns are never read. The model's own `Serialize` impl — which could
//!   alias the decrypted value under an allowed key, nest it, emit it as a
//!   key or quote it in an error — plays no part, so the primary table's
//!   ciphertext never reaches the outbox as plaintext, whatever serde
//!   attributes or hand-written impls the model carries.
//! # The companion table
//! The migration projection synthesizes `{table}_outbox` for every model
//! whose descriptor has `has_outbox` set, so `djogi migrations compose`,
//! `djogi::testing::sync_models` and `#[djogi_test(sync_models = [...])]`
//! all create it; nothing in this module issues DDL.

// ---------------------------------------------------------------------------
// Worker / publisher sub-modules — feature-gated on `outbox`.
// ---------------------------------------------------------------------------

#[cfg(feature = "outbox")]
pub mod publisher;
#[cfg(feature = "outbox")]
pub mod publishers;
#[cfg(feature = "outbox")]
pub mod worker;

/// Re-exported for `djogi::outbox::PublishError` and `djogi::outbox::Publisher`
/// convenience paths.
#[cfg(feature = "outbox")]
pub use publisher::{PublishError, Publisher};

/// Re-exported for the `djogi::outbox::OutboxRow` convenience path.
#[cfg(feature = "outbox")]
pub use worker::OutboxRow;

// ---------------------------------------------------------------------------
// Write-side implementation — always compiled.
// ---------------------------------------------------------------------------

use crate::DjogiError;
use crate::context::DjogiContext;
use crate::descriptor::{FieldDescriptor, ModelDescriptor};
use crate::model::Model;
use postgres_types::ToSql;
use serde::Serialize;
use std::fmt::Write as _;

/// The version of the event payload this release writes into every outbox
/// row's `payload_version` column.
///
/// Version 1 is the payload [`EventPayload`] builds: a model with a field
/// encrypted at rest publishes a column-by-column projection that never
/// reads an encrypted field. Rows written before the column existed carry
/// `0` (the column's default, which the migration adding it gives every
/// existing row), as does a row an older writer inserts into the upgraded
/// table; their payloads have no such guarantee. The outbox worker
/// (`djogi::outbox::worker`, behind the `outbox` feature) claims only rows
/// carrying at least this version and quarantines the rest.
pub const PAYLOAD_VERSION: i16 = 1;

// Postgres parameter indices are `u16`-bounded (`$1..$65535`). Bulk save
// outbox inserts use 3 binds per row (`row_id`, `action`, `payload`; the
// payload version is a constant), so cap each statement well below the
// ceiling.
const BULK_SAVE_INSERT_MAX_BINDS: usize = 30_000;
const BULK_SAVE_INSERT_ROWS_PER_CHUNK: usize = BULK_SAVE_INSERT_MAX_BINDS / 3;

/// The three CRUD operations a model can emit an outbox row for.
/// Stored as a `TEXT` column so downstream consumers (Python, TS, SQL
/// dashboards) do not need Postgres enum-to-enum bindings. Lowercase
/// ASCII to match the informal convention used by CDC tools like
/// Debezium (`c` / `u` / `d` → `create` / `update` / `delete`; we use
/// `save` rather than `update` because the framework's write verb is
/// `save`, not "update").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxAction {
    /// `Model::create` — new row inserted into the primary table.
    Create,
    /// `Model::save` — existing row updated via `UPDATE ... RETURNING *`.
    /// Payload carries the DB-refreshed values (post-trigger, post-
    /// default) because `save` rehydrates the receiver before the
    /// outbox call runs.
    Save,
    /// `Model::delete` — row removed from the primary table. Payload
    /// carries the removed row as the `DELETE` returned it, so downstream
    /// consumers can reconstruct what was removed.
    Delete,
}

impl OutboxAction {
    /// String literal used in the outbox `action` column. Stable — any
    /// rename would be a breaking change for downstream consumers, so
    /// future additions land as new variants rather than renames.
    pub const fn as_sql_str(&self) -> &'static str {
        match self {
            OutboxAction::Create => "create",
            OutboxAction::Save => "save",
            OutboxAction::Delete => "delete",
        }
    }
}

/// Emit a transactional outbox row for `row` through `ctx`.
/// Called from macro-generated CRUD bodies exactly when
/// `T::descriptor().has_outbox` is `true` — i.e. the model opted into
/// `#[model(events)]`, which also implements [`EventPayload`] for it.
/// Application code may call it too, to re-emit an event for an existing
/// row (inside [`atomic`](crate::transaction::atomic), see the module docs).
/// # Error flow
/// - `T` is a proxy, or a model that does not declare `#[model(events)]`
///   (which the [`EventPayload`] bound already rules out for every type
///   `#[model]` generates) → [`DjogiError::ProxyEventWrite`] for a proxy of an
///   events owner, [`DjogiError::Validation`] otherwise; refused before the
///   payload is built or any SQL runs.
/// - Payload construction failure (a column's — or, for a model without
///   encrypted fields, the row's — serializer failed) →
///   `DjogiError::Serde`, carrying the failure category, never the value.
/// - Database execute failure → `DjogiError::Pg`.
///   All are propagated verbatim so the calling CRUD method's `?`
///   rolls the transaction back on any failure.
/// # Payload shape
/// The payload is `row.event_payload()` — see [`EventPayload`] for the
/// shape of a model with and without fields encrypted at rest. A model
/// with encrypted fields never has its whole row serialized.
pub async fn emit_event<T: EventPayload>(
    ctx: &mut DjogiContext,
    row: &T,
    action: OutboxAction,
) -> Result<(), DjogiError>
where
    T::Pk: std::fmt::Display,
{
    refuse_non_owner::<T>("emit_event")?;
    let payload = row.event_payload()?;
    // Validate the **derived** outbox table identifier (not the source
    // table alone). The 7-byte `_outbox` suffix can push an otherwise-
    // valid 57-63 byte table name past Postgres's 63-byte identifier
    // limit. Matches the defense-in-depth check in
    // `query::refresh::fetch_delta` and `outbox::worker::validate_table_ident`.
    let outbox_table = crate::migrate::naming::outbox_table_name(T::table_name());
    crate::ident::check_plain_ident(&outbox_table, false).map_err(|e| {
        DjogiError::Db(crate::error::DbError::other(format!(
            "outbox emit_event: invalid outbox table name {outbox_table:?}: {e:?}"
        )))
    })?;
    let sql = insert_sql(&outbox_table);
    let action_str = action.as_sql_str();

    let params: &[&(dyn ToSql + Sync)] = &[row.pk_value(), &action_str, &payload];
    ctx.execute(&sql, params).await?;

    // Synchronous in-process publisher hook for `crate::notify`
    // subscribers — fires `pg_notify('djogi_<table>', '{kind,id}')`
    // in the same transaction. Distinct from the
    // `NotifyPublisher`, which carries full JSONB payloads on
    // user-named channels for downstream relay. The `check_plain_ident`
    // pass guards against a malicious macro fork smuggling an invalid
    // table name through the SQL embedding.
    #[cfg(feature = "notify")]
    {
        let table = T::table_name();
        let channel = format!("djogi_{table}");
        // Validate the **derived channel** (not just the table). The
        // 6-byte `djogi_` prefix can push an otherwise-valid 58-63 byte
        // table name past Postgres's 63-byte identifier limit, which
        // matches the subscriber-side validation in `crate::notify`.
        crate::ident::check_plain_ident(&channel, false).map_err(|e| {
            DjogiError::Db(crate::error::DbError::other(format!(
                "notify hook: invalid channel name {channel:?}: {e:?}"
            )))
        })?;
        let id_str = format!("{}", row.pk_value());
        let notify_payload = build_notify_payload(action, &id_str);
        ctx.execute(
            "SELECT pg_notify($1, $2)",
            &[&channel.as_str(), &notify_payload.as_str()],
        )
        .await?;
    }

    Ok(())
}

/// Emit one outbox row with `action` per entry in `rows`, batched.
///
/// The bulk writes — `bulk_create`, `bulk_upsert`, their `_insecurely`
/// variants, `execute_returning_pairs`, and the queryset `update` /
/// `delete` terminals of an events model — call this so a write of N rows
/// issues one `INSERT ... VALUES (...), (...), ...` per chunk of rows and,
/// with the `notify` feature, one statement for all N notifications,
/// instead of a round trip per row. Each payload is the row's
/// [`EventPayload`], exactly as [`emit_event`] builds it, and every payload
/// is built before any SQL runs, so a payload that fails to build writes
/// nothing.
///
/// # Errors
/// As [`emit_event`]: the refusal of a proxy or a model without events —
/// before the empty-input return, a payload or any SQL —
/// [`DjogiError::Serde`] when a payload fails to build, database errors
/// from the inserts or the notification.
pub async fn emit_events_batch<T: EventPayload>(
    ctx: &mut DjogiContext,
    rows: &[&T],
    action: OutboxAction,
) -> Result<(), DjogiError>
where
    T::Pk: std::fmt::Display,
{
    refuse_non_owner::<T>("emit_events_batch")?;
    if rows.is_empty() {
        return Ok(());
    }

    let outbox_table = crate::migrate::naming::outbox_table_name(T::table_name());
    crate::ident::check_plain_ident(&outbox_table, false).map_err(|e| {
        DjogiError::Db(crate::error::DbError::other(format!(
            "outbox emit_events_batch: invalid outbox table name {outbox_table:?}: {e:?}"
        )))
    })?;

    let mut payloads = Vec::with_capacity(rows.len());
    for row in rows {
        payloads.push(row.event_payload()?);
    }

    let action_str = action.as_sql_str();
    for (chunk_idx, chunk) in rows
        .chunks(BULK_SAVE_INSERT_ROWS_PER_CHUNK.max(1))
        .enumerate()
    {
        let mut sql = format!(
            "INSERT INTO {outbox_table} (row_id, action, payload, payload_version) VALUES "
        );
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(chunk.len() * 3);
        let payload_base = chunk_idx * BULK_SAVE_INSERT_ROWS_PER_CHUNK.max(1);

        for (i, row) in chunk.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            let base = i * 3;
            let _ = write!(
                sql,
                "(${}, ${}, ${}, {PAYLOAD_VERSION})",
                base + 1,
                base + 2,
                base + 3
            );
            params.push(row.pk_value());
            params.push(&action_str);
            params.push(&payloads[payload_base + i]);
        }

        ctx.execute(&sql, &params).await?;
    }

    #[cfg(feature = "notify")]
    {
        let table = T::table_name();
        let channel = format!("djogi_{table}");
        crate::ident::check_plain_ident(&channel, false).map_err(|e| {
            DjogiError::Db(crate::error::DbError::other(format!(
                "notify hook: invalid channel name {channel:?}: {e:?}"
            )))
        })?;
        let notify_payloads: Vec<String> = rows
            .iter()
            .map(|row| build_notify_payload(action, &row.pk_value().to_string()))
            .collect();
        // One statement for every row's notification, sent in row order.
        ctx.execute(BATCH_NOTIFY_SQL, &[&channel.as_str(), &notify_payloads])
            .await?;
    }

    Ok(())
}

/// Emit one `Save` outbox row per entry in `rows`, batched — shorthand for
/// [`emit_events_batch`] with [`OutboxAction::Save`].
///
/// # Errors
/// As [`emit_events_batch`].
pub async fn emit_save_events_batch<T: EventPayload>(
    ctx: &mut DjogiContext,
    rows: &[&T],
) -> Result<(), DjogiError>
where
    T::Pk: std::fmt::Display,
{
    emit_events_batch(ctx, rows, OutboxAction::Save).await
}

/// Notifies `$1` once per element of `$2`, in array order: the volatile
/// `pg_notify` call is evaluated after the `ORDER BY`.
#[cfg(feature = "notify")]
const BATCH_NOTIFY_SQL: &str = "SELECT pg_notify($1, n.payload) \
     FROM unnest($2::text[]) WITH ORDINALITY AS n(payload, ord) ORDER BY n.ord";

/// Build the slim `{kind, id}` JSON payload for the notify hook.
/// `serde_json::json!` (not `format!`) so a future PK type whose
/// `Display` produces double-quotes or backslashes still emits valid
/// JSON.
#[cfg(feature = "notify")]
pub(crate) fn build_notify_payload(action: OutboxAction, id_str: &str) -> String {
    serde_json::json!({
        "kind": action.as_sql_str(),
        "id": id_str,
    })
    .to_string()
}

/// Build the outbox `INSERT` SQL for a given outbox table. Caller is
/// responsible for validating the identifier via `check_plain_ident`
/// before passing it in (the SQL embeds the name unquoted).
fn insert_sql(outbox_table: &str) -> String {
    format!(
        "INSERT INTO {outbox_table} (row_id, action, payload, payload_version) \
         VALUES ($1, $2, $3, {PAYLOAD_VERSION})"
    )
}

/// The outbox payload of one row of an `#[model(events)]` model.
///
/// # What
/// `#[model(events)]` implements this trait for a storage owner with a
/// primary key, and both outbox emitters —
/// [`emit_event`] for single-row writes and [`emit_events_batch`] for the
/// bulk writes — call it for every row they write, so
/// single and batched events share one payload shape. Application code does
/// not normally call it.
///
/// # Payload shape
/// - **A model that stores no field encrypted at rest** serializes the
///   whole row through its `serde::Serialize` impl and drops the columns
///   marked `#[field(outbox = "ignore")]` — the shape the outbox has always
///   written: serde renames apply, and a serialization that is not a JSON
///   object passes through unfiltered.
/// - **A model with a field encrypted at rest** never serializes the whole
///   row. Its payload is a JSON object built column by column: every
///   column that is neither encrypted nor `outbox = "ignore"` — the
///   framework columns included — is serialized on its own, through the
///   field type's `Serialize` impl, under its canonical column name. A
///   relation field contributes its key. Encrypted columns are never read,
///   and the model's own `Serialize` impl, if it has one, plays no part, so
///   no serializer can alias, flatten, nest, key or echo an encrypted value
///   into the payload. A column whose type does not implement `Serialize`
///   is a compile error at its declaration; mark it `outbox = "ignore"` or
///   give the type a `Serialize` impl.
///
/// # Implementations
/// `#[model(events)]` implements this trait for a storage owner with a
/// primary key that declares `events`. Its supertrait lives in a private module and is
/// satisfied by a model whose storage classification — macro support that
/// `#[model]` generates — publishes events, so for the types `#[model]`
/// generates a hand-written impl does not compile: on a proxy (which
/// publishes no events of its own: every write through a proxy of an
/// events owner is refused), on a model without `events`, or alongside the
/// generated impl, which it would conflict with. A type that
/// hand-implements the macro-support traits to satisfy the bound is
/// outside the supported surface, as raw SQL is; the emitters then trust
/// the descriptor and storage record it supplies.
///
/// # Errors
/// [`DjogiError::Serde`] when a column's serializer (or, for a model
/// without encrypted fields, the row's) fails. The error carries the
/// failure category, never the value.
#[diagnostic::on_unimplemented(
    message = "`{Self}` builds no outbox events of its own",
    label = "`{Self}` is not a `#[model(events)]` storage owner",
    note = "`#[model(events)]` implements `EventPayload` for a storage owner with a primary key \
            that declares `events`; a proxy or a model without events builds no payload of its \
            own. The trait follows the storage classification `#[model]` generates, so this \
            refuses a type `#[model]` classified otherwise; it does not stop a hand-written \
            implementation of that macro support, which is outside the supported surface"
)]
pub trait EventPayload: Model + sealed::Sealed {
    /// Build this row's outbox payload.
    fn event_payload(&self) -> Result<serde_json::Value, DjogiError>;
}

/// The event classifications `#[model]` gives a model's storage through
/// [`StorageModel::EventClassification`](crate::storage_identity::StorageModel::EventClassification).
/// Generated code names them through `::djogi::__private`; they carry no
/// values.
#[doc(hidden)]
pub mod classification {
    /// A storage owner with a primary key that declares `#[model(events)]`:
    /// `#[model]` implements [`super::EventPayload`] for it.
    #[derive(Debug)]
    pub enum Publishes {}
    /// Every other model — one without `events` or a primary key, and every
    /// proxy: it builds no outbox events of its own.
    #[derive(Debug)]
    pub enum Silent {}
}

/// The seal of [`EventPayload`]. The module is private, so no path outside
/// this crate names its traits: `Sealed`'s only impl is the one below, for
/// models whose storage classification is [`classification::Publishes`]
/// — the only type implementing `PublishesEvents`. The classification is
/// macro support `#[model]` generates, so the seal decides for the types
/// `#[model]` generates; a hand-written `StorageModel` impl is outside the
/// supported surface.
mod sealed {
    use crate::storage_identity::StorageModel;

    pub trait Sealed {}

    impl<T> Sealed for T
    where
        T: StorageModel,
        T::EventClassification: PublishesEvents,
    {
    }

    #[diagnostic::on_unimplemented(
        message = "the model builds no outbox events: `#[model]` classified its storage as \
                   `{Self}`",
        label = "classified `{Self}`",
        note = "`#[model(events)]` implements `EventPayload` for a storage owner with a primary \
                key that declares `events`; a proxy, or a model without events, builds no \
                payload of its own. The sealed supertrait is met through the storage \
                classification `#[model]` generates, so this refuses a type `#[model]` \
                classified otherwise; it does not stop a hand-written implementation of that \
                macro support, which is outside the supported surface"
    )]
    pub trait PublishesEvents {}

    impl PublishesEvents for super::classification::Publishes {}
}

/// Refuse an emitter call for a model that publishes no events of its own,
/// before its payload is built or any SQL runs: a proxy of an events owner
/// ([`DjogiError::ProxyEventWrite`]) or any model without
/// `#[model(events)]` ([`DjogiError::Validation`]). The [`EventPayload`]
/// bound already excludes both for every type `#[model]` generates; this
/// keeps the emitters from writing such a model's outbox for a type outside
/// the supported surface that satisfies the bound — as far as the
/// descriptor and storage record it supplies describe it.
fn refuse_non_owner<T: Model>(operation: &'static str) -> Result<(), DjogiError> {
    if write_publishes_events::<T>(operation)? {
        return Ok(());
    }
    Err(DjogiError::Validation(format!(
        "{operation}: `{}` does not declare `#[model(events)]`, so it has no outbox events to \
         emit",
        T::descriptor().type_name,
    )))
}

/// Whether a write to `M`'s table publishes outbox events.
///
/// Event policy belongs to the table's storage owner: an owner that
/// declares `#[model(events)]` publishes one event per changed row. A proxy
/// shares its owner's table and outbox but cannot build the owner's event
/// from its own columns, so a write through a proxy of an owner that
/// publishes events is refused outright rather than run without its events.
///
/// # Errors
/// [`DjogiError::ProxyEventWrite`] for such a proxy, naming `operation`.
pub(crate) fn write_publishes_events<M: Model>(
    operation: &'static str,
) -> Result<bool, DjogiError> {
    let descriptor = M::descriptor();
    if descriptor.proxy_for.is_none() {
        return Ok(descriptor.has_outbox);
    }
    let storage = M::__djogi_table_storage();
    // `#[model]` refuses `events` on a proxy, so only the owner's policy can
    // apply; a proxy descriptor that claims events is refused all the same.
    if storage.owner_events || descriptor.has_outbox {
        return Err(DjogiError::ProxyEventWrite {
            proxy: descriptor.type_name,
            owner: storage.owner,
            operation,
        });
    }
    Ok(false)
}

/// The events model whose table a set-based statement into `M` would write,
/// if any: `M` itself when it publishes events, or its storage owner when
/// `M` is a proxy of an owner that does. `INSERT ... SELECT`, `MERGE` and
/// closure materialization compute their rows in SQL and return no row to
/// build an event from, so they refuse such a target.
pub(crate) fn events_model_written_by<M: Model>() -> Option<&'static str> {
    let descriptor = M::descriptor();
    if descriptor.has_outbox {
        return Some(descriptor.type_name);
    }
    let storage = M::__djogi_table_storage();
    (descriptor.proxy_for.is_some() && storage.owner_events).then_some(storage.owner)
}

/// Payload helpers `#[model(events)]`-generated [`EventPayload`] impls call.
/// Reached through `::djogi::__private::outbox`; not adopter API.
#[doc(hidden)]
pub mod __macro_support {
    use super::{DjogiError, Model, Serialize};

    /// Refuse a write through the proxy `M` when its table's storage owner
    /// publishes outbox events. `#[model]` calls this first in every write
    /// method of a proxy — before any SQL, hook, tenant statement or
    /// empty-input short-circuit.
    ///
    /// # Errors
    /// [`DjogiError::ProxyEventWrite`], naming `operation`.
    pub fn refuse_proxy_write<M: Model>(operation: &'static str) -> Result<(), DjogiError> {
        super::write_publishes_events::<M>(operation).map(|_| ())
    }

    /// Builds the payload of a model with fields encrypted at rest one
    /// column at a time; the generated impl adds exactly the columns it
    /// may publish.
    #[derive(Default)]
    pub struct EventColumns {
        columns: serde_json::Map<String, serde_json::Value>,
    }

    impl EventColumns {
        /// Serialize `value` on its own under `column`.
        ///
        /// # Errors
        /// [`DjogiError::Serde`] when `value`'s serializer fails.
        pub fn column<V: Serialize + ?Sized>(
            &mut self,
            column: &'static str,
            value: &V,
        ) -> Result<(), DjogiError> {
            let value = serde_json::to_value(value)?;
            self.columns.insert(column.to_owned(), value);
            Ok(())
        }

        /// The finished payload: a JSON object of the added columns.
        pub fn finish(self) -> serde_json::Value {
            serde_json::Value::Object(self.columns)
        }
    }

    /// The payload of a model with no field encrypted at rest: the
    /// serialized row minus its `outbox = "ignore"` columns.
    ///
    /// # Errors
    /// `Validation` for a model with an encrypted field; `Serde` on a failure.
    pub fn serialized_row<T: Model + Serialize>(row: &T) -> Result<serde_json::Value, DjogiError> {
        super::serialized_row_payload(row, T::descriptor())
    }
}

/// Serialize `row` into a JSON value, then strip every key the descriptor
/// marks `outbox_exclude` — the payload of a model with no field encrypted
/// at rest.
/// Separated from the emitters so the filter semantics are unit-testable
/// without a database. Accepts `&ModelDescriptor` rather than re-fetching
/// via `T::descriptor()` so the test callers can pass a minimal fixture
/// descriptor.
/// # Errors
/// - `DjogiError::Validation` when the descriptor has a field encrypted at
///   rest. Such a model's payload is built column by column by its
///   generated [`EventPayload`] impl; this function refuses before running
///   any serializer, so the row's `Serialize` impl never sees the
///   decrypted value and no key it would emit reaches an error message.
/// - `DjogiError::Serde` when `row` fails to serialize.
fn serialized_row_payload<T: Serialize>(
    row: &T,
    descriptor: &ModelDescriptor,
) -> Result<serde_json::Value, DjogiError> {
    if descriptor.fields.iter().any(is_encrypted_at_rest) {
        return Err(DjogiError::Validation(format!(
            "model `{}` stores fields encrypted at rest; its outbox payload is built \
             column by column by its generated `EventPayload` impl, never by \
             serializing the whole row",
            descriptor.type_name,
        )));
    }
    let mut value = serde_json::to_value(row)?;
    if let serde_json::Value::Object(map) = &mut value {
        for field in descriptor.fields {
            if field.outbox_exclude {
                map.remove(field.name);
            }
        }
    }
    Ok(value)
}

/// `true` when the field stores codec output (ciphertext) rather than its
/// in-memory value — i.e. it declares `#[field(protected(codec = "..."))]`.
fn is_encrypted_at_rest(field: &FieldDescriptor) -> bool {
    field.protected.is_some_and(|p| p.codec.is_some())
}

/// The outbox table of the model `descriptor` describes, for `operation`,
/// which names its outbox by that model.
///
/// An outbox belongs to its table, and `#[model(events)]` on the table's
/// storage owner creates it. A proxy maps its storage owner's table, so its
/// outbox is the owner's, and a model that declares no events has none;
/// neither is accepted, so no operation that names an outbox by its model
/// reaches another table's outbox, or a table that is not an outbox.
///
/// # Errors
/// [`DjogiError::Validation`], naming `operation`, when the model is a
/// proxy (the message names the storage owner) or declares no events.
#[cfg(any(test, feature = "testing", feature = "outbox"))]
pub(crate) fn events_owner_outbox_table(
    operation: &'static str,
    descriptor: &ModelDescriptor,
    storage: &crate::storage_identity::TableStorage,
) -> Result<String, DjogiError> {
    if descriptor.proxy_for.is_some() {
        return Err(DjogiError::Validation(format!(
            "model `{}` is a proxy, and its table's outbox belongs to the table's storage owner \
             `{}`; run `{operation}` on the storage owner",
            descriptor.type_name, storage.owner
        )));
    }
    if !descriptor.has_outbox {
        return Err(DjogiError::Validation(format!(
            "model `{}` declares no events, so it has no outbox for `{operation}`",
            descriptor.type_name
        )));
    }
    Ok(crate::migrate::naming::outbox_table_name(
        descriptor.table_name,
    ))
}

#[cfg(test)]
mod tests {
    //! Payload-shaping tests — `emit_event` itself needs a live DB and
    //! is covered by the integration suite. The filter logic
    //! is pure and lives here.

    use super::*;
    use crate::descriptor::{
        FieldDescriptor, FieldSqlType, ModelDescriptor, PkType, field_descriptor, model_descriptor,
    };

    fn minimal_descriptor_with_exclusions(exclusions: &'static [&'static str]) -> ModelDescriptor {
        // Build a descriptor whose fields match the serde output of the
        // test payload. Columns listed in `exclusions` are flagged
        // `outbox_exclude = true`; all others are `false`. A `&[]`
        // `exclusions` slice yields a descriptor with no exclusions
        // the identity case.
        // We use static `FieldDescriptor` slices so the returned
        // `ModelDescriptor` can borrow them with `'static` lifetimes.
        static FIELDS: &[FieldDescriptor] = &[
            FieldDescriptor {
                ..field_descriptor("keep", FieldSqlType::Text, false)
            },
            FieldDescriptor {
                outbox_exclude: true,
                ..field_descriptor("secret", FieldSqlType::Text, false)
            },
        ];

        // The test helper caller hands in `&["secret"]` to match the
        // static above, or `&[]` to bypass exclusions. Rather than
        // building the descriptor dynamically (which would require
        // leaking memory or fighting the 'static bound), we return
        // the pre-baked slice when the caller asked for the "secret"
        // exclusion and a separate non-excluding slice otherwise.
        static FIELDS_NO_EXCLUDE: &[FieldDescriptor] = &[
            FieldDescriptor {
                ..field_descriptor("keep", FieldSqlType::Text, false)
            },
            FieldDescriptor {
                ..field_descriptor("secret", FieldSqlType::Text, false)
            },
        ];

        let fields = if exclusions.contains(&"secret") {
            FIELDS
        } else {
            FIELDS_NO_EXCLUDE
        };

        ModelDescriptor {
            has_outbox: true,
            ..model_descriptor("TestRow", "test_rows", PkType::HeerId, fields)
        }
    }

    #[derive(Serialize)]
    struct TestRow {
        keep: &'static str,
        secret: &'static str,
    }

    #[test]
    fn serialized_row_strips_excluded_fields() {
        let row = TestRow {
            keep: "public",
            secret: "confidential",
        };
        let descriptor = minimal_descriptor_with_exclusions(&["secret"]);
        let payload = serialized_row_payload(&row, &descriptor).unwrap();

        let obj = payload.as_object().expect("payload must be an object");
        assert!(obj.contains_key("keep"));
        assert!(
            !obj.contains_key("secret"),
            "outbox_exclude field must be stripped, got: {obj:?}"
        );
        assert_eq!(obj["keep"], serde_json::Value::String("public".into()));
    }

    #[test]
    fn serialized_row_preserves_all_fields_when_no_exclusions() {
        let row = TestRow {
            keep: "a",
            secret: "b",
        };
        let descriptor = minimal_descriptor_with_exclusions(&[]);
        let payload = serialized_row_payload(&row, &descriptor).unwrap();

        let obj = payload.as_object().expect("payload must be an object");
        assert!(obj.contains_key("keep"));
        assert!(obj.contains_key("secret"));
    }

    /// Protected-field metadata for an `aes256_gcm_v1`-encrypted column.
    const ENCRYPTED: crate::descriptor::ProtectedFieldMetadata =
        crate::descriptor::ProtectedFieldMetadata {
            sensitivity: crate::descriptor::Sensitivity::Secret,
            rationale: "encrypted at rest",
            redaction: crate::descriptor::RedactionPolicy::None,
            codec: Some("aes256_gcm_v1"),
            retention: crate::descriptor::RetentionLabel::Standard,
        };

    /// `TestRow`'s columns with `secret` encrypted at rest (and NOT marked
    /// `outbox_exclude`, so stripping comes from the encryption alone).
    fn descriptor_with_encrypted_secret() -> ModelDescriptor {
        static FIELDS: &[FieldDescriptor] = &[
            FieldDescriptor {
                ..field_descriptor("keep", FieldSqlType::Text, false)
            },
            FieldDescriptor {
                protected: Some(ENCRYPTED),
                ..field_descriptor("secret", FieldSqlType::Bytea, false)
            },
        ];
        ModelDescriptor {
            has_outbox: true,
            ..model_descriptor("TestRow", "test_rows", PkType::HeerId, FIELDS)
        }
    }

    /// A serializer that must never run: the payload of a model with
    /// encrypted fields is never the serialized row.
    struct PanickingRow;

    impl Serialize for PanickingRow {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            panic!("the row serializer of a model with encrypted fields must not run")
        }
    }

    #[test]
    fn serialized_row_refuses_models_with_encrypted_fields_without_serializing() {
        let err = serialized_row_payload(&PanickingRow, &descriptor_with_encrypted_secret())
            .expect_err("a model with encrypted fields has no serialized-row payload");
        let DjogiError::Validation(msg) = &err else {
            panic!("expected DjogiError::Validation, got {err:?}");
        };
        assert!(msg.contains("`TestRow`"), "{msg}");
        assert!(msg.contains("column by column"), "{msg}");
    }

    #[test]
    fn serialized_row_keeps_permissive_shape_without_encrypted_fields() {
        // Models without encrypted fields keep the historical behaviour:
        // renamed keys and non-object payloads pass through unfiltered.
        #[derive(Serialize)]
        struct AliasedRow {
            #[serde(rename = "keepValue")]
            keep: &'static str,
            secret: &'static str,
        }
        #[derive(Serialize)]
        struct TupleRow(&'static str, &'static str);

        let descriptor = minimal_descriptor_with_exclusions(&[]);
        let payload = serialized_row_payload(
            &AliasedRow {
                keep: "k",
                secret: "s",
            },
            &descriptor,
        )
        .unwrap();
        assert!(payload.as_object().unwrap().contains_key("keepValue"));
        let tuple = serialized_row_payload(&TupleRow("k", "s"), &descriptor).unwrap();
        assert!(tuple.is_array());
    }

    #[test]
    fn event_columns_serialize_each_column_under_its_name() {
        #[derive(Serialize)]
        struct Nested {
            depth: u8,
        }
        let mut columns = __macro_support::EventColumns::default();
        columns.column("label", "public").unwrap();
        columns.column("count", &3_i64).unwrap();
        columns.column("absent", &Option::<String>::None).unwrap();
        columns.column("nested", &Nested { depth: 2 }).unwrap();
        assert_eq!(
            columns.finish(),
            serde_json::json!({
                "label": "public",
                "count": 3,
                "absent": null,
                "nested": { "depth": 2 },
            })
        );
    }

    #[test]
    fn event_columns_report_a_failing_column_without_its_value() {
        struct Failing;
        impl Serialize for Failing {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("column-canary-value"))
            }
        }
        let err = __macro_support::EventColumns::default()
            .column("broken", &Failing)
            .expect_err("a failing column fails the payload");
        let text = format!("{err} {err:?} {err:#?}");
        assert!(
            !text.contains("column-canary-value"),
            "the payload error formats the serializer's message"
        );
        assert!(matches!(err, DjogiError::Serde(_)), "{err:?}");
    }

    /// Models that satisfy `EventPayload`'s bound by hand-implementing macro
    /// support without being events owners. The emitters must refuse them
    /// before their payload is built or any SQL runs.
    mod forged {
        use super::super::*;
        use crate::descriptor::{ModelDescriptor, PkType, model_descriptor};
        use crate::query::protected::test_models::fake_storage_model;
        use crate::storage_identity::StorageColumn;

        static COLUMNS: [StorageColumn; 2] = [
            StorageColumn::new("id", None, false),
            StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        ];
        /// A proxy of an events owner (its descriptor claims the owner's
        /// outbox).
        static PROXY: ModelDescriptor = ModelDescriptor {
            proxy_for: Some("Ledger"),
            has_outbox: true,
            ..model_descriptor("LedgerView", "ledgers", PkType::HeerId, &[])
        };
        /// A model without events.
        static QUIET: ModelDescriptor =
            model_descriptor("QuietRow", "quiet_rows", PkType::HeerId, &[]);

        fake_storage_model!(LedgerView, "ledgers", COLUMNS, descriptor = &PROXY);
        fake_storage_model!(QuietRow, "quiet_rows", COLUMNS, descriptor = &QUIET);

        /// Give `$name` the publishing classification and a payload that
        /// must never be built.
        macro_rules! forge_payload {
            ($name:ident) => {
                impl crate::storage_identity::StorageModel for $name {
                    const TYPE_NAME: &'static str = stringify!($name);
                    const STORAGE_OWNER: &'static str = stringify!($name);
                    const STORAGE_TABLE: &'static str = "forged_rows";
                    const STORAGE_COLUMNS: &'static [StorageColumn] = &COLUMNS;
                    const STORAGE_EVENTS: bool = false;
                    type CacheClassification = crate::cache::classification::Ineligible;
                    type EventClassification = classification::Publishes;
                }
                impl EventPayload for $name {
                    fn event_payload(&self) -> Result<serde_json::Value, DjogiError> {
                        panic!("a refused emitter call must not build the payload")
                    }
                }
            };
        }
        forge_payload!(LedgerView);
        forge_payload!(QuietRow);

        /// A context whose pool never connects: a refusal must come first.
        async fn unconnected_context() -> DjogiContext {
            let pool =
                crate::pg::pool::DjogiPool::builder("postgres://localhost/_djogi_unreachable")
                    .max_size(1)
                    .build()
                    .await
                    .expect("pool construction should not connect until checkout");
            DjogiContext::from_pool(pool)
        }

        fn assert_proxy_refused(err: DjogiError, operation: &str) {
            match err {
                DjogiError::ProxyEventWrite {
                    proxy: "LedgerView",
                    operation: refused,
                    ..
                } => assert_eq!(refused, operation),
                other => panic!("expected the proxy refused by {operation}, got {other:?}"),
            }
        }

        fn assert_silent_refused(err: DjogiError, operation: &str) {
            let DjogiError::Validation(message) = &err else {
                panic!("expected a validation refusal from {operation}, got {err:?}");
            };
            assert!(message.starts_with(operation), "{message}");
            assert!(message.contains("`QuietRow`"), "{message}");
            assert!(message.contains("#[model(events)]"), "{message}");
        }

        #[tokio::test]
        async fn emitters_refuse_a_proxy_before_building_its_payload() {
            let mut ctx = unconnected_context().await;
            let err = emit_event(&mut ctx, &LedgerView, OutboxAction::Create)
                .await
                .expect_err("a proxy builds no event of its own");
            assert_proxy_refused(err, "emit_event");
            let err = emit_events_batch(&mut ctx, &[&LedgerView], OutboxAction::Save)
                .await
                .expect_err("a proxy builds no event of its own");
            assert_proxy_refused(err, "emit_events_batch");
            // Also when there is nothing to emit.
            let err = emit_save_events_batch::<LedgerView>(&mut ctx, &[])
                .await
                .expect_err("refused before the empty-input return");
            assert_proxy_refused(err, "emit_events_batch");
        }

        #[tokio::test]
        async fn emitters_refuse_a_model_without_events_before_building_its_payload() {
            let mut ctx = unconnected_context().await;
            let err = emit_event(&mut ctx, &QuietRow, OutboxAction::Delete)
                .await
                .expect_err("a model without events has no outbox");
            assert_silent_refused(err, "emit_event");
            let err = emit_save_events_batch(&mut ctx, &[&QuietRow])
                .await
                .expect_err("a model without events has no outbox");
            assert_silent_refused(err, "emit_events_batch");
            let err = emit_events_batch::<QuietRow>(&mut ctx, &[], OutboxAction::Create)
                .await
                .expect_err("refused before the empty-input return");
            assert_silent_refused(err, "emit_events_batch");
        }
    }

    #[test]
    fn outbox_action_as_sql_str_matches_spec() {
        assert_eq!(OutboxAction::Create.as_sql_str(), "create");
        assert_eq!(OutboxAction::Save.as_sql_str(), "save");
        assert_eq!(OutboxAction::Delete.as_sql_str(), "delete");
    }

    #[test]
    fn insert_sql_uses_caller_supplied_table() {
        // Caller is now responsible for `_outbox` suffix construction +
        // ident validation; `insert_sql` is a pure formatter.
        let sql = insert_sql("accounts_outbox");
        assert!(sql.contains("accounts_outbox"));
        assert!(sql.contains("row_id"));
        assert!(sql.contains("action"));
        assert!(sql.contains("payload"));
        assert!(sql.contains("$1"));
        assert!(sql.contains("$2"));
        assert!(sql.contains("$3"));
        assert!(
            sql.contains(&format!(
                "payload_version) VALUES ($1, $2, $3, {PAYLOAD_VERSION})"
            )),
            "every row is stamped with the payload version: {sql}"
        );
    }

    // build_notify_payload byte-shape tests. The receiver's decoder
    // depends on `kind` being a known enum variant and `id` being a
    // string, so a regression that widened the payload or reordered
    // keys would fail here.
    #[cfg(feature = "notify")]
    #[test]
    fn notify_payload_shape_create_byte_exact() {
        let payload = build_notify_payload(OutboxAction::Create, "12345");
        assert_eq!(payload, r#"{"kind":"create","id":"12345"}"#);
    }

    #[cfg(feature = "notify")]
    #[test]
    fn notify_payload_shape_save_byte_exact() {
        let payload = build_notify_payload(OutboxAction::Save, "67890");
        assert_eq!(payload, r#"{"kind":"save","id":"67890"}"#);
    }

    #[cfg(feature = "notify")]
    #[test]
    fn notify_payload_shape_delete_byte_exact() {
        let payload = build_notify_payload(OutboxAction::Delete, "abcdef-ghi");
        assert_eq!(payload, r#"{"kind":"delete","id":"abcdef-ghi"}"#);
    }

    #[cfg(feature = "notify")]
    #[test]
    fn notify_payload_round_trips_via_serde() {
        let payload = build_notify_payload(OutboxAction::Save, "99");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("payload must be valid JSON");
        assert_eq!(parsed["kind"], "save");
        assert_eq!(parsed["id"], "99");
    }

    #[cfg(feature = "notify")]
    #[test]
    fn notify_payload_escapes_special_chars_in_id() {
        // Defensive: PK types whose Display output contains double
        // quotes or backslashes must still produce valid JSON.
        // serde_json::json! handles this; raw format! would not.
        let payload = build_notify_payload(OutboxAction::Save, r#"id"with\quotes"#);
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("escaped payload must round-trip");
        assert_eq!(parsed["id"], r#"id"with\quotes"#);
    }

    /// The only outbox transport features in the manifest are the internal
    /// placeholders; no public feature may enable an unimplemented publisher.
    ///
    /// The manifest is parsed rather than string-scanned so a quoted TOML key
    /// cannot slip past the check.
    #[test]
    fn placeholder_publisher_features_are_internal_only() {
        use figment::{
            Figment,
            providers::{Format, Toml},
        };
        use std::collections::BTreeMap;

        let features: BTreeMap<String, Vec<String>> =
            Figment::from(Toml::string(include_str!("../../Cargo.toml")))
                .extract_inner("features")
                .expect("djogi manifest declares a [features] table");
        for transport in ["redis", "kafka", "nats"] {
            let public = format!("outbox-{transport}");
            let internal = format!("__unstable-outbox-{transport}");
            assert!(
                !features.contains_key(&public),
                "feature `{public}` must not be declared"
            );
            assert_eq!(
                features.get(&internal),
                Some(&vec!["outbox".to_string()]),
                "`{internal}` must exist and enable only `outbox`"
            );
        }
    }
}
