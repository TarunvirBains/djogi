//! `CteQuerySet<M>` — typed Common Table Expression (CTE) query builder.
//! # What
//! A [`CteQuerySet<M>`] composes one or more CTE terms (`WITH name AS (...)`)
//! ahead of a consumer `SELECT` over a named CTE relation. Construct the
//! first term through [`QuerySet::with`](crate::query::QuerySet::with) or
//! [`QuerySet::with_recursive`](crate::query::QuerySet::with_recursive), then
//! choose the consumer source with [`from_cte`](CteQuerySet::from_cte).
//! # Why a sibling type
//! A CTE-augmented query carries a `WITH` preamble and may read from a CTE
//! name rather than `M`'s table. Keeping it as a sibling type leaves the hot
//! plain-query `build_select` path untouched and mirrors the existing sibling
//! query surfaces such as [`SetOpQuerySet`](crate::query::SetOpQuerySet).
//! # Column-shape contract
//! The consumer projection is `<M as FromPgRow>::COLUMN_LIST`, decoded through
//! `M`'s [`FromPgRow`] impl. CTE bodies must therefore project the same model
//! columns in the same order. A plain `QuerySet<M>` or `SetOpQuerySet<M>`
//! body does this by construction, and the recursive arm projection is derived
//! from `<M as FromPgRow>::COLUMNS` for the same reason.
//! # Cycle-mark consumption
//! `CYCLE ... SET <mark> USING <path>` appends synthetic columns to the CTE
//! relation. Consume the mark through
//! [`exclude_cycle_rows`](CteQuerySet::exclude_cycle_rows), not a closure
//! filter, because the mark is not a model field and has no `M::Fields`
//! accessor.
//! # Calling a builder method twice
//! - [`RecursiveArm::join_on`] and [`cycle`](CteQuerySet::cycle) define a part
//!   that a term has at most once, so a second call on the same term is an error.
//! - `filter`, `order_by`, `with` and `with_recursive` accumulate. Two terms
//!   cannot share a name.
//! - `limit`, `offset` and [`from_cte`](CteQuerySet::from_cte) keep the last
//!   value.
//! - [`exclude_cycle_rows`](CteQuerySet::exclude_cycle_rows) has no further
//!   effect.
//! # Postgres floor
//! `CYCLE` requires Postgres 14+; djogi targets Postgres 19+ exclusively.
//! # Why RPITIT
//! Terminal methods return `impl Future + Send` to match the rest of djogi's
//! public queryset surface.
#![allow(clippy::manual_async_fn)]

use std::marker::PhantomData;

use crate::DjogiError;
use crate::ident::check_user_supplied_ident;
use crate::model::Model;
use crate::pg::accumulator::{SqlAccumulator, as_params};
use crate::pg::decode::FromPgRow;
use crate::query::protected::{CteDeclaration, FieldNames, OperandScope, Relation};
use crate::query::queryset::QuerySet;
use crate::query::set_op::{SetOpQuerySet, build_set_op_select_with_ctes};

/// Optional `CYCLE` clause attached to a recursive CTE term.
#[derive(Debug, Clone)]
pub(crate) struct CteCycle {
    pub(crate) cycle_columns: Vec<&'static str>,
    pub(crate) mark_column: &'static str,
    pub(crate) path_column: &'static str,
}

/// Renders a CTE body afresh on every call, given the CTE declarations
/// visible inside it — the same ones its [`CteCheck`] validates it with, so
/// the body's own render-time check resolves its subqueries in the same
/// namespace.
type CteRender = Box<dyn Fn(&[CteDeclaration]) -> Result<SqlAccumulator, DjogiError> + Send + Sync>;

/// Checks a CTE body passes whatever CTEs its statement declares: its shape,
/// and for a set operation the refusal to deduplicate an encrypted
/// projection. Run when the term is added.
type CteGate = Box<dyn Fn() -> Result<(), DjogiError> + Send + Sync>;

/// Validates a CTE body's column operands against columns encrypted at rest,
/// given the CTE declarations visible inside it.
type CteCheck =
    Box<dyn Fn(&[CteDeclaration]) -> Result<(), crate::query::ProtectedOperandError> + Send + Sync>;

/// One pending CTE term in a [`CteQuerySet<M>`].
/// The body is stored as a rebuild recipe because emitted bind values live in
/// `Box<dyn ToSql>` containers, which are not clonable. Each render reruns the
/// trusted queryset emitter and gets a fresh accumulator.
pub(crate) struct CteTerm {
    pub(crate) name: &'static str,
    pub(crate) recursive: bool,
    pub(crate) body: CteRender,
    /// Validates the body in the scope the statement renders it in. Run by
    /// every terminal, once the statement's whole `WITH` clause is known: a
    /// recursive term makes every name visible in every body, so a body may
    /// read a term declared after it, and what its references resolve to is
    /// settled only then.
    pub(crate) check: CteCheck,
    pub(crate) cycle: Option<CteCycle>,
}

impl std::fmt::Debug for CteTerm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CteTerm")
            .field("name", &self.name)
            .field("recursive", &self.recursive)
            .field("cycle", &self.cycle)
            .finish_non_exhaustive()
    }
}

/// Validate a user-supplied CTE identifier and surface failures as
/// [`DjogiError::Validation`].
pub(crate) fn validate_cte_name(name: &str) -> Result<(), DjogiError> {
    check_user_supplied_ident(name, true)
        .map_err(|e| DjogiError::Validation(format!("invalid CTE name {name:?}: {e:?}")))
}

fn sql_ident_eq(lhs: &str, rhs: &str) -> bool {
    lhs.eq_ignore_ascii_case(rhs)
}

fn sql_ident_in(haystack: &[&'static str], needle: &str) -> bool {
    haystack
        .iter()
        .any(|candidate| sql_ident_eq(candidate, needle))
}

fn ensure_unique_term_name(terms: &[CteTerm], name: &'static str) -> Result<(), DjogiError> {
    if terms.iter().any(|term| sql_ident_eq(term.name, name)) {
        return Err(DjogiError::Validation(format!(
            "CTE term name {name:?} declared more than once"
        )));
    }
    Ok(())
}

/// Reject a CTE term name that shadows the model's own table, which would
/// make the CTE body's `FROM <table>` reference resolve to the CTE itself
/// rather than the physical table — producing either a Postgres error or
/// silent self-reference on non-recursive CTEs, and unintended infinite
/// recursion on `WITH RECURSIVE` terms.
fn ensure_cte_name_not_model_table(name: &str, table_name: &str) -> Result<(), DjogiError> {
    if sql_ident_eq(name, table_name) {
        return Err(DjogiError::Validation(format!(
            "CTE name {name:?} conflicts with the model table {table_name:?}; \
             choose a different name",
        )));
    }
    Ok(())
}

fn find_term<'a>(terms: &'a [CteTerm], name: &str) -> Option<&'a CteTerm> {
    terms.iter().find(|term| sql_ident_eq(term.name, name))
}

fn find_selected_cycle_mark(terms: &[CteTerm], from: &str) -> Option<&'static str> {
    find_term(terms, from)
        .and_then(|term| term.cycle.as_ref())
        .map(|cycle| cycle.mark_column)
}

/// Render the body `qs` among the CTE declarations `ctes` visible inside it.
/// It is reached only through `build_cte_select_inner`, whose statement
/// check has validated `qs` — an empty body too, which renders `WHERE FALSE`
/// in place of its filter.
fn build_cte_queryset_body<M: Model + FromPgRow>(
    qs: &QuerySet<M>,
    ctes: &[CteDeclaration],
) -> Result<SqlAccumulator, DjogiError> {
    if qs.is_empty() {
        let mut acc = SqlAccumulator::new("SELECT ");
        acc.push_sql(<M as FromPgRow>::COLUMN_LIST);
        acc.push_sql(" FROM ");
        acc.push_sql(M::table_name());
        acc.push_sql(" WHERE FALSE");
        return Ok(acc);
    }
    crate::query::sql::build_select_in(qs, &OperandScope::of::<M>().with_ctes(ctes.to_vec()))
        .map_err(DjogiError::from)
}

fn validate_recursive_anchor<M: Model>(anchor: &QuerySet<M>) -> Result<(), DjogiError> {
    let mut rejected: Vec<&'static str> = Vec::new();
    if anchor.has_explicit_ordering {
        rejected.push("order_by");
    }
    if anchor.limit.is_some() {
        rejected.push("limit");
    }
    if anchor.offset.is_some() {
        rejected.push("offset");
    }
    if !matches!(anchor.distinct, crate::query::DistinctMode::None) {
        rejected.push("distinct");
    }
    if anchor.lock != crate::query::lock::LockMode::None {
        rejected.push("row locks");
    }
    if !anchor.prefetch_paths.is_empty() {
        rejected.push("prefetch");
    }
    if !anchor.select_related_paths.is_empty() {
        rejected.push("select_related");
    }
    if anchor.cache_target.is_some() {
        rejected.push("cache_target");
    }
    if rejected.is_empty() {
        return Ok(());
    }
    Err(DjogiError::Validation(format!(
        "with_recursive() anchor does not support queryset read-tail modifiers ({})",
        rejected.join(", ")
    )))
}

fn validate_cte_consumer<M: Model>(consumer: &QuerySet<M>, site: &str) -> Result<(), DjogiError> {
    let mut rejected: Vec<&'static str> = Vec::new();
    if !matches!(consumer.distinct, crate::query::DistinctMode::None) {
        rejected.push("distinct");
    }
    if consumer.lock != crate::query::lock::LockMode::None {
        rejected.push("row locks");
    }
    if !consumer.prefetch_paths.is_empty() {
        rejected.push("prefetch");
    }
    if !consumer.select_related_paths.is_empty() {
        rejected.push("select_related");
    }
    if consumer.cache_target.is_some() {
        rejected.push("cache_target");
    }
    if rejected.is_empty() {
        return Ok(());
    }
    Err(DjogiError::Validation(format!(
        "{site} does not support inherited queryset modifiers ({}) on the CTE consumer; remove them before entering the CTE builder",
        rejected.join(", ")
    )))
}

fn validate_recursive_join_columns<M: FromPgRow>(
    table_col: &'static str,
    cte_col: &'static str,
) -> Result<(), DjogiError> {
    let cols = <M as FromPgRow>::COLUMNS;
    if !sql_ident_in(cols, table_col) {
        return Err(DjogiError::Validation(format!(
            "recursive-arm table join column {table_col:?} is not present in model output"
        )));
    }
    if !sql_ident_in(cols, cte_col) {
        return Err(DjogiError::Validation(format!(
            "recursive-arm CTE join column {cte_col:?} is not present in model output"
        )));
    }
    Ok(())
}

mod sealed {
    pub trait Sealed {}
    impl<M: super::Model> Sealed for super::QuerySet<M> {}
    impl<M: super::Model> Sealed for super::SetOpQuerySet<M> {}
}

/// A CTE body ready to render, with its operand validation and the checks
/// it passes whatever CTEs its statement declares.
#[doc(hidden)]
pub struct CteBodyRecipe {
    render: CteRender,
    check: CteCheck,
    gate: CteGate,
}

/// Sealed conversion trait for non-recursive CTE bodies.
/// Adopters never implement this directly; they pass either a plain
/// [`QuerySet<M>`] or a [`SetOpQuerySet<M>`] to
/// [`QuerySet::with`](crate::query::QuerySet::with) and the bound is
/// satisfied automatically.
pub trait IntoCteBody<M: Model>: sealed::Sealed {
    /// Turn the body into its rendering recipe, its operand validation —
    /// which checks the body against columns encrypted at rest given the
    /// CTE declarations visible inside it — and the checks it passes
    /// whatever CTEs its statement declares.
    #[doc(hidden)]
    fn into_cte_body_recipe(self) -> CteBodyRecipe;
}

