//! Grouped query state types. See plan for the type-state
//! contract and method legality table.
//! # Type-state transitions
//! - `QuerySet<T>` → `GroupedQuerySet<T, K>` via `.group_by`
//! - `GroupedQuerySet<T, K>` → `GroupedAnnotatedQuerySet<T, K, A>` via `.annotate`
//! - `GroupedAnnotatedQuerySet<T, K, A>` is the only state with terminals
//!   (`.fetch_all`, `.stream`)
//!   Premature `.fetch_all` on `GroupedQuerySet<T, K>` is a compile error
//!   (no such method exists). This is enforced structurally rather than via
//!   runtime checks.

#![allow(clippy::manual_async_fn)]

use crate::model::Model;
use crate::pg::accumulator::SqlAccumulator;
use crate::query::field::{DjogiField, FieldRef};
use crate::query::queryset::QuerySet;
use std::marker::PhantomData;

/// Crate-private seal for `IntoGroupKeyTuple`.
/// The `pub(crate)` visibility lets sibling modules (notably
/// `spatial_grouping.rs`) implement `IntoGroupKeyTuple` for their key types
/// without weakening the seal against downstream crates — the trait is still
/// un-namable outside `djogi`.
pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Typed group-key tuple — produced by the closure passed to
/// `QuerySet::group_by`. Arity 1..=4 supported; wider shapes steer
/// users to a local struct post-hoc (same policy as annotate).
pub trait IntoGroupKeyTuple: sealed::Sealed {
    /// The Rust tuple the terminal decodes each grouped row into.
    type Decoded;

    /// Emit the column list for the `GROUP BY` clause onto `acc`.
    /// Validate the grouping key columns against columns encrypted at
    /// rest, in `scope`.
    #[doc(hidden)]
    fn __check_operands(
        &self,
        scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError>;

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator);

    /// Emit the same column list as the SELECT-list leading columns.
    fn push_select_columns(&self, acc: &mut SqlAccumulator);

    /// Decode the N leading columns of a grouped row into `Decoded`.
    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error>;

    /// The aliases of the key values the select list computes — `geohash`,
    /// a region key's `rk0` — which the statement's own `ORDER BY` reaches
    /// before any input column. A key that passes an input column through
    /// under its own name contributes none.
    #[doc(hidden)]
    fn __computed_outputs(&self) -> &'static [&'static str] {
        &[]
    }
}

// ── Arity 1: single FieldRef<M, V> ───────────────────────────────────────

impl<M: Model, V> sealed::Sealed for FieldRef<M, V> {}

impl<M: Model, V> IntoGroupKeyTuple for FieldRef<M, V>
where
    V: for<'a> postgres_types::FromSql<'a> + Send + Unpin + 'static,
{
    type Decoded = V;

    fn __check_operands(
        &self,
        scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        crate::query::protected::check_column(
            scope,
            self.column(),
            crate::query::OperandUse::Grouping,
        )
    }

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql(self.column());
    }

    fn push_select_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql(self.column());
    }

    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        row.try_get::<_, V>(0)
    }
}

// ── Arity 2..=4: tuples of FieldRef<M, V_i> ──────────────────────────────

macro_rules! impl_into_group_key_tuple {
    (
        arity = $arity:tt,
        types = [ $( ($ty:ident, $slot:tt, $pos:literal) ),+ $(,)? ]
    ) => {
        impl<M: Model, $($ty),+> sealed::Sealed for ( $(FieldRef<M, $ty>,)+ ) {}

        impl<M: Model, $($ty),+> IntoGroupKeyTuple for ( $(FieldRef<M, $ty>,)+ )
        where
            $( $ty: for<'a> postgres_types::FromSql<'a> + Send + Unpin + 'static, )+
        {
            type Decoded = ( $($ty,)+ );

            fn __check_operands(
                &self,
                scope: &crate::query::protected::OperandScope,
            ) -> Result<(), crate::query::ProtectedOperandError> {
                $(
                    crate::query::protected::check_column(
                        scope,
                        self.$slot.column(),
                        crate::query::OperandUse::Grouping,
                    )?;
                )+
                Ok(())
            }

            fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
                let mut first = true;
                $(
                    if !first { acc.push_sql(", "); }
                    first = false;
                    acc.push_sql(self.$slot.column());
                )+
                let _ = first;
            }

            fn push_select_columns(&self, acc: &mut SqlAccumulator) {
                let mut first = true;
                $(
                    if !first { acc.push_sql(", "); }
                    first = false;
                    acc.push_sql(self.$slot.column());
                )+
                let _ = first;
            }

            fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
                Ok((
                    $( row.try_get::<_, $ty>($pos)?, )+
                ))
            }
        }
    };
}

impl_into_group_key_tuple!(arity = 2, types = [(A, 0, 0), (B, 1, 1)]);
impl_into_group_key_tuple!(arity = 3, types = [(A, 0, 0), (B, 1, 1), (C, 2, 2)]);
impl_into_group_key_tuple!(
    arity = 4,
    types = [(A, 0, 0), (B, 1, 1), (C, 2, 2), (D, 3, 3)]
);

// ── Arity 1: single DjogiField<M, V> ────────────────────────────────────────
// PR3: post-flip root accessors return `DjogiField<M, V>`. `GROUP BY` is a
// SQL-only boundary (no Punnu evaluator participates in column emission),
// so the impl forwards the wrapper's column metadata through the same
// emission code paths `FieldRef` already drives. Sealing stays in place
// `DjogiField` is a Djogi-owned type that can only be constructed
// through the validated `__make_djogi_field` macro entry point.

impl<M: Model, V> sealed::Sealed for DjogiField<M, V> {}

impl<M: Model, V> IntoGroupKeyTuple for DjogiField<M, V>
where
    V: for<'a> postgres_types::FromSql<'a> + Send + Unpin + 'static,
{
    type Decoded = V;

    fn __check_operands(
        &self,
        scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        crate::query::protected::check_column(
            scope,
            self.column(),
            crate::query::OperandUse::Grouping,
        )
    }

    fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql(self.column());
    }

    fn push_select_columns(&self, acc: &mut SqlAccumulator) {
        acc.push_sql(self.column());
    }

    fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        row.try_get::<_, V>(0)
    }
}

