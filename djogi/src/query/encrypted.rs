//! Restricted handles for columns encrypted at rest.
//!
//! # What
//!
//! A field declared `#[field(protected(codec = "..."))]` stores randomized
//! ciphertext: every write encrypts under a fresh nonce, so two rows holding
//! the same plaintext never hold equal bytes, and the database never sees
//! the plaintext. A query therefore cannot compare, order, group, copy or
//! assign such a column's value — the operation would run against
//! ciphertext, and any literal bound against the column would send the
//! plaintext to the database. `#[model]` gives every encrypted field a
//! restricted handle instead of the ordinary
//! [`DjogiField`](crate::query::DjogiField) /
//! [`FieldRef`](crate::query::FieldRef) /
//! [`OuterRef`](crate::expr::OuterRef):
//!
//! - [`EncryptedField`] from the generated `{Model}Fields` and
//!   `{Model}SqlFields` accessors;
//! - [`EncryptedOuterRef`] from the generated `{Model}OuterRef` accessors;
//! - a `{Model}Filter` setter taking a [`NullLookup`] for a nullable
//!   encrypted field (a non-nullable one has no setter).
//!
//! The only operations a restricted handle offers are SQL null tests on a
//! nullable field: `IS NULL` compares no value, and the codec stores `None`
//! as SQL `NULL`. Everything else — `eq`, `set`, `set_field`, `as_expr`,
//! `asc`, aggregates, grouping, `DISTINCT ON`, correlated outer-reference
//! operands — is absent, so misuse is a compile error naming the
//! restricted type. Query values built some other way (erased filter
//! clauses, hidden constructors, conditions built from another model's
//! fields) are refused when the query runs; see
//! [`crate::query::protected`].
//!
//! # How
//!
//! Read and write an encrypted field through the model: `create`, `save`
//! and the generated bulk writes encode through the codec, and every model
//! read decodes. Filter on presence with the null tests:
//!
//! ```ignore
//! let with_token = Vault::objects()
//!     .filter(|f| f.token().is_not_null())
//!     .fetch_all(&mut ctx)
//!     .await?;
//! ```
//!
//! # Where
//!
//! Adopters receive these types from generated accessors and never
//! construct them; the constructors live in the hidden [`__macro_support`]
//! module.

use crate::model::Model;
use crate::query::condition::{Condition, FilterValue, Leaf, LookupOp};
use crate::tracked::Tracked;
use std::marker::PhantomData;

/// Restricted handle for a column encrypted at rest.
///
/// Returned by the generated `{Model}Fields` / `{Model}SqlFields` accessor
/// of a `#[field(protected(codec = "..."))]` field in place of the ordinary
/// field handle. It offers only [`is_null`](Self::is_null) and
/// [`is_not_null`](Self::is_not_null), and only when the field is nullable
/// (`V` implements [`EncryptedNullable`]); see the [module
/// documentation](self) for why value operations are unavailable.
pub struct EncryptedField<M: Model, V> {
    column: &'static str,
    _m: PhantomData<fn() -> M>,
    _v: PhantomData<fn() -> V>,
}

impl<M: Model, V> Copy for EncryptedField<M, V> {}
impl<M: Model, V> Clone for EncryptedField<M, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: Model, V> std::fmt::Debug for EncryptedField<M, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EncryptedField({})", self.column)
    }
}

mod nullable_seal {
    pub trait Sealed {}
    impl<T> Sealed for Option<T> {}
    impl<T> Sealed for crate::tracked::Tracked<Option<T>> {}
}

/// Field types whose encrypted column is nullable: `Option<T>` (which also
/// covers `Option<Tracked<T>>`) and `Tracked<Option<T>>`.
///
/// Sealed — the set of nullable wrapper shapes is fixed by `#[model]`.
pub trait EncryptedNullable: nullable_seal::Sealed {}
impl<T> EncryptedNullable for Option<T> {}
impl<T> EncryptedNullable for Tracked<Option<T>> {}

impl<M: Model, V: EncryptedNullable> EncryptedField<M, V> {
    /// `column IS NULL` — matches rows whose encrypted value is absent.
    #[must_use = "conditions are lazy — dropping one silently omits the filter"]
    pub fn is_null(self) -> Condition {
        Condition::Leaf(Leaf::new(self.column, LookupOp::IsNull, FilterValue::Null))
    }