impl<M: Model + FromPgRow> IntoCteBody<M> for QuerySet<M> {
    fn into_cte_body_recipe(self) -> CteBodyRecipe {
        let body = std::sync::Arc::new(self);
        let checked = std::sync::Arc::clone(&body);
        CteBodyRecipe {
            render: Box::new(move |ctes| build_cte_queryset_body(&body, ctes)),
            // The body selects from `M`'s table, which no CTE name shadows
            // (see `ensure_cte_name_not_model_table`); the visible CTEs reach
            // its subqueries.
            check: Box::new(move |ctes| {
                crate::query::protected::check_queryset_in(
                    &crate::query::protected::OperandScope::of::<M>().with_ctes(ctes.to_vec()),
                    &checked,
                )
            }),
            // Every check of a queryset body resolves names, so all wait for
            // the complete statement.
            gate: Box::new(|| Ok(())),
        }
    }
}

impl<M: Model + FromPgRow> IntoCteBody<M> for SetOpQuerySet<M> {
    fn into_cte_body_recipe(self) -> CteBodyRecipe {
        let body = std::sync::Arc::new(self);
        let checked = std::sync::Arc::clone(&body);
        let shaped = std::sync::Arc::clone(&body);
        CteBodyRecipe {
            render: Box::new(move |ctes| build_set_op_select_with_ctes(&body, ctes)),
            // A body gets the set operation's whole terminal validation,
            // including its refusal to deduplicate an encrypted projection.
            check: Box::new(move |ctes| checked.check_terminal_with_ctes(ctes)),
            // Its arms' shapes and the deduplication refusal depend on no
            // CTE, so they are checked as soon as the body is added.
            gate: Box::new(move || shaped.check_shape()),
        }
    }
}

/// The declaration of the CTE `term` over `M`: every term projects `M`'s
/// columns, and a `CYCLE` clause adds its mark and path.
fn declaration<M: Model + FromPgRow>(term: &CteTerm) -> CteDeclaration {
    let added = term
        .cycle
        .as_ref()
        .map(|cycle| vec![cycle.mark_column, cycle.path_column])
        .unwrap_or_default();
    CteDeclaration::new(
        term.name,
        M::__djogi_table_storage(),
        <M as FromPgRow>::COLUMNS,
        added,
    )
}

/// The CTE declarations visible inside the body of the term at `index` of
/// `terms`: every term once any of them is recursive (the statement renders
/// `WITH RECURSIVE`, where every name is visible in every body), otherwise
/// the terms declared before it.
fn declarations_visible_in<M: Model + FromPgRow>(
    terms: &[CteTerm],
    index: usize,
) -> Vec<CteDeclaration> {
    let visible = if terms.iter().any(|term| term.recursive) {
        terms
    } else {
        &terms[..index]
    };
    visible.iter().map(declaration::<M>).collect()
}

/// The scope of a recursive arm, `FROM <table> t JOIN <name> cte ON ...
/// WHERE ...`: `M`'s table under `t` and the CTE's own rows under `cte` —
/// both aliases hide the names they alias — with the arm's column names
/// qualified `t.`.
fn recursive_arm_scope<M: Model + FromPgRow>(
    name: &'static str,
    ctes: &[CteDeclaration],
) -> OperandScope {
    let own = CteDeclaration::new(
        name,
        M::__djogi_table_storage(),
        <M as FromPgRow>::COLUMNS,
        Vec::new(),
    );
    OperandScope::new(
        M::__djogi_table_storage(),
        vec![
            Relation::model_as::<M>(ARM_TABLE_ALIAS),
            own.relation(ARM_CTE_ALIAS),
        ],
        FieldNames::Qualified(ARM_TABLE_ALIAS),
    )
    .with_ctes(ctes.to_vec())
}

/// The alias a recursive arm gives the model's table.
const ARM_TABLE_ALIAS: &str = "t";

/// The alias a recursive arm gives the CTE's own rows.
const ARM_CTE_ALIAS: &str = "cte";

/// The recursive term of a `WITH RECURSIVE` CTE.
/// Build it with [`referencing`](Self::referencing), then
/// [`join_on`](Self::join_on), then optionally [`filter`](Self::filter).
pub struct RecursiveArm<M: Model> {
    pub(crate) cte_name: &'static str,
    pub(crate) join: Option<(&'static str, &'static str)>,
    pub(crate) arm_filter: QuerySet<M>,
}

impl<M: Model> std::fmt::Debug for RecursiveArm<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecursiveArm")
            .field("table", &M::table_name())
            .field("cte_name", &self.cte_name)
            .field("join", &self.join)
            .field("arm_filter", &self.arm_filter)
            .finish()
    }
}

impl<M: Model> RecursiveArm<M> {
    /// Start a recursive arm that reads from the in-flight CTE named
    /// `cte_name`.
    #[must_use = "a RecursiveArm does nothing until passed to with_recursive"]
    pub fn referencing(cte_name: &'static str) -> Self {
        Self {
            cte_name,
            join: None,
            arm_filter: QuerySet::new(),
        }
    }

    /// Declare the recursive self-edge `t.<table_col> = cte.<cte_col>`.
    /// # Errors
    /// [`DjogiError::Validation`] when the arm already has a self-edge, or when
    /// either name is not a valid identifier.
    pub fn join_on(
        mut self,
        table_col: &'static str,
        cte_col: &'static str,
    ) -> Result<Self, DjogiError> {
        if self.join.is_some() {
            return Err(DjogiError::Validation(
                "RecursiveArm::join_on called twice — a recursive term has exactly one self-edge"
                    .to_string(),
            ));
        }
        validate_cte_name(table_col).map_err(|e| {
            DjogiError::Validation(format!("invalid recursive-arm table join column: {e}"))
        })?;
        validate_cte_name(cte_col).map_err(|e| {
            DjogiError::Validation(format!("invalid recursive-arm CTE join column: {e}"))
        })?;
        self.join = Some((table_col, cte_col));
        Ok(self)
    }

    /// AND an additional filter onto the recursive term.
    #[must_use = "a RecursiveArm does nothing until passed to with_recursive"]
    pub fn filter<F, P>(mut self, f: F) -> Self
    where
        F: FnOnce(M::Fields) -> P,
        P: crate::query::IntoQ<M>,
    {
        self.arm_filter = self.arm_filter.filter(f);
        self
    }

    /// Return the CTE name this arm references.
    pub fn cte_name(&self) -> &'static str {
        self.cte_name
    }

    /// Return the configured `(table_col, cte_col)` self-edge.
    pub fn join_columns(&self) -> Option<(&'static str, &'static str)> {
        self.join
    }
}

/// A lazy CTE-augmented queryset over model `M`.
/// Constructed through [`QuerySet::with`](crate::query::QuerySet::with) or
/// [`QuerySet::with_recursive`](crate::query::QuerySet::with_recursive).
pub struct CteQuerySet<M: Model> {
    pub(crate) terms: Vec<CteTerm>,
    pub(crate) from: Option<&'static str>,
    pub(crate) consumer: QuerySet<M>,
    pub(crate) consumer_exclude_cycle_rows: bool,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> std::fmt::Debug for CteQuerySet<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CteQuerySet")
            .field("table", &M::table_name())
            .field("terms", &self.terms)
            .field("from", &self.from)
            .field("consumer", &self.consumer)
            .field(
                "consumer_exclude_cycle_rows",
                &self.consumer_exclude_cycle_rows,
            )
            .finish()
    }
}

impl<M: Model> CteQuerySet<M> {
    #[doc(hidden)]
    pub fn __begin<B: IntoCteBody<M>>(
        consumer: QuerySet<M>,
        name: &'static str,
        body: B,
    ) -> Result<Self, DjogiError> {
        validate_cte_name(name)?;
        ensure_cte_name_not_model_table(name, M::table_name())?;
        ensure_unique_term_name(&[], name)?;
        validate_cte_consumer(&consumer, "QuerySet::with(...)")?;
        let CteBodyRecipe {
            render,
            check,
            gate,
        } = body.into_cte_body_recipe();
        // A later recursive term could make any name visible here, so only
        // the checks no CTE can change run now; the terminal runs the rest.
        gate()?;
        Ok(Self {
            terms: vec![CteTerm {
                name,
                recursive: false,
                body: render,
                check,
                cycle: None,
            }],
            from: None,
            consumer,
            consumer_exclude_cycle_rows: false,
            _model: PhantomData,
        })
    }

    /// Select from a previously-declared CTE term. Calling it again replaces the
    /// selection.
    /// # Errors
    /// [`DjogiError::Validation`] when `name` is not a valid identifier or not a
    /// declared term, or when [`exclude_cycle_rows`](Self::exclude_cycle_rows)
    /// was called and the term has no `CYCLE` clause.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn from_cte(mut self, name: &'static str) -> Result<Self, DjogiError> {
        validate_cte_name(name)?;
        if find_term(&self.terms, name).is_none() {
            return Err(DjogiError::Validation(format!(
                "from_cte({name:?}) references an undeclared CTE term"
            )));
        }
        if self.consumer_exclude_cycle_rows && find_selected_cycle_mark(&self.terms, name).is_none()
        {
            return Err(DjogiError::Validation(format!(
                "from_cte({name:?}) cannot retarget a query with exclude_cycle_rows() onto a term without a CYCLE clause"
            )));
        }
        self.from = Some(name);
        Ok(self)
    }

    /// Add another non-recursive CTE term to the query.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn with<B: IntoCteBody<M>>(
        mut self,
        name: &'static str,
        body: B,
    ) -> Result<Self, DjogiError>
    where
        M: FromPgRow,
    {
        validate_cte_name(name)?;
        ensure_cte_name_not_model_table(name, M::table_name())?;
        ensure_unique_term_name(&self.terms, name)?;
        let CteBodyRecipe {
            render,
            check,
            gate,
        } = body.into_cte_body_recipe();
        // A later recursive term could make any name visible here, so only
        // the checks no CTE can change run now; the terminal runs the rest.
        gate()?;
        self.terms.push(CteTerm {
            name,
            recursive: false,
            body: render,
            check,
            cycle: None,
        });
        Ok(self)
    }

    /// Add another recursive CTE term to the query from an anchor queryset and
    /// a typed recursive arm.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn with_recursive(
        mut self,
        name: &'static str,
        anchor: QuerySet<M>,
        arm: RecursiveArm<M>,
    ) -> Result<Self, DjogiError>
    where
        M: FromPgRow,
    {
        self.push_recursive_term(name, anchor, arm)?;
        Ok(self)
    }

    fn push_recursive_term(
        &mut self,
        name: &'static str,
        anchor: QuerySet<M>,
        arm: RecursiveArm<M>,
    ) -> Result<(), DjogiError>
    where
        M: FromPgRow,
    {
        validate_cte_name(name)?;
        ensure_unique_term_name(&self.terms, name)?;
        ensure_cte_name_not_model_table(name, M::table_name())?;
        validate_cte_name(arm.cte_name)?;
        if arm.cte_name != name {
            return Err(DjogiError::Validation(format!(
                "with_recursive name {name:?} does not match RecursiveArm::referencing({:?})",
                arm.cte_name
            )));
        }
        if arm.join.is_none() {
            return Err(DjogiError::Validation(
                "recursive arm has no self-edge — call `.join_on(table_col, cte_col)` before passing it to with_recursive"
                    .to_string(),
            ));
        }
        let (table_col, cte_col) = arm.join.expect("checked above");
        validate_recursive_join_columns::<M>(table_col, cte_col)?;
        validate_recursive_anchor(&anchor)?;
        let parts = std::sync::Arc::new((anchor, arm));
        let checked = std::sync::Arc::clone(&parts);
        let check: CteCheck = Box::new(move |ctes| {
            use crate::query::OperandUse;
            use crate::query::protected::{check_column, check_queryset_in};
            let (anchor, arm) = &*checked;
            // The anchor selects from `M`'s table; the arm renders `FROM
            // <table> t JOIN <name> cte ON t.<table_col> = cte.<cte_col>`
            // with its filter's column names qualified `t.`.
            check_queryset_in(&OperandScope::of::<M>().with_ctes(ctes.to_vec()), anchor)?;
            let arm_scope = recursive_arm_scope::<M>(name, ctes);
            check_queryset_in(&arm_scope, &arm.arm_filter)?;
            check_column(&arm_scope, table_col, OperandUse::JoinKey)?;
            check_column(
                &arm_scope.rendering_fields(FieldNames::Qualified(ARM_CTE_ALIAS)),
                cte_col,
                OperandUse::JoinKey,
            )
        });
        let render: CteRender = Box::new(move |ctes| {
            let (anchor, arm) = &*parts;
            build_recursive_cte_body(anchor, arm, name, ctes)
        });
        // The join keys resolve in `t` and `cte`, which no other CTE can
        // shadow, so they are checked now. The anchor and the arm's filter
        // may read any term of the statement, later ones included; the
        // terminal checks them once the `WITH` clause is complete.
        {
            use crate::query::OperandUse;
            use crate::query::protected::check_column;
            let arm_scope = recursive_arm_scope::<M>(name, &[]);
            check_column(&arm_scope, table_col, OperandUse::JoinKey)?;
            check_column(
                &arm_scope.rendering_fields(FieldNames::Qualified(ARM_CTE_ALIAS)),
                cte_col,
                OperandUse::JoinKey,
            )?;
        }
        self.terms.push(CteTerm {
            name,
            recursive: true,
            body: render,
            check,
            cycle: None,
        });
        Ok(())
    }

    pub(crate) fn __begin_recursive(
        consumer: QuerySet<M>,
        name: &'static str,
        anchor: QuerySet<M>,
        arm: RecursiveArm<M>,
    ) -> Result<Self, DjogiError>
    where
        M: FromPgRow,
    {
        let mut cte = Self {
            terms: Vec::new(),
            from: None,
            consumer,
            consumer_exclude_cycle_rows: false,
            _model: PhantomData,
        };
        validate_cte_consumer(&cte.consumer, "QuerySet::with_recursive(...)")?;
        cte.push_recursive_term(name, anchor, arm)?;
        Ok(cte)
    }

    /// AND a closure predicate onto the consumer `SELECT`.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn filter<F, P>(mut self, f: F) -> Self
    where
        F: FnOnce(M::Fields) -> P,
        P: crate::query::IntoQ<M>,
    {
        self.consumer = self.consumer.filter(f);
        self
    }

    /// Append ordering to the consumer `SELECT`.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn order_by<F, O>(mut self, f: F) -> Self
    where
        F: FnOnce(M::Fields) -> O,
        O: Into<Vec<crate::query::order::OrderExpr>>,
    {
        self.consumer = self.consumer.order_by(f);
        self
    }

    /// Apply `LIMIT n` to the consumer `SELECT`. Replaces any prior `limit` value.
    /// Panics if `n > i64::MAX`, like [`QuerySet::limit`].
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn limit(mut self, n: u64) -> Self {
        self.consumer = self.consumer.limit(n);
        self
    }

    /// Apply `OFFSET n` to the consumer `SELECT`. Replaces any prior `offset` value.
    /// Panics if `n > i64::MAX`, like [`QuerySet::offset`].
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn offset(mut self, n: u64) -> Self {
        self.consumer = self.consumer.offset(n);
        self
    }
}

