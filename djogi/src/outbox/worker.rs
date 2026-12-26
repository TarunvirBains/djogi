//! Outbox worker primitives.
//! These functions implement the consumer side of the transactional outbox
//! pattern. They are gated on the `outbox` cargo feature so adopters who only
//! write to the outbox (via `#[model(events)]`) do not pull in this module.
//! # State machine
//! ```text
//! pending ──claim_pending──► processing ──mark_published──► published
//!                                │
//!                                ├──mark_failed(retryable, retry_count < MAX_RETRY)──► pending
//!                                └──mark_failed(permanent OR retry_count >= MAX_RETRY)──► failed
//!
//! processing ──recover_stale (lease expired)──► pending
//!
//! pending / processing (older payload version) ──quarantine──► quarantined
//! ```
//! # Payload provenance
//! Every row a framework writer inserts carries
//! [`PAYLOAD_VERSION`] in `payload_version`.
//! A row with a lower version — written before the column existed (the
//! migration that adds it gives existing rows `0`), or by an older writer
//! still running against the upgraded table — has a payload of unknown
//! provenance: an earlier release could serialize a decrypted field into it.
//! No worker primitive hands such a row to a publisher:
//! - [`claim_pending`] claims only rows stamped with at least the current
//!   version and, in the same statement, moves older-version pending rows
//!   to `quarantined`;
//! - [`recover_stale`] returns an expired lease stamped with at least the
//!   current version to `pending` but an older-version one to `quarantined`;
//! - a retry ([`mark_failed`]) returns a row to `pending`, where the claim
//!   gate applies again.
//!
//! Quarantined rows wait for an operator: [`quarantined_rows`] lists them
//! without their payloads, [`purge_unverified`] deletes every unverified row
//! of a table, and [`release_quarantined_insecurely`] re-queues the
//! quarantined rows of a table whose storage owner stores no column
//! encrypted at rest, once every quarantined payload is an object of the
//! columns the owner publishes today. The upgrade procedure in the outbox
//! guide walks through them.
//! # Failure reasons
//! `failed_reason` records [`PublishError::failure_reason`] — the failure class
//! and, for transient and permanent failures, the publisher's static reason —
//! never a provider error's text, which can quote the payload it was given.
//! # Retry budget
//! `MAX_RETRY_COUNT = 10` — if a retryable failure occurs ten or more times the
//! row transitions to `failed` terminally. This is a hard-coded constant rather
//! than a deployment configuration because retry budgets belong in the operator's
//! monitoring + alerting stack, not the framework. If the adopter needs a custom
//! budget they can wrap `mark_failed` in their own relay logic.
//! # Table name validation
//! Every function that accepts an `outbox_table` argument validates it before
//! embedding it in SQL. The remediation functions — [`quarantine_unverified`],
//! [`quarantined_rows`], [`purge_unverified`] and
//! [`release_quarantined_insecurely`] — take no table name: each names the
//! outbox by the events model that owns it. A valid identifier is: an ASCII letter or underscore as
//! the first byte, followed by ASCII alphanumerics or underscores, up to 63
//! bytes total. Anything that fails this check returns
//! `DjogiError::Db(DbError::other("invalid outbox table name: ..."))`.
//! Validation is done with byte-level checks — no regex engine is used or
//! permitted anywhere in this codebase.

use crate::context::DjogiContext;
use crate::error::DbError;
use crate::model::Model;
use crate::outbox::PAYLOAD_VERSION;
use crate::outbox::publisher::PublishError;
use crate::{DjogiError, HeerId};
use time::OffsetDateTime;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum number of retryable failures before a row becomes terminally failed.
/// Chosen as a round number large enough to absorb transient downstream
/// hiccups without letting poison-pill rows spin forever. Deployments that need
/// more or fewer retries should wrap `mark_failed` in their own relay loop that
/// provides a custom budget.
pub const MAX_RETRY_COUNT: i32 = 10;

// ---------------------------------------------------------------------------
// OutboxRow
// ---------------------------------------------------------------------------

/// A claimed outbox row, returned by [`claim_pending`].
/// The fields correspond to the outbox table's columns. The `id` here is the
/// outbox row's own primary key (not the application row's PK); use `row_id`
/// to correlate with the source table.
///
/// Only [`claim_pending`] constructs an `OutboxRow` (the type is
/// `#[non_exhaustive]`), and it claims only rows whose `payload_version` is
/// at least [`PAYLOAD_VERSION`], so the rows the relay hands a
/// [`Publisher`](crate::outbox::Publisher) carry such a version. That holds
/// for the relay's path, not for every call: a claimed row is `Clone` with
/// public fields, so code holding one can change them, and any code may
/// call `Publisher::publish` with a row it holds. The version is the
/// payload format a row is stamped with, not a record of who wrote the
/// payload: framework writers stamp it on insert, and
/// [`release_quarantined_insecurely`] re-stamps the reviewed rows it
/// releases. It does not verify the payload's content.
///
/// `Debug` shows the row's metadata and the payload's size, never the
/// payload itself.
#[derive(Clone)]
#[non_exhaustive]
pub struct OutboxRow {
    /// Primary key of the outbox row itself. Used by `mark_published` /
    /// `mark_failed` to target the exact row.
    pub id: HeerId,

