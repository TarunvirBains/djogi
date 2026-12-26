//! Typed `MERGE INTO ... USING ...` query surface.
//! Djogi targets PostgreSQL 19+; the `WHEN NOT MATCHED BY SOURCE` form is
//! available in PostgreSQL 17 and later.
//! # What
//! `MERGE` is a single statement that can perform `INSERT`, `UPDATE`, or `DELETE`
//! operations on a target table based on whether rows match a source relation.
//! # Why
//! Adopters who need to perform upserts, "update if changed" guards, or
//! soft-delete missing source rows previously had to drop to raw SQL.
//! # How
//! ```ignore
//! use djogi::prelude::*;
//! use djogi::query::MergeWhenCondition;
//!
//! source_qs.merge_into::<Target, _, _>(|target, source| {
//!     target.external_id().merge_on_eq(source.external_id())
//! })
//! .when_matched_and_update(Some(
//!     Target::fields().payload().is_distinct_from_source(Source::fields().payload())
//! ), vec![
//!     Target::fields().payload().merge_copy_from(Source::fields().payload()),
//! ])
//! .when_not_matched_then_insert(None::<MergeWhenCondition<Source, Target>>, vec![
//!     Target::fields().external_id().merge_insert_from(Source::fields().external_id()),
//!     Target::fields().payload().merge_insert_from(Source::fields().payload()),
//! ])
//! .execute(&mut ctx)
//! .await?;
//! ```
//! # Columns encrypted at rest
//! `MERGE` matches, copies and writes values inside the database, where no
//! field codec runs. A column declared `#[field(protected(codec = "..."))]`
//! cannot be an `ON` key, appear in a branch condition (a null test on a
//! nullable encrypted column excepted), be an update or insert target, be
//! copied from the source, or appear inside an action expression: a written
//! value would bypass the codec, and copied ciphertext would be exposed or
//! moved to a column that authenticates under another identity. The
//! restricted handles of an encrypted field have no `merge_*` methods, and
//! [`MergeStmt::execute`] refuses a statement built any other way with
//! [`DjogiError::ProtectedOperand`] before any SQL, tenant statement or
//! `none()` short-circuit — checking every branch, including one no source
//! row would reach.

use crate::DjogiError;
use crate::context::DjogiContext;
use crate::expr::node::{CmpOp, ExprNode};
use crate::model::Model;
use crate::pg::accumulator::as_params;
use crate::pg::decode::FromPgRow;
use crate::query::field::{DjogiField, FieldRef, IntoFieldFilterValue};
use crate::query::queryset::QuerySet;
use crate::query::sql::build_merge;
use crate::query::terminal::auto_set_tenant;
use std::collections::HashSet;
use std::marker::PhantomData;

/// Framework-fixed alias for the target table in `MERGE`.
pub(crate) const TGT_ALIAS: &str = "tgt";
/// Framework-fixed alias for the source subquery in `MERGE`.
pub(crate) const SRC_ALIAS: &str = "__djogi_src";

/// Result count for a `MERGE` operation.
/// PostgreSQL returns the total number of rows affected across all actions
/// in the command tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct MergeCounts {
    pub total_affected: u64,
}

impl MergeCounts {
    pub fn zero() -> Self {
        Self::default()
    }
}

/// A `MERGE INTO` statement.
pub struct MergeStmt<S: Model + FromPgRow, T: Model> {
    pub(crate) source: QuerySet<S>,
    pub(crate) on: Vec<MergeOnEq<S, T>>,
    pub(crate) branches: Vec<MergeBranch<S, T>>,
    pub(crate) _target: PhantomData<T>,
}

impl<S: Model + FromPgRow, T: Model> Clone for MergeStmt<S, T> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            on: self.on.clone(),
            branches: self.branches.clone(),
            _target: PhantomData,
        }
    }
}

impl<S: Model + FromPgRow, T: Model> std::fmt::Debug for MergeStmt<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeStmt")
            .field("source", &self.source)
            .field("on", &self.on)
            .field("branches", &self.branches)
            .finish()
    }
}

impl<S: Model + FromPgRow, T: Model> MergeStmt<S, T> {
    /// Add a `WHEN MATCHED [AND condition] THEN UPDATE SET ...` branch.
    pub fn when_matched_and_update<C, U>(mut self, condition: Option<C>, updates: U) -> Self
    where
        C: IntoMergeWhenCondition<S, T>,
        U: IntoMergeUpdates<S, T>,
    {
        self.branches.push(MergeBranch {
            match_kind: MergeMatchKind::Matched,
            condition: condition.map(|c| c.into_condition()),
            action: MergeAction::<S, T>::Update(updates.into_merge_updates()),
        });
        self
    }

    /// Add a `WHEN MATCHED [AND condition] THEN DELETE` branch.
    pub fn when_matched_and_delete<C>(mut self, condition: Option<C>) -> Self
    where
        C: IntoMergeWhenCondition<S, T>,
    {
        self.branches.push(MergeBranch {
            match_kind: MergeMatchKind::Matched,
            condition: condition.map(|c| c.into_condition()),
            action: MergeAction::<S, T>::Delete,
        });
        self
    }

    /// Add a `WHEN NOT MATCHED [BY TARGET] [AND condition] THEN INSERT (...) VALUES (...)` branch.
    pub fn when_not_matched_then_insert<C, I>(mut self, condition: Option<C>, columns: I) -> Self
    where
        C: IntoMergeWhenCondition<S, T>,
        I: IntoMergeInsertColumns<S, T>,
    {
        self.branches.push(MergeBranch {
            match_kind: MergeMatchKind::NotMatchedByTarget,
            condition: condition.map(|c| c.into_condition()),
            action: MergeAction::<S, T>::Insert(columns.into_merge_insert_columns()),
        });
        self
    }

    /// Add a `WHEN NOT MATCHED BY SOURCE [AND condition] THEN UPDATE SET ...` branch.
    pub fn when_not_matched_by_source_then_update<C, U>(
        mut self,
        condition: Option<C>,
        updates: U,
    ) -> Self
    where
        C: IntoMergeWhenCondition<S, T>,
        U: IntoMergeUpdates<S, T>,
    {
        self.branches.push(MergeBranch {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: condition.map(|c| c.into_condition()),
            action: MergeAction::<S, T>::Update(updates.into_merge_updates()),
        });
        self
    }

    /// Add a `WHEN NOT MATCHED BY SOURCE [AND condition] THEN DELETE` branch.
    pub fn when_not_matched_by_source_then_delete<C>(mut self, condition: Option<C>) -> Self
    where
        C: IntoMergeWhenCondition<S, T>,
    {
        self.branches.push(MergeBranch {
            match_kind: MergeMatchKind::NotMatchedBySource,
            condition: condition.map(|c| c.into_condition()),
            action: MergeAction::<S, T>::Delete,
        });
        self
    }

    /// Convenience for `WHEN MATCHED AND (tgt.col IS DISTINCT FROM __djogi_src.col OR ...) THEN UPDATE SET ...`.
    /// Automatically builds a condition that only updates rows where at least one of the
    /// mapped columns has changed. Only columns mapped with `merge_copy_from` are
    /// included in the change check.
    pub fn when_matched_update_changed<U>(self, updates: U) -> Self
    where
        U: IntoMergeUpdates<S, T> + Clone,
    {
        let upds = updates.clone().into_merge_updates();
        let mut condition: Option<MergeWhenCondition<S, T>> = None;

        for update in &upds {
            if let MergeValue::SourceField(source_col, _) = &update.value {
                let cond = MergeWhenCondition {
                    node: ExprNode::Cmp {
                        op: crate::expr::node::CmpOp::IsDistinctFrom,
                        lhs: Box::new(ExprNode::Field {
                            column: update.target_col,
                        }),
                        rhs: Box::new(ExprNode::OuterRefColumn {
                            table: SRC_ALIAS,
                            column: source_col,
                        }),
                    },
                    _marker: PhantomData,
                };

                condition = match condition {
                    Some(c) => Some(c.or(cond)),
                    None => Some(cond),
                };
            }
        }

        // Safety rail: if no `merge_copy_from` mappings were provided, this helper
        // must not silently degrade into an unconditional MATCHED update.
        // Force the branch predicate to `FALSE` so the statement becomes a no-op
        // for MATCHED rows instead of broad-updating unexpectedly.
        let condition = condition.or_else(|| {
            Some(MergeWhenCondition {
                node: ExprNode::Literal(crate::query::condition::FilterValue::Bool(false)),
                _marker: PhantomData,
            })
        });

        self.when_matched_and_update(condition, updates)
    }