// ── Arity 2..=4: tuples of DjogiField<M, V_i> ───────────────────────────────
// Mirrors the `FieldRef` tuple impl set so post-PR3 root closures returning
// `(f.col_a(), f.col_b(), ...)` compose directly without unwrapping each
// accessor.

macro_rules! impl_into_group_key_tuple_djogi {
    (
        arity = $arity:tt,
        types = [ $( ($ty:ident, $slot:tt, $pos:literal) ),+ $(,)? ]
    ) => {
        impl<M: Model, $($ty),+> sealed::Sealed for ( $(DjogiField<M, $ty>,)+ ) {}

        impl<M: Model, $($ty),+> IntoGroupKeyTuple for ( $(DjogiField<M, $ty>,)+ )
        where
            $( $ty: for<'a> postgres_types::FromSql<'a> + Send + Unpin + 'static, )+
        {
            type Decoded = ( $($ty,)+ );

            fn __check_operands(
                &self,
                scope: &crate::query::protected::OperandScope,
            ) -> Result<(), crate::query::ProtectedOperandError> {
                $(
                    crate::query::protected::check_column(
                        scope,
                        self.$slot.column(),
                        crate::query::OperandUse::Grouping,
                    )?;
                )+
                Ok(())
            }

            fn push_group_by_columns(&self, acc: &mut SqlAccumulator) {
                let mut first = true;
                $(
                    if !first { acc.push_sql(", "); }
                    first = false;
                    acc.push_sql(self.$slot.column());
                )+
                let _ = first;
            }

            fn push_select_columns(&self, acc: &mut SqlAccumulator) {
                let mut first = true;
                $(
                    if !first { acc.push_sql(", "); }
                    first = false;
                    acc.push_sql(self.$slot.column());
                )+
                let _ = first;
            }

            fn decode_tuple(row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
                Ok((
                    $( row.try_get::<_, $ty>($pos)?, )+
                ))
            }
        }
    };
}

impl_into_group_key_tuple_djogi!(arity = 2, types = [(A, 0, 0), (B, 1, 1)]);
impl_into_group_key_tuple_djogi!(arity = 3, types = [(A, 0, 0), (B, 1, 1), (C, 2, 2)]);
impl_into_group_key_tuple_djogi!(
    arity = 4,
    types = [(A, 0, 0), (B, 1, 1), (C, 2, 2), (D, 3, 3)]
);

// ── Spatial group source ─────────────────────────────────────────────────────
// `SpatialGroupSource` consolidates the three spatial emission strategies
// (region-join, DBSCAN window, geohash scalar) into a single enum so
// `GroupedQuerySet` / `GroupedAnnotatedQuerySet` carries one optional field
// and the SQL builder dispatches on a single match arm rather than
// cascading through three separate Option fields.

/// Discriminated union of the three spatial group-source strategies.
/// - `Join` — region path: LEFT JOIN + `ST_Covers` + GROUP BY region PK.
/// - `Cluster` — DBSCAN path: `ST_ClusterDBSCAN(...) OVER ()` window aggregate.
/// - `Geohash` — geohash path: `ST_GeoHash(..., precision)` scalar function.
///   Stored as `Option<SpatialGroupSource>` on `GroupedQuerySet` and
///   `GroupedAnnotatedQuerySet`; `None` means a plain non-spatial GROUP BY.
#[cfg(feature = "spatial")]
#[derive(Debug, Clone)]
pub(crate) enum SpatialGroupSource {
    /// Region-join path.
    Join(crate::query::spatial_grouping::SpatialJoinSpec),
    /// DBSCAN clustering path.
    Cluster(crate::query::spatial_grouping::ClusterSpec),
    /// Geohash-bucket path.
    Geohash(crate::query::spatial_grouping::GeohashSpec),
}

#[cfg(feature = "spatial")]
impl SpatialGroupSource {
    /// Validate the grouped model's geography column — which the statement
    /// renders qualified by the data alias, `t.<column>` — and, for a
    /// region join, the region model's columns.
    fn check_operands(
        &self,
        scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        use crate::query::OperandUse;
        use crate::query::protected::{FieldNames, check_column};
        let scope = &scope.rendering_fields(FieldNames::Qualified(
            crate::query::spatial_grouping::DATA_ALIAS,
        ));
        match self {
            SpatialGroupSource::Join(spec) => {
                check_column(scope, spec.t_geo_col, OperandUse::Grouping)?;
                spec.check_region_operands()
            }
            SpatialGroupSource::Cluster(spec) => {
                check_column(scope, spec.t_geo_col, OperandUse::Grouping)
            }
            SpatialGroupSource::Geohash(spec) => {
                check_column(scope, spec.t_geo_col, OperandUse::Grouping)
            }
        }
    }
}

// `IntoGroupKeyTuple` impls for the spatial key types (`RegionKey<R>`,
// `ClusterId`, `GeohashKey`) live alongside their definitions in
// `spatial_grouping.rs`. The seal module above is `pub(crate)` so spatial
// impls can name `sealed::Sealed` directly without weakening the public seal.

// ── Arity 0: unit key () — used exclusively by group_by_sets ─────────────
// GROUPING SETS emits its own column list directly from the `Sets` payload;
// the key tuple plays no role in SQL emission for that mode. The `()` impl
// exists only so `GroupedQuerySet<T, ()>` satisfies the `IntoGroupKeyTuple`
// bound — it is a structural marker, not a real decoder.

impl sealed::Sealed for () {}

impl IntoGroupKeyTuple for () {
    fn __check_operands(
        &self,
        _scope: &crate::query::protected::OperandScope,
    ) -> Result<(), crate::query::ProtectedOperandError> {
        Ok(())
    }

    type Decoded = ();

    fn push_group_by_columns(&self, _acc: &mut SqlAccumulator) {
        // No-op — GROUPING SETS emits its column list from the Sets payload,
        // not from the key tuple. This method is never called for Sets mode.
    }

    fn push_select_columns(&self, _acc: &mut SqlAccumulator) {
        // No-op — the SELECT list for a group_by_sets query consists only of
        // aggregate columns; there are no typed key columns to project.
    }

    fn decode_tuple(_row: &tokio_postgres::Row) -> Result<Self::Decoded, tokio_postgres::Error> {
        // The unit key decodes as `()` — callers access grouped-set column
        // values via raw row access on the returned `tokio_postgres::Row`,
        // not through this typed decode path.
        Ok(())
    }
}

// ── GroupedQuerySet ───────────────────────────────────────────────────────

/// Grouping mode for `GROUP BY` variant.
/// `Plain` emits a plain `GROUP BY col [, col ...]`. `Rollup` and `Cube`
/// wrap the column list in `ROLLUP (...)` and `CUBE (...)` respectively.
/// `Sets` emits `GROUPING SETS (...)` with an explicit per-set column list,
/// enabling arbitrary subtotal combinations in a single query pass.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum GroupingMode {
    /// `GROUP BY col [, col ...]`
    Plain,
    /// `GROUP BY ROLLUP (col [, col ...])`
    Rollup,
    /// `GROUP BY CUBE (col [, col ...])`
    Cube,
    /// `GROUP BY GROUPING SETS ((col_a), (col_b), ...)`. Each inner
    /// `Vec<&'static str>` is one grouping set's column list, rendered as
    /// written: a field handle's column, or a column name spelled as
    /// [`QuerySet::group_by_sets`](crate::query::QuerySet::group_by_sets)
    /// describes, which the statement's operand check reads before any SQL
    /// renders.
    Sets(Vec<Vec<&'static str>>),
}

/// Grouped queryset with no annotations yet. No terminal available
/// user must call `.annotate(...)` before fetching.
/// This is the intermediate state produced by `QuerySet::group_by`. Dropping
/// one without annotating is flagged by the `#[must_use]` attribute — the
/// query is silently discarded if the result is not used.
/// The optional `spatial_source` field carries the spatial group-source spec
/// for spatially-derived group keys (`group_by_region`, `cluster_by_proximity`,
/// `bucket_by_cell`). `None` means a plain `GROUP BY col` query. The SQL
/// builder reads this field to decide which emission path to take.
#[must_use = "grouped queries are lazy — dropping one silently omits the query"]
pub struct GroupedQuerySet<T: Model, K: IntoGroupKeyTuple> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) keys: K,
    pub(crate) grouping: GroupingMode,
    /// Spatial group source — `None` for all plain GROUP BY paths.
    #[cfg(feature = "spatial")]
    pub(crate) spatial_source: Option<SpatialGroupSource>,
    pub(crate) _k: PhantomData<fn() -> K>,
}