    /// Primary key of the source application row that triggered this event,
    /// decoded as text so non-BIGINT source primary keys can flow through the
    /// worker without losing type information in the database.
    pub row_id: String,

    /// The CRUD action that produced this outbox entry. Matches the
    /// `OutboxAction::as_sql_str()` values: `"create"`, `"save"`, or `"delete"`.
    pub action: String,

    /// The event payload the writer built (see
    /// [`EventPayload`](crate::outbox::EventPayload)).
    pub payload: serde_json::Value,

    /// The event-payload version the writer recorded — at least
    /// [`PAYLOAD_VERSION`] for every claimed row.
    pub payload_version: i16,

    /// Wall-clock time the outbox row was inserted, in UTC.
    pub created_at: OffsetDateTime,
}

impl std::fmt::Debug for OutboxRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxRow")
            .field("id", &self.id)
            .field("row_id", &self.row_id)
            .field("action", &self.action)
            .field(
                "payload",
                &format_args!("<{} bytes>", self.payload.to_string().len()),
            )
            .field("payload_version", &self.payload_version)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// An outbox row held in quarantine, returned by [`quarantined_rows`].
///
/// Carries what a remediation needs to find the source row — never the
/// payload, whose provenance is unknown.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QuarantinedRow {
    /// Primary key of the outbox row itself.
    pub id: HeerId,
    /// Primary key of the source row the event describes, as text.
    pub row_id: String,
    /// The recorded action: `"create"`, `"save"` or `"delete"`.
    pub action: String,
    /// The payload version the row carries (below [`PAYLOAD_VERSION`]).
    pub payload_version: i16,
    /// Wall-clock time the outbox row was inserted, in UTC.
    pub created_at: OffsetDateTime,
}

// ---------------------------------------------------------------------------
// Identifier validation
// ---------------------------------------------------------------------------

/// Validate that `name` is safe to embed as an unquoted SQL identifier.
/// Validates the Postgres unquoted-identifier contract for the outbox
/// table name. Routes through [`crate::ident::check_user_supplied_ident`]
/// so the rules stay in lock-step with every other runtime ident check
/// AND so a caller cannot smuggle a `__djogi_*` framework-reserved
/// table name through the worker SQL embedding.
fn validate_table_ident(name: &str) -> Result<(), DjogiError> {
    use crate::ident::IdentError;
    crate::ident::check_user_supplied_ident(name, false).map_err(|e| {
        let msg = match e {
            IdentError::Empty | IdentError::TooLong { .. } => {
                format!("invalid outbox table name {name:?}: must be 1–63 bytes")
            }
            IdentError::BadFirst { .. } => format!(
                "invalid outbox table name {name:?}: first character must be an ASCII letter or underscore"
            ),
            IdentError::BadByte { byte, .. } => format!(
                "invalid outbox table name {name:?}: contains disallowed character '{}'",
                byte as char
            ),
            IdentError::Reserved => unreachable!("check_user_supplied_ident(reserved=false) cannot return Reserved"),
            IdentError::ReservedDjogiPrefix => format!(
                "invalid outbox table name {name:?}: starts with the framework-reserved \
                 `__djogi_` prefix; choose a different name"
            ),
        };
        DjogiError::Db(DbError::other(msg))
    })
}

// ---------------------------------------------------------------------------
// Worker primitives
// ---------------------------------------------------------------------------