    /// Run the `MERGE` and return the number of target rows it affected.
    ///
    /// The whole statement is validated first — before any SQL, tenant
    /// statement or empty-source short-circuit — and returns
    /// [`MergeCounts::zero`] without touching the database when the source
    /// queryset is `QuerySet::none()`-derived.
    ///
    /// # Errors
    /// - [`DjogiError::EventWriteUnsupported`] when the target model
    ///   publishes outbox events (`#[model(events)]`): `MERGE` inserts,
    ///   updates and deletes target rows in SQL without returning them, so
    ///   no event could be built for them. Write those rows through the
    ///   model's own write methods.
    /// - [`DjogiError::ProtectedOperand`] when the statement uses a column
    ///   encrypted at rest.
    /// - [`DjogiError::MergeNoBranches`], [`DjogiError::MergeSourceInvalid`]
    ///   and [`DjogiError::MergeBranchInvalid`] for a malformed statement.
    /// - Database errors from the statement.
    pub async fn execute(self, ctx: &mut DjogiContext) -> Result<MergeCounts, DjogiError> {
        // 1. Validation before short-circuit
        self.validate()?;

        // 2. Short-circuit: structural-empty source.
        // If there are BY SOURCE branches, we cannot short-circuit because an empty
        // source means all target rows are NOT MATCHED BY SOURCE.
        // However, structural-empty source (`.none()`) with BY SOURCE branches is
        // rejected in validate() to prevent unintentional broad updates.
        if self.source.is_empty() {
            return Ok(MergeCounts::zero());
        }

        // 3. Tenant / RLS auto-set (Target then Source)
        auto_set_tenant::<T>(ctx).await?;
        auto_set_tenant::<S>(ctx).await?;

        // 4. SQL Assembly
        let acc = build_merge::<S, T>(&self.source, &self.on, &self.branches, None)
            .map_err(DjogiError::from)?;

        // 5. Execution
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let rows_affected = ctx.execute(&sql, &params).await?;

        Ok(MergeCounts {
            total_affected: rows_affected,
        })
    }

    /// Validate every column the statement reads or writes against columns
    /// encrypted at rest.
    ///
    /// `MERGE` matches, copies and writes values inside the database, where
    /// no field codec runs, so an encrypted column is refused as an `ON`
    /// key, in any branch condition (null tests excepted), as an update or
    /// insert target, as a copied source value and inside an action
    /// expression. Every branch is checked, including one no row of the
    /// supplied source would reach, and the source queryset's filter and
    /// ordering are checked against the source model.
    fn check_operands(&self) -> Result<(), crate::query::ProtectedOperandError> {
        check_merge_operands(&self.source, &self.on, &self.branches)
    }

    fn validate(&self) -> Result<(), DjogiError> {
        // MERGE inserts, updates and deletes target rows in SQL without
        // returning them, so no event can be built for them: refuse a
        // target whose table's storage owner publishes events — the target
        // itself, or the owner of a proxy target — rather than change rows
        // without them.
        if let Some(model) = crate::outbox::events_model_written_by::<T>() {
            return Err(DjogiError::event_write_unsupported(model, "MERGE"));
        }
        let target_table = T::table_name();
        if self.on.is_empty() {
            return Err(DjogiError::MergeNoBranches {
                table: target_table,
                reason: "MERGE requires at least one ON condition".to_string(),
            });
        }
        if self.branches.is_empty() {
            return Err(DjogiError::MergeNoBranches {
                table: target_table,
                reason: "MERGE requires at least one WHEN branch".to_string(),
            });
        }

        // 1. Reject incompatible source state.
        if !self.source.prefetch_paths.is_empty() {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "prefetch is not supported in MERGE source",
            });
        }
        if !self.source.select_related_paths.is_empty() {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "select_related is not supported in MERGE source",
            });
        }
        if self.source.cache_target.is_some() {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "cache-bound querysets are not supported in MERGE source",
            });
        }
        if self.source.lock != crate::query::lock::LockMode::None {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "lock (FOR UPDATE/SHARE) is not supported in MERGE source subquery",
            });
        }
        if self.source.distinct != crate::query::queryset::DistinctMode::None {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "DISTINCT is not supported in MERGE source",
            });
        }

        // Reject structural-empty source with BY SOURCE branches by default (Spec #178 BLOCK 1).
        let has_by_source = self
            .branches
            .iter()
            .any(|b| b.match_kind == MergeMatchKind::NotMatchedBySource);
        if self.source.is_empty() && has_by_source {
            return Err(DjogiError::MergeSourceInvalid {
                table: S::table_name(),
                reason: "structural-empty source (.none()) is rejected when BY SOURCE branches exist to prevent broad updates; use an explicit filter that matches no rows if this was intentional",
            });
        }

        // 2. Branch-level validations.
        let mut seen_unconditional_matched = false;
        let mut seen_unconditional_not_matched = false;
        let mut seen_unconditional_not_matched_by_source = false;

        for (i, branch) in self.branches.iter().enumerate() {
            let is_unconditional = branch.condition.is_none();

            match branch.match_kind {
                MergeMatchKind::Matched => {
                    if seen_unconditional_matched {
                        return Err(DjogiError::MergeBranchInvalid {
                            table: target_table,
                            reason: format!(
                                "branch {} (WHEN MATCHED) is unreachable: a previous unconditional MATCHED branch already covers all cases",
                                i + 1
                            ),
                        });
                    }
                    if is_unconditional {
                        seen_unconditional_matched = true;
                    }
                }
                MergeMatchKind::NotMatchedByTarget => {
                    if seen_unconditional_not_matched {
                        return Err(DjogiError::MergeBranchInvalid {
                            table: target_table,
                            reason: format!(
                                "branch {} (WHEN NOT MATCHED) is unreachable: a previous unconditional NOT MATCHED branch already covers all cases",
                                i + 1
                            ),
                        });
                    }
                    if is_unconditional {
                        seen_unconditional_not_matched = true;
                    }
                }
                MergeMatchKind::NotMatchedBySource => {
                    if seen_unconditional_not_matched_by_source {
                        return Err(DjogiError::MergeBranchInvalid {
                            table: target_table,
                            reason: format!(
                                "branch {} (WHEN NOT MATCHED BY SOURCE) is unreachable: a previous unconditional NOT MATCHED BY SOURCE branch already covers all cases",
                                i + 1
                            ),
                        });
                    }
                    if is_unconditional {
                        seen_unconditional_not_matched_by_source = true;
                    }
                }
            }

            // BY SOURCE predicates must only reference target fields (Spec #178 BLOCK 2).
            if branch.match_kind == MergeMatchKind::NotMatchedBySource
                && let Some(cond) = &branch.condition
            {
                check_target_only_predicate(&cond.node, target_table)?;
            }
            if branch.match_kind == MergeMatchKind::NotMatchedByTarget
                && let Some(cond) = &branch.condition
            {
                check_source_only_predicate(&cond.node, target_table)?;
            }

            // Action validations.
            match &branch.action {
                MergeAction::Update(updates) => {
                    let mut cols = HashSet::new();
                    for update in updates {
                        if update.target_col.eq_ignore_ascii_case("updated_at") {
                            return Err(DjogiError::MergeBranchInvalid {
                                table: target_table,
                                reason: format!(
                                    "branch {}: manual assignment to `updated_at` is rejected; MERGE always auto-stamps updated_at = now()",
                                    i + 1
                                ),
                            });
                        }
                        if !cols.insert(crate::ident::unquoted_key(update.target_col)) {
                            return Err(DjogiError::MergeBranchInvalid {
                                table: target_table,
                                reason: format!(
                                    "branch {}: duplicate target column `{}` in UPDATE action",
                                    i + 1,
                                    update.target_col
                                ),
                            });
                        }
                        if branch.match_kind == MergeMatchKind::NotMatchedBySource {
                            check_by_source_update_value(&update.value, target_table)?;
                        }
                    }
                }
                MergeAction::Insert(columns) => {
                    let mut cols = HashSet::new();
                    for col in columns {
                        if !cols.insert(crate::ident::unquoted_key(col.target_col)) {
                            return Err(DjogiError::MergeBranchInvalid {
                                table: target_table,
                                reason: format!(
                                    "branch {}: duplicate target column `{}` in INSERT action",
                                    i + 1,
                                    col.target_col
                                ),
                            });
                        }
                        if branch.match_kind == MergeMatchKind::NotMatchedByTarget {
                            check_not_matched_insert_value(&col.value, target_table)?;
                        }
                    }
                }
                MergeAction::Delete => {}
                MergeAction::_Marker(_) => {
                    unreachable!("MergeAction::_Marker is a type marker only")
                }
            }
        }

        // Column operands last: the structural checks above name a misplaced
        // reference (a source field in a `BY SOURCE` branch, a target field
        // in a `NOT MATCHED` one) more precisely than the namespace that
        // cannot resolve it. All of it runs before any SQL.
        self.check_operands()?;
        Ok(())
    }
}