    /// `column IS NOT NULL` — matches rows that hold an encrypted value.
    #[must_use = "conditions are lazy — dropping one silently omits the filter"]
    pub fn is_not_null(self) -> Condition {
        Condition::Leaf(Leaf::new(
            self.column,
            LookupOp::IsNotNull,
            FilterValue::Null,
        ))
    }
}

mod value_operand_seal {
    pub trait Sealed {}
}

/// Never implemented: names the restriction when code calls a value
/// operation on an [`EncryptedField`].
///
/// Method names the restricted handle deliberately lacks would otherwise
/// resolve to an unrelated `Iterator` method in the compiler's diagnostic
/// (`eq`, `count`, ...), reporting that the handle "is not an iterator".
/// The handle declares those names with a `Self: EncryptedValueOperand`
/// bound no type satisfies, so the call fails with this trait's message
/// instead.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is a column encrypted at rest; its stored ciphertext cannot be \
               compared, ordered or aggregated",
    label = "an encrypted column offers only `is_null` / `is_not_null`",
    note = "read and write the value through the model; filter on presence with \
            `is_null()` / `is_not_null()` on a nullable field"
)]
pub trait EncryptedValueOperand: value_operand_seal::Sealed {
    /// Uninhabited witness — the trait has no implementations.
    #[doc(hidden)]
    fn __uninhabited(self) -> std::convert::Infallible;
}

/// Value operations whose names collide with `Iterator` methods, refused at
/// compile time with the [`EncryptedValueOperand`] diagnostic. None can be
/// called: the bound is unsatisfiable. Each returns the type the ordinary
/// field handle's method returns, so the refusal is the only error a call
/// site reports.
impl<M: Model, V> EncryptedField<M, V> {
    /// Refused: an encrypted column cannot be compared with a value.
    #[doc(hidden)]
    pub fn eq<P>(self, value: P) -> Condition
    where
        Self: EncryptedValueOperand,
    {
        let _ = value;
        match self.__uninhabited() {}
    }

    /// Refused: an encrypted column cannot be ordered.
    #[doc(hidden)]
    pub fn gt<P>(self, value: P) -> Condition
    where
        Self: EncryptedValueOperand,
    {
        let _ = value;
        match self.__uninhabited() {}
    }

    /// Refused: an encrypted column cannot be ordered.
    #[doc(hidden)]
    pub fn lt<P>(self, value: P) -> Condition
    where
        Self: EncryptedValueOperand,
    {
        let _ = value;
        match self.__uninhabited() {}
    }

    /// Refused: an encrypted column cannot be aggregated.
    #[doc(hidden)]
    pub fn count(self) -> crate::expr::AggregateExpr<i64>
    where
        Self: EncryptedValueOperand,
    {
        match self.__uninhabited() {}
    }

    /// Refused: an encrypted column cannot be aggregated.
    #[doc(hidden)]
    pub fn max(self) -> crate::expr::AggregateExpr<V>
    where
        Self: EncryptedValueOperand,
    {
        match self.__uninhabited() {}
    }

    /// Refused: an encrypted column cannot be aggregated.
    #[doc(hidden)]
    pub fn min(self) -> crate::expr::AggregateExpr<V>
    where
        Self: EncryptedValueOperand,
    {
        match self.__uninhabited() {}
    }
}

/// Restricted outer-scope handle for a column encrypted at rest.
///
/// Returned by the generated `{Model}OuterRef` accessor of an encrypted
/// field in place of [`OuterRef`](crate::expr::OuterRef). It has no
/// operations: a correlated subquery would use the outer column as a value
/// operand, which ciphertext cannot serve as. The type exists so that
/// reaching for the column reports a missing method on a type that names
/// the restriction.
pub struct EncryptedOuterRef<M: Model, V> {
    column: &'static str,
    _m: PhantomData<fn() -> M>,
    _v: PhantomData<fn() -> V>,
}

impl<M: Model, V> Copy for EncryptedOuterRef<M, V> {}
impl<M: Model, V> Clone for EncryptedOuterRef<M, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: Model, V> std::fmt::Debug for EncryptedOuterRef<M, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EncryptedOuterRef({})", self.column)
    }
}

/// Null test accepted by the generated `{Model}Filter` setter of a nullable
/// encrypted field — the closure-free counterpart of
/// [`EncryptedField::is_null`] / [`EncryptedField::is_not_null`].
///
/// ```ignore
/// let rows = Vault::objects()
///     .filter_struct(VaultFilter::new().token(NullLookup::IsNotNull))
///     .fetch_all(&mut ctx)
///     .await?;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullLookup {
    /// `column IS NULL`.
    IsNull,
    /// `column IS NOT NULL`.
    IsNotNull,
}

