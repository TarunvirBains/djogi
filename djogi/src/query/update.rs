//! Bulk update — `QuerySet::update(|f| f.col.set(v))` + `QuerySet::delete`.
//! # What
//! [`UpdateAssignment`] is a single `SET column = value` leaf produced by
//! a typed field method. [`IntoAssignments`] is the closure-return shape — one
//! assignment or many — that [`QuerySet::update`] accepts. [`UpdateStmt`]
//! is the terminal-pending struct the builder returns; the actual `UPDATE`
//! runs when the caller invokes [`UpdateStmt::execute`] with an executor.
//! The sibling `.delete(...)` terminal lives on [`QuerySet`] directly rather
//! than going through an `UpdateStmt`-style intermediate — DELETE has no
//! payload to carry across a builder/terminal split, so it is wired the
//! same way [`QuerySet::fetch_all`] and friends are.
//! # Why the terminal split for UPDATE
//! `.update(|f| ...)` returns a pending [`UpdateStmt`] rather than a future
//! because the builder shape is symmetric with the read terminals
//! ([`QuerySet::fetch_all`] also takes the executor *at terminal time*,
//! not during builder accumulation). The intermediate type also lets
//! callers:
//! - **Log or inspect** the queued assignments before execution.
//! - **Retry** an UPDATE without re-running the filter closure. `UpdateStmt`
//!   is `Clone` because [`QuerySet`] is `Clone`; cloning the statement is
//!   exactly as cheap as cloning the underlying queryset.
//! - **Branch on short-circuit**: callers that already know a mutation is
//!   inert can avoid constructing it; otherwise mutation terminals run
//!   `validate_mutation_read_tail(...)` first (mirroring `insert_select.rs`),
//!   then short-circuit on pure `none()` / empty assignments.
//! # Constructor-only invariant on `UpdateAssignment`
//! Field methods construct assignments with macro-generated column names.
//! [`FieldRef::set`] and [`FieldRef::set_optional`] bind present values via
//! [`IntoFilterValue`]. Only an optional field can be cleared with
//! `set_optional(None)`, which emits a fixed SQL null literal.
//! Users who need `col = col + N`, `col = other_col`, or other
//! field-vs-field / arithmetic assignments reach for the expression
//! builder [`FieldRef::set_expr`]: it wraps an [`crate::expr::Expr<V>`]
//! IR tree into the same [`UpdateAssignment`] shape the literal `.set(v)`
//! produces. For richer SQL the emitter cannot express (`NOW() - interval
//! '1 day'`, `CASE WHEN ...` before Task 5 lands), the raw
//! `SqlAccumulator` escape hatch in [`crate::raw`] is still there.
//! # `updated_at = now()` stamping
//! The SQL emitter ([`build_update`]) always appends `updated_at = now()`
//! to the SET list. Both update terminals reject manual assignments to this
//! column and repeated targets before executing a query, including on
//! `QuerySet::none()`. This preserves parity with
//! the single-row [`crate::model::Model::save`] path, which also bumps
//! `updated_at` on every write. Users who need to preserve `updated_at`
//! across a bulk update reach for the raw escape hatch — same as any
//! other ORM layer that makes auditing hard to bypass.
//! # Mutation validation + `is_empty` short-circuit
//! UPDATE/DELETE terminals validate unsupported read-tail state first (same
//! contract as `insert_select.rs`), then honour `TASK6:empty_contract`.
//! A pure [`QuerySet::none`]-derived queryset (or a pure empty assignment
//! list, for UPDATE) still returns `Ok(0)` / empty output without issuing
//! SQL. The grep marker lives on the `is_empty` field in `queryset.rs`
//! if that field's shape ever changes, every terminal that honours it
//! surfaces through the marker.
//! [`build_update`]: crate::query::sql::build_update
//! [`FieldRef`]: crate::query::field::FieldRef
//! [`QuerySet`]: crate::query::queryset::QuerySet
#![allow(clippy::manual_async_fn)]

use crate::DjogiError;
use crate::context::DjogiContext;
use crate::model::Model;
use crate::outbox::OutboxAction;
use crate::pg::accumulator::as_params;
use crate::pg::decode::{FromJoinedPgRow, FromPgRow, decode_at};
use crate::query::condition::FilterValue;
use crate::query::field::{DjogiField, FieldRef, IntoFilterValue, IntoSqlField};
use crate::query::queryset::QuerySet;
use crate::query::returning::ReturningPair;
use crate::query::sql::{
    build_delete, build_delete_returning, build_update, build_update_returning_ids,
    build_update_returning_pairs,
};
use crate::query::terminal::auto_set_tenant;
use crate::transaction::EventWriteScope;
use std::future::Future;
use std::marker::PhantomData;

/// A typed `SET column = value` clause for a required or optional column.
/// # Invariants
/// Fields are `pub(crate)` so the only way to construct an
/// `UpdateAssignment` from outside this crate is through the typed field
/// methods. [`FieldRef::set`] and the present case of [`FieldRef::set_optional`]
/// use [`IntoFilterValue`] for a single value. An absent optional value
/// uses the SQL null literal. [`FieldRef::set_expr`] takes a typed `Expr<V>`.
/// The inner
/// `ExprNode` is crate-private, so supported code builds it through the
/// typed `Expr` constructors (the doc-hidden raw-fragment constructor is
/// code-generation support, outside the supported surface). `column` is
/// always a macro-baked `&'static str`.
/// # Target model
/// `M` is the model whose field produced the assignment. [`QuerySet::update`]
/// accepts only assignments for its own model, so an assignment built from
/// another model's field — even one with the same column name and value
/// type — is a compile error rather than a write of that model's value
/// shape into this model's column.
/// `Clone` and `Debug` are implemented by hand (no `M: Clone` / `M: Debug`
/// bound) so callers can log pending assignments and retry an
/// `UpdateStmt` without re-running the builder closure.
pub struct UpdateAssignment<M: Model> {
    /// SQL column name — macro-baked literal, never user input.
    pub(crate) column: &'static str,
    /// Assignment payload — either a projected literal or an IR tree.
    pub(crate) value: AssignmentValue,
    /// Target-model tag; never owns or borrows an `M`.
    pub(crate) _model: PhantomData<fn() -> M>,
}