// ── GroupedAnnotatedQuerySet ──────────────────────────────────────────────

/// Grouped and annotated queryset — the only grouped state that has terminals.
/// Produced by `GroupedQuerySet::annotate`. Terminals (`fetch_all`) execute the
/// `SELECT keys, aggregates FROM table [WHERE ...] GROUP BY keys
/// [HAVING ...] [ORDER BY ...] [LIMIT ...] [OFFSET ...]` query and decode the
/// result into `Vec<(K::Decoded, A::Decoded)>`.
/// The optional `spatial_source` field carries the spatial group-source spec
/// propagated from `GroupedQuerySet`. `None` for all plain GROUP BY paths.
#[must_use = "grouped queries are lazy — dropping one silently omits the query"]
pub struct GroupedAnnotatedQuerySet<
    T: Model,
    K: IntoGroupKeyTuple,
    A: crate::query::annotate::IntoAggregateTuple,
> {
    pub(crate) qs: QuerySet<T>,
    pub(crate) keys: K,
    pub(crate) grouping: GroupingMode,
    pub(crate) aggregates: A,
    pub(crate) having: Option<crate::expr::node::ExprNode>,
    pub(crate) order: Vec<crate::query::order::OrderExpr>,
    pub(crate) limit: Option<u64>,
    pub(crate) offset: Option<u64>,
    /// Spatial group source propagated from `GroupedQuerySet`. `None` for
    /// plain GROUP BY queries; `Some` for any spatial grouping path.
    #[cfg(feature = "spatial")]
    pub(crate) spatial_source: Option<SpatialGroupSource>,
    pub(crate) _k: PhantomData<fn() -> K>,
    pub(crate) _a: PhantomData<fn() -> A>,
}

// ── GroupedQuerySet::annotate transition ─────────────────────────────────

impl<T: Model, K: IntoGroupKeyTuple> GroupedQuerySet<T, K> {
    /// Attach aggregate expressions to this grouped query, transitioning into
    /// `GroupedAnnotatedQuerySet<T, K, A>` — the state that has terminals.
    /// The closure receives a default-constructed `T::Fields` and returns one
    /// aggregate (arity 1) or a tuple (arity 2..=4). Until this is called,
    /// no terminal method is available; the type-state enforces correct
    /// call order at compile time.
    #[must_use = "grouped queries are lazy — dropping one silently omits the query"]
    pub fn annotate<F, A>(self, f: F) -> GroupedAnnotatedQuerySet<T, K, A>
    where
        F: FnOnce(T::Fields) -> A,
        A: crate::query::annotate::IntoAggregateTuple,
    {
        let aggregates = f(T::Fields::default());
        GroupedAnnotatedQuerySet {
            qs: self.qs,
            keys: self.keys,
            grouping: self.grouping,
            aggregates,
            having: None,
            order: Vec::new(),
            limit: None,
            offset: None,
            // Propagate any spatial group source from the GroupedQuerySet so
            // the SQL builder can read it on the annotated state's fetch_all
            // path.
            #[cfg(feature = "spatial")]
            spatial_source: self.spatial_source,
            _k: PhantomData,
            _a: PhantomData,
        }
    }
}

// ── GroupedAnnotatedQuerySet methods ─────────────────────────────────────

// `.having` and `.order_by` consume clones of `K` and `A` so the closure
// receives them by value — the caller can call consuming methods like
// `AggregateExpr::gt(100)` directly without extra `.clone()` noise.
// `Clone` bounds are intentional here and limited to these two methods.
impl<T: Model, K: IntoGroupKeyTuple + Clone, A: crate::query::annotate::IntoAggregateTuple + Clone>
    GroupedAnnotatedQuerySet<T, K, A>
{
    /// Keep only the groups the condition accepts: a `HAVING` clause.
    /// The closure receives clones of the key tuple and aggregate tuple so the
    /// caller can call consuming methods directly (e.g. `a.gt(100)`). A second
    /// call adds a condition: a group must meet all of them, as with
    /// [`QuerySet::filter`].
    #[must_use = "grouped queries are lazy — dropping one silently omits the query"]
    pub fn having<F>(mut self, f: F) -> Self
    where
        F: FnOnce(K, A) -> crate::expr::Expr<bool>,
    {
        let cond = f(self.keys.clone(), self.aggregates.clone());
        self.having = Some(match self.having.take() {
            Some(earlier) => {
                crate::expr::node::ExprNode::And(Box::new(earlier), Box::new(cond.node))
            }
            None => cond.node,
        });
        self
    }

    /// Append an `ORDER BY` expression to the grouped query.
    /// The closure receives clones of the key tuple and aggregate tuple.
    /// Multiple calls append; they do not replace (same append semantics as
    /// `QuerySet::order_by`). The `ORDER BY` clause is emitted after `HAVING`.
    #[must_use = "grouped queries are lazy — dropping one silently omits the query"]
    pub fn order_by<F>(mut self, f: F) -> Self
    where
        F: FnOnce(K, A) -> crate::query::order::OrderExpr,
    {
        let order = f(self.keys.clone(), self.aggregates.clone());
        self.order.push(order);
        self
    }
}