fn check_by_source_update_value<S: Model, T: Model>(
    value: &MergeValue<S, T>,
    table: &'static str,
) -> Result<(), DjogiError> {
    match value {
        MergeValue::SourceField(column, _) => Err(DjogiError::MergeBranchInvalid {
            table,
            reason: format!(
                "BY SOURCE branch update cannot reference source field `{}`",
                column
            ),
        }),
        MergeValue::TargetExpr(node, _) => check_target_only_predicate(node, table),
        MergeValue::Literal(_, _) => Ok(()),
    }
}

fn check_not_matched_insert_value<S: Model, T: Model>(
    value: &MergeValue<S, T>,
    table: &'static str,
) -> Result<(), DjogiError> {
    match value {
        MergeValue::TargetExpr(node, _) => {
            check_source_only_expr(node, table, "NOT MATCHED branch insert value")
        }
        MergeValue::SourceField(_, _) | MergeValue::Literal(_, _) => Ok(()),
    }
}

fn check_target_only_predicate(node: &ExprNode, table: &'static str) -> Result<(), DjogiError> {
    match node {
        ExprNode::Field { .. } => Ok(()),
        ExprNode::OuterRefColumn {
            table: alias,
            column,
        } => {
            if *alias == SRC_ALIAS {
                return Err(DjogiError::MergeBranchInvalid {
                    table,
                    reason: format!(
                        "BY SOURCE branch condition cannot reference source field `{}`",
                        column
                    ),
                });
            }
            Ok(())
        }
        ExprNode::Literal(_) => Ok(()),
        ExprNode::Add(l, r)
        | ExprNode::Sub(l, r)
        | ExprNode::Mul(l, r)
        | ExprNode::Div(l, r)
        | ExprNode::And(l, r)
        | ExprNode::Or(l, r) => {
            check_target_only_predicate(l, table)?;
            check_target_only_predicate(r, table)
        }
        ExprNode::Not(e) => check_target_only_predicate(e, table),
        ExprNode::Cmp { lhs, rhs, .. } => {
            check_target_only_predicate(lhs, table)?;
            check_target_only_predicate(rhs, table)
        }
        _ => Err(DjogiError::MergeBranchInvalid {
            table,
            reason: "BY SOURCE branch condition uses an unsupported expression shape".to_string(),
        }),
    }
}

fn check_source_only_predicate(node: &ExprNode, table: &'static str) -> Result<(), DjogiError> {
    check_source_only_expr(node, table, "NOT MATCHED branch condition")
}

fn check_source_only_expr(
    node: &ExprNode,
    table: &'static str,
    context: &'static str,
) -> Result<(), DjogiError> {
    match node {
        ExprNode::Field { column } => Err(DjogiError::MergeBranchInvalid {
            table,
            reason: format!("{context} cannot reference target field `{column}`"),
        }),
        ExprNode::OuterRefColumn {
            table: alias,
            column,
        } => {
            if *alias != SRC_ALIAS {
                return Err(DjogiError::MergeBranchInvalid {
                    table,
                    reason: format!("{context} cannot reference target field `{column}`"),
                });
            }
            Ok(())
        }
        ExprNode::Literal(_) => Ok(()),
        ExprNode::Add(l, r)
        | ExprNode::Sub(l, r)
        | ExprNode::Mul(l, r)
        | ExprNode::Div(l, r)
        | ExprNode::And(l, r)
        | ExprNode::Or(l, r) => {
            check_source_only_expr(l, table, context)?;
            check_source_only_expr(r, table, context)
        }
        ExprNode::Not(e) => check_source_only_expr(e, table, context),
        ExprNode::Cmp { lhs, rhs, .. } => {
            check_source_only_expr(lhs, table, context)?;
            check_source_only_expr(rhs, table, context)
        }
        _ => Err(DjogiError::MergeBranchInvalid {
            table,
            reason: format!("{context} uses an unsupported expression shape"),
        }),
    }
}

/// Validate every column a `MERGE` reads or writes against columns
/// encrypted at rest — see [`MergeStmt`]'s validation. Its terminal and its
/// SQL builder both run this before any SQL.
pub(crate) fn check_merge_operands<S: Model + FromPgRow, T: Model>(
    source_qs: &QuerySet<S>,
    on_keys: &[MergeOnEq<S, T>],
    branches: &[MergeBranch<S, T>],
) -> Result<(), crate::query::ProtectedOperandError> {
    use crate::query::protected::{
        FieldNames, OperandScope, OperandUse, check_column, check_expr, check_queryset,
    };
    // The source's own filter and ordering render inside its subquery,
    // over the source table alone.
    check_queryset(source_qs)?;
    // `UPDATE SET <column>` and `INSERT (<column>)` name the target
    // table's columns, unqualified.
    let target = OperandScope::of::<T>();
    // `ON tgt.<column> = __djogi_src.<column>` sees both relations.
    let on = merge_scope::<S, T>(None);
    let target_keys = on.rendering_fields(FieldNames::Qualified(TGT_ALIAS));
    let source_keys = on.rendering_fields(FieldNames::Qualified(SRC_ALIAS));
    for key in on_keys {
        check_column(&target_keys, key.target_col, OperandUse::JoinKey)?;
        check_column(&source_keys, key.source_col, OperandUse::JoinKey)?;
    }
    for branch in branches {
        // A branch condition and action expression render with the
        // target's column names qualified `tgt.`, among the relations
        // the branch kind makes visible; a source field renders
        // `__djogi_src.<column>`.
        let scope = merge_scope::<S, T>(Some(branch.match_kind));
        let sources = scope.rendering_fields(FieldNames::Qualified(SRC_ALIAS));
        let check_value = |value: &MergeValue<S, T>| match value {
            MergeValue::Literal(..) => Ok(()),
            MergeValue::SourceField(column, _) => {
                check_column(&sources, column, OperandUse::CopySource)
            }
            MergeValue::TargetExpr(node, _) => check_expr(&scope, node, OperandUse::Expression),
        };
        if let Some(condition) = &branch.condition {
            check_expr(&scope, &condition.node, OperandUse::Predicate)?;
        }
        match &branch.action {
            MergeAction::Update(updates) => {
                for update in updates {
                    check_column(&target, update.target_col, OperandUse::Assignment)?;
                    check_value(&update.value)?;
                }
            }
            MergeAction::Insert(columns) => {
                for column in columns {
                    check_column(&target, column.target_col, OperandUse::InsertTarget)?;
                    check_value(&column.value)?;
                }
            }
            MergeAction::Delete | MergeAction::_Marker(_) => {}
        }
    }
    Ok(())
}

/// The scope of a clause of `MERGE INTO <target> AS tgt USING (<source
/// select>) AS __djogi_src`, whose target's column names render qualified
/// `tgt.`: the target table under its alias, which hides the table name,
/// and the source relation, which exposes only the columns the source
/// select projects (classified by the source table). The `ON` clause
/// (`branch` `None`) and a `WHEN MATCHED` branch see both; a `WHEN NOT
/// MATCHED [BY TARGET]` branch sees only the source, a `WHEN NOT MATCHED BY
/// SOURCE` branch only the target, as PostgreSQL scopes them.
pub(crate) fn merge_scope<S: Model + FromPgRow, T: Model>(
    branch: Option<MergeMatchKind>,
) -> crate::query::protected::OperandScope {
    use crate::query::protected::{FieldNames, OperandScope, Relation};
    let (target, source) = match branch {
        None | Some(MergeMatchKind::Matched) => (true, true),
        Some(MergeMatchKind::NotMatchedByTarget) => (false, true),
        Some(MergeMatchKind::NotMatchedBySource) => (true, false),
    };
    let mut relations = Vec::with_capacity(2);
    if target {
        relations.push(Relation::model_as::<T>(TGT_ALIAS));
    }
    if source {
        relations.push(Relation::derived(
            SRC_ALIAS,
            S::__djogi_table_storage(),
            <S as FromPgRow>::COLUMNS,
            Vec::new(),
        ));
    }
    OperandScope::new(
        T::__djogi_table_storage(),
        relations,
        FieldNames::Qualified(TGT_ALIAS),
    )
}

pub struct MergeBranch<S: Model, T: Model> {
    pub(crate) match_kind: MergeMatchKind,
    pub(crate) condition: Option<MergeWhenCondition<S, T>>,
    pub(crate) action: MergeAction<S, T>,
}