/// Atomically claim up to `batch_size` pending outbox rows and return them.
/// Uses `FOR UPDATE SKIP LOCKED` inside a sub-`SELECT` so multiple concurrent
/// worker processes claim disjoint batches without coordination overhead.
/// Each claimed row transitions `pending → processing` and its `leased_until`
/// is set to `now() + lease_duration`, giving the caller a window in which to
/// publish before [`recover_stale`] can reclaim the row.
/// The claim is atomic: if the enclosing transaction rolls back, the rows
/// remain `pending`. Callers should therefore wrap their claim + publish cycle
/// in `atomic()` so a publish failure or crash does not leave orphaned
/// `processing` rows.
/// # Payload provenance
/// Only rows carrying at least [`PAYLOAD_VERSION`] are claimed; that filter
/// is what keeps an unverified payload from a publisher. The same statement
/// moves every pending row with a lower version to `quarantined`, so it
/// does not wait silently in `pending`. The claim and the quarantine are one
/// statement: a table the claim cannot run on — one without the outbox's
/// columns — is left unchanged.
/// # Parameters
/// - `outbox_table` — the bare table name (e.g. `"worker_outbox"`). Validated
///   before SQL embedding; returns an error if invalid.
/// - `batch_size` — maximum number of rows to claim in one call.
/// - `lease_duration` — how long the claimed rows are locked. Pass a value
///   long enough to cover the publish round-trip plus reasonable retry padding.
pub async fn claim_pending(
    ctx: &mut DjogiContext,
    outbox_table: &str,
    batch_size: u32,
    lease_duration: time::Duration,
) -> Result<Vec<OutboxRow>, DjogiError> {
    validate_table_ident(outbox_table)?;

    // `time::Duration` does not implement `postgres_types::ToSql` directly
    // (the `with-time-0_3` feature covers timestamps, not intervals). We embed
    // the whole-second count directly into the SQL string as an integer literal
    // so Postgres can parse it at planning time without any bind-parameter type
    // ambiguity. The value comes from `whole_seconds()` on a validated
    // `time::Duration`, not from user input, so direct embedding is safe.
    // `leased_until IS NULL OR leased_until <= now()` gates pending rows that
    // are still inside a retry backoff window (see `mark_failed`). Freshly
    // inserted rows have `leased_until = NULL` and claim immediately; rows that
    // were re-queued after a retryable failure have a `leased_until` in the
    // future that encodes their next-attempt time.
    //
    // The data-modifying CTE quarantines unverified pending rows in the same
    // statement. PostgreSQL plans the statement as a whole, so a table
    // without the claimed columns fails before either update writes, and
    // both updates read one snapshot and touch disjoint rows (their version
    // predicates differ).
    let lease_secs = lease_duration.whole_seconds();
    let sql = format!(
        "WITH quarantined AS ( \
            UPDATE {outbox_table} SET state = 'quarantined', leased_until = NULL \
            WHERE state = 'pending' AND payload_version < {PAYLOAD_VERSION} \
         ) \
         UPDATE {outbox_table} \
         SET state = 'processing', leased_until = now() + make_interval(secs => {lease_secs}) \
         WHERE id IN ( \
            SELECT id FROM {outbox_table} \
            WHERE state = 'pending' \
              AND payload_version >= {PAYLOAD_VERSION} \
              AND (leased_until IS NULL OR leased_until <= now()) \
            ORDER BY created_at \
            LIMIT $1 \
            FOR UPDATE SKIP LOCKED \
         ) \
         RETURNING id, row_id::text, action, payload, payload_version, created_at"
    );

    // batch_size is u32; i64::from is lossless (u32::MAX < i64::MAX).
    let batch_size_i64: i64 = i64::from(batch_size);
    let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&batch_size_i64];
    let rows = ctx.query_all(&sql, params).await?;

    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let id_raw: i64 = row
            .try_get(0)
            .map_err(|e| crate::pg::decode::decode_failure("id", &e))?;
        let row_id: String = row
            .try_get(1)
            .map_err(|e| crate::pg::decode::decode_failure("row_id", &e))?;
        let action: String = row
            .try_get(2)
            .map_err(|e| crate::pg::decode::decode_failure("action", &e))?;
        let payload: serde_json::Value = row
            .try_get(3)
            .map_err(|e| crate::pg::decode::decode_failure("payload", &e))?;
        let payload_version: i16 = row
            .try_get(4)
            .map_err(|e| crate::pg::decode::decode_failure("payload_version", &e))?;
        let created_at: OffsetDateTime = row
            .try_get(5)
            .map_err(|e| crate::pg::decode::decode_failure("created_at", &e))?;

        let id = HeerId::from_i64(id_raw).map_err(|_| {
            DjogiError::Db(DbError::other(
                "claim_pending: an outbox row id is not a valid HeerId",
            ))
        })?;

        result.push(OutboxRow {
            id,
            row_id,
            action,
            payload,
            payload_version,
            created_at,
        });
    }

    Ok(result)
}

/// Transition an outbox row from `processing` to `published` (terminal success).
/// After this call the row will never be claimed again. Callers should invoke
/// this only after the downstream publisher has confirmed delivery.
/// `row_id` here is the `id` column of the **outbox** row (the value in
/// `OutboxRow::id`), not the source application row's PK.
pub async fn mark_published(
    ctx: &mut DjogiContext,
    outbox_table: &str,
    row_id: HeerId,
) -> Result<(), DjogiError> {
    validate_table_ident(outbox_table)?;

    let sql = format!(
        "UPDATE {outbox_table} \
         SET state = 'published' \
         WHERE id = $1 AND state = 'processing'"
    );

    let id_raw = row_id.as_i64();
    let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&id_raw];
    ctx.execute(&sql, params).await?;
    Ok(())
}

