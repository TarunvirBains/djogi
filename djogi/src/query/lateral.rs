use crate::Result;
use crate::context::DjogiContext;
use crate::error::DjogiError;
use crate::model::Model;
use crate::pg::accumulator::{SqlAccumulator, as_params};
use crate::pg::decode::{FromJoinedPgRow, FromPgRow};
use crate::query::joined::{
    LEFT_ALIAS, LEFT_COLUMN_PREFIX, PairSide, RIGHT_ALIAS, RIGHT_COLUMN_PREFIX,
    push_aliased_columns,
};
use crate::query::lock::LockMode;
use crate::query::queryset::DistinctMode;
use crate::query::queryset::QuerySet;
use crate::query::sql::{build_select, push_tail_in};
use crate::query::terminal::auto_set_tenant;
use std::marker::PhantomData;

/// Mode marker for a `JOIN LATERAL` where the parent row is dropped if there is no child row.
pub struct InnerLateral;

/// Mode marker for a `LEFT JOIN LATERAL` where the parent row is preserved with `None` if there is no child row.
pub struct LeftLateral;

/// A query representing a lateral join between an outer queryset `L` and an inner queryset `R`.
pub struct LateralQuerySet<L: Model, R: Model, M = InnerLateral> {
    pub(crate) outer: QuerySet<L>,
    pub(crate) inner: QuerySet<R>,
    pub(crate) _mode: PhantomData<M>,
}

impl<L: Model + FromPgRow, R: Model + FromPgRow, M> LateralQuerySet<L, R, M> {
    /// The operand scope of the lateral subquery. The statement renders
    /// `FROM (<outer select>) AS l JOIN LATERAL (SELECT ... FROM <R table>
    /// WHERE ...) AS r`, so the subquery is a query level of its own over
    /// `R`'s table, nested in the level of the outer relation `l` — which
    /// exposes only the columns the outer select projects, classified by
    /// `L`'s table — and `r` is not visible inside it. A bare name resolves
    /// in `R`'s table first, then in `l`; a lateral outer reference renders
    /// `l.<column>` and resolves to the nearest relation named `l`.
    /// [`Self::validate`] checks the subquery in this scope, and the
    /// subquery's `WHERE` renders from it.
    fn inner_scope() -> crate::query::protected::OperandScope {
        use crate::query::protected::{FieldNames, OperandScope, Relation};
        OperandScope::new(
            R::__djogi_table_storage(),
            vec![Relation::derived(
                LEFT_ALIAS,
                L::__djogi_table_storage(),
                <L as FromPgRow>::COLUMNS,
                Vec::new(),
            )],
            FieldNames::Bare,
        )
        .with_inner_level(vec![Relation::model::<R>()], FieldNames::Bare)
        .with_lateral_outer::<L>(LEFT_ALIAS)
    }

    /// Validate both querysets, then their compatibility with a lateral
    /// join. Column operands are checked against columns encrypted at rest
    /// first: the outer queryset against `L`, the lateral subquery in
    /// [`Self::inner_scope`]. Every terminal runs this before its
    /// empty-input return and before any tenant statement.
    fn validate(&self) -> Result<()> {
        use crate::query::protected::{check_queryset, check_queryset_in};
        check_queryset(&self.outer)?;
        check_queryset_in(&Self::inner_scope(), &self.inner)?;
        if !self.outer.prefetch_paths.is_empty() || !self.inner.prefetch_paths.is_empty() {
            return Err(DjogiError::Validation(
                "Lateral queries do not support prefetch paths".into(),
            ));
        }
        if !self.outer.select_related_paths.is_empty()
            || !self.inner.select_related_paths.is_empty()
        {
            return Err(DjogiError::Validation(
                "Lateral queries do not support select_related".into(),
            ));
        }
        if self.outer.cache_target.is_some() || self.inner.cache_target.is_some() {
            return Err(DjogiError::Validation(
                "Lateral queries do not support cache_target".into(),
            ));
        }
        if !matches!(self.outer.lock, LockMode::None) || !matches!(self.inner.lock, LockMode::None)
        {
            return Err(DjogiError::Validation(
                "Lateral queries do not support row locks".into(),
            ));
        }
        Ok(())
    }

