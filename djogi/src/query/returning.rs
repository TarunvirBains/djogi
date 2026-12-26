//! `ReturningPair<T>` — the public result type for PostgreSQL 18 `OLD`/`NEW`
//! `RETURNING` on `UPDATE` statements.
//! # PostgreSQL 18 background
//! PostgreSQL 18 extended `RETURNING` to support per-row old and new snapshots:
//! ```sql
//! UPDATE posts SET title = $1
//! RETURNING WITH (OLD AS __djogi_old, NEW AS __djogi_new)
//!   __djogi_old.id AS "o0", ...,
//!   __djogi_new.id AS "n0", ...
//! ```
//! `ReturningPair<T>` carries both snapshots as fully-typed model instances.
//! Djogi emits the projection using its `__djogi_` reserved namespace and
//! decodes both sides through
//! [`FromJoinedPgRow`](crate::pg::decode::FromJoinedPgRow) using aliases
//! `"__djogi_old__"` / `"__djogi_new__"` and stable `o0` / `n0` column aliases.
//! # Requires PostgreSQL 18 or later
//! Djogi's floor (PostgreSQL 19) always provides it. No fallback, CTE polyfill, or
//! trigger-backed emulation is provided — the native syntax is the only
//! supported path.
//! # Scope
//! `ReturningPair<T>` covers **UPDATE only**. DELETE exposes the old row as a
//! plain `T` (the `OLD` side only; the `NEW` side is absent by definition). INSERT
//! has no non-null `OLD` side in the normal case and is not modelled here; see
//! `Model::create` for the INSERT result type.
//! # Protected fields
//! Both `old` and `new` are ordinary model values holding every field decoded,
//! including the plaintext of fields encrypted at rest. The pair's `Debug`
//! output delegates to the model's, which prints encrypted fields as
//! `<redacted>`; a model with encrypted fields can derive `Serialize` only by
//! skipping them. Persisting or exporting the decrypted values themselves is the
//! application's responsibility.

/// A before/after snapshot pair returned by PostgreSQL 18 `OLD`/`NEW`
/// `RETURNING` on an `UPDATE` statement.
/// Both sides are non-null full-model instances decoded from the database:
/// `old` is the row's state immediately before the `UPDATE` (including any
/// `BEFORE UPDATE` trigger effects on the old values), and `new` is the state
/// after the `UPDATE` and all trigger effects.
/// # Usage
/// ```ignore
/// use djogi::prelude::*;
///
/// let pair = post.update_returning_pair(&mut ctx).await?;
/// // pair.old — what was in the database before the update.
/// // pair.new — what is in the database after the update.
/// assert!(pair.new.updated_at >= pair.old.updated_at);
/// ```
/// # Consuming `self`
/// [`Model::update_returning_pair`](crate::model::Model::update_returning_pair)
/// consumes `self`. This is intentional — the caller's in-memory value is stale
/// after the update, and ownership transfer at the type level prevents accidental
/// reuse. Use `pair.new` to continue working with the updated row.
/// # Bulk variant
/// For bulk updates see
/// [`UpdateStmt::execute_returning_pairs`](crate::query::update::UpdateStmt::execute_returning_pairs).
/// That method materializes one `ReturningPair<T>` per affected row into a
/// `Vec<ReturningPair<T>>` — read the rustdoc warning on that method about
/// unbounded memory consumption.
/// # Protected fields
/// Both sides hold every field decoded, including the plaintext of fields
/// encrypted at rest. `Debug` output redacts those fields (it delegates to
/// the model's generated `Debug`); the values themselves are application
/// data — persist or export them deliberately.
#[must_use = "inspect both old and new snapshots or explicitly drop the pair"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturningPair<T> {
    /// Row state immediately before the `UPDATE` (and any `BEFORE UPDATE`
    /// trigger effects on the old row).
    pub old: T,
    /// Row state after the `UPDATE` and all trigger effects — the value to
    /// continue working with.
    pub new: T,
}