/// Transition an outbox row from `processing` according to a failed publish.
/// - **Retryable** (a [`PublishError`] that
///   [`is_retryable`](PublishError::is_retryable)) **and below budget**: row
///   moves back to `pending`, `retry_count` increments by one, and
///   `leased_until` holds the next attempt back by an exponential backoff.
///   The next [`claim_pending`] after that picks it up again.
/// - **Permanent, or budget exhausted** (`retry_count >= MAX_RETRY_COUNT`):
///   row transitions to `failed` terminally.
///
/// `failed_reason` records [`PublishError::failure_reason`] — never a
/// provider error's text, which can quote the payload it was given.
/// `row_id` is the outbox row's own `id` (from `OutboxRow::id`).
pub async fn mark_failed(
    ctx: &mut DjogiContext,
    outbox_table: &str,
    row_id: HeerId,
    failure: &PublishError,
) -> Result<(), DjogiError> {
    validate_table_ident(outbox_table)?;
    let reason = failure.failure_reason();

    // First, fetch current retry_count so we can decide which branch to take.
    // We do this as a separate query rather than a single conditional UPDATE to
    // keep the SQL readable. The row is still in state='processing' so no
    // other worker can claim it during this window (they skip 'processing').
    let fetch_sql =
        format!("SELECT retry_count FROM {outbox_table} WHERE id = $1 AND state = 'processing'");
    let id_raw = row_id.as_i64();
    let fetch_params: &[&(dyn postgres_types::ToSql + Sync)] = &[&id_raw];
    let maybe_row = ctx.query_opt(&fetch_sql, fetch_params).await?;

    let current_retry: i32 = match maybe_row {
        Some(row) => row
            .try_get(0)
            .map_err(|e| crate::pg::decode::decode_failure("retry_count", &e))?,
        None => {
            // Row not found or not in 'processing' state — nothing to do.
            return Ok(());
        }
    };

    let transition_to_pending = failure.is_retryable() && current_retry < MAX_RETRY_COUNT;

    if transition_to_pending {
        // Retryable and within budget: return to pending, increment counter, and
        // schedule the next attempt with exponential backoff.
        // The backoff reuses `leased_until` as a "not claimable before" gate on
        // pending rows (see `claim_pending`, which filters out pending rows whose
        // `leased_until` is still in the future). This avoids a schema change.
        // Delay = 2^new_retry seconds, capped at 1024 (≈17 min). Base-2 doubling
        // starting at 2s for the first retry, 4s, 8s, … up to the cap at
        // retry_count = 10. Poison-pill rows hit the retry budget before the cap
        // becomes relevant in practice.
        let new_retry = current_retry.saturating_add(1);
        let shift = new_retry.clamp(0, 10) as u32;
        let backoff_secs: i64 = (1i64 << shift).min(1024);

        let sql = format!(
            "UPDATE {outbox_table} \
             SET state = 'pending', retry_count = retry_count + 1, \
                 leased_until = now() + make_interval(secs => {backoff_secs}), \
                 failed_reason = $2 \
             WHERE id = $1 AND state = 'processing'"
        );
        let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&id_raw, &reason];
        ctx.execute(&sql, params).await?;
    } else {
        // Non-retryable or budget exhausted: mark terminal failure.
        let sql = format!(
            "UPDATE {outbox_table} \
             SET state = 'failed', failed_reason = $2 \
             WHERE id = $1 AND state = 'processing'"
        );
        let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&id_raw, &reason];
        ctx.execute(&sql, params).await?;
    }

    Ok(())
}

/// Reset stale `processing` rows so they can be reclaimed.
/// A row is considered stale when its `leased_until` timestamp is more than
/// `stale_threshold` seconds in the past — i.e. the worker that claimed it
/// failed to call `mark_published` or `mark_failed` within the lease window
/// and the caller-supplied grace threshold has also elapsed. The grace window
/// avoids racing healthy workers whose lease has only just expired. This is
/// the crash-recovery path.
/// A stale row stamped with at least the current version returns to
/// `pending`; one with an older payload version — claimed by an older relay — moves to
/// `quarantined` instead, so recovery never re-queues it for publication.
/// Returns the number of rows moved out of `processing`.
/// # When to call this
/// Call `recover_stale` periodically (e.g. once per poll loop iteration) from
/// a separate context — not inside the same atomic scope as `claim_pending`.
/// This ensures that rows abandoned by crashed workers are available to the
/// next healthy claim.
pub async fn recover_stale(
    ctx: &mut DjogiContext,
    outbox_table: &str,
    stale_threshold: time::Duration,
) -> Result<u64, DjogiError> {
    validate_table_ident(outbox_table)?;

    // Same interval-embedding approach as claim_pending: embed the whole-second
    // count directly in the SQL string to avoid bind-parameter type ambiguity
    // with Postgres interval arithmetic.
    let threshold_secs = stale_threshold.whole_seconds();
    let sql = format!(
        "UPDATE {outbox_table} \
         SET state = CASE WHEN payload_version >= {PAYLOAD_VERSION} \
                          THEN 'pending' ELSE 'quarantined' END, \
             leased_until = NULL \
         WHERE state = 'processing' AND leased_until < now() - make_interval(secs => {threshold_secs})"
    );

    let params: &[&(dyn postgres_types::ToSql + Sync)] = &[];
    let count = ctx.execute(&sql, params).await?;
    Ok(count)
}

/// Move every `pending` or `processing` row of `M`'s outbox whose payload
/// version is below [`PAYLOAD_VERSION`] to `quarantined`, returning how many
/// moved.
///
/// [`claim_pending`] quarantines older-version pending rows on every call; run
/// this once during an upgrade — with the older relays stopped — to also
/// take the rows an older relay left in `processing` out of circulation and
/// to count what needs remediation. Rows already `published` or `failed`
/// are left as they are; [`purge_unverified`] removes them.
///
/// `M` names the outbox: the events model that owns its table. Call it from
/// a binary that links the application's models.
///
/// # Errors
/// [`DjogiError::Validation`] — before any SQL — when `M` is a proxy (the
/// error names the storage owner) or declares no events; a database error
/// when the statement fails.
pub async fn quarantine_unverified<M: Model>(ctx: &mut DjogiContext) -> Result<u64, DjogiError> {
    let outbox_table = events_owner_outbox::<M>("quarantine_unverified")?;
    let sql = format!(
        "UPDATE {outbox_table} SET state = 'quarantined', leased_until = NULL \
         WHERE state IN ('pending', 'processing') AND payload_version < {PAYLOAD_VERSION}"
    );
    ctx.execute(&sql, &[]).await
}