impl<S: Model, T: Model> Clone for MergeBranch<S, T> {
    fn clone(&self) -> Self {
        Self {
            match_kind: self.match_kind,
            condition: self.condition.clone(),
            action: self.action.clone(),
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeBranch<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeBranch")
            .field("match_kind", &self.match_kind)
            .field("condition", &self.condition)
            .field("action", &self.action)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMatchKind {
    Matched,
    NotMatchedByTarget,
    NotMatchedBySource,
}

pub enum MergeAction<S: Model, T: Model> {
    Update(Vec<MergeUpdateAssignment<S, T>>),
    Delete,
    Insert(Vec<MergeInsertColumn<S, T>>),
    /// Marker to satisfy unused type parameters.
    _Marker(PhantomData<(S, T)>),
}

impl<S: Model, T: Model> Clone for MergeAction<S, T> {
    fn clone(&self) -> Self {
        match self {
            Self::Update(v) => Self::Update(v.clone()),
            Self::Delete => Self::Delete,
            Self::Insert(v) => Self::Insert(v.clone()),
            Self::_Marker(_) => Self::_Marker(PhantomData),
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeAction<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Update(v) => f.debug_tuple("Update").field(v).finish(),
            Self::Delete => f.write_str("Delete"),
            Self::Insert(v) => f.debug_tuple("Insert").field(v).finish(),
            Self::_Marker(_) => f.write_str("_Marker"),
        }
    }
}

pub struct MergeOnEq<S: Model, T: Model> {
    pub(crate) target_col: &'static str,
    pub(crate) source_col: &'static str,
    pub(crate) _marker: PhantomData<(S, T)>,
}

impl<S: Model, T: Model> Clone for MergeOnEq<S, T> {
    fn clone(&self) -> Self {
        Self {
            target_col: self.target_col,
            source_col: self.source_col,
            _marker: PhantomData,
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeOnEq<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeOnEq")
            .field("target_col", &self.target_col)
            .field("source_col", &self.source_col)
            .finish()
    }
}

pub struct MergeWhenCondition<S: Model, T: Model> {
    pub(crate) node: ExprNode,
    pub(crate) _marker: PhantomData<(S, T)>,
}

impl<S: Model, T: Model> Clone for MergeWhenCondition<S, T> {
    fn clone(&self) -> Self {
        Self {
            node: self.node.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeWhenCondition<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeWhenCondition")
            .field("node", &self.node)
            .finish()
    }
}

impl<S: Model, T: Model> MergeWhenCondition<S, T> {
    pub fn and(self, other: Self) -> Self {
        Self {
            node: ExprNode::And(Box::new(self.node), Box::new(other.node)),
            _marker: PhantomData,
        }
    }

    pub fn or(self, other: Self) -> Self {
        Self {
            node: ExprNode::Or(Box::new(self.node), Box::new(other.node)),
            _marker: PhantomData,
        }
    }
}

impl<S: Model, T: Model> std::ops::Not for MergeWhenCondition<S, T> {
    type Output = Self;

    fn not(self) -> Self::Output {
        Self {
            node: ExprNode::Not(Box::new(self.node)),
            _marker: PhantomData,
        }
    }
}

pub struct MergeUpdateAssignment<S: Model, T: Model> {
    pub(crate) target_col: &'static str,
    pub(crate) value: MergeValue<S, T>,
    pub(crate) _marker: PhantomData<(S, T)>,
}

impl<S: Model, T: Model> Clone for MergeUpdateAssignment<S, T> {
    fn clone(&self) -> Self {
        Self {
            target_col: self.target_col,
            value: self.value.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeUpdateAssignment<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeUpdateAssignment")
            .field("target_col", &self.target_col)
            .field("value", &self.value)
            .finish()
    }
}

pub struct MergeInsertColumn<S: Model, T: Model> {
    pub(crate) target_col: &'static str,
    pub(crate) value: MergeValue<S, T>,
    pub(crate) _marker: PhantomData<(S, T)>,
}

impl<S: Model, T: Model> Clone for MergeInsertColumn<S, T> {
    fn clone(&self) -> Self {
        Self {
            target_col: self.target_col,
            value: self.value.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeInsertColumn<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeInsertColumn")
            .field("target_col", &self.target_col)
            .field("value", &self.value)
            .finish()
    }
}

pub struct MergeTargetExpr<T: Model, V> {
    pub(crate) node: ExprNode,
    pub(crate) _marker: PhantomData<(T, V)>,
}

impl<T: Model, V> Clone for MergeTargetExpr<T, V> {
    fn clone(&self) -> Self {
        Self {
            node: self.node.clone(),
            _marker: PhantomData,
        }
    }
}

impl<T: Model, V> std::fmt::Debug for MergeTargetExpr<T, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeTargetExpr")
            .field("node", &self.node)
            .finish()
    }
}

pub struct MergeSourceExpr<S: Model, V> {
    pub(crate) node: ExprNode,
    pub(crate) _marker: PhantomData<(S, V)>,
}

impl<S: Model, V> Clone for MergeSourceExpr<S, V> {
    fn clone(&self) -> Self {
        Self {
            node: self.node.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: Model, V> std::fmt::Debug for MergeSourceExpr<S, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeSourceExpr")
            .field("node", &self.node)
            .finish()
    }
}

pub trait IntoMergeTargetExpr<T: Model, V> {
    fn into_merge_target_expr(self) -> MergeTargetExpr<T, V>;
}

impl<T: Model, V> IntoMergeTargetExpr<T, V> for MergeTargetExpr<T, V> {
    fn into_merge_target_expr(self) -> MergeTargetExpr<T, V> {
        self
    }
}

impl<T: Model, V> IntoMergeTargetExpr<T, V> for FieldRef<T, V> {
    fn into_merge_target_expr(self) -> MergeTargetExpr<T, V> {
        MergeTargetExpr {
            node: ExprNode::Field {
                column: self.column(),
            },
            _marker: PhantomData,
        }
    }
}

impl<T: Model, V> IntoMergeTargetExpr<T, V> for DjogiField<T, V> {
    fn into_merge_target_expr(self) -> MergeTargetExpr<T, V> {
        self.sql.into_merge_target_expr()
    }
}

pub trait IntoMergeSourceExpr<S: Model, V> {
    fn into_merge_source_expr(self) -> MergeSourceExpr<S, V>;
}

impl<S: Model, V> IntoMergeSourceExpr<S, V> for MergeSourceExpr<S, V> {
    fn into_merge_source_expr(self) -> MergeSourceExpr<S, V> {
        self
    }
}

impl<S: Model, V> IntoMergeSourceExpr<S, V> for FieldRef<S, V> {
    fn into_merge_source_expr(self) -> MergeSourceExpr<S, V> {
        MergeSourceExpr {
            node: ExprNode::OuterRefColumn {
                table: SRC_ALIAS,
                column: self.column(),
            },
            _marker: PhantomData,
        }
    }
}

impl<S: Model, V> IntoMergeSourceExpr<S, V> for DjogiField<S, V> {
    fn into_merge_source_expr(self) -> MergeSourceExpr<S, V> {
        self.sql.into_merge_source_expr()
    }
}

pub(crate) enum MergeValue<S: Model, T: Model> {
    Literal(crate::query::condition::FilterValue, PhantomData<(S, T)>),
    SourceField(&'static str, PhantomData<(S, T)>),
    TargetExpr(crate::expr::node::ExprNode, PhantomData<(S, T)>),
}

impl<S: Model, T: Model> Clone for MergeValue<S, T> {
    fn clone(&self) -> Self {
        match self {
            Self::Literal(v, _) => Self::Literal(v.clone(), PhantomData),
            Self::SourceField(c, _) => Self::SourceField(c, PhantomData),
            Self::TargetExpr(e, _) => Self::TargetExpr(e.clone(), PhantomData),
        }
    }
}

impl<S: Model, T: Model> std::fmt::Debug for MergeValue<S, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Literal(v, _) => f.debug_tuple("Literal").field(v).finish(),
            Self::SourceField(c, _) => f.debug_tuple("SourceField").field(c).finish(),
            Self::TargetExpr(e, _) => f.debug_tuple("TargetExpr").field(e).finish(),
        }
    }
}

pub trait IntoMergeWhenCondition<S: Model, T: Model> {
    fn into_condition(self) -> MergeWhenCondition<S, T>;
}

impl<S: Model, T: Model> IntoMergeWhenCondition<S, T> for MergeWhenCondition<S, T> {
    fn into_condition(self) -> MergeWhenCondition<S, T> {
        self
    }
}

pub trait IntoMergeUpdates<S: Model, T: Model> {
    fn into_merge_updates(self) -> Vec<MergeUpdateAssignment<S, T>>;
}

impl<S: Model, T: Model> IntoMergeUpdates<S, T> for Vec<MergeUpdateAssignment<S, T>> {
    fn into_merge_updates(self) -> Vec<MergeUpdateAssignment<S, T>> {
        self
    }
}

impl<S: Model, T: Model> IntoMergeUpdates<S, T> for MergeUpdateAssignment<S, T> {
    fn into_merge_updates(self) -> Vec<MergeUpdateAssignment<S, T>> {
        vec![self]
    }
}

pub trait IntoMergeInsertColumns<S: Model, T: Model> {
    fn into_merge_insert_columns(self) -> Vec<MergeInsertColumn<S, T>>;
}

impl<S: Model, T: Model> IntoMergeInsertColumns<S, T> for Vec<MergeInsertColumn<S, T>> {
    fn into_merge_insert_columns(self) -> Vec<MergeInsertColumn<S, T>> {
        self
    }
}

impl<S: Model, T: Model> IntoMergeInsertColumns<S, T> for MergeInsertColumn<S, T> {
    fn into_merge_insert_columns(self) -> Vec<MergeInsertColumn<S, T>> {
        vec![self]
    }
}

pub trait IntoMergeOn<S: Model, T: Model> {
    fn into_merge_on(self) -> Vec<MergeOnEq<S, T>>;
}

impl<S: Model, T: Model> IntoMergeOn<S, T> for MergeOnEq<S, T> {
    fn into_merge_on(self) -> Vec<MergeOnEq<S, T>> {
        vec![self]
    }
}

impl<S: Model, T: Model> IntoMergeOn<S, T> for Vec<MergeOnEq<S, T>> {
    fn into_merge_on(self) -> Vec<MergeOnEq<S, T>> {
        self
    }
}

fn merge_condition<S: Model, T: Model>(
    lhs: ExprNode,
    op: CmpOp,
    rhs: ExprNode,
) -> MergeWhenCondition<S, T> {
    MergeWhenCondition {
        node: ExprNode::Cmp {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        _marker: PhantomData,
    }
}

fn target_field_node(column: &'static str) -> ExprNode {
    ExprNode::Field { column }
}

fn source_field_node(column: &'static str) -> ExprNode {
    ExprNode::OuterRefColumn {
        table: SRC_ALIAS,
        column,
    }
}

fn literal_node<V, P>(value: P) -> ExprNode
where
    P: IntoFieldFilterValue<V>,
{
    ExprNode::Literal(value.into_field_filter_value())
}

impl<T: Model, V> FieldRef<T, V> {
    /// Bind this target column to a source column for the `MERGE ... ON` clause.
    pub fn merge_on_eq<S: Model>(self, source: FieldRef<S, V>) -> MergeOnEq<S, T> {
        MergeOnEq {
            target_col: self.column(),
            source_col: source.column(),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to a source column for a `MERGE` update action.
    pub fn merge_copy_from<S: Model>(self, source: FieldRef<S, V>) -> MergeUpdateAssignment<S, T> {
        MergeUpdateAssignment {
            target_col: self.column(),
            value: MergeValue::SourceField(source.column(), PhantomData),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to a source column for a `MERGE` insert action.
    pub fn merge_insert_from<S: Model>(self, source: FieldRef<S, V>) -> MergeInsertColumn<S, T> {
        MergeInsertColumn {
            target_col: self.column(),
            value: MergeValue::SourceField(source.column(), PhantomData),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to a literal value for a `MERGE` update action.
    pub fn merge_set<S: Model>(self, value: V) -> MergeUpdateAssignment<S, T>
    where
        V: crate::query::field::IntoFilterValue,
    {
        MergeUpdateAssignment {
            target_col: self.column(),
            value: MergeValue::Literal(value.into_filter_value(), PhantomData),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to a literal value for a `MERGE` insert action.
    pub fn merge_insert_value<S: Model>(self, value: V) -> MergeInsertColumn<S, T>
    where
        V: crate::query::field::IntoFilterValue,
    {
        MergeInsertColumn {
            target_col: self.column(),
            value: MergeValue::Literal(value.into_filter_value(), PhantomData),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to an expression for a `MERGE` update action.
    pub fn merge_set_expr<S: Model, E>(self, value: E) -> MergeUpdateAssignment<S, T>
    where
        E: IntoMergeTargetExpr<T, V>,
    {
        let expr = value.into_merge_target_expr();
        MergeUpdateAssignment {
            target_col: self.column(),
            value: MergeValue::TargetExpr(expr.node, PhantomData),
            _marker: PhantomData,
        }
    }

    /// Bind this target column to an expression for a `MERGE` insert action.
    pub fn merge_insert_expr<S: Model, E>(self, value: E) -> MergeInsertColumn<S, T>
    where
        E: IntoMergeTargetExpr<T, V>,
    {
        let expr = value.into_merge_target_expr();
        MergeInsertColumn {
            target_col: self.column(),
            value: MergeValue::TargetExpr(expr.node, PhantomData),
            _marker: PhantomData,
        }
    }

    /// `tgt.col IS DISTINCT FROM __djogi_src.col` condition for `WHEN MATCHED AND ...`.
    pub fn is_distinct_from_source<S: Model>(
        self,
        source: FieldRef<S, V>,
    ) -> MergeWhenCondition<S, T> {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::IsDistinctFrom,
            source_field_node(source.column()),
        )
    }

    /// Target-only `tgt.col = rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_eq<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Eq,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col = value` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_eq_value<S: Model, P>(self, value: P) -> MergeWhenCondition<S, T>
    where
        P: IntoFieldFilterValue<V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Eq,
            literal_node::<V, P>(value),
        )
    }

    /// Target-only `tgt.col <> rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_neq<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Neq,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col > rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_gt<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Gt,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col >= rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_gte<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Gte,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col < rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_lt<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Lt,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col <= rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_lte<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::Lte,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col IS DISTINCT FROM rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_is_distinct_from<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::IsDistinctFrom,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Target-only `tgt.col IS NOT DISTINCT FROM rhs` condition for `WHEN NOT MATCHED BY SOURCE`.
    pub fn merge_target_is_not_distinct_from<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        merge_condition(
            target_field_node(self.column()),
            CmpOp::IsNotDistinctFrom,
            rhs.into_merge_target_expr().node,
        )
    }

    /// Source-only `__djogi_src.col = rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_eq<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Eq,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col = value` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_eq_value<Target: Model, P>(self, value: P) -> MergeWhenCondition<T, Target>
    where
        P: IntoFieldFilterValue<V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Eq,
            literal_node::<V, P>(value),
        )
    }

    /// Source-only `__djogi_src.col <> rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_neq<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Neq,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col > rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_gt<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Gt,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col >= rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_gte<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Gte,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col < rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_lt<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Lt,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col <= rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_lte<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::Lte,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col IS DISTINCT FROM rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_is_distinct_from<Target: Model, R>(
        self,
        rhs: R,
    ) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::IsDistinctFrom,
            rhs.into_merge_source_expr().node,
        )
    }

    /// Source-only `__djogi_src.col IS NOT DISTINCT FROM rhs` condition for `WHEN NOT MATCHED [BY TARGET]`.
    pub fn merge_source_is_not_distinct_from<Target: Model, R>(
        self,
        rhs: R,
    ) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        merge_condition(
            source_field_node(self.column()),
            CmpOp::IsNotDistinctFrom,
            rhs.into_merge_source_expr().node,
        )
    }
}

impl<T: Model, V> DjogiField<T, V> {
    pub fn merge_on_eq<S: Model>(self, source: DjogiField<S, V>) -> MergeOnEq<S, T> {
        self.sql.merge_on_eq(source.sql)
    }

    pub fn merge_copy_from<S: Model>(
        self,
        source: DjogiField<S, V>,
    ) -> MergeUpdateAssignment<S, T> {
        self.sql.merge_copy_from(source.sql)
    }

    pub fn merge_insert_from<S: Model>(self, source: DjogiField<S, V>) -> MergeInsertColumn<S, T> {
        self.sql.merge_insert_from(source.sql)
    }

    pub fn merge_set<S: Model>(self, value: V) -> MergeUpdateAssignment<S, T>
    where
        V: crate::query::field::IntoFilterValue,
    {
        self.sql.merge_set(value)
    }

    pub fn merge_insert_value<S: Model>(self, value: V) -> MergeInsertColumn<S, T>
    where
        V: crate::query::field::IntoFilterValue,
    {
        self.sql.merge_insert_value(value)
    }

    pub fn merge_set_expr<S: Model, E>(self, value: E) -> MergeUpdateAssignment<S, T>
    where
        E: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_set_expr(value)
    }

    pub fn merge_insert_expr<S: Model, E>(self, value: E) -> MergeInsertColumn<S, T>
    where
        E: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_insert_expr(value)
    }

    pub fn is_distinct_from_source<S: Model>(
        self,
        source: DjogiField<S, V>,
    ) -> MergeWhenCondition<S, T> {
        self.sql.is_distinct_from_source(source.sql)
    }

    pub fn merge_target_eq<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_eq(rhs)
    }

    pub fn merge_target_eq_value<S: Model, P>(self, value: P) -> MergeWhenCondition<S, T>
    where
        P: IntoFieldFilterValue<V>,
    {
        self.sql.merge_target_eq_value(value)
    }

    pub fn merge_target_neq<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_neq(rhs)
    }

    pub fn merge_target_gt<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_gt(rhs)
    }