/// Macro-only constructors. **Not** part of the stable public API: the
/// generated accessors are the only supported callers.
#[doc(hidden)]
pub mod __macro_support {
    use super::{EncryptedField, EncryptedOuterRef, NullLookup};
    use crate::model::Model;
    use crate::query::condition::{FilterValue, LookupOp};
    use crate::query::field::__macro_support::resolve_column_path;
    use crate::query::filter::FilterClause;
    use std::marker::PhantomData;

    /// Construct an [`EncryptedField<M, V>`] for `column`, prefixed with
    /// `prefix` on a traversal path — the same path resolution the ordinary
    /// field handle uses.
    ///
    /// # Panics
    ///
    /// Panics when `column` or `prefix` is not a plain identifier.
    #[doc(hidden)]
    pub fn __make_encrypted_field<M: Model, V>(
        prefix: Option<&'static str>,
        column: &'static str,
    ) -> EncryptedField<M, V> {
        EncryptedField {
            column: resolve_column_path(prefix, column),
            _m: PhantomData,
            _v: PhantomData,
        }
    }

    /// Construct an [`EncryptedOuterRef<M, V>`] for `column`.
    ///
    /// # Panics
    ///
    /// Panics when `column` is not a plain identifier.
    #[doc(hidden)]
    pub fn __make_encrypted_outer_ref<M: Model, V>(
        column: &'static str,
    ) -> EncryptedOuterRef<M, V> {
        EncryptedOuterRef {
            column: resolve_column_path(None, column),
            _m: PhantomData,
            _v: PhantomData,
        }
    }

    /// The erased `{Model}Filter` clause for a null test on `column`.
    ///
    /// # Panics
    ///
    /// Panics when `column` is not a plain identifier.
    #[doc(hidden)]
    pub fn __encrypted_null_clause(column: &'static str, lookup: NullLookup) -> FilterClause {
        let op = match lookup {
            NullLookup::IsNull => LookupOp::IsNull,
            NullLookup::IsNotNull => LookupOp::IsNotNull,
        };
        FilterClause {
            column: resolve_column_path(None, column),
            op,
            value: FilterValue::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::__macro_support::*;
    use super::*;
    use crate::query::filter::FilterClause;

    struct Vault;
    impl crate::model::__sealed::Sealed for Vault {}
    #[allow(clippy::manual_async_fn)]
    impl Model for Vault {
        type Pk = i64;
        type Fields = ();
        fn table_name() -> &'static str {
            "vaults"
        }
        fn pk_value(&self) -> &i64 {
            unreachable!()
        }
        fn descriptor() -> &'static crate::descriptor::ModelDescriptor {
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

    fn leaf(condition: Condition) -> (&'static str, LookupOp) {
        match condition {
            Condition::Leaf(leaf) => (leaf.column(), leaf.op()),
            other => panic!("expected a leaf, got {other:?}"),
        }
    }

    #[test]
    fn null_tests_build_null_leaves() {
        let token: EncryptedField<Vault, Option<String>> = __make_encrypted_field(None, "token");
        assert_eq!(leaf(token.is_null()), ("token", LookupOp::IsNull));
        assert_eq!(leaf(token.is_not_null()), ("token", LookupOp::IsNotNull));
        let tracked: EncryptedField<Vault, Tracked<Option<String>>> =
            __make_encrypted_field(None, "recovery");
        assert_eq!(leaf(tracked.is_null()), ("recovery", LookupOp::IsNull));
    }

    #[test]
    fn traversal_paths_resolve_like_field_refs() {
        let token: EncryptedField<Vault, Option<String>> =
            __make_encrypted_field(Some("vault"), "token");
        assert_eq!(leaf(token.is_null()).0, "vault.token");
        assert_eq!(format!("{token:?}"), "EncryptedField(vault.token)");
    }

    #[test]
    fn constructors_reject_non_identifiers() {
        assert!(
            std::panic::catch_unwind(|| __make_encrypted_field::<Vault, String>(None, "a b"))
                .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| __make_encrypted_outer_ref::<Vault, String>("select"))
                .is_err()
        );
    }

    #[test]
    fn null_clauses_carry_no_value() {
        let clause: FilterClause = __encrypted_null_clause("token", NullLookup::IsNotNull);
        let parts = clause.into_parts();
        assert_eq!(parts.column, "token");
        assert_eq!(parts.op, LookupOp::IsNotNull);
        assert!(matches!(parts.value, FilterValue::Null));
    }
}