/// The `quarantined` rows of `M`'s outbox, oldest first, at most `limit` —
/// without their payloads.
///
/// A remediation reads them to find the source rows whose events it can
/// rebuild — for example, re-reading a row that still exists and emitting
/// a fresh event for its current state with
/// [`emit_event`](crate::outbox::emit_event) inside `atomic()` — before
/// disposing of the quarantined rows with [`purge_unverified`].
///
/// # Errors
/// [`DjogiError::Validation`] — before any SQL — when `M` is a proxy (the
/// error names the storage owner) or declares no events; a database error
/// when the query fails or a row does not decode.
pub async fn quarantined_rows<M: Model>(
    ctx: &mut DjogiContext,
    limit: u32,
) -> Result<Vec<QuarantinedRow>, DjogiError> {
    let outbox_table = events_owner_outbox::<M>("quarantined_rows")?;
    let sql = format!(
        "SELECT id, row_id::text, action, payload_version, created_at FROM {outbox_table} \
         WHERE state = 'quarantined' ORDER BY created_at, id LIMIT $1"
    );
    let limit = i64::from(limit);
    let rows = ctx.query_all(&sql, &[&limit]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id_raw: i64 = row
            .try_get(0)
            .map_err(|e| crate::pg::decode::decode_failure("id", &e))?;
        let id = HeerId::from_i64(id_raw).map_err(|_| {
            DjogiError::Db(DbError::other(
                "quarantined_rows: an outbox row id is not a valid HeerId",
            ))
        })?;
        out.push(QuarantinedRow {
            id,
            row_id: row
                .try_get(1)
                .map_err(|e| crate::pg::decode::decode_failure("row_id", &e))?,
            action: row
                .try_get(2)
                .map_err(|e| crate::pg::decode::decode_failure("action", &e))?,
            payload_version: row
                .try_get(3)
                .map_err(|e| crate::pg::decode::decode_failure("payload_version", &e))?,
            created_at: row
                .try_get(4)
                .map_err(|e| crate::pg::decode::decode_failure("created_at", &e))?,
        });
    }
    Ok(out)
}

/// Delete every row of `M`'s outbox whose payload version is below
/// [`PAYLOAD_VERSION`] — in any state, `published` and `failed` included —
/// returning how many were deleted.
///
/// This is the disposal step for payloads of unknown provenance: an earlier
/// release could have written a decrypted field into a payload, and the
/// row keeps that copy at rest whatever its state. Rows a framework writer
/// stamped with the current version are untouched. Export anything you must
/// keep for audit first, and note that deleting `delete` rows also removes
/// the tombstones a cache refresh would read from them.
///
/// `M` names the outbox, so no table other than an events model's outbox
/// can be purged.
///
/// # Errors
/// [`DjogiError::Validation`] — before any SQL — when `M` is a proxy (the
/// error names the storage owner) or declares no events; a database error
/// when the statement fails.
pub async fn purge_unverified<M: Model>(ctx: &mut DjogiContext) -> Result<u64, DjogiError> {
    let outbox_table = events_owner_outbox::<M>("purge_unverified")?;
    let sql = format!("DELETE FROM {outbox_table} WHERE payload_version < {PAYLOAD_VERSION}");
    ctx.execute(&sql, &[]).await
}

/// The outbox of `M`, the events model that owns its table, for
/// `operation` ([`crate::outbox::events_owner_outbox_table`]), checked for
/// embedding like every other outbox name.
fn events_owner_outbox<M: Model>(operation: &'static str) -> Result<String, DjogiError> {
    let outbox_table = crate::outbox::events_owner_outbox_table(
        operation,
        M::descriptor(),
        &M::__djogi_table_storage(),
    )?;
    validate_table_ident(&outbox_table)?;
    Ok(outbox_table)
}