impl<M: Model> Clone for UpdateAssignment<M> {
    fn clone(&self) -> Self {
        Self {
            column: self.column,
            value: self.value.clone(),
            _model: PhantomData,
        }
    }
}

impl<M: Model> std::fmt::Debug for UpdateAssignment<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateAssignment")
            .field("column", &self.column)
            .field("value", &self.value)
            .finish()
    }
}

/// The right-hand side of an `UpdateAssignment`.
/// `Literal` carries a single bind value (the shape). `Expr`
/// carries an IR node whose emission (`col = col + 1`, `col = other_col`,
/// arithmetic combinations) is handled by the expression emitter.
#[derive(Debug, Clone)]
pub(crate) enum AssignmentValue {
    /// A single bind or a SQL null literal, emitted via
    /// [`crate::query::sql::push_filter_value`].
    Literal(FilterValue),
    /// Expression IR — emitted via
    /// [`crate::expr::sql::emit_expr`]; the emitter recurses through
    /// arithmetic, field refs, and comparisons.
    Expr(crate::expr::node::ExprNode),
}

impl<M: Model> UpdateAssignment<M> {
    /// Internal constructor for literal assignments — called only by
    /// [`FieldRef::set`] and [`FieldRef::set_optional`]. Kept `pub(crate)` because the public-API path
    /// is the typed `FieldRef::set` surface; hand-building an assignment
    /// from downstream code would bypass the `V: IntoFilterValue` type
    /// check.
    pub(crate) fn new(column: &'static str, value: FilterValue) -> Self {
        Self {
            column,
            value: AssignmentValue::Literal(value),
            _model: PhantomData,
        }
    }

    /// Internal constructor for expression-backed assignments — called
    /// only by [`FieldRef::set_expr`]. The `ExprNode` tree is already
    /// `V`-safe at construction; the emitter walks it directly.
    pub(crate) fn new_expr(column: &'static str, node: crate::expr::node::ExprNode) -> Self {
        Self {
            column,
            value: AssignmentValue::Expr(node),
            _model: PhantomData,
        }
    }

    /// Internal accessor for the column name. Used by the SQL emitter
    /// ([`crate::query::sql::build_update`]) to render the SET clause.
    #[doc(hidden)]
    pub fn column(&self) -> &'static str {
        self.column
    }

    /// Internal accessor for the assignment payload. Used by the SQL
    /// emitter to dispatch between the literal-bind and expression-IR
    /// emission paths.
    #[doc(hidden)]
    pub(crate) fn value(&self) -> &AssignmentValue {
        &self.value
    }
}

/// Typed constructor — `field.set(value)` produces a single
/// [`UpdateAssignment`] that slots into the closure passed to
/// [`QuerySet::update`].
/// Mirrors the `V: IntoFilterValue` bound every other [`FieldRef`] lookup
/// method uses, so newtype columns and string-like types compose the same
/// way they do in `.eq` / `.gte` / `.in_list`.
/// ```ignore
/// Post::objects()
///     .filter(|f| f.published().eq(true))
///     .update(|f| f.view_count().set(999i32))
///     .execute(&mut ctx).await?;
/// ```
impl<M: Model, V: IntoFilterValue> FieldRef<M, V> {
    /// Build a typed `SET column = value` assignment for
    /// [`QuerySet::update`].
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn set(self, value: V) -> UpdateAssignment<M> {
        UpdateAssignment::new(self.column(), value.into_filter_value())
    }
}

impl<M: Model, V: IntoFilterValue> FieldRef<M, Option<V>> {
    /// Assign a nullable column in a typed bulk update.
    /// A present value uses the same binding as a non-nullable field.
    /// An absent value emits SQL `NULL` without consuming a bind parameter.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn set_optional(self, value: Option<V>) -> UpdateAssignment<M> {
        UpdateAssignment::new(
            self.column(),
            value.map_or(FilterValue::Null, IntoFilterValue::into_filter_value),
        )
    }
}

impl<M: Model, V: IntoFilterValue> DjogiField<M, Option<V>> {
    /// Assign or clear a nullable field inside [`crate::query::QuerySet::update`].
    /// See [`FieldRef::set_optional`] for binding behavior.
    ///
    /// ```compile_fail
    /// use djogi::{model::Model, query::DjogiField};
    /// fn required<M: Model>(field: DjogiField<M, String>) {
    ///     field.set_optional(None);
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use djogi::{model::Model, query::DjogiField};
    /// fn wrong_value<M: Model>(field: DjogiField<M, Option<i32>>) {
    ///     field.set_optional(Some("not an integer"));
    /// }
    /// ```
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn set_optional(self, value: Option<V>) -> crate::query::update::UpdateAssignment<M> {
        self.into_sql_field().set_optional(value)
    }
}