    pub fn merge_target_gte<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_gte(rhs)
    }

    pub fn merge_target_lt<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_lt(rhs)
    }

    pub fn merge_target_lte<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_lte(rhs)
    }

    pub fn merge_target_is_distinct_from<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_is_distinct_from(rhs)
    }

    pub fn merge_target_is_not_distinct_from<S: Model, R>(self, rhs: R) -> MergeWhenCondition<S, T>
    where
        R: IntoMergeTargetExpr<T, V>,
    {
        self.sql.merge_target_is_not_distinct_from(rhs)
    }

    pub fn merge_source_eq<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_eq(rhs)
    }

    pub fn merge_source_eq_value<Target: Model, P>(self, value: P) -> MergeWhenCondition<T, Target>
    where
        P: IntoFieldFilterValue<V>,
    {
        self.sql.merge_source_eq_value(value)
    }

    pub fn merge_source_neq<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_neq(rhs)
    }

    pub fn merge_source_gt<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_gt(rhs)
    }

    pub fn merge_source_gte<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_gte(rhs)
    }

    pub fn merge_source_lt<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_lt(rhs)
    }

    pub fn merge_source_lte<Target: Model, R>(self, rhs: R) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_lte(rhs)
    }

    pub fn merge_source_is_distinct_from<Target: Model, R>(
        self,
        rhs: R,
    ) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_is_distinct_from(rhs)
    }

    pub fn merge_source_is_not_distinct_from<Target: Model, R>(
        self,
        rhs: R,
    ) -> MergeWhenCondition<T, Target>
    where
        R: IntoMergeSourceExpr<T, V>,
    {
        self.sql.merge_source_is_not_distinct_from(rhs)
    }
}