/// Return the quarantined rows of `M`'s outbox to `pending`, stamped with
/// [`PAYLOAD_VERSION`], returning how many were released.
///
/// For a model that stores no field encrypted at rest, an earlier release
/// serialized its payload as this one does, so its quarantined events can
/// be published after an operator has reviewed them. The outbox belongs to
/// the table, not to one of the models mapping it, so `M` must be the
/// table's storage owner, and neither `M` nor any column of its table may be
/// encrypted at rest.
///
/// # Payload provenance
/// The release re-queues payloads as they are, so it first establishes
/// that each one has the shape the model publishes today: a JSON object
/// whose every key is a column of the table that `M` stores in plaintext
/// and does not exclude from its payload (`outbox = "ignore"`). A legacy
/// payload with any other key — a column the model no longer declares, which
/// an earlier release may have stored encrypted, a column now excluded from
/// the payload, or a key the model's serde attributes renamed — or one that
/// is not an object has a provenance the release cannot establish, so the
/// whole release is refused and no row changes. The check and the update
/// run as one statement, so a row quarantined concurrently is never
/// released unchecked. Rebuild such events from their source rows or purge
/// them ([`purge_unverified`]); purge as well when a column has come to
/// hold data you now treat as sensitive.
///
/// Every call is logged at `warn` level with its caller's location, and the
/// `_insecurely` suffix keeps every call site searchable.
///
/// # Errors
/// [`DjogiError::Validation`] — before any SQL — when `M` is a proxy (the
/// error names the storage owner), declares no events, or its table has a
/// column encrypted at rest: such a table's legacy payloads may carry
/// decrypted values and must be rebuilt from the source rows or purged,
/// never released. [`DjogiError::Validation`] after the check, with no row
/// changed, when a quarantined payload's provenance cannot be established;
/// the message counts the rows and never quotes a payload.
#[track_caller]
pub fn release_quarantined_insecurely<M: Model>(
    ctx: &mut DjogiContext,
) -> impl std::future::Future<Output = Result<u64, DjogiError>> + Send + '_ {
    let caller = std::panic::Location::caller();
    async move {
        let descriptor = M::descriptor();
        let storage = M::__djogi_table_storage();
        let outbox_table = check_releasable(descriptor, &storage)?;
        tracing::warn!(
            target: "djogi::outbox",
            model = descriptor.type_name,
            method = "release_quarantined_insecurely",
            caller = %caller,
            "releasing quarantined outbox rows for publication",
        );
        validate_table_ident(&outbox_table)?;
        let published = published_columns(descriptor);
        let sql = release_sql(&outbox_table);
        let row = ctx.query_one(&sql, &[&published]).await?;
        let unproven: i64 = row
            .try_get(0)
            .map_err(|e| crate::pg::decode::decode_failure("unproven", &e))?;
        let released: i64 = row
            .try_get(1)
            .map_err(|e| crate::pg::decode::decode_failure("released", &e))?;
        if unproven > 0 {
            let rows = if unproven == 1 { "row" } else { "rows" };
            return Err(DjogiError::Validation(format!(
                "{unproven} quarantined {rows} of `{outbox_table}` carry a payload that is not an \
                 object of the columns `{}` publishes, so its provenance cannot be established \
                 and nothing was released — rebuild those events from their source rows or purge \
                 them",
                descriptor.type_name
            )));
        }
        u64::try_from(released).map_err(|_| {
            DjogiError::Db(DbError::other(
                "release_quarantined_insecurely: the database returned a negative row count",
            ))
        })
    }
}

/// The statement [`release_quarantined_insecurely`] runs on `outbox_table`,
/// with the published column names bound as `$1`.
///
/// `unproven` counts the quarantined rows whose payload is not an object of
/// published columns, and the update runs only when there are none; both
/// read the statement's single snapshot. The object test guards the key
/// test through `CASE`, whose branches PostgreSQL evaluates only when
/// reached: `jsonb_object_keys` raises an error on a scalar or an array,
/// and the operands of `OR` may be evaluated in any order.
fn release_sql(outbox_table: &str) -> String {
    format!(
        "WITH unproven AS ( \
            SELECT count(*) AS n FROM {outbox_table} \
            WHERE state = 'quarantined' AND payload_version < {PAYLOAD_VERSION} \
              AND CASE WHEN jsonb_typeof(payload) = 'object' \
                       THEN EXISTS (SELECT 1 FROM jsonb_object_keys(payload) AS k(key) \
                                    WHERE NOT (k.key = ANY($1::text[]))) \
                       ELSE true END \
         ), released AS ( \
            UPDATE {outbox_table} \
            SET state = 'pending', payload_version = {PAYLOAD_VERSION}, leased_until = NULL \
            WHERE state = 'quarantined' AND payload_version < {PAYLOAD_VERSION} \
              AND (SELECT n FROM unproven) = 0 \
            RETURNING 1 \
         ) \
         SELECT (SELECT n FROM unproven), (SELECT count(*) FROM released)"
    )
}

/// The outbox [`release_quarantined_insecurely`] may release, refusing a
/// model that does not own its table, declares no events, or whose table
/// holds a column encrypted at rest.
fn check_releasable(
    descriptor: &crate::descriptor::ModelDescriptor,
    storage: &crate::storage_identity::TableStorage,
) -> Result<String, DjogiError> {
    let outbox_table = crate::outbox::events_owner_outbox_table(
        "release_quarantined_insecurely",
        descriptor,
        storage,
    )?;
    if descriptor
        .fields
        .iter()
        .any(|field| field.protected.is_some_and(|p| p.codec.is_some()))
        || crate::storage_identity::any_encrypted(storage.columns)
    {
        return Err(DjogiError::Validation(format!(
            "model `{}` stores fields encrypted at rest; its quarantined outbox rows may carry \
             decrypted values — rebuild its events from the source rows or purge them",
            descriptor.type_name
        )));
    }
    Ok(outbox_table)
}

/// The columns a payload of `descriptor`'s model may carry: every column it
/// stores in plaintext and does not exclude with `outbox = "ignore"`, under
/// its column name.
fn published_columns(descriptor: &crate::descriptor::ModelDescriptor) -> Vec<&'static str> {
    descriptor
        .fields
        .iter()
        .filter(|field| field.protected.is_none_or(|p| p.codec.is_none()) && !field.outbox_exclude)
        .map(|field| field.name)
        .collect()
}