/// Expression-backed assignment builder — `field.set_expr(Expr<V>)`
/// produces an [`UpdateAssignment`] whose SQL right-hand side is the
/// compiled IR tree rather than a single bind.
/// Typical call sites:
/// ```ignore
/// // col = col + 1
/// Account::objects()
///     .update(|f| f.balance().set_expr(f.balance().as_expr() + Expr::literal(1i64)))
///     .execute(&mut ctx).await?;
///
/// // col = other_col  (field-vs-field copy)
/// Account::objects()
///     .update(|f| f.balance().set_expr(f.overdraft_limit().as_expr()))
///     .execute(&mut ctx).await?;
/// ```
/// The `V: IntoFilterValue` bound is kept for symmetry with
/// [`FieldRef::set`] — both entry points flow through the same typed
/// surface, and the `ExprNode` tree has already committed to a value
/// type by the time the user reaches this method.
impl<M: Model, V: IntoFilterValue> FieldRef<M, V> {
    /// Build an expression-backed `SET column = <expr>` assignment for
    /// [`QuerySet::update`]. `<expr>` composes field references,
    /// arithmetic, and literals via the [`crate::expr::Expr<V>`] IR.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn set_expr(self, expr: crate::expr::Expr<V>) -> UpdateAssignment<M> {
        UpdateAssignment::new_expr(self.column(), expr.node)
    }

    /// Build a column-to-column copy assignment: `SET self = other`.
    /// Sugar for `self.set_expr(other.as_expr())`. Both sides must be
    /// refs on the same model `M` with matching value type `V` — the
    /// type system enforces this at compile time. Both `self` and
    /// `other` are taken by value because [`FieldRef`] is `Copy`.
    /// # Example
    /// ```ignore
    /// // Reset each account's working_balance to its confirmed_balance.
    /// Account::objects()
    ///     .filter(|f| f.needs_reset().eq(true))
    ///     .update(|f| f.working_balance().set_field(f.confirmed_balance()))
    ///     .execute(&mut ctx).await?;
    /// ```
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn set_field(self, other: FieldRef<M, V>) -> UpdateAssignment<M> {
        UpdateAssignment::new_expr(self.column(), other.as_expr().node)
    }
}

/// Numeric-column arithmetic assignments — `increment(amount)` and
/// `decrement(amount)` emit `SET col = col + $n` and `SET col = col - $n`
/// respectively.
/// The `V: Numeric` bound is the same sealed trait that gates
/// [`crate::expr::Expr<V>`] arithmetic (`+`, `-`, `*`, `/`). Djogi's
/// [`crate::expr::arithmetic::Numeric`] is sealed to the framework-blessed
/// numeric types: `i16`, `i32`, `i64`, `f32`, `f64`, and
/// `time::Duration`. Calling `increment` / `decrement` on a non-numeric
/// field type is a compile error.
/// The additional `Into<crate::expr::Expr<V>>` bound lets
/// [`crate::expr::Expr::literal`] wrap `amount` into the expression IR;
/// every `Numeric` type has a matching `From<V> for Expr<V>` impl so
/// this bound is always satisfied alongside `Numeric`.
/// # Examples
/// ```ignore
/// use djogi::prelude::*;
///
/// // Increment a post's view count by 1.
/// Post::objects()
///     .filter(|f| f.id().eq(post_id))
///     .update(|f| f.view_count().increment(1i32))
///     .execute(&mut ctx).await?;
///
/// // Deduct a withdrawal amount from an account balance.
/// Account::objects()
///     .filter(|f| f.id().eq(account_id))
///     .update(|f| f.balance().decrement(withdrawal_amount))
///     .execute(&mut ctx).await?;
/// ```
impl<M: Model, V> FieldRef<M, V>
where
    V: IntoFilterValue + crate::expr::arithmetic::Numeric + Into<crate::expr::Expr<V>>,
{
    /// Build `SET col = col + amount` — emits `col = col + $n` in SQL.
    /// `amount` is bound as a positional parameter (`$n`), not inlined.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn increment(self, amount: V) -> UpdateAssignment<M> {
        let expr = self.as_expr() + crate::expr::Expr::literal(amount);
        UpdateAssignment::new_expr(self.column(), expr.node)
    }

    /// Build `SET col = col - amount` — emits `col = col - $n` in SQL.
    /// `amount` is bound as a positional parameter (`$n`), not inlined.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn decrement(self, amount: V) -> UpdateAssignment<M> {
        let expr = self.as_expr() - crate::expr::Expr::literal(amount);
        UpdateAssignment::new_expr(self.column(), expr.node)
    }
}

impl<M: Model> FieldRef<M, crate::Interval> {
    /// Build `SET col = col + amount` — emits `col = col + $n` in SQL.
    /// `amount` is bound as a positional parameter (`$n`), not inlined.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn increment(self, amount: crate::Interval) -> UpdateAssignment<M> {
        let expr = self.as_expr() + crate::expr::Expr::literal(amount);
        UpdateAssignment::new_expr(self.column(), expr.node)
    }

    /// Build `SET col = col - amount` — emits `col = col - $n` in SQL.
    /// `amount` is bound as a positional parameter (`$n`), not inlined.
    #[must_use = "assignments are lazy — drop one and the SET clause is silently omitted"]
    pub fn decrement(self, amount: crate::Interval) -> UpdateAssignment<M> {
        let expr = self.as_expr() - crate::expr::Expr::literal(amount);
        UpdateAssignment::new_expr(self.column(), expr.node)
    }
}

/// Closure-return shape for [`QuerySet::update`]. The closure can return
/// a single [`UpdateAssignment`] or a `Vec<UpdateAssignment>` — this trait
/// bridges both so the user writes the natural thing at the call site.
/// Sealed-by-convention: only the two provided impls (`UpdateAssignment<M>`
/// and `Vec<UpdateAssignment<M>>`) exist, and there is no public trait
/// method that a downstream impl would add value beyond. Users do not
/// implement this trait by hand. `M` is the model being updated: an
/// assignment for another model does not implement `IntoAssignments<M>`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a set of update assignments for `{M}`",
    label = "expected assignments built from `{M}`'s own fields",
    note = "an assignment carries the model whose field built it; build it from the \
            `{M}` field handle the update closure receives"
)]
pub trait IntoAssignments<M: Model> {
    /// Flatten `self` into the ordered list of assignments the UPDATE
    /// emitter renders as `SET col = $n, col = $n, ...`.
    fn into_assignments(self) -> Vec<UpdateAssignment<M>>;
}