impl<S: Model + FromPgRow> QuerySet<S> {
    /// Enter a `MERGE INTO` statement with this queryset as the source.
    pub fn merge_into<T, F, O>(self, on_f: F) -> MergeStmt<S, T>
    where
        T: Model,
        F: FnOnce(T::Fields, S::Fields) -> O,
        O: IntoMergeOn<S, T>,
    {
        let on = on_f(T::Fields::default(), S::Fields::default()).into_merge_on();
        MergeStmt {
            source: self,
            on,
            branches: Vec::new(),
            _target: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::ModelDescriptor;

    use crate::pg::decode::FromPgRow;

    #[derive(Clone)]
    struct Fake;
    impl crate::model::__sealed::Sealed for Fake {}
    #[allow(clippy::manual_async_fn)]
    impl Model for Fake {
        type Pk = i64;
        type Fields = FakeFields;
        fn table_name() -> &'static str {
            "fake"
        }
        fn pk_value(&self) -> &i64 {
            unreachable!()
        }
        fn descriptor() -> &'static ModelDescriptor {
            // Model-level metadata only: no fields, no events.
            static DESCRIPTOR: ModelDescriptor = crate::descriptor::model_descriptor(
                "Fake",
                "fake",
                crate::descriptor::PkType::HeerId,
                &[],
            );
            &DESCRIPTOR
        }
        fn get(
            _ctx: &mut DjogiContext,
            _id: i64,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }
        fn create(
            _ctx: &mut DjogiContext,
            _v: Self,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send {
            async { unreachable!() }
        }
        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }
        fn delete(
            self,
            _ctx: &mut DjogiContext,
        ) -> impl std::future::Future<Output = Result<(), DjogiError>> + Send {
            async { unreachable!() }
        }
        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut DjogiContext,
        ) -> impl std::future::Future<Output = Result<Self, DjogiError>> + Send + 'ctx {
            async { unreachable!() }
        }
    }

    impl FromPgRow for Fake {
        const COLUMNS: &'static [&'static str] = &["id", "created_at", "updated_at", "payload"];
        const COLUMN_LIST: &'static str = "id, created_at, updated_at, payload";
        fn from_pg_row(_row: &tokio_postgres::Row) -> Result<Self, DjogiError> {
            unreachable!()
        }
    }

    #[derive(Default, Clone, Copy)]
    struct FakeFields;
    impl FakeFields {
        fn id(self) -> FieldRef<Fake, i64> {
            FieldRef::new("id")
        }
        fn payload(self) -> FieldRef<Fake, String> {
            FieldRef::new("payload")
        }
    }

    impl Fake {
        fn fields() -> FakeFields {
            FakeFields
        }
    }

    #[test]
    fn merge_basic_sql_emission() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_matched_and_update(
                None::<MergeWhenCondition<Fake, Fake>>,
                vec![
                    Fake::fields()
                        .payload()
                        .merge_copy_from(Fake::fields().payload()),
                ],
            )
            .when_not_matched_then_insert(
                None::<MergeWhenCondition<Fake, Fake>>,
                vec![
                    Fake::fields().id().merge_insert_from(Fake::fields().id()),
                    Fake::fields()
                        .payload()
                        .merge_insert_from(Fake::fields().payload()),
                ],
            );

        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        let sql = acc.sql();

        assert!(sql.contains("MERGE INTO fake AS tgt"));
        assert!(sql.contains(
            "USING (SELECT id, created_at, updated_at, payload FROM fake) AS __djogi_src"
        ));
        assert!(sql.contains("ON tgt.id = __djogi_src.id"));
        assert!(sql.contains(
            "WHEN MATCHED THEN UPDATE SET updated_at = now(), payload = __djogi_src.payload"
        ));
        assert!(sql.contains("WHEN NOT MATCHED THEN INSERT (id, payload) VALUES (__djogi_src.id, __djogi_src.payload)"));
    }

    #[test]
    fn merge_update_changed_sql_emission() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_matched_update_changed(vec![
                Fake::fields()
                    .payload()
                    .merge_copy_from(Fake::fields().payload()),
            ]);

        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        let sql = acc.sql();

        assert!(sql.contains(
            "WHEN MATCHED AND tgt.payload IS DISTINCT FROM __djogi_src.payload THEN UPDATE SET"
        ));
    }

    #[test]
    fn merge_update_changed_without_source_mapping_is_guarded() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_matched_update_changed(vec![Fake::fields().payload().merge_set("x".to_string())]);

        let branch = stmt
            .branches
            .first()
            .expect("expected one WHEN MATCHED UPDATE branch");
        assert!(
            branch.condition.is_some(),
            "update_changed must not degrade to unconditional MATCHED UPDATE"
        );

        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        assert!(acc.sql().contains("WHEN MATCHED AND $1 THEN UPDATE SET"));
    }

    #[test]
    fn merge_validation_rejects_empty_on() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = MergeStmt::<Fake, Fake> {
            source,
            on: vec![],
            branches: vec![],
            _target: PhantomData,
        };
        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeNoBranches { .. })));
    }

    #[test]
    fn merge_validation_rejects_duplicate_columns() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_matched_and_update(
                None::<MergeWhenCondition<Fake, Fake>>,
                vec![
                    Fake::fields().payload().merge_set("a".to_string()),
                    Fake::fields().payload().merge_set("b".to_string()),
                ],
            );

        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeBranchInvalid { .. })));
        if let Err(DjogiError::MergeBranchInvalid { reason, .. }) = res {
            assert!(reason.contains("duplicate target column `payload`"));
        }
    }

    #[test]
    fn target_validation_folds_unquoted_merge_columns() {
        let stmt = QuerySet::<Fake>::new()
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()));
        let column = Fake::fields().payload();
        let alias: FieldRef<Fake, String> = FieldRef::new("PayLoad");
        let clock: FieldRef<Fake, String> = FieldRef::new("UPDATED_AT");
        for updates in [
            vec![column.merge_set("a".into()), alias.merge_set("b".into())],
            vec![clock.merge_set("a".into())],
        ] {
            let update = stmt
                .clone()
                .when_matched_and_update(None::<MergeWhenCondition<Fake, Fake>>, updates);
            assert!(matches!(
                update.validate(),
                Err(DjogiError::MergeBranchInvalid { .. })
            ));
        }
        let insert = stmt.when_not_matched_then_insert(
            None::<MergeWhenCondition<Fake, Fake>>,
            vec![
                column.merge_insert_from(column),
                alias.merge_insert_from(column),
            ],
        );
        assert!(matches!(
            insert.validate(),
            Err(DjogiError::MergeBranchInvalid { .. })
        ));
    }

    #[test]
    fn merge_validation_rejects_structural_none_with_by_source() {
        let source: QuerySet<Fake> = QuerySet::new().none();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_by_source_then_delete(None::<MergeWhenCondition<Fake, Fake>>);

        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeSourceInvalid { .. })));
        if let Err(DjogiError::MergeSourceInvalid { reason, .. }) = res {
            assert!(reason.contains("structural-empty source (.none()) is rejected"));
        }
    }

    #[test]
    fn merge_validation_rejects_by_source_with_source_ref() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_by_source_then_delete(Some(
                Fake::fields()
                    .payload()
                    .is_distinct_from_source(Fake::fields().payload()),
            ));

        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeBranchInvalid { .. })));
        if let Err(DjogiError::MergeBranchInvalid { reason, .. }) = res {
            assert!(reason.contains("BY SOURCE branch condition cannot reference source field"));
        }
    }

    #[test]
    fn merge_validation_rejects_by_source_update_copy_from_source() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_by_source_then_update(
                None::<MergeWhenCondition<Fake, Fake>>,
                Fake::fields()
                    .payload()
                    .merge_copy_from(Fake::fields().payload()),
            );

        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeBranchInvalid { .. })));
        if let Err(DjogiError::MergeBranchInvalid { reason, .. }) = res {
            assert!(reason.contains("BY SOURCE branch update cannot reference source field"));
        }
    }

    #[test]
    fn merge_by_source_accepts_target_only_condition() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_by_source_then_delete(Some(
                Fake::fields()
                    .payload()
                    .merge_target_eq_value::<Fake, _>("stale"),
            ));

        stmt.validate().unwrap();
        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        assert!(
            acc.sql()
                .contains("WHEN NOT MATCHED BY SOURCE AND tgt.payload = $1 THEN DELETE")
        );
    }

    #[test]
    fn merge_not_matched_accepts_source_only_condition() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_then_insert(
                Some(
                    Fake::fields()
                        .payload()
                        .merge_source_eq_value::<Fake, _>("new"),
                ),
                Fake::fields()
                    .payload()
                    .merge_insert_from(Fake::fields().payload()),
            );

        stmt.validate().unwrap();
        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        assert!(
            acc.sql()
                .contains("WHEN NOT MATCHED AND __djogi_src.payload = $1 THEN INSERT")
        );
    }

    #[test]
    fn merge_validation_rejects_not_matched_target_condition_with_target_ref() {
        let source: QuerySet<Fake> = QuerySet::new();
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_not_matched_then_insert(
                Some(
                    Fake::fields()
                        .payload()
                        .is_distinct_from_source(Fake::fields().payload()),
                ),
                Fake::fields()
                    .payload()
                    .merge_insert_from(Fake::fields().payload()),
            );

        let res = stmt.validate();
        assert!(matches!(res, Err(DjogiError::MergeBranchInvalid { .. })));
        if let Err(DjogiError::MergeBranchInvalid { reason, .. }) = res {
            assert!(reason.contains("NOT MATCHED branch condition cannot reference target field"));
        }
    }

    #[test]
    fn merge_boolean_predicates_preserve_tree_grouping() {
        let source: QuerySet<Fake> = QuerySet::new();
        let condition = Fake::fields()
            .id()
            .is_distinct_from_source(Fake::fields().id())
            .and(
                Fake::fields()
                    .payload()
                    .is_distinct_from_source(Fake::fields().payload())
                    .or(Fake::fields()
                        .id()
                        .is_distinct_from_source(Fake::fields().id())),
            );
        let stmt = source
            .merge_into::<Fake, _, _>(|tgt, src| tgt.id().merge_on_eq(src.id()))
            .when_matched_and_delete(Some(condition));

        let acc = build_merge(&stmt.source, &stmt.on, &stmt.branches, None).unwrap();
        let sql = acc.sql();

        assert!(
            sql.contains(
                "WHEN MATCHED AND tgt.id IS DISTINCT FROM __djogi_src.id AND (tgt.payload IS DISTINCT FROM __djogi_src.payload OR tgt.id IS DISTINCT FROM __djogi_src.id) THEN DELETE"
            ),
            "SQL did not preserve nested OR grouping: {sql}"
        );
    }

    mod encrypted {
        //! Matches, copies and writes against columns encrypted at rest.
        use super::super::*;
        use crate::query::ProtectedOperandError;
        use crate::query::protected::OperandUse;
        use crate::query::protected::test_models::{
            ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model,
        };

        fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
        fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);

        fn field<M: Model, V>(column: &'static str) -> FieldRef<M, V> {
            FieldRef::new(column)
        }

        fn refused<S: Model + FromPgRow, T: Model>(
            stmt: MergeStmt<S, T>,
            column: &str,
            usage: OperandUse,
        ) {
            match stmt.validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                    column: c,
                    usage: u,
                    ..
                })) => assert_eq!((c, u), (column, usage)),
                other => panic!("expected `{column}` refused as {usage}, got {other:?}"),
            }
        }

        /// `MERGE INTO vaults USING entries ON vaults.label = entries.note`.
        fn into_vault(source: QuerySet<Entry>) -> MergeStmt<Entry, Vault> {
            source.merge_into::<Vault, _, _>(|_, _| {
                field::<Vault, String>("label").merge_on_eq(field::<Entry, String>("note"))
            })
        }

        /// `MERGE INTO entries USING vaults ON entries.note = vaults.label`.
        fn from_vault() -> MergeStmt<Vault, Entry> {
            QuerySet::<Vault>::new().merge_into::<Entry, _, _>(|_, _| {
                field::<Entry, String>("note").merge_on_eq(field::<Vault, String>("label"))
            })
        }

        const NONE: Option<MergeWhenCondition<Entry, Vault>> = None;
        const NONE_FROM_VAULT: Option<MergeWhenCondition<Vault, Entry>> = None;

        static EVENT_ENTRY_DESCRIPTOR: crate::descriptor::ModelDescriptor =
            crate::descriptor::ModelDescriptor {
                has_outbox: true,
                ..crate::descriptor::model_descriptor(
                    "EventEntry",
                    "event_entries",
                    crate::descriptor::PkType::HeerId,
                    &[],
                )
            };
        fake_storage_model!(
            EventEntry,
            "event_entries",
            ENTRY_COLUMNS,
            descriptor = &EVENT_ENTRY_DESCRIPTOR
        );

        #[test]
        fn events_targets_are_refused_before_any_other_check() {
            const NONE_INTO_EVENTS: Option<MergeWhenCondition<Entry, EventEntry>> = None;
            for source in [QuerySet::<Entry>::new(), QuerySet::<Entry>::new().none()] {
                let stmt = source
                    .merge_into::<EventEntry, _, _>(|_, _| {
                        field::<EventEntry, String>("note")
                            .merge_on_eq(field::<Entry, String>("note"))
                    })
                    .when_matched_and_delete(NONE_INTO_EVENTS);
                match stmt.validate() {
                    Err(DjogiError::EventWriteUnsupported { model, operation }) => {
                        assert_eq!((model, operation), ("EventEntry", "MERGE"));
                    }
                    other => panic!("expected EventWriteUnsupported, got {other:?}"),
                }
            }
        }

        /// A plain `token` column.
        static PLAIN_TOKEN: [crate::storage_identity::StorageColumn; 3] = [
            crate::storage_identity::StorageColumn::new("id", None, false),
            crate::storage_identity::StorageColumn::new("label", None, false),
            crate::storage_identity::StorageColumn::new("token", None, true),
        ];
        // A real table named like the target alias.
        fake_storage_model!(TableTgt, "tgt", PLAIN_TOKEN);
        // A source decoding fewer columns than its table holds.
        fake_storage_model!(TgtLabels, "tgt", PLAIN_TOKEN, projection = ["id", "label"]);

        fn condition<S: Model, T: Model>(node: ExprNode) -> Option<MergeWhenCondition<S, T>> {
            Some(MergeWhenCondition {
                node,
                _marker: PhantomData,
            })
        }

        /// `<M's table>.<column> = 'x'`, the qualified outer reference.
        fn qualified<M: Model>(column: &'static str) -> ExprNode {
            crate::expr::subquery::__macro_support::__make_outer_ref::<M, String>(column)
                .as_qualified_expr()
                .eq(crate::expr::Expr::literal("x".to_string()))
                .node
        }

        #[test]
        fn branch_references_resolve_in_the_relations_the_branch_sees() {
            // `MERGE INTO vaults AS tgt USING (SELECT ... FROM tgt) AS
            // __djogi_src`: in a matched branch `tgt.token` is the target's
            // encrypted column — the source table `tgt` is visible only as
            // `__djogi_src`.
            let into = |source: QuerySet<TableTgt>| {
                source.merge_into::<Vault, _, _>(|_, _| {
                    field::<Vault, String>("label").merge_on_eq(field::<TableTgt, String>("label"))
                })
            };
            refused(
                into(QuerySet::new())
                    .when_matched_and_delete(condition(qualified::<TableTgt>("token"))),
                "token",
                OperandUse::Predicate,
            );
            // A bare outer name both relations declare is ambiguous there.
            let bare =
                crate::expr::subquery::__macro_support::__make_outer_ref::<TableTgt, String>(
                    "label",
                )
                .as_expr()
                .eq(crate::expr::Expr::literal("x".to_string()))
                .node;
            match into(QuerySet::new())
                .when_matched_and_delete(condition(bare))
                .validate()
            {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::AmbiguousColumn {
                    reference: "label",
                    ..
                })) => {}
                other => panic!("expected `label` ambiguous, got {other:?}"),
            }
            // A `NOT MATCHED` branch sees only the source, whose `label` is
            // plain.
            let source_label = ExprNode::Cmp {
                op: CmpOp::Eq,
                lhs: Box::new(ExprNode::OuterRefColumn {
                    table: SRC_ALIAS,
                    column: "label",
                }),
                rhs: Box::new(ExprNode::Literal(
                    crate::query::condition::FilterValue::String("x".into()),
                )),
            };
            assert!(
                into(QuerySet::new())
                    .when_not_matched_then_insert(
                        condition(source_label),
                        vec![field::<Vault, String>("label").merge_insert_from(field::<
                            TableTgt,
                            String,
                        >(
                            "label"
                        )),],
                    )
                    .validate()
                    .is_ok()
            );
        }

        #[test]
        fn the_source_relation_exposes_only_the_columns_its_select_projects() {
            // `__djogi_src` is `(SELECT id, label FROM tgt)`: `token` is a
            // column of the source table, not of the relation the statement
            // copies from. With an encrypted target table in the statement,
            // the name cannot be classified and is refused …
            let stmt = QuerySet::<TgtLabels>::new()
                .merge_into::<Vault, _, _>(|_, _| {
                    field::<Vault, String>("label").merge_on_eq(field::<TgtLabels, String>("label"))
                })
                .when_matched_and_update(
                    None::<MergeWhenCondition<TgtLabels, Vault>>,
                    vec![
                        field::<Vault, String>("label")
                            .merge_copy_from(field::<TgtLabels, String>("token")),
                    ],
                );
            match stmt.validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::UnknownColumn {
                    reference: "token",
                    ..
                })) => {}
                other => panic!("expected `__djogi_src.token` unknown, got {other:?}"),
            }
            // … while a statement over plain tables leaves it to PostgreSQL.
            let plain = QuerySet::<TgtLabels>::new()
                .merge_into::<Entry, _, _>(|_, _| {
                    field::<Entry, String>("note").merge_on_eq(field::<TgtLabels, String>("label"))
                })
                .when_matched_and_update(
                    None::<MergeWhenCondition<TgtLabels, Entry>>,
                    vec![
                        field::<Entry, String>("note")
                            .merge_copy_from(field::<TgtLabels, String>("token")),
                    ],
                );
            assert!(plain.validate().is_ok());
        }

        #[test]
        fn on_keys_cannot_compare_ciphertext() {
            let on_target = QuerySet::<Entry>::new()
                .merge_into::<Vault, _, _>(|_, _| {
                    field::<Vault, String>("token").merge_on_eq(field::<Entry, String>("note"))
                })
                .when_matched_and_delete(NONE);
            refused(on_target, "token", OperandUse::JoinKey);
            let on_source = QuerySet::<Vault>::new()
                .merge_into::<Entry, _, _>(|_, _| {
                    field::<Entry, String>("note").merge_on_eq(field::<Vault, String>("Secret"))
                })
                .when_matched_and_delete(NONE_FROM_VAULT);
            refused(on_source, "secret", OperandUse::JoinKey);
        }

        #[test]
        fn actions_cannot_write_or_copy_encrypted_columns() {
            let token = field::<Vault, String>("token");
            refused(
                into_vault(QuerySet::new())
                    .when_matched_and_update(NONE, vec![token.merge_set("plain".to_string())]),
                "token",
                OperandUse::Assignment,
            );
            refused(
                into_vault(QuerySet::new()).when_not_matched_by_source_then_update(
                    NONE,
                    vec![token.merge_set_expr(field::<Vault, String>("label"))],
                ),
                "token",
                OperandUse::Assignment,
            );
            // An insert branch no row reaches, on a `none()` source, is
            // still refused.
            refused(
                into_vault(QuerySet::new().none()).when_not_matched_then_insert(
                    NONE,
                    vec![token.merge_insert_from(field::<Entry, String>("note"))],
                ),
                "token",
                OperandUse::InsertTarget,
            );
            refused(
                from_vault().when_matched_and_update(
                    NONE_FROM_VAULT,
                    vec![
                        field::<Entry, String>("note")
                            .merge_copy_from(field::<Vault, String>("token")),
                    ],
                ),
                "token",
                OperandUse::CopySource,
            );
            refused(
                from_vault().when_not_matched_then_insert(
                    NONE_FROM_VAULT,
                    vec![
                        field::<Entry, String>("note")
                            .merge_insert_from(field::<Vault, String>("secret")),
                    ],
                ),
                "secret",
                OperandUse::CopySource,
            );
            refused(
                into_vault(QuerySet::new()).when_matched_and_update(
                    NONE,
                    vec![field::<Vault, String>("label").merge_set_expr(token)],
                ),
                "token",
                OperandUse::Expression,
            );
        }

        #[test]
        fn branch_conditions_cannot_compare_ciphertext() {
            let token = field::<Vault, String>("token");
            refused(
                into_vault(QuerySet::new()).when_matched_and_delete(Some(
                    token.is_distinct_from_source(field::<Entry, String>("note")),
                )),
                "token",
                OperandUse::Predicate,
            );
            refused(
                into_vault(QuerySet::new()).when_not_matched_by_source_then_delete(Some(
                    token.merge_target_eq_value::<Entry, _>("plain".to_string()),
                )),
                "token",
                OperandUse::Predicate,
            );
            refused(
                from_vault().when_not_matched_then_insert(
                    Some(
                        field::<Vault, String>("token")
                            .merge_source_eq_value::<Entry, _>("plain".to_string()),
                    ),
                    vec![
                        field::<Entry, String>("note")
                            .merge_insert_from(field::<Vault, String>("label")),
                    ],
                ),
                "token",
                OperandUse::Predicate,
            );
            // The changed-value helper compares each copied pair.
            refused(
                from_vault().when_matched_update_changed(vec![
                    field::<Entry, String>("note").merge_copy_from(field::<Vault, String>("token")),
                ]),
                "token",
                OperandUse::Predicate,
            );
        }

        #[test]
        fn plain_columns_and_null_tests_still_merge() {
            let present = MergeWhenCondition::<Entry, Vault> {
                node: ExprNode::IsNotNull(Box::new(ExprNode::Field { column: "token" })),
                _marker: PhantomData,
            };
            let stmt = into_vault(QuerySet::new())
                .when_matched_and_update(
                    Some(present),
                    vec![field::<Vault, String>("label").merge_set("x".to_string())],
                )
                .when_not_matched_then_insert(
                    NONE,
                    vec![
                        field::<Vault, String>("label")
                            .merge_insert_from(field::<Entry, String>("note")),
                    ],
                );
            assert!(stmt.validate().is_ok());
        }

        #[test]
        fn debug_output_carries_no_values() {
            const CANARY: &str = "merge-canary";
            let label = field::<Vault, String>("label");
            let stmt = into_vault(
                QuerySet::new().filter(|_| field::<Entry, String>("note").eq(CANARY.to_string())),
            )
            .when_matched_and_update(
                Some(label.merge_target_eq_value::<Entry, _>(CANARY.to_string())),
                vec![label.merge_set(CANARY.to_string())],
            )
            .when_not_matched_then_insert(
                Some(
                    field::<Entry, String>("note")
                        .merge_source_eq_value::<Vault, _>(CANARY.to_string()),
                ),
                vec![label.merge_insert_value(CANARY.to_string())],
            );
            for text in [format!("{stmt:?}"), format!("{stmt:#?}")] {
                assert!(
                    !text.contains(CANARY),
                    "`MergeStmt` `Debug` formats a value"
                );
                assert!(text.contains("label"), "{text}");
            }
        }
    }
}