    fn build_inner_lateral_select(&self, is_left: bool) -> Result<SqlAccumulator> {
        // Inner lateral query
        let inner_for_sql;
        let inner = if self.inner.is_empty {
            // Structural-none inner query: preserve the lateral shape but
            // force the subquery to return no rows so LEFT JOIN LATERAL keeps
            // the outer row and decodes the right side as `None`.
            inner_for_sql = {
                let mut qs = self.inner.clone();
                qs.condition = crate::query::Q::always_false();
                qs
            };
            &inner_for_sql
        } else {
            &self.inner
        };

        let mut inner_acc = SqlAccumulator::new("");
        match &inner.distinct {
            DistinctMode::None => {
                inner_acc.push_sql("SELECT ");
            }
            DistinctMode::Plain => {
                inner_acc.push_sql("SELECT DISTINCT ");
            }
            DistinctMode::On(cols) => {
                inner_acc.push_sql("SELECT DISTINCT ON (");
                inner_acc.push_csv(cols.iter().copied());
                inner_acc.push_sql(") ");
            }
        }
        // We only need R columns, no alias prefixes for the subquery's own projection.
        for (i, col) in <R as FromPgRow>::COLUMNS.iter().enumerate() {
            if i > 0 {
                inner_acc.push_sql(", ");
            }
            inner_acc.push_sql(col);
        }
        if is_left {
            inner_acc.push_sql(", TRUE AS __djogi_lateral_present");
        }
        inner_acc.push_sql(" FROM ");
        inner_acc.push_sql(R::table_name());
        push_tail_in(&mut inner_acc, inner, &Self::inner_scope())?;

        Ok(inner_acc)
    }

    /// Render the lateral statement — the row select, or its count when
    /// `is_count` — after [`Self::validate`], the check every terminal runs,
    /// so no caller (the SQL hooks among them) gets a statement a terminal
    /// would refuse.
    pub(crate) fn build_sql(
        &self,
        is_left: bool,
        is_count: bool,
        final_tuple_limit: Option<i64>,
    ) -> Result<SqlAccumulator> {
        self.validate()?;
        let mut acc = SqlAccumulator::new("");

        if is_count {
            acc.push_sql("SELECT COUNT(*) FROM (");
        }

        acc.push_sql("SELECT ");
        push_aliased_columns::<L>(&mut acc, PairSide::Left, true);
        push_aliased_columns::<R>(&mut acc, PairSide::Right, false);

        if is_left {
            acc.push_sql(", ");
            acc.push_sql(RIGHT_ALIAS);
            acc.push_sql(".__djogi_lateral_present");
        }

        // Outer queryset is treated as the source relation so its WHERE / DISTINCT /
        // ORDER / LIMIT / OFFSET semantics apply before lateral fan-out.
        acc.push_sql(" FROM (");
        let outer_acc = build_select(&self.outer)?;
        acc.extend_with(outer_acc);
        acc.push_sql(") AS ");
        acc.push_sql(LEFT_ALIAS);

        if is_left {
            acc.push_sql(" LEFT JOIN LATERAL (");
        } else {
            acc.push_sql(" JOIN LATERAL (");
        }

        let inner_acc = self.build_inner_lateral_select(is_left)?;
        acc.extend_with(inner_acc);

        acc.push_sql(") AS ");
        acc.push_sql(RIGHT_ALIAS);
        acc.push_sql(" ON TRUE");

        if let Some(limit) = final_tuple_limit {
            acc.push_sql(" LIMIT ");
            acc.push_bind(limit);
        }

        if is_count {
            acc.push_sql(")");
        }

        Ok(acc)
    }
}