impl<M: Model> IntoAssignments<M> for UpdateAssignment<M> {
    fn into_assignments(self) -> Vec<UpdateAssignment<M>> {
        vec![self]
    }
}

impl<M: Model> IntoAssignments<M> for Vec<UpdateAssignment<M>> {
    fn into_assignments(self) -> Vec<UpdateAssignment<M>> {
        self
    }
}

/// Terminal-pending bulk update. [`UpdateStmt::execute`] emits the
/// `UPDATE` and returns the affected row count.
/// The struct is `Clone` because [`QuerySet`] is `Clone` — both fields
/// are cheap structural vectors, so cloning an `UpdateStmt` to retry a
/// transient failure (deadlock, serialization error) is a constant-time
/// operation that does not re-run the user's builder closure.
/// `Clone` / `Debug` are hand-rolled (not derived) so they do not
/// require `T: Clone` / `T: Debug` — `UpdateStmt` never owns or borrows
/// a `T`, it only carries a `PhantomData<fn() -> T>` tag, mirroring the
/// pattern on [`QuerySet<T>`].
#[must_use = "UpdateStmt is inert — call .execute(ctx) to run the UPDATE"]
pub struct UpdateStmt<T: Model> {
    /// The accumulated queryset — contributes the `WHERE` clause and the
    /// `is_empty` short-circuit flag.
    pub(crate) qs: QuerySet<T>,
    /// The `SET col = $n, ...` payload built by the closure the user
    /// passed to [`QuerySet::update`].
    pub(crate) assignments: Vec<UpdateAssignment<T>>,
    /// Covariant `T` tag — matches [`QuerySet<T>`]'s variance so an
    /// `UpdateStmt<T>` composes with the same `Send + Sync` story.
    pub(crate) _m: PhantomData<fn() -> T>,
}

impl<T: Model> Clone for UpdateStmt<T> {
    fn clone(&self) -> Self {
        UpdateStmt {
            qs: self.qs.clone(),
            assignments: self.assignments.clone(),
            _m: PhantomData,
        }
    }
}

impl<T: Model> std::fmt::Debug for UpdateStmt<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateStmt")
            .field("table", &T::table_name())
            .field("qs", &self.qs)
            .field("assignments", &self.assignments)
            .finish()
    }
}

impl<T: Model> UpdateStmt<T> {
    /// Validate the statement's filter and assignments against columns
    /// encrypted at rest: an encrypted column is refused as an assignment
    /// target in every form (literal, expression, copy), and as an
    /// operand of an assignment expression.
    fn check_operands(&self) -> Result<(), crate::query::ProtectedOperandError> {
        crate::query::protected::check_queryset(&self.qs)?;
        crate::query::protected::check_assignments(
            &crate::query::protected::OperandScope::of::<T>(),
            &self.assignments,
        )
    }

    /// Validate the complete statement the way `terminal` does before it
    /// runs: encrypted-column operands, unsupported queryset modifiers,
    /// explicit `updated_at` assignments and repeated targets. Both update
    /// terminals call this before tenant setup, the cache-aware path and
    /// either SQL emitter; the generated `bulk_update` wrappers call it
    /// before their empty-input return and before any row-security
    /// statement, so a refused statement fails for every input. Only
    /// macro-provided column names belong in its diagnostics.
    #[doc(hidden)]
    pub fn __validate(&self, terminal: &str) -> Result<(), DjogiError> {
        self.check_operands()?;
        self.qs.validate_mutation_read_tail(terminal)?;
        let mut targets = std::collections::HashSet::new();
        for assignment in &self.assignments {
            let column = assignment.column;
            if column.eq_ignore_ascii_case("updated_at") {
                return Err(DjogiError::Validation(format!(
                    "{terminal} automatically sets `updated_at`. Remove the explicit assignment."
                )));
            }
            if self.assignments.len() > 1 && !targets.insert(crate::ident::unquoted_key(column)) {
                return Err(DjogiError::Validation(format!(
                    "{terminal} assigns column `{column}` more than once"
                )));
            }
        }
        Ok(())
    }