// `.limit` and `.offset` need no `Clone` bound — they don't touch `K` or `A`.
impl<T: Model, K: IntoGroupKeyTuple, A: crate::query::annotate::IntoAggregateTuple>
    GroupedAnnotatedQuerySet<T, K, A>
{
    /// Return at most `n` groups. A second call replaces the first.
    /// A `limit` set before `group_by` is separate: it picks the rows that
    /// are grouped.
    pub fn limit(mut self, n: u64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Skip the first `n` groups. A second call replaces the first. An
    /// `offset` set before `group_by` is separate, as for
    /// [`limit`](Self::limit).
    pub fn offset(mut self, n: u64) -> Self {
        self.offset = Some(n);
        self
    }
}

// ── GroupedAnnotatedQuerySet::fetch_all terminal ─────────────────────────

/// The scopes a grouped statement renders its clauses in
/// ([`GroupedAnnotatedQuerySet::clause_scopes`]).
pub(crate) struct GroupedScopes {
    /// The `WHERE` clause's scope, which is also the one a spatial
    /// grouping's source column renders in.
    pub(crate) filter: crate::query::protected::OperandScope,
    /// The scope of the grouping keys and sets, aggregates, `HAVING` and
    /// ordering, which render column names bare.
    pub(crate) grouped: crate::query::protected::OperandScope,
}

impl<T: Model, K: IntoGroupKeyTuple, A: crate::query::annotate::IntoAggregateTuple>
    GroupedAnnotatedQuerySet<T, K, A>
{
    /// The scopes the grouped statement renders its clauses in:
    /// - the filter's: the statement's `FROM` — the model's table (aliased
    ///   `t` under a spatial grouping) and, under a region join, the region
    ///   table `r` — with the model's column names qualified the way the
    ///   `WHERE` renders them;
    /// - the grouped clauses' (grouping keys and sets, aggregates,
    ///   `HAVING`, ordering), which render column names bare over the same
    ///   relations — except under DBSCAN clustering, whose outer query reads
    ///   the derived table `t`: every column of the model's table plus the
    ///   materialised `cluster_id`, which the filter, running before
    ///   clustering, cannot see.
    ///
    /// The terminal validates each clause in its scope and the builders
    /// render the filter from the first.
    pub(crate) fn clause_scopes(&self) -> GroupedScopes {
        use crate::query::protected::OperandScope;
        #[cfg(feature = "spatial")]
        if let Some(source) = &self.spatial_source {
            use crate::query::protected::{FieldNames, Relation};
            use crate::query::spatial_grouping::DATA_ALIAS;
            let filter = match source {
                SpatialGroupSource::Join(spec) => spec.filter_scope::<T>(),
                SpatialGroupSource::Cluster(_) | SpatialGroupSource::Geohash(_) => {
                    OperandScope::new(
                        T::__djogi_table_storage(),
                        vec![Relation::model_as::<T>(DATA_ALIAS)],
                        FieldNames::Bare,
                    )
                }
            };
            let grouped = match source {
                SpatialGroupSource::Cluster(_) => OperandScope::new(
                    T::__djogi_table_storage(),
                    vec![Relation::widened_table(
                        DATA_ALIAS,
                        T::__djogi_table_storage(),
                        vec![crate::query::spatial_grouping::CLUSTER_ID_COLUMN],
                    )],
                    FieldNames::Bare,
                ),
                SpatialGroupSource::Join(_) | SpatialGroupSource::Geohash(_) => {
                    filter.rendering_fields(FieldNames::Bare)
                }
            };
            return GroupedScopes { filter, grouped };
        }
        GroupedScopes {
            filter: OperandScope::of::<T>(),
            grouped: OperandScope::of::<T>(),
        }
    }

    /// Validate the grouped query's filter, grouping keys and sets,
    /// aggregates, `HAVING`, ordering and spatial source column against
    /// columns encrypted at rest, each in the scope its clause renders in
    /// ([`Self::clause_scopes`]). The terminal runs this before any SQL,
    /// and every grouped builder again before it renders a clause.
    pub(crate) fn check_operands(&self) -> Result<(), crate::query::ProtectedOperandError> {
        use crate::query::OperandUse;
        use crate::query::protected::{check_column, check_expr, check_orderings, check_source};
        let GroupedScopes {
            filter: filter_scope,
            grouped: scope,
        } = self.clause_scopes();
        check_source(&filter_scope, &self.qs)?;
        self.keys.__check_operands(&scope)?;
        if let GroupingMode::Sets(sets) = &self.grouping {
            for column in sets.iter().flatten() {
                check_column(&scope, column, OperandUse::Grouping)?;
            }
        }
        self.aggregates.__check_operands(&scope)?;
        if let Some(having) = &self.having {
            check_expr(&scope, having, OperandUse::Predicate)?;
        }
        // The statement's `ORDER BY` may name a computed key or an
        // aggregate's slot; `HAVING` above cannot.
        let ordered = scope.with_outputs(
            self.keys
                .__computed_outputs()
                .iter()
                .copied()
                .chain(self.aggregates.__output_names()),
        );
        check_orderings(&ordered, &self.order)?;
        #[cfg(feature = "spatial")]
        if let Some(source) = &self.spatial_source {
            // The source column renders where the filter does: in the join
            // condition, or the query clustering or bucketing the rows.
            source.check_operands(&filter_scope)?;
        }
        Ok(())
    }
}

impl<T: Model, K: IntoGroupKeyTuple + Send, A: crate::query::annotate::IntoAggregateTuple + Send>
    GroupedAnnotatedQuerySet<T, K, A>
where
    T: Send,
    K::Decoded: Send,
    A::Decoded: Send,
{
    /// Execute the grouped query and collect every result row into
    /// `Vec<(K::Decoded, A::Decoded)>`.
    /// Keys are decoded positionally (ordinals 0..N_keys). Aggregates are
    /// decoded by alias (`__djogi_agg_N`). With an auth context attached,
    /// the terminal applies its tenant to `app.tenant_id` after local
    /// validation and before SQL emission.
    #[allow(clippy::type_complexity)]
    pub fn fetch_all<'ctx>(
        self,
        ctx: &'ctx mut crate::context::DjogiContext,
    ) -> impl std::future::Future<Output = Result<Vec<(K::Decoded, A::Decoded)>, crate::DjogiError>>
    + Send
    + 'ctx
    where
        T: 'ctx,
        K: 'ctx,
        A: 'ctx,
        K::Decoded: 'ctx,
        A::Decoded: 'ctx,
    {
        async move {
            self.check_operands()?;
            // Validate DISTINCT modifier combinations before building SQL
            // rejected combos surface as DjogiError::UnsupportedAggregate.
            self.aggregates.check_legality()?;

            // Reject pair-only aggregates on the single-Model grouped
            // path. Two signals together cover the rejection set: the
            // narrower `requires_closure_pair_join()` (today:
            // `PairClosureKinshipSum<C>`) and the broader
            // `requires_pair_tuple_scope()` (today: also
            // `PairAreaOverlapRatio<L, R>` — see the matching gate on
            // `AnnotatedQuerySet::fetch_all` for the design rationale).
            // The grouped path emits a single-table FROM with no
            // pair-side scope, so any pair-only slot here would surface
            // as `42P01 missing FROM-clause entry for table "l"` at
            // execute time without this gate.
            if self.aggregates.requires_pair_tuple_scope()
                || self.aggregates.requires_closure_pair_join()
            {
                return Err(crate::DjogiError::Validation(
                    "grouped single-Model annotate cannot host a pair-tuple aggregate \
                     (e.g. PairClosureKinshipSum, PairAreaOverlapRatio). These aggregates \
                     reference pair-tuple emitter aliases (`l.` / `r.` / `la.` / `ra.`) that \
                     are only in scope inside a JoinedQuerySet. Use \
                     `model_objects.self_pairs().annotate(...)` (or \
                     `.left_join_closure_pair::<C>().annotate(...)` for closure-pair aggregates) \
                     for the joined-annotated terminal."
                        .to_string(),
                ));
            }

            crate::query::terminal::auto_set_tenant::<T>(ctx).await?;

            let acc = crate::query::sql::build_grouped_annotated_select(&self)
                .map_err(crate::DjogiError::from)?;
            // Defensive alias-collision check — fires only if a future API
            // extension introduces a path that collides with a group-key
            // column name or another __djogi_agg_N alias. Today's emitter
            // cannot produce a collision; the check guards future regressions.
            crate::query::sql::assert_no_alias_collision(acc.sql())?;
            let (sql, binds) = acc.into_parts();
            let params: Vec<&(dyn postgres_types::ToSql + Sync)> = binds
                .iter()
                .map(|b| b.as_ref() as &(dyn postgres_types::ToSql + Sync))
                .collect();
            let rows = ctx.query_all(&sql, &params).await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                let k = K::decode_tuple(row).map_err(crate::DjogiError::from)?;
                let a = self
                    .aggregates
                    .decode_tuple(row)
                    .map_err(crate::DjogiError::from)?;
                out.push((k, a));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::ModelDescriptor;

    // Inert local model — mirrors the stub used across annotate.rs tests.
    // The full `impl Model for Fake` is required because the grouped types
    // carry `T: Model` bounds.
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

    // Step 1.2 — arity-1
    #[test]
    fn arity_one_field_ref_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<FieldRef<Fake, i64>>();
    }

    // Step 1.3 — arity 2..=4
    #[test]
    fn arity_two_tuple_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<(FieldRef<Fake, i64>, FieldRef<Fake, String>)>();
    }

    #[test]
    fn arity_three_tuple_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<(
            FieldRef<Fake, i64>,
            FieldRef<Fake, String>,
            FieldRef<Fake, i32>,
        )>();
    }

    #[test]
    fn arity_four_tuple_implements_into_group_key_tuple() {
        fn assert_bound<T: IntoGroupKeyTuple>() {}
        assert_bound::<(
            FieldRef<Fake, i64>,
            FieldRef<Fake, String>,
            FieldRef<Fake, i32>,
            FieldRef<Fake, bool>,
        )>();
    }

    // Step 1.4 — QuerySet::group_by type transition
    #[test]
    fn queryset_group_by_returns_grouped_queryset() {
        let qs: QuerySet<Fake> = QuerySet::new();
        let f: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let _grouped: GroupedQuerySet<Fake, FieldRef<Fake, i64>> = qs.group_by(|_| f);
    }

    // Step 1.6 — .annotate transition
    #[test]
    fn group_by_then_annotate_returns_grouped_annotated_queryset() {
        use crate::expr::AggregateExpr;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let _gaq: GroupedAnnotatedQuerySet<Fake, FieldRef<Fake, i64>, AggregateExpr<i64>> =
            qs.group_by(|_| keys).annotate(|_| vals.sum());
    }

    #[test]
    fn grouped_annotate_accepts_ordered_set_kind_without_synthesized_over() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, f64> = FieldRef::new("score");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.percentile_cont(0.5));
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("PERCENTILE_CONT") && sql.contains("WITHIN GROUP"),
            "expected ordered-set aggregate in grouped annotate, got: {sql}"
        );
        assert!(
            !sql.contains("OVER ()"),
            "grouped annotate must not synthesize OVER () for ordered-set aggregates, got: {sql}"
        );
    }

    #[test]
    fn grouped_annotate_accepts_hypothetical_set_kind_without_synthesized_over() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("salary");
        let gaq = qs.group_by(|_| keys).annotate(|_| vals.rank_of(7_500));
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("RANK(") && sql.contains("WITHIN GROUP"),
            "expected hypothetical-set aggregate in grouped annotate, got: {sql}"
        );
        assert!(
            !sql.contains("OVER ()"),
            "grouped annotate must not synthesize OVER () for hypothetical-set aggregates, got: {sql}"
        );
    }

    #[test]
    fn grouped_annotate_accepts_metadata_kind_without_synthesized_over() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let region: FieldRef<Fake, i64> = FieldRef::new("region");
        let gaq = qs.rollup(|_| region).annotate(|_| region.grouping());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUPING(region)"),
            "expected metadata aggregate in grouped annotate, got: {sql}"
        );
        assert!(
            !sql.contains("OVER ()"),
            "grouped annotate must not synthesize OVER () for metadata aggregates, got: {sql}"
        );
    }

    // Step 1.9 — HAVING, ORDER BY, LIMIT, OFFSET SQL emission
    #[test]
    fn having_clause_emits_after_group_by() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.sum())
            .having(|k, _a| k.as_expr().gt(crate::expr::Expr::literal(0i64)));
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY") && sql.contains("HAVING"),
            "got: {sql}"
        );
        // HAVING must come after GROUP BY
        let group_pos = sql.find("GROUP BY").unwrap();
        let having_pos = sql.find("HAVING").unwrap();
        assert!(
            having_pos > group_pos,
            "HAVING must appear after GROUP BY, got: {sql}"
        );
    }

    #[test]
    fn grouped_order_by_emits_after_group_by() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.sum())
            .order_by(|k, _a| k.asc());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY") && sql.contains("ORDER BY"),
            "got: {sql}"
        );
        let group_pos = sql.find("GROUP BY").unwrap();
        let order_pos = sql.find("ORDER BY").unwrap();
        assert!(
            order_pos > group_pos,
            "ORDER BY must appear after GROUP BY, got: {sql}"
        );
    }

    #[test]
    fn grouped_limit_offset_emit_in_order() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.sum())
            .limit(10)
            .offset(20);
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(sql.contains("LIMIT"), "expected LIMIT, got: {sql}");
        assert!(sql.contains("OFFSET"), "expected OFFSET, got: {sql}");
        let limit_pos = sql.find("LIMIT").unwrap();
        let offset_pos = sql.find("OFFSET").unwrap();
        assert!(
            offset_pos > limit_pos,
            "OFFSET must come after LIMIT, got: {sql}"
        );
    }

    // P1-2 — arity-2 key tuple: verify Clone is satisfied transitively and
    // that `.having` emits a HAVING clause when K is a 2-tuple.
    #[test]
    fn having_on_arity_two_key_emits_having_clause() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let k1: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let k2: FieldRef<Fake, i64> = FieldRef::new("region_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        // `.having` closure receives (K, A) by value — both must be Clone.
        // FieldRef<M, V> is Copy, so 2-tuples of FieldRef are also Clone.
        let gaq = qs
            .group_by(|_| (k1, k2))
            .annotate(|_| vals.sum())
            .having(|(_k1, _k2), _a| {
                crate::expr::Expr::literal(1i64).gt(crate::expr::Expr::literal(0i64))
            });
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY") && sql.contains("HAVING"),
            "expected GROUP BY + HAVING for arity-2 key, got: {sql}"
        );
    }

    // .rollup and .cube entry points produce GroupedQuerySet with the
    // correct GroupingMode. The mode is verified via the SQL emitter — calling
    // .annotate then build_grouped_annotated_select and asserting the clause.

    #[test]
    fn queryset_rollup_returns_grouped_queryset_with_rollup_mode() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let f: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs.rollup(|_| f).annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY ROLLUP (org_id)"),
            "expected ROLLUP clause via .rollup entry point, got: {sql}"
        );
    }

    #[test]
    fn queryset_cube_returns_grouped_queryset_with_cube_mode() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let f: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs.cube(|_| f).annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY CUBE (org_id)"),
            "expected CUBE clause via .cube entry point, got: {sql}"
        );
    }

    // .group_by_sets entry point produces GroupedQuerySet<T, >
    // and the emitter outputs GROUPING SETS (...).

    #[test]
    fn queryset_group_by_sets_returns_grouped_queryset_unit_key() {
        // Type-level check: group_by_sets returns GroupedQuerySet<T, ()>.
        // Also verifies the GROUPING SETS clause is emitted correctly via
        // the SQL emitter.
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by_sets(|_| ["org_id", "region"])
            .annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUPING SETS ((org_id), (region))"),
            "expected GROUPING SETS clause, got: {sql}"
        );
    }

    /// A grouping-set key may be schema-qualified with any name PostgreSQL
    /// reads unquoted: Djogi renders it as written and still classifies the
    /// column it names.
    #[test]
    fn schema_qualified_grouping_keys_render_as_written() {
        use crate::query::protected::test_models::{VAULT_COLUMNS, fake_storage_model};
        use crate::query::sql::build_grouped_annotated_select;
        fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = QuerySet::<Fake>::new()
            .group_by_sets(|_| ["tenant$1.fakes.org_id"])
            .annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("a schema-qualified key renders");
        assert!(
            acc.sql()
                .contains("GROUPING SETS ((tenant$1.fakes.org_id))"),
            "{}",
            acc.sql()
        );
        let ids: FieldRef<Vault, i64> = FieldRef::new("id");
        let encrypted = QuerySet::<Vault>::new()
            .group_by_sets(|_| ["tenant$1.vaults.token"])
            .annotate(|_| ids.count());
        assert!(matches!(
            encrypted.check_operands(),
            Err(crate::query::ProtectedOperandError::EncryptedColumn {
                column: "token",
                ..
            })
        ));
    }

    // .grouping_sets entry point supports multi-column sets per
    // group AND the empty grand-total set.

    #[test]
    fn queryset_grouping_sets_supports_multi_column_sets() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .grouping_sets(|_| vec![vec!["region", "dept"], vec!["region"], vec![]])
            .annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUPING SETS ((region, dept), (region), ())"),
            "expected multi-column + empty-set GROUPING SETS clause, got: {sql}"
        );
    }

    #[test]
    fn queryset_grouping_sets_extracts_columns_from_field_refs() {
        // Verify the closure receives `T::Fields` and adopters can call
        // `.column()` on each FieldRef to extract column names.
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let region: FieldRef<Fake, i64> = FieldRef::new("region");
        let dept: FieldRef<Fake, i64> = FieldRef::new("dept");
        let gaq = qs
            .grouping_sets(|_| {
                vec![
                    vec![region.column(), dept.column()],
                    vec![region.column()],
                    vec![],
                ]
            })
            .annotate(|_| vals.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUPING SETS ((region, dept), (region), ())"),
            "expected sets extracted via FieldRef::column(), got: {sql}"
        );
    }

    /// Two `having` calls keep the groups both conditions accept.
    #[test]
    fn having_calls_combine_with_and() {
        use crate::expr::Expr;
        use crate::query::sql::build_grouped_annotated_select;
        let org: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let amount: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = QuerySet::<Fake>::new()
            .group_by(|_| org)
            .annotate(|_| amount.sum())
            .having(|k, _a| k.as_expr().gte(Expr::literal(1i64)))
            .having(|k, _a| k.as_expr().lt(Expr::literal(9i64)));
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        assert!(
            acc.sql()
                .ends_with(" GROUP BY org_id HAVING org_id >= $1 AND org_id < $2"),
            "got: {}",
            acc.sql()
        );
    }

    // P1-2 — arity-3 key tuple: same check.
    #[test]
    fn group_by_reads_distinct_rows() {
        use crate::query::sql::build_grouped_annotated_select;
        let org: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let amount: FieldRef<Fake, i64> = FieldRef::new("amount");
        let qs: QuerySet<Fake> = QuerySet::new().distinct();
        let gaq = qs.group_by(|_| org).annotate(|_| amount.sum());
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        assert!(
            acc.sql()
                .contains(" FROM (SELECT DISTINCT * FROM fakes) AS fakes GROUP BY org_id"),
            "got: {}",
            acc.sql()
        );
    }

    #[test]
    fn group_by_filters_once_when_limited() {
        use crate::query::condition::{Condition, FilterValue, Leaf};
        use crate::query::sql::build_grouped_annotated_select;
        let org: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let amount: FieldRef<Fake, i64> = FieldRef::new("amount");
        let qs: QuerySet<Fake> = QuerySet::new()
            .filter(|_| Condition::Leaf(Leaf::eq_raw("active", FilterValue::Bool(true))))
            .limit(2);
        let gaq = qs.group_by(|_| org).annotate(|_| amount.sum()).limit(5);
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        assert!(
            acc.sql().ends_with(
                " FROM (SELECT * FROM fakes WHERE active = $1 LIMIT $2) AS fakes \
                 GROUP BY org_id LIMIT $3"
            ),
            "got: {}",
            acc.sql()
        );
    }

    #[test]
    fn having_on_arity_three_key_emits_having_clause() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let k1: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let k2: FieldRef<Fake, i64> = FieldRef::new("region_id");
        let k3: FieldRef<Fake, i64> = FieldRef::new("product_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| (k1, k2, k3))
            .annotate(|_| vals.sum())
            .having(|(_k1, _k2, _k3), _a| {
                crate::expr::Expr::literal(1i64).gt(crate::expr::Expr::literal(0i64))
            });
        let acc = build_grouped_annotated_select(&gaq).expect("grouped select");
        let sql = acc.sql();
        assert!(
            sql.contains("GROUP BY") && sql.contains("HAVING"),
            "expected GROUP BY + HAVING for arity-3 key, got: {sql}"
        );
    }

    #[test]
    #[should_panic(expected = "grouped LIMIT (n = 18446744073709551615) overflows i64")]
    fn grouped_limit_over_i64_max_panics() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.sum())
            .limit(u64::MAX);
        let _ = build_grouped_annotated_select(&gaq);
    }

    #[test]
    #[should_panic(expected = "grouped OFFSET (n = 18446744073709551615) overflows i64")]
    fn grouped_offset_over_i64_max_panics() {
        use crate::query::sql::build_grouped_annotated_select;
        let qs: QuerySet<Fake> = QuerySet::new();
        let keys: FieldRef<Fake, i64> = FieldRef::new("org_id");
        let vals: FieldRef<Fake, i64> = FieldRef::new("amount");
        let gaq = qs
            .group_by(|_| keys)
            .annotate(|_| vals.sum())
            .offset(u64::MAX);
        let _ = build_grouped_annotated_select(&gaq);
    }
}