impl<L: Model + FromJoinedPgRow + FromPgRow, R: Model + FromJoinedPgRow + FromPgRow>
    LateralQuerySet<L, R, InnerLateral>
{
    /// Build the lateral SELECT SQL this queryset would execute, without
    /// touching a database. **Internal-test plumbing — never call
    /// this from adopter code.**
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn __sql_for_test(&self) -> Result<String> {
        let acc = self.build_sql(false, false, None)?;
        let (sql, _binds) = acc.into_parts();
        Ok(sql)
    }

    /// Build the lateral COUNT SQL this queryset would execute, without
    /// touching a database. **Internal-test plumbing — never call
    /// this from adopter code.**
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn __count_sql_for_test(&self) -> Result<String> {
        let acc = self.build_sql(false, true, None)?;
        let (sql, _binds) = acc.into_parts();
        Ok(sql)
    }

    pub async fn count(self, ctx: &mut DjogiContext) -> Result<i64> {
        self.validate()?;
        if self.outer.is_empty || self.inner.is_empty {
            return Ok(0);
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(false, true, None)?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let row = ctx.query_one(&sql, &params).await?;
        Ok(row.get(0))
    }

    pub async fn fetch_all(self, ctx: &mut DjogiContext) -> Result<Vec<(L, R)>> {
        self.validate()?;
        if self.outer.is_empty || self.inner.is_empty {
            return Ok(Vec::new());
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(false, false, None)?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let rows = ctx.query_all(&sql, &params).await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push((
                L::from_joined_pg_row(&row, LEFT_COLUMN_PREFIX)?,
                R::from_joined_pg_row(&row, RIGHT_COLUMN_PREFIX)?,
            ));
        }
        Ok(out)
    }

    pub async fn first(self, ctx: &mut DjogiContext) -> Result<Option<(L, R)>> {
        self.validate()?;
        if self.outer.is_empty || self.inner.is_empty {
            return Ok(None);
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(false, false, Some(1))?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let row = ctx.query_opt(&sql, &params).await?;
        let Some(row) = row else {
            return Ok(None);
        };

        Ok(Some((
            L::from_joined_pg_row(&row, LEFT_COLUMN_PREFIX)?,
            R::from_joined_pg_row(&row, RIGHT_COLUMN_PREFIX)?,
        )))
    }
}

impl<L: Model + FromJoinedPgRow + FromPgRow, R: Model + FromJoinedPgRow + FromPgRow>
    LateralQuerySet<L, R, LeftLateral>
{
    /// Build the lateral SELECT SQL this queryset would execute, without
    /// touching a database. **Internal-test plumbing — never call
    /// this from adopter code.**
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn __sql_for_test(&self) -> Result<String> {
        let acc = self.build_sql(true, false, None)?;
        let (sql, _binds) = acc.into_parts();
        Ok(sql)
    }

    /// Build the lateral COUNT SQL this queryset would execute, without
    /// touching a database. **Internal-test plumbing — never call
    /// this from adopter code.**
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn __count_sql_for_test(&self) -> Result<String> {
        let acc = self.build_sql(true, true, None)?;
        let (sql, _binds) = acc.into_parts();
        Ok(sql)
    }

    pub async fn count(self, ctx: &mut DjogiContext) -> Result<i64> {
        self.validate()?;
        if self.outer.is_empty {
            return Ok(0);
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(true, true, None)?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let row = ctx.query_one(&sql, &params).await?;
        Ok(row.get(0))
    }

    pub async fn fetch_all(self, ctx: &mut DjogiContext) -> Result<Vec<(L, Option<R>)>> {
        self.validate()?;
        if self.outer.is_empty {
            return Ok(Vec::new());
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(true, false, None)?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let rows = ctx.query_all(&sql, &params).await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let left = L::from_joined_pg_row(&row, LEFT_COLUMN_PREFIX)?;
            let present: Option<bool> = row.get("__djogi_lateral_present");
            let right = if present.unwrap_or(false) {
                Some(R::from_joined_pg_row(&row, RIGHT_COLUMN_PREFIX)?)
            } else {
                None
            };
            out.push((left, right));
        }
        Ok(out)
    }

    pub async fn first(self, ctx: &mut DjogiContext) -> Result<Option<(L, Option<R>)>> {
        self.validate()?;
        if self.outer.is_empty {
            return Ok(None);
        }
        auto_set_tenant::<L>(ctx).await?;
        auto_set_tenant::<R>(ctx).await?;

        let acc = self.build_sql(true, false, Some(1))?;
        let (sql, binds) = acc.into_parts();
        let params = as_params(&binds);
        let row = ctx.query_opt(&sql, &params).await?;
        let Some(row) = row else {
            return Ok(None);
        };

        let left = L::from_joined_pg_row(&row, LEFT_COLUMN_PREFIX)?;
        let present: Option<bool> = row.get("__djogi_lateral_present");
        let right = if present.unwrap_or(false) {
            Some(R::from_joined_pg_row(&row, RIGHT_COLUMN_PREFIX)?)
        } else {
            None
        };

        Ok(Some((left, right)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::ModelDescriptor;
    use crate::pg::decode::{FromJoinedPgRow, FromPgRow};
    use crate::query::field::{DjogiField, djogi_field_macro_support::__make_djogi_field};
    use std::future::Future;

    #[derive(Copy, Clone, Default)]
    struct BrokenFields;

    struct BrokenModel {
        score: i32,
    }

    impl BrokenFields {
        fn score(self) -> DjogiField<BrokenModel, i32> {
            __make_djogi_field::<BrokenModel, i32>("score", |m| &m.score)
        }
    }

    impl crate::model::__sealed::Sealed for BrokenModel {}

    // Hand-written test fixtures mirror `Model`'s explicit
    // `fn -> impl Future + Send` shape, which is also what the macro emits.
    #[allow(clippy::manual_async_fn)]
    impl Model for BrokenModel {
        type Pk = i64;
        type Fields = BrokenFields;

        fn table_name() -> &'static str {
            "broken_lateral_models"
        }

        fn pk_value(&self) -> &Self::Pk {
            unreachable!("not used in lateral tests")
        }

        fn descriptor() -> &'static ModelDescriptor {
            unreachable!("not used in lateral tests")
        }

        fn get(
            _ctx: &mut crate::context::DjogiContext,
            _id: Self::Pk,
        ) -> impl Future<Output = crate::Result<Self>> + Send {
            async { unreachable!("not used in lateral tests") }
        }

        fn create(
            _ctx: &mut crate::context::DjogiContext,
            _v: Self,
        ) -> impl Future<Output = crate::Result<Self>> + Send {
            async { unreachable!("not used in lateral tests") }
        }

        fn save<'ctx>(
            &'ctx mut self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl Future<Output = crate::Result<()>> + Send + 'ctx {
            async { unreachable!("not used in lateral tests") }
        }

        fn delete(
            self,
            _ctx: &mut crate::context::DjogiContext,
        ) -> impl Future<Output = crate::Result<()>> + Send {
            async { unreachable!("not used in lateral tests") }
        }

        fn refresh_from_db<'ctx>(
            &'ctx self,
            _ctx: &'ctx mut crate::context::DjogiContext,
        ) -> impl Future<Output = crate::Result<Self>> + Send + 'ctx {
            async { unreachable!("not used in lateral tests") }
        }
    }

    impl FromPgRow for BrokenModel {
        const COLUMNS: &'static [&'static str] = &["score"];
        const COLUMN_LIST: &'static str = "score";

        fn from_pg_row(_row: &tokio_postgres::Row) -> crate::Result<Self> {
            unreachable!("not used in lateral tests")
        }
    }

    impl FromJoinedPgRow for BrokenModel {
        fn from_joined_pg_row(_row: &tokio_postgres::Row, _prefix: &str) -> crate::Result<Self> {
            unreachable!("not used in lateral tests")
        }
    }

    #[test]
    fn lateral_inner_predicate_lowering_failure_maps_to_predicate() {
        let outer = BrokenModel::objects();
        let inner = BrokenModel::objects().filter(|f| f.score().eq(1));

        let err = outer
            .join_lateral(inner)
            .__sql_for_test()
            .expect_err("unsupported portable predicate must fail SQL emission");

        assert!(
            matches!(err, crate::DjogiError::Predicate(_)),
            "expected predicate error, got {err:?}"
        );
    }

    #[test]
    fn lateral_outer_predicate_lowering_failure_maps_to_predicate() {
        let outer = BrokenModel::objects().filter(|f| f.score().eq(1));
        let inner = BrokenModel::objects();

        let err = outer
            .join_lateral(inner)
            .__sql_for_test()
            .expect_err("unsupported portable predicate must fail SQL emission");

        assert!(
            matches!(err, crate::DjogiError::Predicate(_)),
            "expected predicate error, got {err:?}"
        );
    }

    mod encrypted {
        //! Lateral joins check both querysets against encrypted columns.
        use super::super::*;
        use crate::DjogiError;
        use crate::query::ProtectedOperandError;
        use crate::query::condition::{Condition, FilterValue, Leaf, LookupOp};
        use crate::query::field::FieldRef;
        use crate::query::protected::OperandUse;
        use crate::query::protected::test_models::{
            ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model,
        };

        fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
        fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);

        fn refused<M>(lateral: LateralQuerySet<Vault, Entry, M>, column: &str, usage: OperandUse) {
            match lateral.validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                    column: c,
                    usage: u,
                    ..
                })) => assert_eq!((c, u), (column, usage)),
                other => panic!("expected `{column}` refused as {usage}, got {other:?}"),
            }
        }

        fn lateral(
            outer: QuerySet<Vault>,
            inner: QuerySet<Entry>,
        ) -> LateralQuerySet<Vault, Entry> {
            LateralQuerySet {
                outer,
                inner,
                _mode: PhantomData,
            }
        }

        #[test]
        fn both_querysets_are_checked_in_their_scopes() {
            let outer = QuerySet::<Vault>::new()
                .filter(|_| FieldRef::<Vault, String>::new("token").eq("x".to_string()));
            refused(
                lateral(outer, QuerySet::new()),
                "token",
                OperandUse::Predicate,
            );
            // `secret` is not an `entries` column, so inside the lateral
            // subquery it resolves to the outer relation's encrypted column.
            let inner = QuerySet::<Entry>::new().filter(|_| {
                Condition::Leaf(Leaf::new(
                    "secret",
                    LookupOp::Eq,
                    FilterValue::String("x".into()),
                ))
            });
            refused(
                lateral(QuerySet::new(), inner),
                "secret",
                OperandUse::Predicate,
            );
            let ordered = QuerySet::<Entry>::new()
                .order_by(|_| FieldRef::<Entry, String>::new("token").asc());
            refused(
                lateral(QuerySet::new(), ordered),
                "token",
                OperandUse::Ordering,
            );
            // The inner table's own columns shadow the outer relation's.
            let plain = QuerySet::<Entry>::new()
                .filter(|_| FieldRef::<Entry, String>::new("note").eq("x".to_string()));
            assert!(lateral(QuerySet::new(), plain).validate().is_ok());
        }

        /// The inner queryset comparing `note` with the bare outer reference
        /// `column` of `Vault`.
        fn note_compared_with_outer(column: &'static str) -> QuerySet<Entry> {
            QuerySet::<Entry>::new().filter_expr(move |_| {
                crate::expr::subquery::__macro_support::__make_outer_ref::<Vault, String>(column)
                    .as_expr()
                    .eq(FieldRef::<Entry, String>::new("note").as_expr())
            })
        }

        /// A plain `token` column.
        static PLAIN_TOKEN: [crate::storage_identity::StorageColumn; 2] = [
            crate::storage_identity::StorageColumn::new("id", None, false),
            crate::storage_identity::StorageColumn::new("token", None, true),
        ];
        /// An encrypted `token` column.
        static ENCRYPTED_TOKEN: [crate::storage_identity::StorageColumn; 2] = [
            crate::storage_identity::StorageColumn::new("id", None, false),
            crate::storage_identity::StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        ];
        fake_storage_model!(PlainToken, "plain_tokens", PLAIN_TOKEN);
        // Real tables named like the lateral outer alias.
        fake_storage_model!(EncryptedL, "l", ENCRYPTED_TOKEN);
        fake_storage_model!(PlainL, "l", PLAIN_TOKEN);
        /// A table with an `extra` plain column its proxy does not map.
        static OWNER_COLUMNS: [crate::storage_identity::StorageColumn; 3] = [
            crate::storage_identity::StorageColumn::new("id", None, false),
            crate::storage_identity::StorageColumn::new("label", None, false),
            crate::storage_identity::StorageColumn::new("extra", None, false),
        ];
        fake_storage_model!(
            LabelProxy,
            "owners",
            OWNER_COLUMNS,
            projection = ["id", "label"]
        );
        /// The same table with a column encrypted at rest beside them.
        static SECRET_OWNER_COLUMNS: [crate::storage_identity::StorageColumn; 4] = [
            crate::storage_identity::StorageColumn::new("id", None, false),
            crate::storage_identity::StorageColumn::new("label", None, false),
            crate::storage_identity::StorageColumn::new("extra", None, false),
            crate::storage_identity::StorageColumn::new("secret", Some("aes256_gcm_v1"), true),
        ];
        fake_storage_model!(
            SecretLabelProxy,
            "secret_owners",
            SECRET_OWNER_COLUMNS,
            projection = ["id", "label"]
        );

        /// A lateral join of `L` with `R` whose subquery compares the lateral
        /// outer reference to `O`'s `column` — rendered `l.<column>` — with a
        /// literal.
        fn lateral_of<L: Model + FromPgRow, R: Model + FromPgRow, O: Model>(
            column: &'static str,
        ) -> LateralQuerySet<L, R> {
            let inner = QuerySet::<R>::new().filter_expr(move |_| {
                crate::expr::subquery::__macro_support::__make_outer_ref::<O, String>(column)
                    .as_lateral_outer_expr()
                    .eq(crate::expr::Expr::literal("x".to_string()))
            });
            LateralQuerySet {
                outer: QuerySet::new(),
                inner,
                _mode: PhantomData,
            }
        }

        #[test]
        fn a_nearer_table_named_l_decides_a_lateral_outer_reference() {
            // `FROM (...) AS l JOIN LATERAL (SELECT ... FROM l WHERE l.token
            // = $1)`: the inner `FROM l` is the nearer `l`, so the rendered
            // `l.token` is the inner table's encrypted column, although the
            // reference was built for the plain outer model.
            match lateral_of::<PlainToken, EncryptedL, PlainToken>("token").validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                    table: "l",
                    column: "token",
                    ..
                })) => {}
                other => panic!("expected the inner `l.token` refused, got {other:?}"),
            }
            // The inverse: an outer model's encrypted column is refused as a
            // property of the reference, whatever the inner table holds.
            match lateral_of::<Vault, PlainL, Vault>("token").validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                    table: "vaults",
                    column: "token",
                    ..
                })) => {}
                other => panic!("expected the outer `token` refused, got {other:?}"),
            }
            // A qualified name never falls back to an outer relation: the
            // inner `l` has no `label`, so `l.label` cannot be resolved, even
            // though the outer relation `l` projects one.
            match lateral_of::<Vault, PlainL, Vault>("label").validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::UnknownColumn {
                    reference: "label",
                    ..
                })) => {}
                other => panic!("expected `l.label` unresolved in the inner `l`, got {other:?}"),
            }
            // Without a nearer `l`, the same reference reaches the outer
            // relation's plain column.
            assert!(
                lateral_of::<Vault, Entry, Vault>("label")
                    .validate()
                    .is_ok(),
                "{:?}",
                lateral_of::<Vault, Entry, Vault>("label").validate()
            );
        }

        #[test]
        fn a_subquery_inside_the_lateral_body_shadows_the_outer_alias_too() {
            use crate::expr::subquery::Exists;
            // `... JOIN LATERAL (SELECT ... FROM entries WHERE EXISTS (SELECT
            // 1 FROM l WHERE l.token = $1))`: the subquery's `FROM l` is the
            // nearest `l`.
            let nested = QuerySet::<EncryptedL>::new().filter_expr(|_| {
                crate::expr::subquery::__macro_support::__make_outer_ref::<PlainToken, String>(
                    "token",
                )
                .as_lateral_outer_expr()
                .eq(crate::expr::Expr::literal("x".to_string()))
            });
            let inner = QuerySet::<Entry>::new()
                .filter(move |_| Condition::Expr(Exists::new(nested).as_expr()));
            let lateral: LateralQuerySet<PlainToken, Entry> = LateralQuerySet {
                outer: QuerySet::new(),
                inner,
                _mode: PhantomData,
            };
            match lateral.validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                    table: "l",
                    column: "token",
                    ..
                })) => {}
                other => panic!("expected the nested `l.token` refused, got {other:?}"),
            }
        }

        #[test]
        fn the_outer_relation_exposes_only_the_columns_its_select_projects() {
            // `l` is `(SELECT id, label FROM secret_owners)`: `extra` is a
            // column of the outer model's table, but not of the relation the
            // lateral subquery sees, so it cannot be classified there — and
            // that table holds an encrypted column.
            match lateral_of::<SecretLabelProxy, Entry, SecretLabelProxy>("extra").validate() {
                Err(DjogiError::ProtectedOperand(ProtectedOperandError::UnknownColumn {
                    reference: "extra",
                    ..
                })) => {}
                other => panic!("expected `l.extra` unknown, got {other:?}"),
            }
            assert!(
                lateral_of::<SecretLabelProxy, Entry, SecretLabelProxy>("label")
                    .validate()
                    .is_ok()
            );
            // Over a table without one, PostgreSQL resolves or refuses
            // `l.extra` itself.
            assert!(
                lateral_of::<LabelProxy, Entry, LabelProxy>("extra")
                    .validate()
                    .is_ok()
            );
        }

        #[test]
        fn a_condition_expression_keeps_the_lateral_outer_relation() {
            // The same correlation as `lateral_of`, carried as a condition.
            let inner = QuerySet::<Entry>::new().filter(|_| {
                Condition::Expr(
                    crate::expr::subquery::__macro_support::__make_outer_ref::<Vault, String>(
                        "label",
                    )
                    .as_lateral_outer_expr()
                    .eq(FieldRef::<Entry, String>::new("note").as_expr()),
                )
            });
            let lateral = lateral(QuerySet::new(), inner);
            assert!(lateral.validate().is_ok());
            let (sql, _) = lateral
                .build_sql(false, false, None)
                .expect("renders against the lateral outer relation")
                .into_parts();
            assert!(sql.contains("FROM entries WHERE l.label = note"), "{sql}");
        }

        #[test]
        fn the_rendered_filter_is_rechecked_in_the_lateral_scope() {
            // `label` is not an `entries` column, so the bare outer name
            // resolves to the outer relation's plain column, where the
            // terminal accepted it — and so does the statement it renders.
            let accepted = lateral(QuerySet::new(), note_compared_with_outer("label"));
            assert!(accepted.validate().is_ok());
            let (sql, _) = accepted
                .build_sql(false, false, None)
                .expect("rendered in the scope the terminal validated it in")
                .into_parts();
            assert!(sql.contains("FROM entries WHERE label = note"), "{sql}");
            // Built without the terminal's validation, the statement still
            // refuses an encrypted outer column as it renders the filter.
            for is_left in [false, true] {
                match lateral(QuerySet::new(), note_compared_with_outer("secret"))
                    .build_sql(is_left, false, None)
                {
                    Err(DjogiError::ProtectedOperand(ProtectedOperandError::EncryptedColumn {
                        column: "secret",
                        usage: OperandUse::Predicate,
                        ..
                    })) => {}
                    Err(other) => panic!("expected `secret` refused as it renders, got {other:?}"),
                    Ok(acc) => panic!("expected `secret` refused, rendered {}", acc.sql()),
                }
            }
        }

        /// Every rendering of a lateral join — the select and count hooks of
        /// both join kinds — checks both querysets first, as the terminals
        /// do: the subquery's ordering and `DISTINCT ON` keys as well as its
        /// filter, and the outer queryset's ordering.
        #[test]
        fn rendering_a_lateral_join_checks_both_querysets() {
            // `token` is not an `entries` column: inside the subquery it is
            // the outer relation's encrypted column.
            let sorted = || {
                QuerySet::<Entry>::new().order_by(|_| FieldRef::<Entry, String>::new("token").asc())
            };
            let keyed = || {
                let mut qs = QuerySet::<Entry>::new();
                qs.distinct = DistinctMode::On(vec!["token"]);
                qs
            };
            let outer_sorted = || {
                QuerySet::<Vault>::new().order_by(|_| FieldRef::<Vault, String>::new("token").asc())
            };
            let refused = |result: Result<String>| {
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
            for (shape, outer, inner) in [
                ("subquery ordering", QuerySet::new(), sorted()),
                ("subquery DISTINCT ON key", QuerySet::new(), keyed()),
                ("outer ordering", outer_sorted(), QuerySet::new()),
            ] {
                let left = LateralQuerySet::<Vault, Entry, LeftLateral> {
                    outer: outer.clone(),
                    inner: inner.clone(),
                    _mode: PhantomData,
                };
                let inner_join = lateral(outer, inner);
                for (path, result) in [
                    ("select", inner_join.__sql_for_test()),
                    ("count", inner_join.__count_sql_for_test()),
                    ("left select", left.__sql_for_test()),
                    ("left count", left.__count_sql_for_test()),
                ] {
                    if !refused(result) {
                        failures.push(format!("{shape}: {path}"));
                    }
                }
            }
            assert!(failures.is_empty(), "{failures:#?}");
            let plain = lateral(
                QuerySet::new(),
                QuerySet::<Entry>::new().order_by(|_| FieldRef::<Entry, String>::new("note").asc()),
            );
            let sql = plain.__sql_for_test().expect("a plain ordering renders");
            assert!(sql.contains(" ORDER BY note ASC"), "{sql}");
        }
    }
}