    /// Run the accumulated UPDATE and return the affected row count.
    /// Validation checks unsupported query modifiers, explicit `updated_at`
    /// assignments and duplicate column targets before inert paths short-circuit.
    /// Short-circuits to `Ok(0)` when either:
    /// - The underlying queryset is `QuerySet::none()`-derived
    ///   (`is_empty()` is `true`), or
    /// - The closure produced zero assignments — `UPDATE ... SET ...`
    ///   with an empty SET list is a Postgres syntax error, so the
    ///   short-circuit here is both a contract shortcut and a safety
    ///   rail.
    ///   Takes `&mut DjogiContext`, matching [`QuerySet::fetch_all`] /
    ///   [`QuerySet::count`] — the same call site works against a pool-
    ///   backed context or a transaction-backed one post-Phase-4 retrofit.
    ///   Returns `u64` — the row-count from `tokio_postgres`'s
    ///   `CommandTag::rows_affected()`. Postgres' UPDATE rowcount is
    ///   non-negative by definition, so there is no sign conversion at
    ///   the call site.
    /// # Cache invalidation
    /// For macro-backed models with a registered Punnu, transaction-backed bulk
    /// updates collect affected primary keys internally with `UPDATE ... RETURNING
    /// <pk>` and enqueue one `on_commit` invalidation callback. Warmed entries are
    /// evicted after commit and preserved after rollback.
    /// The public return type remains `u64`. Pool-backed contexts keep the
    /// existing row-count fast path; wrap the call in `atomic(...)` when bulk cache
    /// invalidation must be commit/rollback-aware.
    /// # Events
    /// For a `#[model(events)]` model the update returns every changed row
    /// and publishes one `Save` event per row, built from its returned
    /// image — it runs as [`execute_returning_pairs`](Self::execute_returning_pairs)
    /// and returns the number of rows — so a count-only update never
    /// changes rows without their events. On a proxy whose table's storage
    /// owner publishes events it fails with
    /// [`DjogiError::ProxyEventWrite`] before any SQL, also for an empty
    /// statement: the proxy cannot build the owner's events.
    pub fn execute<'ctx>(
        self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl Future<Output = Result<u64, DjogiError>> + Send + 'ctx
    where
        T: 'ctx,
    {
        async move {
            // Event policy first: a proxy of an events owner is refused
            // before validation, SQL or the empty-input return.
            let publishes = crate::outbox::write_publishes_events::<T>("queryset update")?;
            self.__validate("update")?;
            // TASK6:empty_contract — runs AFTER validation (see
            // insert_select.rs validate-then-short-circuit contract):
            // structural-none queryset OR empty assignment list returns
            // `Ok(0)` without touching the DB.
            // The assignment-list branch is load-bearing: a closure that
            // produces `vec![]` would otherwise lead to
            // `UPDATE <table> SET, updated_at = now WHERE ...`, which
            // Postgres rejects with a syntax error. Short-circuiting here
            // keeps the user's call site free of "why did this panic?"
            // and matches the structural-empty contract on `QuerySet::none()`.
            if self.qs.is_empty() || self.assignments.is_empty() {
                return Ok(0);
            }
            // An events model publishes a `Save` event per changed row, so
            // its update returns every changed row (see
            // `execute_returning_pairs`) instead of only counting them.
            if publishes {
                return T::__djogi_update_emitting_events(self, ctx).await;
            }
            auto_set_tenant::<T>(ctx).await?;
            if T::__djogi_should_collect_bulk_update_ids(ctx) {
                // Transaction-backed + Punnu registered: collect affected IDs for deferred invalidation.
                let acc = build_update_returning_ids(&self.qs, &self.assignments)
                    .map_err(crate::DjogiError::from)?;
                let pk_column = T::descriptor().pk_column().expect(
                    "Model implementations with CRUD support must expose a primary-key column",
                );
                let (sql, binds) = acc.into_parts();
                let params = as_params(&binds);
                // NOTE: loads all affected PKs into memory (unbounded allocation).
                // Operators with large matched sets should batch updates via
                // scoped filters. See docs/guide/queries.md for guidance.
                let rows = ctx.query_all(&sql, &params).await?;

                let mut ids = Vec::with_capacity(rows.len());
                for row in &rows {
                    ids.push(decode_at::<T::Pk>(row, 0, pk_column)?);
                }

                let rows_affected = ids.len() as u64;
                <T as Model>::__djogi_enqueue_bulk_on_save_cache_invalidation(ctx, ids)?;
                Ok(rows_affected)
            } else {
                // Pool-backed or no Punnu: keep the existing fast row-count path.
                let acc =
                    build_update(&self.qs, &self.assignments).map_err(crate::DjogiError::from)?;
                let (sql, binds) = acc.into_parts();
                let params = as_params(&binds);
                let rows_affected = ctx.execute(&sql, &params).await?;
                Ok(rows_affected)
            }
        }
    }

    /// Run the accumulated UPDATE and return a before/after snapshot pair for
    /// every affected row.
    /// Uses PostgreSQL 18 `RETURNING WITH (OLD AS __djogi_old, NEW AS
    /// __djogi_new)` to retrieve both row images in a single round-trip. The
    /// rows are decoded using [`FromJoinedPgRow`] with the `"__djogi_old__"`
    /// and `"__djogi_new__"` prefixes.
    /// # Short-circuits
    /// Validation checks unsupported query modifiers, explicit `updated_at`
    /// assignments and duplicate column targets before inert paths short-circuit.
    /// Returns `Ok(Vec::new())` without issuing any SQL when:
    /// - The underlying queryset is `QuerySet::none()`-derived.
    /// - The assignment list is empty (an UPDATE with an empty SET list is a
    ///   Postgres syntax error).
    /// # Warning — unbounded materialization
    /// This method loads **one `ReturningPair<T>` per affected row** into memory.
    /// On large tables or unfiltered updates this can exhaust available memory.
    /// Narrow the queryset with `.filter(...)` before calling
    /// `execute_returning_pairs`, or process rows in application-level chunks
    /// using multiple filtered update passes.
    /// # Protected fields
    /// Both `old` and `new` hold every field decoded, including the
    /// plaintext of fields encrypted at rest. `Debug` output redacts those
    /// fields (the model's generated `Debug` prints them as `<redacted>`);
    /// the values themselves are application data — persist or export them
    /// deliberately.
    /// # Requires PostgreSQL 18 or later
    /// Djogi's floor (PostgreSQL 19) always provides it. No fallback or
    /// polyfill is provided for older PostgreSQL versions.
    /// # Hooks, outbox, and cache invalidation
    /// Lifecycle hooks are **not** run for this bulk path:
    /// `before_save`/`after_save` do not fire per row.
    /// For `#[model(events)]` models, this method emits one `Save` outbox row
    /// per returned `pair.new` payload using a batched insert path, and the
    /// update, its outbox rows and its notifications run in one
    /// framework-owned transaction (pool-backed context) or savepoint
    /// (inside a transaction), so they commit together or not at all. On a
    /// proxy whose table's storage owner publishes events it fails with
    /// [`DjogiError::ProxyEventWrite`] before any SQL.
    /// Cache invalidation is enqueued once per bulk statement with
    /// `InvalidationReason::OnSave` via `ctx.on_commit`, invalidating every
    /// returned `pair.new` primary key after commit and preserving warmed entries
    /// after rollback.
    pub fn execute_returning_pairs<'ctx>(
        self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl Future<Output = Result<Vec<ReturningPair<T>>, DjogiError>> + Send + 'ctx
    where
        T: FromPgRow + FromJoinedPgRow + 'ctx,
    {
        async move {
            let publishes = crate::outbox::write_publishes_events::<T>("execute_returning_pairs")?;
            self.__validate("execute_returning_pairs")?;
            // TASK6:empty_contract — runs AFTER validation (see
            // insert_select.rs validate-then-short-circuit contract):
            // structural-none queryset OR empty assignment list returns an
            // empty vector without touching the DB.
            if self.qs.is_empty() || self.assignments.is_empty() {
                return Ok(Vec::new());
            }
            if publishes {
                // The update, its events and its notifications commit
                // together or not at all.
                let mut scope = EventWriteScope::open(ctx).await?;
                let outcome =
                    EventWriteScope::catch(update_returning_pairs(&self, scope.context())).await;
                return scope.finish(outcome).await;
            }
            update_returning_pairs(&self, ctx).await
        }
    }
}