/// A region-grouped statement renders its `HAVING`, aggregates and ordering
/// over the same join as its filter: `FROM <data> AS t LEFT JOIN <region>
/// AS r`, with column names bare.
#[cfg(all(test, feature = "spatial"))]
mod region_namespace_tests {
    use super::*;
    use crate::expr::node::{CmpOp, ExprNode};
    use crate::query::ProtectedOperandError;
    use crate::query::condition::FilterValue;
    use crate::query::field::FieldRef;
    use crate::query::protected::test_models::{ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model};
    use crate::query::spatial_grouping::{RegionKey, SpatialJoinSpec};
    use std::marker::PhantomData;

    fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
    fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);

    /// `entries` grouped by `vaults` regions, with `having` and the count
    /// of `aggregated`.
    fn grouped(
        having: Option<ExprNode>,
        aggregated: &'static str,
    ) -> GroupedAnnotatedQuerySet<Entry, RegionKey<Vault>, crate::expr::AggregateExpr<i64>> {
        GroupedAnnotatedQuerySet {
            qs: QuerySet::new(),
            keys: RegionKey::<Vault> {
                region_pk: None,
                r_pk_col: Some("id"),
                _phantom: PhantomData,
            },
            grouping: GroupingMode::Plain,
            aggregates: FieldRef::<Entry, i64>::new(aggregated).count(),
            having,
            order: Vec::new(),
            limit: None,
            offset: None,
            spatial_source: Some(SpatialGroupSource::Join(SpatialJoinSpec {
                t_geo_col: "note",
                regions: crate::query::spatial_grouping::RegionRows::of(QuerySet::<Vault>::new()),
                r_geo_col: "label",
                r_pk_col: "id",
                r_storage: <Vault as Model>::__djogi_table_storage(),
            })),
            _k: PhantomData,
            _a: PhantomData,
        }
    }

    /// `COUNT(<column>) > 0`.
    fn count_positive(column: &'static str) -> ExprNode {
        ExprNode::Cmp {
            op: CmpOp::Gt,
            lhs: Box::new(FieldRef::<Entry, i64>::new(column).count().node),
            rhs: Box::new(ExprNode::Literal(FilterValue::I64(0))),
        }
    }

    #[test]
    fn having_and_aggregates_resolve_among_the_data_and_the_region() {
        // `label` is a column only the region declares: plain there.
        assert_eq!(
            grouped(Some(count_positive("label")), "label").check_operands(),
            Ok(())
        );
        // `note` is the data table's own.
        assert_eq!(
            grouped(Some(count_positive("note")), "note").check_operands(),
            Ok(())
        );
        // `token` is the region's encrypted column, in `HAVING` or as the
        // aggregated column.
        assert!(matches!(
            grouped(Some(count_positive("token")), "note").check_operands(),
            Err(ProtectedOperandError::EncryptedColumn { .. })
        ));
        assert!(matches!(
            grouped(None, "token").check_operands(),
            Err(ProtectedOperandError::EncryptedColumn { .. })
        ));
        // `id` is declared by both, so the bare name is ambiguous there.
        assert!(matches!(
            grouped(Some(count_positive("id")), "note").check_operands(),
            Err(ProtectedOperandError::AmbiguousColumn { .. })
        ));
    }
}