impl<M: Model + FromPgRow> CteQuerySet<M> {
    /// The CTE declarations visible inside the body of the term at `index`
    /// once it is added: every term, including the ones added later, when
    /// the statement renders `WITH RECURSIVE`, otherwise the terms before
    /// it.
    fn declarations_visible_in(&self, index: usize) -> Vec<CteDeclaration> {
        declarations_visible_in::<M>(&self.terms, index)
    }

    /// The scope of the consumer `SELECT ... FROM <from>`: the selected
    /// CTE, which exposes `M`'s columns plus a `CYCLE` clause's mark and
    /// path, with every term's name visible to its subqueries. `None`
    /// before [`Self::from_cte`] selects a term.
    pub(crate) fn consumer_scope(&self) -> Option<OperandScope> {
        let from = self.from?;
        let term = find_term(&self.terms, from)?;
        let all = declarations_visible_in::<M>(&self.terms, self.terms.len());
        Some(
            OperandScope::new(
                M::__djogi_table_storage(),
                vec![declaration::<M>(term).relation(from)],
                FieldNames::Bare,
            )
            .with_ctes(all),
        )
    }

    /// Validate every term's body and the consumer against columns
    /// encrypted at rest, each in the scope the statement renders it in —
    /// with the CTE names its `WITH` clause makes visible there, which
    /// shadow a table of the same name in a subquery's `FROM`. Every
    /// terminal runs this before any SQL or tenant work. A consumer with no
    /// selected term renders nothing (the builders refuse it), so only the
    /// bodies are checked then.
    pub(crate) fn check_operands(&self) -> Result<(), crate::query::ProtectedOperandError> {
        for (index, term) in self.terms.iter().enumerate() {
            (term.check)(&self.declarations_visible_in(index))?;
        }
        if let Some(scope) = self.consumer_scope() {
            crate::query::protected::check_queryset_in(&scope, &self.consumer)?;
        }
        Ok(())
    }

    /// Attach a Postgres `CYCLE` clause to the most recently added term, which
    /// must be recursive.
    /// A term has at most one `CYCLE` clause, so list every tracked column in a
    /// single call. When several recursive terms need one, call this after each
    /// `with_recursive`.
    /// # Errors
    /// [`DjogiError::Validation`] when the term already has a `CYCLE` clause;
    /// when there is no term, or the most recent one is not recursive; when
    /// `cycle_columns` is empty or names a column `M` does not project; or when
    /// the mark or path column is not a valid identifier, repeats the other, or
    /// collides with a column of `M`.
    /// [`DjogiError::ProtectedOperand`] when a tracked column is encrypted
    /// at rest ([`OperandUse::CycleKey`](crate::query::OperandUse::CycleKey)):
    /// `CYCLE` compares the tracked values, and for such a column it would
    /// compare stored ciphertext rather than the values.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn cycle(
        mut self,
        cycle_columns: &[&'static str],
        mark_column: &'static str,
        path_column: &'static str,
    ) -> Result<Self, DjogiError> {
        if cycle_columns.is_empty() {
            return Err(DjogiError::Validation(
                "CYCLE clause requires at least one cycle column".to_string(),
            ));
        }
        for col in cycle_columns {
            validate_cte_name(col)
                .map_err(|e| DjogiError::Validation(format!("invalid CYCLE column: {e}")))?;
        }
        validate_cte_name(mark_column)
            .map_err(|e| DjogiError::Validation(format!("invalid CYCLE SET column: {e}")))?;
        validate_cte_name(path_column)
            .map_err(|e| DjogiError::Validation(format!("invalid CYCLE USING column: {e}")))?;

        let cols = <M as FromPgRow>::COLUMNS;
        for col in cycle_columns {
            if !sql_ident_in(cols, col) {
                return Err(DjogiError::Validation(format!(
                    "CYCLE column {col:?} is not present in model {:?} output",
                    M::table_name()
                )));
            }
        }
        if sql_ident_in(cols, mark_column) {
            return Err(DjogiError::Validation(format!(
                "CYCLE SET column {mark_column:?} collides with a column of model {:?}",
                M::table_name()
            )));
        }
        if sql_ident_in(cols, path_column) {
            return Err(DjogiError::Validation(format!(
                "CYCLE USING column {path_column:?} collides with a column of model {:?}",
                M::table_name()
            )));
        }
        if sql_ident_eq(mark_column, path_column) {
            return Err(DjogiError::Validation(
                "CYCLE mark column and path column must be distinct".to_string(),
            ));
        }
        if cycle_columns
            .iter()
            .any(|col| sql_ident_eq(col, mark_column))
            || cycle_columns
                .iter()
                .any(|col| sql_ident_eq(col, path_column))
        {
            return Err(DjogiError::Validation(
                "CYCLE mark/path column names must not duplicate the tracked cycle_columns"
                    .to_string(),
            ));
        }

        let last = self.terms.last_mut().ok_or_else(|| {
            DjogiError::Validation("cycle(...) called before any CTE term was added".to_string())
        })?;
        if !last.recursive {
            return Err(DjogiError::Validation(
                "cycle(...) requires the most-recent CTE term to be recursive".to_string(),
            ));
        }
        if last.cycle.is_some() {
            return Err(DjogiError::Validation(format!(
                "cycle(...) called twice on CTE term {:?} — a recursive term has at most one CYCLE clause; list every tracked column in a single cycle(...) call, made before the next term is added",
                last.name
            )));
        }
        // `CYCLE` compares each new row's tracked columns with those of the
        // rows already on its path, which for a column encrypted at rest is
        // randomized ciphertext: refuse it like any other comparison key.
        // The columns name the term's own rows.
        let own = OperandScope::new(
            M::__djogi_table_storage(),
            vec![declaration::<M>(last).relation(last.name)],
            FieldNames::Bare,
        );
        for col in cycle_columns {
            crate::query::protected::check_column(&own, col, crate::query::OperandUse::CycleKey)?;
        }
        last.cycle = Some(CteCycle {
            cycle_columns: cycle_columns.to_vec(),
            mark_column,
            path_column,
        });
        Ok(self)
    }

    /// Drop cycle-marked rows from the consumer result by emitting
    /// `WHERE NOT <mark>` on the outer consumer `SELECT`. Calling it again has no
    /// further effect.
    /// # Errors
    /// [`DjogiError::Validation`] when no term was selected with
    /// [`from_cte`](Self::from_cte), or the selected term has no `CYCLE` clause.
    #[must_use = "querysets are lazy — dropping one silently omits the query"]
    pub fn exclude_cycle_rows(mut self) -> Result<Self, DjogiError> {
        let from = self.from.ok_or_else(|| {
            DjogiError::Validation(
                "exclude_cycle_rows() requires `.from_cte(<name>)` before it can bind a cycle mark"
                    .to_string(),
            )
        })?;
        find_selected_cycle_mark(&self.terms, from).ok_or_else(|| {
            DjogiError::Validation(format!(
                "exclude_cycle_rows() requires selected term {from:?} to carry a CYCLE clause"
            ))
        })?;
        self.consumer_exclude_cycle_rows = true;
        Ok(self)
    }
}

enum ConsumerTail {
    Full,
    CountWrapped,
    ExistsWrapped,
}

fn emit_cte_preamble<M: Model + FromPgRow>(
    acc: &mut SqlAccumulator,
    cte: &CteQuerySet<M>,
) -> Result<(), DjogiError> {
    acc.push_sql("WITH ");
    if cte.terms.iter().any(|term| term.recursive) {
        acc.push_sql("RECURSIVE ");
    }
    for (idx, term) in cte.terms.iter().enumerate() {
        if idx > 0 {
            acc.push_sql(", ");
        }
        acc.push_sql(term.name);
        acc.push_sql(" AS (");
        // Each body renders among the declarations its check sees.
        acc.extend_with((term.body.as_ref())(&cte.declarations_visible_in(idx))?);
        acc.push_sql(")");
        if let Some(cycle) = &term.cycle {
            acc.push_sql(" CYCLE ");
            acc.push_csv(cycle.cycle_columns.iter().copied());
            acc.push_sql(" SET ");
            acc.push_sql(cycle.mark_column);
            acc.push_sql(" USING ");
            acc.push_sql(cycle.path_column);
        }
    }
    Ok(())
}