/// The body of [`UpdateStmt::execute_returning_pairs`] after validation:
/// run the update, decode both images of every changed row, publish one
/// `Save` event per new image (a no-op for a model without events) and
/// enqueue the cache invalidation.
async fn update_returning_pairs<T>(
    stmt: &UpdateStmt<T>,
    ctx: &mut DjogiContext,
) -> Result<Vec<ReturningPair<T>>, DjogiError>
where
    T: Model + FromPgRow + FromJoinedPgRow,
{
    auto_set_tenant::<T>(ctx).await?;
    let acc = build_update_returning_pairs(&stmt.qs, &stmt.assignments)
        .map_err(crate::DjogiError::from)?;
    let (sql, binds) = acc.into_parts();
    let params = as_params(&binds);
    let rows = ctx.query_all(&sql, &params).await?;
    let mut pairs = Vec::with_capacity(rows.len());
    for row in &rows {
        let old = T::from_joined_pg_row(row, "__djogi_old__")?;
        let new = T::from_joined_pg_row(row, "__djogi_new__")?;
        pairs.push(ReturningPair { old, new });
    }
    let outbox_rows: Vec<&T> = pairs.iter().map(|pair| &pair.new).collect();
    <T as Model>::__djogi_emit_outbox_batch(ctx, &outbox_rows, OutboxAction::Save).await?;
    let cache_ids: Vec<T::Pk> = pairs
        .iter()
        .map(|pair| pair.new.pk_value().clone())
        .collect();
    <T as Model>::__djogi_enqueue_bulk_on_save_cache_invalidation(ctx, cache_ids)?;
    Ok(pairs)
}

impl<T: Model> QuerySet<T> {
    /// Build a bulk `UPDATE <table> SET col = val, ... [WHERE ...]`
    /// statement. The closure receives the model's default-constructed
    /// `Fields` handle and returns one or more typed
    /// [`UpdateAssignment`]s (either a single assignment or a `Vec`).
    /// The closure can combine these forms.
    /// - `f.col().set(value)` binds a typed value.
    /// - `f.col().set_optional(option)` assigns or clears an optional column.
    /// - `f.col().set_expr(expr)` supports `col = col + 1`,
    ///   `col = NOW()`, `col = other_col`, and similar shapes the
    ///   [`crate::expr`] builder supports.
    ///   For SQL the expression builder cannot express, reach for
    ///   [`DjogiContext::raw_execute`](crate::DjogiContext::raw_execute).
    ///   The returned [`UpdateStmt`] is inert — the actual SQL runs when
    ///   the caller invokes [`UpdateStmt::execute`] with a
    ///   `&mut DjogiContext`. Splitting the builder from the terminal keeps
    ///   the call-site shape symmetric with the read terminals
    ///   (`fetch_all`, `count`, etc.) and lets callers log, inspect, or
    ///   retry the pending statement without re-running the closure.
    /// ```ignore
    /// Post::objects()
    ///     .filter(|f| f.published().eq(true))
    ///     .update(|f| f.view_count().set(999i32))
    ///     .execute(&mut ctx)
    ///     .await?;
    /// ```
    #[must_use = "UpdateStmt is inert — call .execute(ctx) to run the UPDATE"]
    pub fn update<F, A>(self, f: F) -> UpdateStmt<T>
    where
        F: FnOnce(T::Fields) -> A,
        A: IntoAssignments<T>,
    {
        let assignments = f(T::Fields::default()).into_assignments();
        UpdateStmt {
            qs: self,
            assignments,
            _m: PhantomData,
        }
    }