#[cfg(all(test, feature = "spatial"))]
mod cluster_namespace_tests {
    use super::*;
    use crate::expr::Expr;
    use crate::expr::subquery::__macro_support::__make_outer_ref;
    use crate::query::ProtectedOperandError;
    use crate::query::condition::Condition;
    use crate::query::field::FieldRef;
    use crate::query::protected::test_models::{ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model};
    use crate::query::spatial_grouping::{ClusterId, ClusterSpec};
    use crate::storage_identity::StorageColumn;
    use std::marker::PhantomData;

    fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);
    fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);

    /// `labels`: a table with a plain column named like DBSCAN's
    /// `cluster_id`, the source of an outer reference to that name.
    static LABEL_COLUMNS: [StorageColumn; 3] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("cluster_id", None, true),
        StorageColumn::new("note", None, false),
    ];
    fake_storage_model!(Label, "labels", LABEL_COLUMNS);
    /// `secret_labels`: the same, with a column encrypted at rest beside
    /// them.
    static SECRET_LABEL_COLUMNS: [StorageColumn; 4] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("cluster_id", None, true),
        StorageColumn::new("note", None, false),
        StorageColumn::new("secret", Some("aes256_gcm_v1"), true),
    ];
    fake_storage_model!(SecretLabel, "secret_labels", SECRET_LABEL_COLUMNS);

    /// `cluster_id >= 0`, rendered bare from another model's outer reference.
    fn cluster_id_nonnegative() -> Expr<bool> {
        __make_outer_ref::<Label, i64>("cluster_id")
            .as_expr()
            .gte(Expr::literal(0_i64))
    }

    fn spec(geo: &'static str) -> ClusterSpec {
        ClusterSpec {
            t_geo_col: geo,
            eps_degrees: 0.1,
            minpoints: 3,
        }
    }

    /// `T` clustered by DBSCAN over `geo`, filtered by `filter` before
    /// clustering, its groups filtered by `having`.
    fn clustered<T: Model>(
        geo: &'static str,
        filter: Option<Condition>,
        having: Option<Expr<bool>>,
    ) -> GroupedAnnotatedQuerySet<T, ClusterId, crate::expr::AggregateExpr<i64>> {
        let qs = match filter {
            Some(filter) => QuerySet::new().filter(move |_| filter),
            None => QuerySet::new(),
        };
        GroupedAnnotatedQuerySet {
            qs,
            keys: ClusterId(None),
            grouping: GroupingMode::Plain,
            aggregates: FieldRef::<T, i64>::new("id").count(),
            having: having.map(|having| having.node),
            order: Vec::new(),
            limit: None,
            offset: None,
            spatial_source: Some(SpatialGroupSource::Cluster(spec(geo))),
            _k: PhantomData,
            _a: PhantomData,
        }
    }

    #[test]
    fn a_clustered_having_sees_cluster_id_and_the_pre_cluster_filter_does_not() {
        // `HAVING` renders over the derived table, which adds `cluster_id` to
        // the data table's columns …
        let grouped = clustered::<Entry>("note", None, Some(cluster_id_nonnegative()));
        assert_eq!(grouped.check_operands(), Ok(()));
        let (sql, _) = crate::query::sql::build_grouped_annotated_select(&grouped)
            .expect("the statement renders")
            .into_parts();
        assert!(
            sql.contains(") AS t GROUP BY cluster_id HAVING cluster_id >= $"),
            "{sql}"
        );
        // … while the filter runs before clustering, over the physical table,
        // which has no `cluster_id`: a table with an encrypted column refuses
        // the name there, and a plain one leaves it to PostgreSQL.
        let filtered = |geo| Some(Condition::Expr(cluster_id_nonnegative())).map(|f| (geo, f));
        let (geo, filter) = filtered("label").expect("a filter");
        let refused = clustered::<Vault>(geo, Some(filter), None);
        assert!(
            matches!(
                refused.check_operands(),
                Err(ProtectedOperandError::UnknownColumn {
                    reference: "cluster_id",
                    ..
                })
            ),
            "{:?}",
            refused.check_operands()
        );
        let (geo, filter) = filtered("note").expect("a filter");
        assert_eq!(
            clustered::<Entry>(geo, Some(filter), None).check_operands(),
            Ok(())
        );
        // An encrypted data column stays refused in `HAVING`.
        let encrypted = clustered::<Vault>(
            "label",
            None,
            Some(
                FieldRef::<Vault, String>::new("token")
                    .as_expr()
                    .eq(Expr::literal("x".to_string())),
            ),
        );
        assert!(matches!(
            encrypted.check_operands(),
            Err(ProtectedOperandError::EncryptedColumn {
                column: "token",
                ..
            })
        ));
        // A table with its own `cluster_id` beside DBSCAN's exposes the name
        // twice, which PostgreSQL refuses as ambiguous: refused here too when
        // the table holds an encrypted column, left to PostgreSQL when not.
        let twice = clustered::<SecretLabel>("note", None, Some(cluster_id_nonnegative()));
        assert!(
            matches!(
                twice.check_operands(),
                Err(ProtectedOperandError::AmbiguousColumn { .. })
            ),
            "{:?}",
            twice.check_operands()
        );
        assert_eq!(
            clustered::<Label>("note", None, Some(cluster_id_nonnegative())).check_operands(),
            Ok(())
        );
    }
}