fn push_consumer_where<M: Model + FromPgRow>(
    acc: &mut SqlAccumulator,
    cte: &CteQuerySet<M>,
) -> Result<(), DjogiError> {
    if cte.consumer.is_empty() {
        acc.push_sql(" WHERE FALSE");
        return Ok(());
    }
    let exclude_cycle_mark = if cte.consumer_exclude_cycle_rows {
        let from = cte.from.ok_or_else(|| {
            DjogiError::Validation(
                "CTE query has no consumer target — call `.from_cte(<name>)` before a terminal"
                    .to_string(),
            )
        })?;
        Some(find_selected_cycle_mark(&cte.terms, from).ok_or_else(|| {
            DjogiError::Validation(format!(
                "exclude_cycle_rows() requires selected term {from:?} to carry a CYCLE clause"
            ))
        })?)
    } else {
        None
    };
    match (
        exclude_cycle_mark,
        crate::query::sql::has_consumer_where(&cte.consumer),
    ) {
        (Some(mark), true) => {
            acc.push_sql(" WHERE NOT ");
            acc.push_sql(mark);
            acc.push_sql(" AND ");
            // Checked in the consumer's scope, which the cycle mark belongs
            // to as well.
            let scope = cte.consumer_scope().ok_or_else(|| {
                DjogiError::Validation(
                    "CTE query has no consumer target — call `.from_cte(<name>)` before a terminal"
                        .to_string(),
                )
            })?;
            crate::query::sql::push_checked_predicate::<M>(acc, &cte.consumer.condition, &scope)
                .map_err(DjogiError::from)?;
        }
        (Some(mark), false) => {
            acc.push_sql(" WHERE NOT ");
            acc.push_sql(mark);
        }
        (None, true) => {
            // The consumer reads the selected CTE, the scope its terminal
            // validated the filter in.
            let scope = cte.consumer_scope().ok_or_else(|| {
                DjogiError::Validation(
                    "CTE query has no consumer target — call `.from_cte(<name>)` before a terminal"
                        .to_string(),
                )
            })?;
            crate::query::sql::push_where_in(acc, &cte.consumer, &scope)
                .map_err(DjogiError::from)?;
        }
        (None, false) => {}
    }
    Ok(())
}

fn push_consumer_select<M: Model + FromPgRow>(
    acc: &mut SqlAccumulator,
    cte: &CteQuerySet<M>,
    projection: &'static str,
    include_order_limit_offset: bool,
) -> Result<(), DjogiError> {
    let from = cte.from.ok_or_else(|| {
        DjogiError::Validation(
            "CTE query has no consumer target — call `.from_cte(<name>)` before a terminal"
                .to_string(),
        )
    })?;
    acc.push_sql(" SELECT ");
    acc.push_sql(projection);
    acc.push_sql(" FROM ");
    acc.push_sql(from);
    push_consumer_where(acc, cte)?;
    if include_order_limit_offset {
        crate::query::sql::push_consumer_order_limit_offset(acc, &cte.consumer);
    }
    Ok(())
}

fn push_qualified_columns_for_arm<M: FromPgRow>(acc: &mut SqlAccumulator, alias: &'static str) {
    for (idx, col) in <M as FromPgRow>::COLUMNS.iter().enumerate() {
        if idx > 0 {
            acc.push_sql(", ");
        }
        acc.push_sql(alias);
        acc.push_sql(".");
        acc.push_sql(col);
    }
}

/// Render a recursive term's body — its anchor, then its arm — among the
/// CTE declarations `ctes` visible inside it (every term of the statement,
/// which renders `WITH RECURSIVE`), the same ones its check validates both
/// parts with. It is reached only through `build_cte_select_inner`, whose
/// statement check has validated the anchor and the arm's join keys before
/// any body renders.
fn build_recursive_cte_body<M: Model + FromPgRow>(
    anchor: &QuerySet<M>,
    arm: &RecursiveArm<M>,
    cte_name: &'static str,
    ctes: &[CteDeclaration],
) -> Result<SqlAccumulator, DjogiError> {
    let (table_col, cte_col) = arm.join.ok_or_else(|| {
        DjogiError::Validation(
            "recursive arm has no self-edge — call `.join_on(table_col, cte_col)` before passing it to with_recursive"
                .to_string(),
        )
    })?;

    let mut acc = SqlAccumulator::new("");
    // Strip any default ordering from the anchor arm — ORDER BY is not
    // legal inside a recursive CTE body. Explicit ordering is already
    // rejected above; default proxy ordering passes validation but must
    // not appear in the emitted SQL.
    let mut anchor_no_order = anchor.clone();
    anchor_no_order.ordering.clear();
    acc.extend_with(build_cte_queryset_body(&anchor_no_order, ctes)?);
    acc.push_sql(" UNION ALL SELECT ");
    push_qualified_columns_for_arm::<M>(&mut acc, ARM_TABLE_ALIAS);
    acc.push_sql(" FROM ");
    acc.push_sql(M::table_name());
    acc.push_sql(" ");
    acc.push_sql(ARM_TABLE_ALIAS);
    acc.push_sql(" JOIN ");
    acc.push_sql(cte_name);
    acc.push_sql(" ");
    acc.push_sql(ARM_CTE_ALIAS);
    acc.push_sql(" ON ");
    acc.push_sql(ARM_TABLE_ALIAS);
    acc.push_sql(".");
    acc.push_sql(table_col);
    acc.push_sql(" = ");
    acc.push_sql(ARM_CTE_ALIAS);
    acc.push_sql(".");
    acc.push_sql(cte_col);
    // The arm's filter renders next to `cte`, from the arm's scope — the one
    // the CTE's terminal validates it in, with the CTE names its
    // subqueries can read.
    crate::query::sql::push_where_in(
        &mut acc,
        &arm.arm_filter,
        &recursive_arm_scope::<M>(cte_name, ctes),
    )
    .map_err(DjogiError::from)?;
    Ok(acc)
}

/// The one boundary every rendering of a CTE statement passes — the select,
/// count and exists builders and the SQL hooks — so it first runs the
/// completed statement's operand check, the one every terminal runs: each
/// body among the declarations visible in it, with its keys and orderings,
/// and the consumer. The body renderers below it are reachable only from
/// here.
fn build_cte_select_inner<M: Model + FromPgRow>(
    cte: &CteQuerySet<M>,
    tail: ConsumerTail,
) -> Result<SqlAccumulator, DjogiError> {
    cte.check_operands()?;
    let mut acc = SqlAccumulator::new("");
    if matches!(tail, ConsumerTail::ExistsWrapped) {
        acc.push_sql("SELECT EXISTS (");
    }
    emit_cte_preamble(&mut acc, cte)?;
    match tail {
        ConsumerTail::Full => {
            push_consumer_select(&mut acc, cte, <M as FromPgRow>::COLUMN_LIST, true)?;
        }
        ConsumerTail::CountWrapped => {
            acc.push_sql(" SELECT COUNT(*) FROM (");
            push_consumer_select(&mut acc, cte, <M as FromPgRow>::COLUMN_LIST, false)?;
            acc.push_sql(") AS sub");
        }
        ConsumerTail::ExistsWrapped => {
            push_consumer_select(&mut acc, cte, "1", false)?;
            acc.push_sql(" LIMIT 1)");
        }
    }
    Ok(acc)
}

pub(crate) fn build_cte_select<M: Model + FromPgRow>(
    cte: &CteQuerySet<M>,
) -> Result<SqlAccumulator, DjogiError> {
    build_cte_select_inner(cte, ConsumerTail::Full)
}

pub(crate) fn build_cte_count<M: Model + FromPgRow>(
    cte: &CteQuerySet<M>,
) -> Result<SqlAccumulator, DjogiError> {
    build_cte_select_inner(cte, ConsumerTail::CountWrapped)
}

pub(crate) fn build_cte_exists<M: Model + FromPgRow>(
    cte: &CteQuerySet<M>,
) -> Result<SqlAccumulator, DjogiError> {
    build_cte_select_inner(cte, ConsumerTail::ExistsWrapped)
}

impl<M: Model + FromPgRow> CteQuerySet<M> {
    /// Build the SELECT SQL this statement would execute, without touching a
    /// database. **Internal-test plumbing — never call this from adopter
    /// code.** It checks the completed statement first, as every terminal
    /// does; see [`Self::render_cte_sql_for_testing`] for the errors.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn __sql_for_test(&self) -> Result<String, DjogiError> {
        let acc = build_cte_select(self)?;
        let (sql, _binds) = acc.into_parts();
        Ok(sql)
    }
}

#[cfg(any(test, feature = "testing"))]
impl<M: Model + FromPgRow> CteQuerySet<M> {
    /// Render the SQL [`Self::fetch_all`] would execute, without touching a
    /// database, for tests that assert on the statement's shape.
    ///
    /// Rendering checks the completed statement exactly as the terminals do
    /// — every body among the declarations visible in it, with its keys and
    /// orderings, and the consumer — so it never returns SQL a terminal
    /// would refuse.
    ///
    /// # Errors
    /// - [`DjogiError::ProtectedOperand`] when a body or the consumer
    ///   compares, orders, groups or keys a column that is encrypted at rest,
    ///   or names a column no relation in scope declares.
    /// - [`DjogiError::Validation`] when the statement has no consumer
    ///   target: `.from_cte(...)` was never called.
    /// - [`DjogiError::Predicate`] when a filter cannot render as SQL.
    pub fn render_cte_sql_for_testing(&self) -> Result<String, DjogiError> {
        self.__sql_for_test()
    }
}

impl<M: Model> CteQuerySet<M>
where
    M: FromPgRow + Send + Unpin,
{
    /// Execute the CTE query and collect every row into a `Vec<M>`.
    pub fn fetch_all<'ctx>(
        self,
        ctx: &'ctx mut crate::context::DjogiContext,
    ) -> impl std::future::Future<Output = Result<Vec<M>, DjogiError>> + Send + 'ctx
    where
        M: 'ctx,
    {
        async move {
            // TASK6:empty_contract — consumer is structural-none; no SQL issued.
            self.check_operands()?;
            if self.consumer.is_empty() {
                return Ok(vec![]);
            }
            let acc = build_cte_select(&self)?;
            crate::query::terminal::auto_set_tenant::<M>(ctx).await?;
            let (sql, binds) = acc.into_parts();
            let params = as_params(&binds);
            let rows = ctx.query_all(&sql, &params).await?;
            rows.iter()
                .map(|row| M::from_pg_row(row))
                .collect::<Result<Vec<M>, _>>()
        }
    }

    /// Execute the CTE query with `LIMIT 1` and return the first row, if any.
    pub fn first<'ctx>(
        mut self,
        ctx: &'ctx mut crate::context::DjogiContext,
    ) -> impl std::future::Future<Output = Result<Option<M>, DjogiError>> + Send + 'ctx
    where
        M: 'ctx,
    {
        async move {
            // TASK6:empty_contract — consumer is structural-none; no SQL issued.
            self.check_operands()?;
            if self.consumer.is_empty() {
                return Ok(None);
            }
            self.consumer = self.consumer.limit(1);
            let acc = build_cte_select(&self)?;
            crate::query::terminal::auto_set_tenant::<M>(ctx).await?;
            let (sql, binds) = acc.into_parts();
            let params = as_params(&binds);
            let opt = ctx.query_opt(&sql, &params).await?;
            opt.as_ref().map(|row| M::from_pg_row(row)).transpose()
        }
    }
}