    /// Run `DELETE FROM <table> [WHERE ...]` and return the affected row
    /// count.
    /// Unlike [`QuerySet::update`], DELETE carries no payload across a
    /// builder/terminal split, so this method is a terminal directly
    /// same shape as [`QuerySet::fetch_all`] / [`QuerySet::count`].
    /// Validation for unsupported queryset read-tail state runs first, then
    /// inert paths short-circuit.
    /// Short-circuits to `Ok(0)` for `QuerySet::none()`-derived
    /// querysets (the `TASK6:empty_contract`). A DELETE with no WHERE
    /// clause (an unfiltered queryset) is still a real DELETE — it
    /// removes every row in the table. Callers who want "wipe this
    /// table" DDL-style reach for `TRUNCATE` via
    /// [`DjogiContext::raw_execute`](crate::DjogiContext::raw_execute);
    /// this method only runs `DELETE FROM`.
    /// # Events
    /// For a `#[model(events)]` model the delete returns every deleted row
    /// and publishes one `Delete` event per row, built from its snapshot —
    /// it runs as [`delete_returning`](Self::delete_returning) and returns
    /// the number of rows. On a proxy whose table's storage owner publishes
    /// events it fails with [`DjogiError::ProxyEventWrite`] before any SQL,
    /// also for a `none()` queryset.
    /// ```ignore
    /// Post::objects()
    ///     .filter(|f| f.published().eq(false))
    ///     .delete(&mut ctx)
    ///     .await?;
    /// ```
    pub fn delete<'ctx>(
        self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl Future<Output = Result<u64, DjogiError>> + Send + 'ctx
    where
        T: 'ctx,
    {
        async move {
            let publishes = crate::outbox::write_publishes_events::<T>("queryset delete")?;
            crate::query::protected::check_queryset(&self)?;
            self.validate_mutation_read_tail("delete")?;
            // TASK6:empty_contract — runs AFTER validation (see
            // insert_select.rs validate-then-short-circuit contract):
            // structural-none queryset returns `Ok(0)` with no SQL.
            if self.is_empty() {
                return Ok(0);
            }
            // An events model publishes a `Delete` event per deleted row,
            // so its delete returns every deleted row (see
            // `delete_returning`) instead of only counting them.
            if publishes {
                return T::__djogi_delete_emitting_events(self, ctx).await;
            }
            auto_set_tenant::<T>(ctx).await?;
            let acc = build_delete(&self).map_err(crate::DjogiError::from)?;
            let (sql, binds) = acc.into_parts();
            let params = as_params(&binds);
            let rows_affected = ctx.execute(&sql, &params).await?;
            Ok(rows_affected)
        }
    }

    /// Run `DELETE FROM <table> [WHERE ...]` and return the deleted rows as
    /// typed model instances.
    /// Uses PostgreSQL 18 `RETURNING WITH (OLD AS __djogi_old)` to retrieve the
    /// pre-delete row snapshot for every deleted row. The rows are decoded using
    /// [`FromJoinedPgRow`] with the `"__djogi_old__"` prefix.
    /// DELETE has no `NEW` side — the returned `Vec<T>` contains only old-row
    /// snapshots. For UPDATE old/new pairs see
    /// [`UpdateStmt::execute_returning_pairs`].
    /// # Short-circuit
    /// Validation for unsupported queryset read-tail state runs first, then
    /// inert paths short-circuit.
    /// Returns `Ok(Vec::new())` for `QuerySet::none()`-derived querysets
    /// without issuing any SQL.
    /// # Warning — unbounded materialization
    /// This method loads **one `T` per deleted row** into memory. On large
    /// tables or unfiltered deletes this can exhaust available memory. Narrow
    /// the queryset with `.filter(...)` or process rows in application-level
    /// chunks.
    /// # Protected fields
    /// The returned snapshots hold every field decoded, including the
    /// plaintext of fields encrypted at rest. `Debug` output redacts those
    /// fields (the model's generated `Debug` prints them as `<redacted>`);
    /// the values themselves are application data.
    /// # Events
    /// For a `#[model(events)]` model, publishes one `Delete` event per
    /// returned snapshot; the delete, its outbox rows and its notifications
    /// run in one framework-owned transaction or savepoint, so they commit
    /// together or not at all. On a proxy whose table's storage owner
    /// publishes events it fails with [`DjogiError::ProxyEventWrite`]
    /// before any SQL.
    /// # Requires PostgreSQL 18 or later
    /// Djogi's floor (PostgreSQL 19) always provides it. No fallback or
    /// polyfill is provided for older PostgreSQL versions.
    pub fn delete_returning<'ctx>(
        self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl Future<Output = Result<Vec<T>, DjogiError>> + Send + 'ctx
    where
        T: FromPgRow + FromJoinedPgRow + 'ctx,
    {
        async move {
            let publishes = crate::outbox::write_publishes_events::<T>("delete_returning")?;
            crate::query::protected::check_queryset(&self)?;
            self.validate_mutation_read_tail("delete_returning")?;
            // TASK6:empty_contract — runs AFTER validation (see
            // insert_select.rs validate-then-short-circuit contract):
            // structural-none queryset returns empty output with no SQL.
            if self.is_empty() {
                return Ok(Vec::new());
            }
            if publishes {
                // The delete, its events and its notifications commit
                // together or not at all.
                let mut scope = EventWriteScope::open(ctx).await?;
                let outcome =
                    EventWriteScope::catch(delete_returning_rows(&self, scope.context())).await;
                return scope.finish(outcome).await;
            }
            delete_returning_rows(&self, ctx).await
        }
    }
}