// ---------------------------------------------------------------------------
// Unit tests — identifier validation (no DB required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_idents_pass() {
        assert!(validate_table_ident("worker_outbox").is_ok());
        assert!(validate_table_ident("accounts_outbox").is_ok());
        assert!(validate_table_ident("orders_outbox_v2").is_ok());
        assert!(validate_table_ident("_private").is_ok());
        assert!(validate_table_ident("a").is_ok());
    }

    #[test]
    fn empty_ident_rejected() {
        assert!(validate_table_ident("").is_err());
    }

    #[test]
    fn ident_over_63_bytes_rejected() {
        // 64 lowercase letters
        let long = "a".repeat(64);
        assert!(validate_table_ident(&long).is_err());
    }

    #[test]
    fn ident_exactly_63_bytes_ok() {
        let ok = "a".repeat(63);
        assert!(validate_table_ident(&ok).is_ok());
    }

    #[test]
    fn digit_first_byte_rejected() {
        assert!(validate_table_ident("1outbox").is_err());
    }

    #[test]
    fn hyphen_rejected() {
        assert!(validate_table_ident("worker-outbox").is_err());
    }

    #[test]
    fn dot_rejected() {
        assert!(validate_table_ident("schema.table").is_err());
    }

    #[test]
    fn space_rejected() {
        assert!(validate_table_ident("worker outbox").is_err());
    }

    #[test]
    fn djogi_reserved_prefix_rejected() {
        // Issue #82 — uniform reservation rule. The outbox worker is
        // an adopter-facing surface (the table name is computed from
        // a user model name in `outbox/mod.rs::emit_event` and could
        // be passed directly here in test fixtures). User-supplied SQL
        // identifier surfaces must not enter the framework-reserved
        // namespace; reject before SQL is composed.
        let err = validate_table_ident("__djogi_outbox").expect_err("must reject reserved prefix");
        let msg = err.to_string();
        assert!(msg.contains("`__djogi_` prefix"), "got: {msg}");
        // Bare prefix is also rejected (no suffix needed).
        assert!(validate_table_ident("__djogi_").is_err());
        // Adopter-derivative reservations stay legal.
        assert!(validate_table_ident("__myadopter_outbox").is_ok());
        // Single-underscore variants stay legal — the rule is the
        // exact double-underscore prefix.
        assert!(validate_table_ident("_djogi_outbox").is_ok());
    }

    #[test]
    fn claim_pending_batch_size_cast_u32_to_i64_is_lossless() {
        // u32::MAX must round-trip through i64 without any bit loss.
        // i64::from(u32) is the form used in production — the From impl is
        // compile-time checked and makes widening intent explicit.
        let max_u32: u32 = u32::MAX;
        let as_i64: i64 = i64::from(max_u32);
        assert_eq!(as_i64, 4_294_967_295_i64);
    }

    #[test]
    fn outbox_row_debug_shows_no_payload() {
        let row = OutboxRow {
            id: HeerId::from_i64(7).expect("valid HeerId"),
            row_id: "42".to_owned(),
            action: "save".to_owned(),
            payload: serde_json::json!({ "email": "debug-canary@example.test" }),
            payload_version: PAYLOAD_VERSION,
            created_at: OffsetDateTime::UNIX_EPOCH,
        };
        let text = format!("{row:?} {row:#?}");
        assert!(
            !text.contains("debug-canary"),
            "`OutboxRow` `Debug` formats its payload"
        );
        assert!(text.contains("payload_version"), "{text}");
        assert!(text.contains("bytes"), "{text}");
    }

    mod release {
        use super::*;
        use crate::descriptor::{
            FieldDescriptor, FieldSqlType, ModelDescriptor, PkType, ProtectedFieldMetadata,
            RedactionPolicy, RetentionLabel, Sensitivity, field_descriptor, model_descriptor,
        };
        use crate::storage_identity::{StorageColumn, TableStorage};

        static PLAIN_FIELDS: [FieldDescriptor; 2] = [
            field_descriptor("label", FieldSqlType::Text, false),
            FieldDescriptor {
                outbox_exclude: true,
                ..field_descriptor("note", FieldSqlType::Text, false)
            },
        ];
        static ENCRYPTED_FIELDS: [FieldDescriptor; 2] = [
            field_descriptor("label", FieldSqlType::Text, false),
            FieldDescriptor {
                protected: Some(ProtectedFieldMetadata {
                    sensitivity: Sensitivity::Secret,
                    rationale: "test",
                    redaction: RedactionPolicy::None,
                    codec: Some("aes256_gcm_v1"),
                    retention: RetentionLabel::Standard,
                }),
                ..field_descriptor("token", FieldSqlType::Bytea, false)
            },
        ];
        static PLAIN_COLUMNS: [StorageColumn; 2] = [
            StorageColumn::new("label", None, false),
            StorageColumn::new("note", None, false),
        ];
        static ENCRYPTED_COLUMNS: [StorageColumn; 2] = [
            StorageColumn::new("label", None, false),
            StorageColumn::new("token", Some("aes256_gcm_v1"), false),
        ];
        static PLAIN_EVENTS: ModelDescriptor = ModelDescriptor {
            has_outbox: true,
            ..model_descriptor("PlainEvents", "plain_events", PkType::HeerId, &PLAIN_FIELDS)
        };
        static ENCRYPTED_EVENTS: ModelDescriptor = ModelDescriptor {
            has_outbox: true,
            ..model_descriptor(
                "EncryptedEvents",
                "encrypted_events",
                PkType::HeerId,
                &ENCRYPTED_FIELDS,
            )
        };
        static LABEL_FIELD: [FieldDescriptor; 1] =
            [field_descriptor("label", FieldSqlType::Text, false)];
        static LABEL_COLUMN: [StorageColumn; 1] = [StorageColumn::new("label", None, false)];
        static NO_EVENTS: ModelDescriptor =
            model_descriptor("NoEvents", "no_events", PkType::HeerId, &LABEL_FIELD);
        /// An events proxy of `EncryptedEvents` mapping only its plain
        /// column: its own fields are plain, its table is not.
        static PLAIN_PROXY: ModelDescriptor = ModelDescriptor {
            has_outbox: true,
            proxy_for: Some("EncryptedEvents"),
            ..model_descriptor(
                "EncryptedLabel",
                "encrypted_events",
                PkType::HeerId,
                &LABEL_FIELD,
            )
        };

        const fn owned(model: &'static str, columns: &'static [StorageColumn]) -> TableStorage {
            TableStorage::new(model, "t", columns)
        }

        #[test]
        fn only_plain_events_models_can_release_quarantined_rows() {
            assert!(check_releasable(&PLAIN_EVENTS, &owned("PlainEvents", &PLAIN_COLUMNS)).is_ok());
            let err = check_releasable(
                &ENCRYPTED_EVENTS,
                &owned("EncryptedEvents", &ENCRYPTED_COLUMNS),
            )
            .expect_err("encrypted");
            assert!(
                matches!(&err, DjogiError::Validation(msg) if msg.contains("`EncryptedEvents`")),
                "{err}"
            );
            let err = check_releasable(&NO_EVENTS, &owned("NoEvents", &LABEL_COLUMN))
                .expect_err("no events");
            assert!(
                matches!(&err, DjogiError::Validation(msg) if msg.contains("declares no events")),
                "{err}"
            );
        }

        #[test]
        fn only_the_storage_owner_can_release_its_tables_rows() {
            // The proxy's own fields are plain, but the outbox is its
            // encrypted owner's.
            let storage =
                TableStorage::new("EncryptedLabel", "encrypted_events", &ENCRYPTED_COLUMNS)
                    .owned_by("EncryptedEvents", true);
            let err = check_releasable(&PLAIN_PROXY, &storage).expect_err("proxy");
            assert!(
                matches!(&err, DjogiError::Validation(msg)
                    if msg.contains("storage owner `EncryptedEvents`")),
                "{err}"
            );
            // An owner is judged by every column of its table, not only the
            // fields its descriptor lists.
            let err = check_releasable(&PLAIN_EVENTS, &owned("PlainEvents", &ENCRYPTED_COLUMNS))
                .expect_err("encrypted table");
            assert!(
                matches!(&err, DjogiError::Validation(msg) if msg.contains("encrypted at rest")),
                "{err}"
            );
        }

        #[test]
        fn an_outbox_is_named_by_the_events_model_that_owns_it() {
            assert_eq!(
                crate::outbox::events_owner_outbox_table(
                    "purge_unverified",
                    &PLAIN_EVENTS,
                    &owned("PlainEvents", &PLAIN_COLUMNS),
                )
                .expect("an events owner"),
                "plain_events_outbox"
            );
            let storage =
                TableStorage::new("EncryptedLabel", "encrypted_events", &ENCRYPTED_COLUMNS)
                    .owned_by("EncryptedEvents", true);
            for (descriptor, storage, reason) in [
                (&PLAIN_PROXY, storage, "storage owner `EncryptedEvents`"),
                (
                    &NO_EVENTS,
                    owned("NoEvents", &LABEL_COLUMN),
                    "declares no events",
                ),
            ] {
                let err = crate::outbox::events_owner_outbox_table(
                    "purge_unverified",
                    descriptor,
                    &storage,
                )
                .expect_err("refused");
                assert!(
                    matches!(&err, DjogiError::Validation(msg)
                        if msg.contains(reason) && msg.contains("`purge_unverified`")),
                    "{err}"
                );
            }
        }

        #[test]
        fn a_payload_may_carry_only_published_columns() {
            assert_eq!(published_columns(&PLAIN_EVENTS), ["label"]);
            assert_eq!(published_columns(&ENCRYPTED_EVENTS), ["label"]);
        }

        #[test]
        fn only_an_object_payload_has_its_keys_read() {
            // `jsonb_object_keys` fails on a scalar or array payload, so the
            // key test runs only in the branch an object reaches: `CASE`
            // fixes that order, `OR` would not.
            let sql: String = release_sql("gate_outbox").split_whitespace().collect();
            assert!(
                sql.contains(
                    "ANDCASEWHENjsonb_typeof(payload)='object'THENEXISTS(SELECT1FROM\
                     jsonb_object_keys(payload)"
                ),
                "{sql}"
            );
            assert!(sql.contains("ELSEtrueEND"), "{sql}");
            assert!(!sql.contains("OREXISTS"), "{sql}");
        }
    }
}