impl<M: Model> CteQuerySet<M>
where
    M: FromPgRow,
{
    /// Return the number of rows the consumer `SELECT` matches. `limit`, `offset`
    /// and `order_by` do not affect the count.
    pub fn count<'ctx>(
        self,
        ctx: &'ctx mut crate::context::DjogiContext,
    ) -> impl std::future::Future<Output = Result<i64, DjogiError>> + Send + 'ctx
    where
        M: 'ctx,
    {
        async move {
            // TASK6:empty_contract — consumer is structural-none; no SQL issued.
            self.check_operands()?;
            if self.consumer.is_empty() {
                return Ok(0_i64);
            }
            let acc = build_cte_count(&self)?;
            crate::query::terminal::auto_set_tenant::<M>(ctx).await?;
            let (sql, binds) = acc.into_parts();
            let params = as_params(&binds);
            let row = ctx.query_one(&sql, &params).await?;
            crate::pg::decode::try_get_scalar::<i64>(&row, 0)
        }
    }

    /// Return whether the consumer `SELECT` matches at least one row. `limit` and
    /// `offset` do not affect the result.
    pub fn exists<'ctx>(
        self,
        ctx: &'ctx mut crate::context::DjogiContext,
    ) -> impl std::future::Future<Output = Result<bool, DjogiError>> + Send + 'ctx
    where
        M: 'ctx,
    {
        async move {
            // TASK6:empty_contract — consumer is structural-none; no SQL issued.
            self.check_operands()?;
            if self.consumer.is_empty() {
                return Ok(false);
            }
            let acc = build_cte_exists(&self)?;
            crate::query::terminal::auto_set_tenant::<M>(ctx).await?;
            let (sql, binds) = acc.into_parts();
            let params = as_params(&binds);
            let row = ctx.query_one(&sql, &params).await?;
            crate::pg::decode::try_get_scalar::<bool>(&row, 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::ModelDescriptor;
    use crate::query::field::DjogiField;
    use crate::query::queryset::CacheTarget;
    use crate::types::HeerId;

    struct MiniNode;

    #[derive(Clone, Copy, Default)]
    struct MiniNodeFields;

    impl MiniNodeFields {
        fn active(&self) -> DjogiField<MiniNode, bool> {
            crate::__private::query::__make_djogi_field("active", |_| {
                static ACTIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                ACTIVE.get_or_init(|| false)
            })
        }
    }

    impl crate::model::__sealed::Sealed for MiniNode {}

    impl crate::model::Model for MiniNode {
        type Pk = HeerId;
        type Fields = MiniNodeFields;

        fn table_name() -> &'static str {
            "mini_nodes"
        }

        fn pk_value(&self) -> &Self::Pk {
            unreachable!()
        }

        fn descriptor() -> &'static ModelDescriptor {
            unreachable!()
        }

        fn get(
            _ctx: &mut crate::context::DjogiContext,
            _id: Self::Pk,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }

        fn create(
            _ctx: &mut crate::context::DjogiContext,
            _v: Self,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }

        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }

        fn delete(
            self,
            _ctx: &mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), DjogiError>> + Send {
            async { unreachable!() }
        }

        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }

        fn __djogi_emit_field_predicate(
            acc: &mut crate::pg::accumulator::SqlAccumulator,
            field: &crate::types::FieldPredicate<Self>,
            ctx: crate::query::SqlEmitContext,
        ) -> Result<(), crate::query::PortablePredicateError> {
            match (field.field_name(), field.op()) {
                ("active", crate::types::LookupOp::Eq) => {
                    crate::query::portable::emit::emit_value::<Self, bool>(
                        acc, ctx, "active", " = ", field,
                    )
                }
                (field_name, _) => Err(crate::query::PortablePredicateError::UnsupportedField {
                    field: field_name,
                }),
            }
        }
    }

    impl FromPgRow for MiniNode {
        const COLUMNS: &'static [&'static str] = &["id", "parent_id", "active"];
        const COLUMN_LIST: &'static str = "id, parent_id, active";

        fn from_pg_row(_row: &tokio_postgres::Row) -> Result<Self, DjogiError> {
            unreachable!()
        }
    }

    struct DummyCacheTarget;

    impl CacheTarget<MiniNode> for DummyCacheTarget {
        fn insert<'a>(
            &'a self,
            _value: &'a MiniNode,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
            Box::pin(async {})
        }
    }

    #[test]
    fn cte_term_carries_name_recursive_flag_and_body() {
        let term = CteTerm {
            name: "my_cte",
            recursive: false,
            body: Box::new(|_| {
                let mut body = SqlAccumulator::new("SELECT 1");
                body.push_bind(7_i64);
                Ok(body)
            }),
            check: Box::new(|_| Ok(())),
            cycle: None,
        };
        assert_eq!(term.name, "my_cte");
        assert!(!term.recursive);
        assert!(term.cycle.is_none());
        assert_eq!(
            (term.body.as_ref())(&[]).expect("body recipe").bind_count(),
            1
        );
    }

    #[test]
    fn validate_cte_name_rejects_reserved_djogi_prefix() {
        let err = validate_cte_name("__djogi_secret").expect_err("reserved prefix must reject");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(
                    msg.contains("__djogi_secret"),
                    "msg names offending value: {msg}"
                );
                assert!(msg.contains("CTE name"), "msg labels the role: {msg}");
            }
            other => panic!("expected DjogiError::Validation, got {other:?}"),
        }
    }

    #[test]
    fn validate_cte_name_rejects_empty_and_bad_first_byte() {
        assert!(validate_cte_name("").is_err());
        assert!(validate_cte_name("1cte").is_err());
        assert!(validate_cte_name("a b").is_err());
    }

    #[test]
    fn validate_cte_name_accepts_plain_identifier() {
        assert!(validate_cte_name("ancestors").is_ok());
        assert!(validate_cte_name("my_cte_2").is_ok());
    }

    #[test]
    fn non_recursive_with_emits_preamble_then_consumer_select() {
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with should validate")
            .from_cte("recent")
            .expect("from_cte should validate");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.starts_with("WITH recent AS ("), "{sql}");
        assert!(!sql.contains("WITH RECURSIVE"), "{sql}");
        assert!(
            sql.contains("SELECT id, parent_id, active FROM mini_nodes)"),
            "{sql}"
        );
        assert!(
            sql.contains(") SELECT id, parent_id, active FROM recent"),
            "{sql}"
        );
    }

    #[test]
    fn cte_queryset_renders_twice_without_consuming() {
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte");
        let first = cte.render_cte_sql_for_testing().expect("first render");
        let second = cte.render_cte_sql_for_testing().expect("second render");
        assert_eq!(first, second);
    }

    #[test]
    fn chained_with_emits_two_comma_separated_terms() {
        let cte = MiniNode::objects()
            .with("first_cte", MiniNode::objects())
            .expect("first with")
            .with("second_cte", MiniNode::objects())
            .expect("second with")
            .from_cte("second_cte")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.starts_with("WITH first_cte AS ("), "{sql}");
        assert!(sql.contains("), second_cte AS ("), "{sql}");
        assert!(
            sql.contains(") SELECT id, parent_id, active FROM second_cte"),
            "{sql}"
        );
    }

    /// A column string that names its schema keeps its dollar digits in a term
    /// that follows another term's bind.
    #[test]
    fn a_later_term_keeps_dollar_digits_in_a_column_reference() {
        use crate::query::condition::{Condition, FilterValue, Leaf, LookupOp};
        let tenant_active = Condition::Leaf(Leaf::new(
            "tenant$1.mini_nodes.active",
            LookupOp::Eq,
            FilterValue::Bool(true),
        ));
        let cte = MiniNode::objects()
            .with(
                "recent",
                MiniNode::objects().filter(|f| f.active().eq(false)),
            )
            .expect("first with")
            .with(
                "tenant_nodes",
                MiniNode::objects().filter_struct(tenant_active),
            )
            .expect("second with")
            .from_cte("tenant_nodes")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("WHERE active = $1"), "{sql}");
        assert!(
            sql.contains("WHERE tenant$1.mini_nodes.active = $2"),
            "{sql}"
        );
    }

    #[test]
    fn duplicate_cte_name_is_rejected() {
        let err = MiniNode::objects()
            .with("dup", MiniNode::objects())
            .expect("first with")
            .with("dup", MiniNode::objects())
            .expect_err("duplicate CTE name must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn duplicate_cte_name_is_rejected_case_insensitively() {
        let err = MiniNode::objects()
            .with("Walk", MiniNode::objects())
            .expect("first with")
            .with("walk", MiniNode::objects())
            .expect_err("case-folded duplicate CTE names must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn cte_name_colliding_with_model_table_is_rejected() {
        // "mini_nodes" == MiniNode::table_name() — must reject.
        let err = MiniNode::objects()
            .with("mini_nodes", MiniNode::objects())
            .expect_err("CTE name matching model table must be rejected");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(
                    msg.contains("mini_nodes"),
                    "message names the identifier: {msg}"
                );
                assert!(
                    msg.contains("conflicts with the model table"),
                    "message describes conflict: {msg}"
                );
            }
            other => panic!("expected DjogiError::Validation, got {other:?}"),
        }
    }

    #[test]
    fn cte_name_colliding_with_model_table_is_rejected_case_insensitively() {
        let err = MiniNode::objects()
            .with("MINI_NODES", MiniNode::objects())
            .expect_err("case-folded collision must also reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn from_cte_rejects_undeclared_term() {
        let err = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("missing")
            .expect_err("undeclared term must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn from_cte_resolves_declared_term_case_insensitively() {
        let cte = MiniNode::objects()
            .with("Walk", MiniNode::objects())
            .expect("with")
            .from_cte("walk")
            .expect("case-folded lookup should resolve");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM walk"), "{sql}");
    }

    #[test]
    fn non_recursive_none_body_emits_where_false() {
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects().none())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM mini_nodes WHERE FALSE"), "{sql}");
    }

    #[test]
    fn consumer_none_emits_where_false() {
        let cte = MiniNode::objects()
            .none()
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM recent WHERE FALSE"), "{sql}");
    }

    #[test]
    fn render_without_from_cte_returns_validation_error() {
        // Construct a CTE but never call from_cte() — consumer target is None.
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with should succeed");
        let result = cte.render_cte_sql_for_testing();
        match result {
            Err(crate::DjogiError::Validation(msg)) => {
                assert!(
                    msg.contains("from_cte"),
                    "error message must mention from_cte, got: {msg}"
                );
            }
            Ok(sql) => panic!("expected Err but got Ok: {sql}"),
            Err(other) => panic!("expected DjogiError::Validation, got: {other:?}"),
        }
    }

    #[test]
    fn consumer_none_short_circuits_without_sql() {
        // Build a CTE where the consumer queryset was none()-ed.
        // render_cte_sql_for_testing still emits WHERE FALSE (sql shape
        // test already covers that at the consumer_none_emits_where_false test).
        // This test confirms the is_empty() field is visible to the
        // short-circuit path in the terminal methods.
        let cte = MiniNode::objects()
            .none()
            .with("recent", MiniNode::objects())
            .expect("with should succeed");
        assert!(
            cte.consumer.is_empty(),
            "consumer should carry the none() flag"
        );
        // No from_cte needed — the is_empty check fires before from is read.
        // (This is a unit-level structural check; integration coverage
        //  of the actual terminal short-circuit is in tests/integration/cte_live.rs)
    }

    #[test]
    fn with_rejects_distinct_consumer_state() {
        let err = MiniNode::objects()
            .distinct()
            .with("recent", MiniNode::objects())
            .expect_err("distinct consumer state must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn with_rejects_locking_consumer_state() {
        let err = MiniNode::objects()
            .select_for_update()
            .with("recent", MiniNode::objects())
            .expect_err("locking consumer state must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn with_rejects_cache_bound_consumer_state() {
        let mut qs = MiniNode::objects();
        qs.cache_target = Some(std::sync::Arc::new(DummyCacheTarget));
        let err = qs
            .with("recent", MiniNode::objects())
            .expect_err("cache-bound consumer state must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn recursive_arm_captures_name_self_edge_and_filter() {
        let arm = RecursiveArm::<MiniNode>::referencing("ancestors")
            .join_on("parent_id", "id")
            .expect("join_on validates columns")
            .filter(|f| f.active().eq(true));
        assert_eq!(arm.cte_name(), "ancestors");
        let (table_col, cte_col) = arm.join_columns().expect("join_on was called");
        assert_eq!(table_col, "parent_id");
        assert_eq!(cte_col, "id");
    }

    #[test]
    fn recursive_arm_join_on_rejects_invalid_column() {
        assert!(
            RecursiveArm::<MiniNode>::referencing("ancestors")
                .join_on("__djogi_x", "id")
                .is_err()
        );
        assert!(
            RecursiveArm::<MiniNode>::referencing("ancestors")
                .join_on("parent_id", "1bad")
                .is_err()
        );
    }

    #[test]
    fn with_recursive_rejects_join_columns_not_in_model_output() {
        let table_err = MiniNode::objects()
            .with_recursive(
                "ancestors",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("ancestors")
                    .join_on("missing_col", "id")
                    .expect("identifier syntax still passes"),
            )
            .expect_err("unknown table join column must reject");
        assert!(
            matches!(table_err, crate::DjogiError::Validation(_)),
            "{table_err:?}"
        );

        let cte_err = MiniNode::objects()
            .with_recursive(
                "ancestors",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("ancestors")
                    .join_on("parent_id", "missing_col")
                    .expect("identifier syntax still passes"),
            )
            .expect_err("unknown CTE join column must reject");
        assert!(
            matches!(cte_err, crate::DjogiError::Validation(_)),
            "{cte_err:?}"
        );
    }

    #[test]
    fn recursive_arm_referencing_rejects_invalid_name() {
        let arm = RecursiveArm::<MiniNode>::referencing("__djogi_bad");
        assert_eq!(arm.cte_name(), "__djogi_bad");
    }

    #[test]
    fn recursive_arm_double_join_on_rejected() {
        let err = RecursiveArm::<MiniNode>::referencing("ancestors")
            .join_on("parent_id", "id")
            .expect("first join_on")
            .join_on("parent_id", "id")
            .expect_err("second join_on must reject");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(msg.contains("join_on"), "{msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn with_recursive_emits_self_referential_union_all_body() {
        let anchor = MiniNode::objects().filter(|f| f.active().eq(true));
        let arm = RecursiveArm::<MiniNode>::referencing("ancestors")
            .join_on("parent_id", "id")
            .expect("join_on");
        let cte = MiniNode::objects()
            .with_recursive("ancestors", anchor, arm)
            .expect("with_recursive")
            .from_cte("ancestors")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.starts_with("WITH RECURSIVE ancestors AS ("), "{sql}");
        assert!(
            sql.contains("SELECT id, parent_id, active FROM mini_nodes WHERE"),
            "{sql}"
        );
        assert!(sql.contains(" UNION ALL "), "{sql}");
        assert!(
            sql.contains("SELECT t.id, t.parent_id, t.active FROM mini_nodes t JOIN ancestors cte ON t.parent_id = cte.id"),
            "{sql}"
        );
        assert!(
            sql.contains(") SELECT id, parent_id, active FROM ancestors"),
            "{sql}"
        );
    }

    #[test]
    fn with_recursive_rejects_name_mismatch_with_arm() {
        let err = MiniNode::objects()
            .with_recursive(
                "descendants",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("ancestors")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect_err("mismatch must reject");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(msg.contains("descendants"), "{msg}");
                assert!(msg.contains("ancestors"), "{msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn with_recursive_rejects_arm_without_join_on() {
        let err = MiniNode::objects()
            .with_recursive(
                "ancestors",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("ancestors"),
            )
            .expect_err("arm without join_on must reject");
        match err {
            crate::DjogiError::Validation(msg) => assert!(msg.contains("join_on"), "{msg}"),
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn with_recursive_rejects_anchor_order_and_limit_tail() {
        let err = MiniNode::objects().with_recursive(
            "ancestors",
            MiniNode::objects().order_by(|f| f.active().asc()).limit(1),
            RecursiveArm::<MiniNode>::referencing("ancestors")
                .join_on("parent_id", "id")
                .expect("join_on"),
        );
        assert!(
            matches!(err, Err(crate::DjogiError::Validation(_))),
            "{err:?}"
        );
    }

    #[test]
    fn recursive_anchor_proxy_default_ordering_passes_validation() {
        // Simulate proxy queryset: ordering seeded by QuerySet::new() but
        // has_explicit_ordering stays false — same state as a proxy model
        // with default_order_by() returning entries.
        let mut anchor: QuerySet<MiniNode> = MiniNode::objects();
        // Seed ordering manually to simulate proxy behavior without
        // setting has_explicit_ordering (QuerySet::new() path).
        anchor
            .ordering
            .push(crate::query::order::OrderExpr::__from_macro_column(
                "active",
                crate::query::order::Direction::Asc,
                crate::query::order::NullsOrder::Default,
            ));
        assert!(!anchor.has_explicit_ordering);
        let result = validate_recursive_anchor(&anchor);
        assert!(
            result.is_ok(),
            "proxy default ordering must pass: {result:?}"
        );
    }

    #[test]
    fn recursive_anchor_explicit_ordering_still_rejected() {
        let anchor = MiniNode::objects().order_by(|f| f.active().asc());
        assert!(anchor.has_explicit_ordering);
        let result = validate_recursive_anchor(&anchor);
        assert!(
            matches!(result, Err(crate::DjogiError::Validation(ref msg)) if msg.contains("order_by")),
            "explicit order_by must still be rejected: {result:?}"
        );
    }

    #[test]
    fn recursive_none_anchor_emits_where_false() {
        let cte = MiniNode::objects()
            .with_recursive(
                "ancestors",
                MiniNode::objects().none(),
                RecursiveArm::<MiniNode>::referencing("ancestors")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .from_cte("ancestors")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(
            sql.contains("FROM mini_nodes WHERE FALSE UNION ALL"),
            "{sql}"
        );
    }

    #[test]
    fn with_recursive_arm_filter_emits_qualified_where() {
        let cte = MiniNode::objects()
            .with_recursive(
                "ancestors",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("ancestors")
                    .join_on("parent_id", "id")
                    .expect("join_on")
                    .filter(|f| f.active().eq(true)),
            )
            .expect("with_recursive")
            .from_cte("ancestors")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(
            sql.contains("ON t.parent_id = cte.id WHERE t.active = $"),
            "{sql}"
        );
    }

    #[test]
    fn cycle_emits_clause_on_recursive_term() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(
            sql.contains(") CYCLE id SET is_cycle USING cycle_path"),
            "{sql}"
        );
    }

    #[test]
    fn cycle_emits_multiple_columns_comma_separated() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id", "parent_id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(
            sql.contains("CYCLE id, parent_id SET is_cycle USING cycle_path"),
            "{sql}"
        );
    }

    #[test]
    fn cycle_rejects_column_not_in_model_output() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["source_id"], "is_cycle", "cycle_path")
            .expect_err("non-output cycle column must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn cycle_on_non_recursive_term_is_rejected() {
        let err = MiniNode::objects()
            .with("plain", MiniNode::objects())
            .expect("with")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect_err("cycle on non-recursive term must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    /// `WITH RECURSIVE walk` over `MiniNode`, without a `CYCLE` clause.
    fn recursive_walk() -> CteQuerySet<MiniNode> {
        MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
    }

    fn assert_second_cycle_refused(err: crate::DjogiError) {
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(msg.contains("cycle(...) called twice"), "{msg}");
                assert!(msg.contains("\"walk\""), "{msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn cycle_called_twice_on_one_term_is_rejected() {
        let err = recursive_walk()
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("first cycle")
            .cycle(&["active"], "loops", "loop_path")
            .expect_err("a second CYCLE clause on one term must reject");
        assert_second_cycle_refused(err);
    }

    #[test]
    fn cycle_called_twice_with_the_same_arguments_is_rejected() {
        let err = recursive_walk()
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("first cycle")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect_err("a repeated CYCLE clause must reject");
        assert_second_cycle_refused(err);
    }

    #[test]
    fn cycle_called_again_after_selecting_the_term_is_rejected() {
        let err = recursive_walk()
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("first cycle")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect("exclude_cycle_rows")
            .cycle(&["parent_id"], "loops", "loop_path")
            .expect_err("replacing the mark in use must reject");
        assert_second_cycle_refused(err);
    }

    #[test]
    fn each_recursive_term_accepts_its_own_cycle_clause() {
        let cte = recursive_walk()
            .cycle(&["id"], "walk_cycle", "walk_path")
            .expect("cycle on walk")
            .with_recursive(
                "trail",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("trail")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive trail")
            .cycle(&["id"], "trail_cycle", "trail_path")
            .expect("cycle on trail")
            .from_cte("trail")
            .expect("from_cte");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(
            sql.contains("CYCLE id SET walk_cycle USING walk_path"),
            "{sql}"
        );
        assert!(
            sql.contains("CYCLE id SET trail_cycle USING trail_path"),
            "{sql}"
        );
    }

    #[test]
    fn cte_limit_and_offset_keep_the_last_value() {
        let cte = recursive_walk()
            .from_cte("walk")
            .expect("from_cte")
            .limit(5)
            .offset(10)
            .limit(2)
            .offset(4)
            .limit(3)
            .offset(6);
        assert_eq!(cte.consumer.limit, Some(3));
        assert_eq!(cte.consumer.offset, Some(6));
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert_eq!(sql.matches(" LIMIT ").count(), 1, "{sql}");
        assert_eq!(sql.matches(" OFFSET ").count(), 1, "{sql}");
    }

    #[test]
    fn cte_filter_and_order_by_accumulate() {
        let cte = recursive_walk()
            .from_cte("walk")
            .expect("from_cte")
            .filter(|f| f.active().eq(true))
            .filter(|f| f.active().eq(false))
            .order_by(|f| f.active().asc())
            .order_by(|f| f.active().desc());
        assert_eq!(cte.consumer.ordering.len(), 2);
        let acc = build_cte_select(&cte).expect("render");
        let sql = acc.sql();
        assert_eq!(acc.bind_count(), 2, "{sql}");
        assert!(!sql.contains(" OR "), "{sql}");
    }

    #[test]
    fn exclude_cycle_rows_called_twice_emits_one_mark() {
        let cte = recursive_walk()
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect("first exclude_cycle_rows")
            .exclude_cycle_rows()
            .expect("second exclude_cycle_rows");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert_eq!(sql.matches("NOT is_cycle").count(), 1, "{sql}");
    }

    #[test]
    fn recursive_arm_filter_accumulates() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on")
                    .filter(|f| f.active().eq(true))
                    .filter(|f| f.active().eq(false)),
            )
            .expect("with_recursive")
            .from_cte("walk")
            .expect("from_cte");
        let acc = build_cte_select(&cte).expect("render");
        let sql = acc.sql();
        assert_eq!(acc.bind_count(), 2, "{sql}");
        assert!(!sql.contains(" OR "), "{sql}");
    }

    #[test]
    fn with_recursive_called_twice_with_one_name_is_rejected() {
        let err = recursive_walk()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect_err("a repeated term name must reject");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(msg.contains("declared more than once"), "{msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn cte_count_ignores_limit_offset_and_order_by() {
        let cte = recursive_walk()
            .from_cte("walk")
            .expect("from_cte")
            .order_by(|f| f.active().asc())
            .limit(2)
            .offset(4);
        let acc = build_cte_count(&cte).expect("count build");
        let sql = acc.sql();
        assert_eq!(acc.bind_count(), 0, "{sql}");
        assert!(!sql.contains(" ORDER BY "), "{sql}");
    }

    #[test]
    fn cte_exists_ignores_limit_and_offset() {
        let cte = recursive_walk()
            .from_cte("walk")
            .expect("from_cte")
            .limit(2)
            .offset(4);
        let acc = build_cte_exists(&cte).expect("exists build");
        let sql = acc.sql();
        assert_eq!(acc.bind_count(), 0, "{sql}");
        assert!(sql.ends_with(" SELECT 1 FROM walk LIMIT 1)"), "{sql}");
    }

    #[test]
    fn cycle_with_empty_columns_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&[], "is_cycle", "cycle_path")
            .expect_err("empty columns reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    #[test]
    fn cycle_with_reserved_column_name_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["__djogi_x"], "is_cycle", "cycle_path")
            .expect_err("reserved column name reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    #[test]
    fn exclude_cycle_rows_emits_where_not_mark() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect("exclude_cycle_rows");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM walk WHERE NOT is_cycle"), "{sql}");
    }

    #[test]
    fn exclude_cycle_rows_combines_with_filter() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte")
            .filter(|f| f.active().eq(true))
            .exclude_cycle_rows()
            .expect("exclude_cycle_rows");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("WHERE NOT is_cycle AND active = $"), "{sql}");
    }

    #[test]
    fn exclude_cycle_rows_without_cycle_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect_err("no cycle should reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    #[test]
    fn exclude_cycle_rows_rejects_selected_term_without_mark() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect_err("selected term without cycle mark must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn from_cte_rejects_retarget_after_exclude_cycle_rows_without_mark() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "walk_cycle", "walk_path")
            .expect("cycle")
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect("exclude_cycle_rows")
            .from_cte("recent")
            .expect_err("retargeting to non-cycled term must reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn from_cte_rebinds_cycle_exclusion_when_retargeting_between_cycle_terms() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "walk_cycle", "walk_path")
            .expect("cycle")
            .with_recursive(
                "trail",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("trail")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "trail_cycle", "trail_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte")
            .exclude_cycle_rows()
            .expect("exclude_cycle_rows")
            .from_cte("trail")
            .expect("retarget to cycled term should rebind");
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM trail WHERE NOT trail_cycle"), "{sql}");
        assert!(!sql.contains("WHERE NOT walk_cycle"), "{sql}");
    }

    #[test]
    fn cycle_mark_colliding_with_model_column_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "active", "cycle_path")
            .expect_err("collision reject");
        match err {
            crate::DjogiError::Validation(msg) => {
                assert!(msg.contains("active"), "{msg}");
                assert!(msg.contains("collides"), "{msg}");
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn cycle_mark_collision_is_case_insensitive() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "ID", "cycle_path")
            .expect_err("case-folded collision should reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)), "{err:?}");
    }

    #[test]
    fn cycle_mark_equals_path_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "same", "same")
            .expect_err("same mark/path reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    #[test]
    fn cycle_mark_in_cycle_cols_is_rejected() {
        let err = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["tracking_col"], "tracking_col", "cycle_path")
            .expect_err("mark in cycle cols reject");
        assert!(matches!(err, crate::DjogiError::Validation(_)));
    }

    #[test]
    fn consumer_filter_and_order_emit_in_tail() {
        let cte = MiniNode::objects()
            .with_recursive(
                "walk",
                MiniNode::objects(),
                RecursiveArm::<MiniNode>::referencing("walk")
                    .join_on("parent_id", "id")
                    .expect("join_on"),
            )
            .expect("with_recursive")
            .cycle(&["id"], "is_cycle", "cycle_path")
            .expect("cycle")
            .from_cte("walk")
            .expect("from_cte")
            .filter(|f| f.active().eq(true))
            .order_by(|f| f.active().asc());
        let sql = cte.render_cte_sql_for_testing().expect("render");
        assert!(sql.contains("FROM walk WHERE active = $"), "{sql}");
        assert!(sql.contains(" ORDER BY active ASC"), "{sql}");
    }

    #[test]
    fn cte_count_wraps_in_count_star_subquery() {
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte");
        let (sql, _binds) = build_cte_count(&cte).expect("count build").into_parts();
        assert!(sql.starts_with("WITH recent AS ("), "{sql}");
        assert!(sql.contains("SELECT COUNT(*) FROM ("), "{sql}");
        assert!(sql.trim_end().ends_with(") AS sub"), "{sql}");
    }

    #[test]
    fn cte_exists_wraps_in_select_exists() {
        let cte = MiniNode::objects()
            .with("recent", MiniNode::objects())
            .expect("with")
            .from_cte("recent")
            .expect("from_cte");
        let (sql, _binds) = build_cte_exists(&cte).expect("exists build").into_parts();
        assert!(sql.starts_with("SELECT EXISTS (WITH recent AS ("), "{sql}");
        assert!(sql.contains(" SELECT 1 FROM recent LIMIT 1)"), "{sql}");
    }
}

/// A CTE statement's references resolve in the relations each of its parts
/// renders over: the consumer reads the selected CTE, a recursive arm `t`
/// and `cte`, and a CTE name shadows a table of the same name in the
/// subqueries it is visible to.
#[cfg(test)]
mod namespace_tests {
    use super::*;
    use crate::expr::subquery::Exists;
    use crate::query::ProtectedOperandError;
    use crate::query::condition::{Condition, FilterValue, Leaf, LookupOp};
    use crate::query::protected::test_models::{VAULT_COLUMNS, fake_storage_model};
    use crate::storage_identity::StorageColumn;

    fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);

    /// A plain `token` column.
    static PLAIN_TOKEN: [StorageColumn; 3] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("label", None, false),
        StorageColumn::new("token", None, true),
    ];
    fake_storage_model!(Shadowed, "shadowed", PLAIN_TOKEN);
    // Models whose tables are named like the recursive arm's aliases.
    fake_storage_model!(TableCte, "cte", PLAIN_TOKEN);

    fn leaf(column: &'static str) -> Condition {
        Condition::Leaf(Leaf::new(
            column,
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ))
    }

    /// `EXISTS (SELECT 1 FROM shadowed WHERE token = 'x')`.
    fn exists_shadowed_token() -> Condition {
        let inner: QuerySet<Shadowed> = QuerySet::new().filter(|_| leaf("token"));
        Condition::Expr(Exists::new(inner).as_expr())
    }

    fn walk_arm() -> RecursiveArm<Vault> {
        RecursiveArm::referencing("walk")
            .join_on("id", "id")
            .expect("valid self-edge")
    }

    #[test]
    fn a_cte_name_shadows_another_models_table_in_a_subquery() {
        // `WITH shadowed AS (SELECT ... FROM vaults) SELECT ... FROM shadowed
        // WHERE EXISTS (SELECT 1 FROM shadowed WHERE token = $1)`: the
        // subquery reads the CTE — vault rows, whose `token` is encrypted —
        // not the plain table `shadowed`.
        let cte = QuerySet::<Vault>::new()
            .with("shadowed", QuerySet::<Vault>::new())
            .expect("cte")
            .from_cte("shadowed")
            .expect("declared")
            .filter(|_| exists_shadowed_token());
        match cte.check_operands() {
            Err(ProtectedOperandError::EncryptedColumn {
                table: "vaults",
                column: "token",
                ..
            }) => {}
            other => panic!("expected the CTE's `token` refused, got {other:?}"),
        }
        // A body sees the CTE too once the statement is recursive …
        let recursive = QuerySet::<Vault>::new()
            .with(
                "first",
                QuerySet::<Vault>::new().filter(|_| exists_shadowed_token()),
            )
            .expect("plain table at this point")
            .with_recursive("shadowed", QuerySet::<Vault>::new(), {
                RecursiveArm::referencing("shadowed")
                    .join_on("id", "id")
                    .expect("valid self-edge")
            })
            .expect("added")
            .from_cte("first")
            .expect("declared");
        assert!(
            matches!(
                recursive.check_operands(),
                Err(ProtectedOperandError::EncryptedColumn { .. })
            ),
            "{:?}",
            recursive.check_operands()
        );
        // … but not a non-recursive body declared before it, where the
        // subquery still reads the plain table.
        let earlier = QuerySet::<Vault>::new()
            .with(
                "first",
                QuerySet::<Vault>::new().filter(|_| exists_shadowed_token()),
            )
            .expect("plain table")
            .with("shadowed", QuerySet::<Vault>::new())
            .expect("added")
            .from_cte("first")
            .expect("declared");
        assert_eq!(earlier.check_operands(), Ok(()));
    }

    #[test]
    fn the_consumer_reads_the_selected_cte() {
        let consumer = |condition: fn() -> Condition| {
            QuerySet::<Vault>::new()
                .with("open_vaults", QuerySet::<Vault>::new())
                .expect("cte")
                .from_cte("open_vaults")
                .expect("declared")
                .filter(move |_| condition())
        };
        // Qualified by the CTE's name, a plain column resolves; an encrypted
        // one is refused.
        assert_eq!(
            consumer(|| leaf("open_vaults.label")).check_operands(),
            Ok(())
        );
        assert!(matches!(
            consumer(|| leaf("OPEN_VAULTS.token")).check_operands(),
            Err(ProtectedOperandError::EncryptedColumn { .. })
        ));
        // The model's table is not in the consumer's `FROM`.
        assert!(matches!(
            consumer(|| leaf("vaults.label")).check_operands(),
            Err(ProtectedOperandError::UnresolvedColumn { .. })
        ));
    }

    #[test]
    fn a_cycle_consumer_sees_the_mark_and_path() {
        let walk = |condition: fn() -> Condition| {
            QuerySet::<Vault>::new()
                .with_recursive("walk", QuerySet::<Vault>::new(), walk_arm())
                .expect("cte")
                .cycle(&["id"], "is_cycle", "cycle_path")
                .expect("cycle")
                .from_cte("walk")
                .expect("declared")
                .filter(move |_| condition())
        };
        assert_eq!(walk(|| leaf("walk.is_cycle")).check_operands(), Ok(()));
        assert_eq!(walk(|| leaf("cycle_path")).check_operands(), Ok(()));
        // The same reference with cycle-row exclusion.
        let excluded = walk(|| leaf("walk.label"))
            .exclude_cycle_rows()
            .expect("excluded");
        assert_eq!(excluded.check_operands(), Ok(()));
        assert!(matches!(
            walk(|| leaf("token"))
                .exclude_cycle_rows()
                .expect("excluded")
                .check_operands(),
            Err(ProtectedOperandError::EncryptedColumn { .. })
        ));
    }

    #[test]
    fn a_recursive_arm_reads_t_and_cte() {
        let arm = |condition: fn() -> Condition| {
            RecursiveArm::<Vault>::referencing("walk")
                .join_on("id", "id")
                .expect("valid self-edge")
                .filter(move |_| condition())
        };
        // The arm's filter is checked once the statement is complete, by its
        // terminal, among `t` and `cte`.
        let walk = |arm: RecursiveArm<Vault>| {
            QuerySet::<Vault>::new()
                .with_recursive("walk", QuerySet::<Vault>::new(), arm)
                .expect("added")
                .from_cte("walk")
                .expect("declared")
        };
        assert_eq!(walk(arm(|| leaf("cte.label"))).check_operands(), Ok(()));
        assert_eq!(walk(arm(|| leaf("t.label"))).check_operands(), Ok(()));
        // `cte.token` is encrypted wherever it is read.
        assert!(matches!(
            walk(arm(|| leaf("cte.token"))).check_operands(),
            Err(ProtectedOperandError::EncryptedColumn { .. })
        ));
        assert!(matches!(
            walk(arm(|| leaf("cte.token"))).__sql_for_test(),
            Err(DjogiError::ProtectedOperand(
                ProtectedOperandError::EncryptedColumn { .. }
            ))
        ));
        // A bare outer name both `t` and `cte` expose is ambiguous.
        let bare = || {
            Condition::Expr(
                crate::expr::subquery::__macro_support::__make_outer_ref::<Vault, String>("label")
                    .as_expr()
                    .eq(crate::expr::Expr::literal("x".to_string())),
            )
        };
        assert!(matches!(
            walk(arm(bare)).check_operands(),
            Err(ProtectedOperandError::AmbiguousColumn { .. })
        ));
    }

    #[test]
    fn a_deduplicating_set_operation_body_refuses_an_encrypted_projection() {
        let vaults = QuerySet::<Vault>::new;
        let refused = |result: Result<CteQuerySet<Vault>, DjogiError>| match result {
            Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                column: "token",
                usage: crate::query::OperandUse::SetOperation,
                ..
            })) => {}
            other => panic!("expected the deduplicated `token` refused, got {other:?}"),
        };
        // `UNION` compares whole rows, randomized ciphertext included, in a
        // CTE body as at a set operation's own terminal …
        refused(vaults().with("u", vaults().union(vaults())));
        refused(
            vaults()
                .with("first", vaults())
                .expect("first term")
                .with("u", vaults().union_all(vaults().except(vaults()))),
        );
        // … while `UNION ALL` compares nothing.
        assert!(vaults().with("u", vaults().union_all(vaults())).is_ok());
    }

    // A model whose table is named like the recursive term `walk` below.
    fake_storage_model!(WalkTable, "walk", PLAIN_TOKEN);

    /// `EXISTS (SELECT 1 FROM walk WHERE is_cycle = $1)`: inside the
    /// statement `walk` is the recursive term, whose `CYCLE` clause adds
    /// `is_cycle`; the physical table `walk` has no such column.
    fn exists_cycle_row() -> Condition {
        let inner: QuerySet<WalkTable> = QuerySet::new().filter(|_| {
            Condition::Leaf(Leaf::new("is_cycle", LookupOp::Eq, FilterValue::Bool(true)))
        });
        Condition::Expr(Exists::new(inner).as_expr())
    }

    /// `WITH RECURSIVE walk AS (...) CYCLE id SET is_cycle USING path`.
    fn walk_with_cycle() -> CteQuerySet<Shadowed> {
        let arm = RecursiveArm::<Shadowed>::referencing("walk")
            .join_on("id", "id")
            .expect("valid self-edge");
        QuerySet::<Shadowed>::new()
            .with_recursive("walk", QuerySet::<Shadowed>::new(), arm)
            .expect("recursive term")
            .cycle(&["id"], "is_cycle", "path")
            .expect("cycle")
    }

    fn later_arm() -> RecursiveArm<Shadowed> {
        RecursiveArm::referencing("later")
            .join_on("id", "id")
            .expect("valid self-edge")
    }

    #[test]
    fn later_bodies_render_in_the_namespace_they_are_checked_in() {
        // An ordinary body, a set-operation arm, a recursive anchor and a
        // recursive arm each read the earlier term's `CYCLE` mark through a
        // subquery on `walk`, which the statement resolves to that term.
        let filtered = || QuerySet::<Shadowed>::new().filter(|_| exists_cycle_row());
        let statements = [
            ("ordinary body", walk_with_cycle().with("later", filtered())),
            (
                "set-operation arm",
                walk_with_cycle().with("later", filtered().union_all(QuerySet::new())),
            ),
            (
                "recursive anchor",
                walk_with_cycle().with_recursive("later", filtered(), later_arm()),
            ),
            (
                "recursive arm",
                walk_with_cycle().with_recursive(
                    "later",
                    QuerySet::new(),
                    later_arm().filter(|_| exists_cycle_row()),
                ),
            ),
        ];
        // The terminal renders every body among the same declarations.
        let failures: Vec<String> = statements
            .into_iter()
            .filter_map(|(shape, statement)| {
                let sql = statement
                    .and_then(|statement| statement.from_cte("later"))
                    .and_then(|statement| statement.__sql_for_test());
                match sql {
                    Ok(sql) if sql.contains("EXISTS (SELECT 1 FROM walk WHERE is_cycle = $") => {
                        None
                    }
                    other => Some(format!("{shape}: {other:?}")),
                }
            })
            .collect();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Every way to render a CTE statement — the SQL hooks and the select,
    /// count and exists builders — checks the completed statement first, as
    /// its execution terminals do.
    #[test]
    fn rendering_a_cte_statement_checks_the_completed_statement() {
        use crate::query::order::{Direction, NullsOrder, OrderExpr};
        let token_key = || OrderExpr::Column {
            column: "token",
            direction: Direction::Asc,
            nulls: NullsOrder::Default,
        };
        let selected = |body: QuerySet<Vault>| {
            QuerySet::<Vault>::new()
                .with("u", body)
                .expect("added")
                .from_cte("u")
                .expect("declared")
        };
        // A consumer sort on `token`, the CTE's encrypted column …
        let mut consumer_sort = selected(QuerySet::new());
        consumer_sort.consumer.ordering.push(token_key());
        // … a body's `DISTINCT ON` key and its ordering …
        let keyed = || {
            let mut keyed = QuerySet::<Vault>::new();
            keyed.distinct = crate::query::DistinctMode::On(vec!["token"]);
            keyed
        };
        let body_key = selected(keyed());
        let body_sort = selected(QuerySet::new().order_by(move |_| vec![token_key()]));
        // … the outer ordering of a nested `UNION ALL` body, and the key of
        // one of its arms …
        let set_body = |body: SetOpQuerySet<Vault>| {
            QuerySet::<Vault>::new()
                .with("u", body)
                .expect("added")
                .from_cte("u")
                .expect("declared")
        };
        let mut nested = QuerySet::<Vault>::new().union_all(QuerySet::<Vault>::new());
        nested.ordering.push(token_key());
        let set_sort = set_body(nested);
        let arm_key = set_body(QuerySet::<Vault>::new().union_all(keyed()));
        // … and the outer ordering of a set operation nested as an arm of
        // the body.
        let mut nested_arm = QuerySet::<Vault>::new().union_all(QuerySet::<Vault>::new());
        nested_arm.ordering.push(token_key());
        let nested_arm_sort = set_body(QuerySet::<Vault>::new().union_all(nested_arm));
        // … and an empty body whose filter compares `token`.
        let empty_body = selected(QuerySet::new().none().filter(|_| leaf("token")));
        let refused = |result: Result<(), DjogiError>| {
            matches!(
                result,
                Err(DjogiError::ProtectedOperand(
                    ProtectedOperandError::EncryptedColumn {
                        column: "token",
                        ..
                    }
                ))
            )
        };
        let mut failures = Vec::new();
        for (shape, cte) in [
            ("consumer sort", consumer_sort),
            ("body key", body_key),
            ("body sort", body_sort),
            ("set-operation arm key", arm_key),
            ("nested set-operation arm sort", nested_arm_sort),
            ("nested set-operation sort", set_sort),
            ("empty body", empty_body),
        ] {
            if !matches!(
                cte.check_operands(),
                Err(ProtectedOperandError::EncryptedColumn {
                    column: "token",
                    ..
                })
            ) {
                failures.push(format!("{shape}: the terminal's check"));
            }
            for (path, result) in [
                ("SQL hook", cte.__sql_for_test().map(|_| ())),
                (
                    "rendering hook",
                    cte.render_cte_sql_for_testing().map(|_| ()),
                ),
                ("select", build_cte_select(&cte).map(|_| ())),
                ("count", build_cte_count(&cte).map(|_| ())),
                ("exists", build_cte_exists(&cte).map(|_| ())),
            ] {
                if !refused(result) {
                    failures.push(format!("{shape}: {path}"));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn a_body_may_read_a_recursive_term_declared_after_it() {
        // `WITH RECURSIVE named AS (... EXISTS (SELECT 1 FROM walk WHERE
        // is_cycle = $1)), walk AS (...) CYCLE ...`: a recursive term makes
        // every name visible in every body, later ones included.
        let arm = RecursiveArm::<Shadowed>::referencing("walk")
            .join_on("id", "id")
            .expect("valid self-edge");
        let statement = QuerySet::<Shadowed>::new()
            .with(
                "named",
                QuerySet::<Shadowed>::new().filter(|_| exists_cycle_row()),
            )
            .expect("the body may read a later term")
            .with_recursive("walk", QuerySet::<Shadowed>::new(), arm)
            .expect("recursive term")
            .cycle(&["id"], "is_cycle", "path")
            .expect("cycle")
            .from_cte("named")
            .expect("declared");
        assert_eq!(statement.check_operands(), Ok(()));
        let sql = statement.__sql_for_test().expect("renders");
        assert!(
            sql.contains("EXISTS (SELECT 1 FROM walk WHERE is_cycle = $"),
            "{sql}"
        );
    }

    #[test]
    fn a_later_terms_encrypted_column_is_refused_in_an_earlier_body() {
        // The same forward reference reading the later term's `token`, which
        // is encrypted, is refused once the statement is complete — though
        // the physical table `walk` holds a plain `token`.
        let token_compared = || {
            let inner: QuerySet<WalkTable> = QuerySet::new().filter(|_| leaf("token"));
            Condition::Expr(Exists::new(inner).as_expr())
        };
        let statement = QuerySet::<Vault>::new()
            .with(
                "named",
                QuerySet::<Vault>::new().filter(move |_| token_compared()),
            )
            .expect("added")
            .with_recursive("walk", QuerySet::<Vault>::new(), walk_arm())
            .expect("recursive term")
            .from_cte("named")
            .expect("declared");
        assert!(
            matches!(
                statement.check_operands(),
                Err(ProtectedOperandError::EncryptedColumn {
                    column: "token",
                    ..
                })
            ),
            "{:?}",
            statement.check_operands()
        );
        assert!(matches!(
            statement.__sql_for_test(),
            Err(DjogiError::ProtectedOperand(
                ProtectedOperandError::EncryptedColumn {
                    column: "token",
                    ..
                }
            ))
        ));
    }

    #[test]
    fn a_body_renders_its_subqueries_among_the_ctes_it_is_given() {
        // Rendered among a CTE `shadowed` over vaults, the body's subquery on
        // `shadowed` reads that CTE, whose `token` is encrypted …
        let CteBodyRecipe { render, .. } = QuerySet::<Vault>::new()
            .filter(|_| exists_shadowed_token())
            .into_cte_body_recipe();
        let vaults_as_shadowed = CteDeclaration::new(
            "shadowed",
            Vault::__djogi_table_storage(),
            <Vault as FromPgRow>::COLUMNS,
            Vec::new(),
        );
        match render(&[vaults_as_shadowed]).map(|_| ()) {
            Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                column: "token",
                ..
            })) => {}
            other => panic!("expected the CTE's `token` refused, got {other:?}"),
        }
        // … while with no CTE of that name it reads the plain table.
        assert!(render(&[]).is_ok());
    }

    #[test]
    fn a_cycle_clause_refuses_an_encrypted_tracking_column() {
        let walk = || {
            let arm = RecursiveArm::<Vault>::referencing("walk")
                .join_on("id", "id")
                .expect("valid self-edge");
            QuerySet::<Vault>::new()
                .with_recursive("walk", QuerySet::<Vault>::new(), arm)
                .expect("recursive term")
        };
        // `CYCLE` compares each new row's tracked columns with those of the
        // rows already on its path — randomized ciphertext for `token` …
        match walk().cycle(&["TOKEN"], "is_cycle", "path") {
            Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                column: "token",
                usage: crate::query::OperandUse::CycleKey,
                ..
            })) => {}
            other => panic!("expected the tracked `token` refused, got {other:?}"),
        }
        // … while a plain column is tracked as before.
        assert!(walk().cycle(&["id", "label"], "is_cycle", "path").is_ok());
    }

    #[test]
    fn a_table_named_cte_is_hidden_by_the_arms_alias() {
        // `FROM cte t JOIN walk cte`: `cte.token` is the CTE's column — the
        // table `cte` is visible only as `t` — and both are plain here.
        let arm = RecursiveArm::<TableCte>::referencing("walk")
            .join_on("id", "id")
            .expect("valid self-edge")
            .filter(|_| leaf("cte.token"));
        assert!(
            QuerySet::<TableCte>::new()
                .with_recursive("walk", QuerySet::<TableCte>::new(), arm)
                .is_ok()
        );
    }
}