/// The body of [`QuerySet::delete_returning`] after validation: run the
/// delete, decode every deleted row's snapshot and publish one `Delete`
/// event per snapshot (a no-op for a model without events).
async fn delete_returning_rows<T>(
    qs: &QuerySet<T>,
    ctx: &mut DjogiContext,
) -> Result<Vec<T>, DjogiError>
where
    T: Model + FromPgRow + FromJoinedPgRow,
{
    auto_set_tenant::<T>(ctx).await?;
    let acc = build_delete_returning(qs).map_err(crate::DjogiError::from)?;
    let (sql, binds) = acc.into_parts();
    let params = as_params(&binds);
    let rows = ctx.query_all(&sql, &params).await?;
    let mut deleted = Vec::with_capacity(rows.len());
    for row in &rows {
        deleted.push(T::from_joined_pg_row(row, "__djogi_old__")?);
    }
    let outbox_rows: Vec<&T> = deleted.iter().collect();
    <T as Model>::__djogi_emit_outbox_batch(ctx, &outbox_rows, OutboxAction::Delete).await?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    //! Unit tests for the builder surface — no SQL, no executor. Live
    //! DB coverage is in `tests/integration/queryset.rs`.
    //! We reach through the `FieldRef` API to build assignments so the
    //! `pub(crate)` fields on `UpdateAssignment` never leak into the
    //! test module's observed surface (same pattern as the Task 8
    //! `FilterClause` tests).

    use super::*;
    use crate::descriptor::ModelDescriptor;
    use crate::query::field::FieldRef;

    // Minimal `Model` impl — mirrors the `Fake` used in `query::field` and
    // `query::sql` unit tests so this file's checks stay independent of
    // `#[model]` macro expansion.
    struct Fake;
    impl crate::model::__sealed::Sealed for Fake {}
    #[allow(clippy::manual_async_fn)]
    impl Model for Fake {
        type Pk = i64;
        type Fields = ();
        fn table_name() -> &'static str {
            "fakes"
        }
        fn pk_value(&self) -> &i64 {
            unreachable!()
        }
        fn descriptor() -> &'static ModelDescriptor {
            unreachable!()
        }
        fn get(
            _ctx: &mut crate::context::DjogiContext,
            _id: i64,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn create(
            _ctx: &mut crate::context::DjogiContext,
            _v: Self,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), crate::DjogiError>> + Send + 'ctx
        {
            async { unreachable!() }
        }
        fn delete(
            self,
            _ctx: &mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), crate::DjogiError>> + Send {
            async { unreachable!() }
        }
        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<Self, crate::DjogiError>> + Send + 'ctx
        {
            async { unreachable!() }
        }
    }

    #[test]
    fn field_ref_set_builds_assignment_with_projected_value() {
        let f: FieldRef<Fake, i32> = FieldRef::new("view_count");
        let a = f.set(42i32);
        assert_eq!(a.column(), "view_count");
        assert!(matches!(
            a.value(),
            crate::query::update::AssignmentValue::Literal(FilterValue::I32(42))
        ));
    }

    #[test]
    fn field_ref_set_expr_builds_expression_assignment() {
        use crate::expr::Expr;
        let f: FieldRef<Fake, i64> = FieldRef::new("balance");
        // balance + 5
        let a = f.set_expr(f.as_expr() + Expr::literal(5i64));
        assert_eq!(a.column(), "balance");
        assert!(matches!(
            a.value(),
            crate::query::update::AssignmentValue::Expr(_)
        ));
    }

    #[test]
    fn into_assignments_single_wraps_in_vec() {
        let f: FieldRef<Fake, bool> = FieldRef::new("published");
        let a = f.set(true);
        let v = a.into_assignments();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].column(), "published");
    }

    #[test]
    fn into_assignments_vec_passes_through() {
        let a: FieldRef<Fake, i32> = FieldRef::new("view_count");
        let b: FieldRef<Fake, bool> = FieldRef::new("published");
        let vs = vec![a.set(0i32), b.set(false)];
        let out = vs.into_assignments();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].column(), "view_count");
        assert_eq!(out[1].column(), "published");
    }

    #[test]
    fn target_validation_folds_unquoted_fields_for_both_terminals() {
        let column: FieldRef<Fake, i32> = FieldRef::new("view_count");
        let alias: FieldRef<Fake, i32> = FieldRef::new("VIEW_COUNT");
        let clock: FieldRef<Fake, crate::prelude::DateTime> = FieldRef::new("UPDATED_AT");
        for qs in [QuerySet::<Fake>::new(), QuerySet::<Fake>::new().none()] {
            let duplicate = qs
                .clone()
                .update(|_| vec![column.set(1), alias.set_field(column)]);
            let timestamp = qs.update(|_| clock.set(crate::prelude::DateTime::now_utc()));
            for terminal in ["update", "execute_returning_pairs"] {
                for stmt in [&duplicate, &timestamp] {
                    assert!(matches!(
                        stmt.__validate(terminal),
                        Err(DjogiError::Validation(_))
                    ));
                }
            }
        }
    }

    #[test]
    fn update_stmt_clones_preserve_assignments() {
        // `UpdateStmt: Clone` is documented on the struct — assert the
        // clone preserves the assignment list without re-running any
        // closure (there isn't one to re-run post-build).
        let f: FieldRef<Fake, i32> = FieldRef::new("view_count");
        let qs: QuerySet<Fake> = QuerySet::new();
        let stmt = qs.update(|_| f.set(42i32));
        let cloned = stmt.clone();
        assert_eq!(cloned.assignments.len(), 1);
        assert_eq!(cloned.assignments[0].column(), "view_count");
    }

    #[test]
    fn set_field_builds_expr_assignment() {
        // set_field(other) — wraps `other.as_expr().node` so the
        // variant is Expr, not Literal. The SQL emitter renders
        // `target_col = source_col` (no bind slot for a column ref).
        let target: FieldRef<Fake, i64> = FieldRef::new("balance");
        let source: FieldRef<Fake, i64> = FieldRef::new("overdraft_limit");
        let a = target.set_field(source);
        assert_eq!(a.column(), "balance");
        assert!(
            matches!(a.value(), AssignmentValue::Expr(_)),
            "set_field must produce an Expr assignment, not a Literal"
        );
    }

    #[test]
    fn increment_builds_add_expr_assignment() {
        // increment(n) — column + literal. The variant must be Expr
        // (the Add node wraps both the field-ref node and the literal
        // node) so the emitter renders `balance = balance + $n`.
        let f: FieldRef<Fake, i64> = FieldRef::new("balance");
        let a = f.increment(10i64);
        assert_eq!(a.column(), "balance");
        assert!(
            matches!(a.value(), AssignmentValue::Expr(_)),
            "increment must produce an Expr assignment"
        );
    }
}
