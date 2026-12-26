//! Validation of column operands against columns encrypted at rest.
//!
//! # What
//!
//! An encrypted column stores randomized ciphertext, so a query can use it
//! only as the operand of `IS NULL` / `IS NOT NULL`: any comparison,
//! ordering, grouping, aggregate, join key or assignment would run against
//! ciphertext, and a literal bound against the column would send its
//! plaintext to the database. The generated restricted handles
//! ([`crate::query::encrypted`]) make such operations compile errors for
//! code that uses them. This module is the second layer, for query values
//! built any other way: erased `{Model}Filter` clauses and
//! [`FilterClause`](crate::query::FilterClause)s, hidden handle
//! constructors, conditions, expressions or orderings built from another
//! model's fields, and string column lists.
//!
//! Every query terminal validates its operation — filter,
//! ordering, `DISTINCT ON` keys, assignments, grouping keys, aggregates,
//! join keys, subqueries, and the columns it copies, exports, or compares
//! in a deduplicating set operation — before it builds SQL, sets the
//! tenant, or returns early for an empty input or a
//! [`QuerySet::none`](crate::query::QuerySet::none) queryset. Every
//! builder runs the same operand check before it renders the statement's
//! operands — a subquery's predicate and projected column are checked with
//! the expression that carries it — whichever path reached it: a terminal,
//! a statement that splices the builder's SQL in, or a `testing` SQL hook,
//! none of which gets SQL with an operand this check refuses. A terminal's
//! structural and eligibility checks (an explicit ordering on a bulk update,
//! state a `VALUES` join's left queryset cannot carry, an unusable
//! `select_related` alias) are separate and run in the terminals. A
//! rejected operation fails with
//! [`DjogiError::ProtectedOperand`](crate::DjogiError::ProtectedOperand) and
//! sends nothing to the database. A `qualify` condition's alias, which the
//! outer `WHERE` names bare, is likewise checked against the columns of the
//! rows it filters by the terminal — before its empty-input return — and
//! again by the builder before it renders any of the statement, refusing a
//! collision with [`DjogiError::Validation`](crate::DjogiError::Validation).
//!
//! A plain `distinct()` is not covered by operand validation: `SELECT
//! DISTINCT` compares every column the query projects, encrypted ones
//! included (`distinct().count()` compares every column of the table).
//! Every compared row carries its model's primary key, so the comparison
//! never merges two rows.
//!
//! # Resolving a reference
//!
//! A column reference is resolved in the namespace of the SQL it is
//! rendered into ([`OperandScope`]), the way PostgreSQL resolves it: a stack
//! of query levels — the statement's own, and one per subquery nested in it
//! — each holding the relations its `FROM` clause makes visible, under the
//! names that clause makes visible. A statement builds this scope once,
//! next to its SQL; its terminal validates in it and its builder renders
//! the clause from it, so validation and SQL qualify a name the same way.
//! Generated SQL names columns, tables and aliases unquoted, and PostgreSQL
//! folds an unquoted identifier's ASCII letters to lowercase, so every name
//! compares ASCII case-insensitively: `TOKEN` refers to the column `token`.
//!
//! - Every reference must be a column name as PostgreSQL reads one: up to
//!   four parts joined by `.`, with whitespace allowed around each part —
//!   `[[catalog.]schema.]relation.column` — each an unquoted identifier as
//!   PostgreSQL reads one (an ASCII letter, an underscore or a non-ASCII
//!   character, followed by those, ASCII digits or dollar signs, at most 63
//!   bytes) or a non-empty double-quoted one,
//!   `"..."` or Unicode-escaped `U&"..."`, of at most 63 bytes once a
//!   doubled `""` is read as the one `"` it stands for and a `U&` part's
//!   escapes are decoded as PostgreSQL decodes them with its default escape
//!   character: `\XXXX` and `\+XXXXXX` code points, a surrogate pair
//!   written as two escapes, `\\` for a backslash. An unquoted part folds
//!   to lowercase; a quoted part compares exactly, so `"token"` and
//!   `U&"t\006Fken"` name `token` while `"TOKEN"` names no column generated
//!   SQL creates. A schema-qualified relation is a table the statement
//!   reads under its own name, never an alias (even one that spells the
//!   table's name) or a CTE; the schema and catalog parts themselves are
//!   verified by PostgreSQL, since the builder does not know which schema
//!   or database a table is in, and PostgreSQL refuses a reference whose
//!   schema or catalog does not hold the relation. Anything else (an
//!   expression, a cast, a comment, a `UESCAPE` clause, an escape PostgreSQL
//!   refuses, a zero byte in any part, a longer name PostgreSQL would
//!   truncate) is SQL text, not a
//!   column name, and fails closed with
//!   [`ProtectedOperandError::InvalidReference`]: PostgreSQL could resolve
//!   it to a column the comparison below never saw. Arbitrary SQL belongs
//!   on the raw SQL surface.
//! - A relation is visible under the name the statement gives it: an alias
//!   hides the table it aliases, so a table that happens to be named like
//!   another relation's alias (`l`, `r`, `t`, `cte`, `rel_<column>`) never
//!   stands in for it, and a CTE name shadows a table of the same name in
//!   the subqueries it is visible to.
//! - A column name of the query's own model renders as its clause renders
//!   it — qualified by a relation's name in a pair side, a query rendered
//!   with `select_related` or `group_by_region` joins, a VALUES join, a
//!   recursive arm or a `MERGE` branch, bare elsewhere — and resolves as
//!   rendered.
//! - A qualified name (`table.column`, or `alias.column`) resolves in the
//!   nearest level that has a relation of that name, and the column must be
//!   one that relation exposes; an outer relation of the same name is never
//!   consulted. A qualifier naming nothing in scope fails closed with
//!   [`ProtectedOperandError::UnresolvedColumn`] (see below for statements
//!   that can see no encrypted column).
//! - A bare name resolves in the nearest level where some relation exposes
//!   it. When more than one relation of that level does, PostgreSQL refuses
//!   it as ambiguous, and so does this validation
//!   ([`ProtectedOperandError::AmbiguousColumn`]), whatever an outer level
//!   declares. A name no relation in scope exposes fails closed with
//!   [`ProtectedOperandError::UnknownColumn`]: every operand the typed
//!   surface builds names a declared column, and a synthetic column a table
//!   physically holds — the tsvector `#[model(fts = ...)]` generates — is
//!   listed among the table's columns.
//! - A physical table exposes every column its storage records and the
//!   system columns PostgreSQL gives every table (`tableoid`, `ctid`,
//!   `xmin`, `xmax`, `cmin`, `cmax`), which are plain; a derived
//!   relation — a lateral join's outer relation, a CTE, a `MERGE` source, a
//!   recursive walk's rows, a set operation's result — exposes only the
//!   columns it projects, classified where it takes them from, plus the
//!   plain columns it adds (a `CYCLE` mark, a walk's depth); every column of
//!   an inline `VALUES` list holds a bound value and is plain.
//! - A bare name in a statement's own `ORDER BY` — and in its `DISTINCT ON`
//!   list, which PostgreSQL reads by the same rules — reaches the values the
//!   statement's select list computes before any input column, as
//!   PostgreSQL resolves it: an annotation's alias, a visage's derived
//!   projection, a grouped statement's computed key (`geohash`, `rk0`) or
//!   aggregate slot. Such a value is plain — its operands are checked where
//!   it renders, and a derived projection's SQL is the adopter's own, outside
//!   this validation like any raw SQL. A qualified name, and every name in a
//!   filter, `HAVING`, a grouping set, or the ordering inside a window or an
//!   aggregate, resolves among the input relations only.
//! - An outer reference carries the model it was built for, and is checked
//!   against that model's table as a policy on the typed handle — when that
//!   table holds an encrypted column, it must name a column the table
//!   declares — and, separately, where PostgreSQL resolves the name the
//!   statement renders.
//!
//! A table's classification comes from its `#[model]` storage record —
//! for a proxy, its storage owner's full column set — so a column the
//! queried model does not itself map is still known to be encrypted.
//!
//! # Statements that can see no encrypted column
//!
//! The refusals of a name that cannot be classified — `UnknownColumn`,
//! `UnresolvedColumn`, `AmbiguousColumn` — exist to keep an encrypted
//! column out of an operation, and a name can reach a column only through
//! a relation the statement makes visible where the name renders. So they
//! apply only while the statement can see a column encrypted at rest: when
//! no relation of any query level — table, alias, joined child, derived
//! relation, CTE declaration, `VALUES` list, lateral outer relation, the
//! queried model's own table — is drawn from a table that holds one, and
//! none is a relation whose columns cannot be classified, an unclassified
//! name cannot be an encrypted column. It renders unchanged and PostgreSQL
//! resolves or refuses it: an output column's alias in `ORDER BY`, a
//! misspelt name (`42703`), an ambiguous one (`42702`). A relation drawn from a table that holds an encrypted column
//! counts under any alias or projection, and a proxy's table with its
//! owner's columns. `InvalidReference` applies on every statement: text
//! that is not a column name can hold a subquery or a function call that
//! reads a table the statement never names.
//!
//! Raw SQL fragments (`#[computed]` / `#[derived]` SQL and the lowered
//! proxy `default_filter`, whose references `#[model]` checks at compile
//! time) are outside this validation, like any raw SQL.

use crate::expr::node::{AggOp, ExprNode, SubqueryNode};
use crate::expr::window::{WindowSpec, WindowTerm};
use crate::model::Model;
use crate::query::condition::{Condition, LookupOp};
use crate::query::order::OrderExpr;
use crate::query::q::{ArrayPredicate, Q};
use crate::query::queryset::{DistinctMode, QuerySet};
use crate::storage_identity::{StorageColumn, TableStorage};
use std::borrow::Cow;

/// How a query used the column a [`ProtectedOperandError`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperandUse {
    /// A filter predicate operand.
    Predicate,
    /// An expression operand (arithmetic, a function argument, a
    /// comparison side, the value of an assignment).
    Expression,
    /// The target column of an update assignment.
    Assignment,
    /// An `ORDER BY` key, or the key a recursive walk's `SEARCH ... FIRST
    /// BY` clause orders its rows by.
    Ordering,
    /// A `GROUP BY` key or grouping-set member.
    Grouping,
    /// A `DISTINCT ON` key.
    DistinctKey,
    /// An aggregate argument or aggregate ordering key.
    Aggregate,
    /// A window `PARTITION BY` / `ORDER BY` term.
    Window,
    /// A join key.
    JoinKey,
    /// The column a scalar or membership subquery projects.
    Projection,
    /// An `ON CONFLICT` target column.
    ConflictTarget,
    /// A column an `INSERT` (an `INSERT ... SELECT`, a `MERGE` insert
    /// action or a materialized closure) writes. A value written there by
    /// SQL bypasses the field codec.
    InsertTarget,
    /// A column whose stored value a statement copies into another column
    /// (an `INSERT ... SELECT` projection, a `MERGE` source value).
    CopySource,
    /// A projected column of a set operation: compared to deduplicate rows
    /// (`UNION`, `INTERSECT`, `EXCEPT`), or carried into the row type of
    /// a cross-model set operation.
    SetOperation,
    /// A column of a whole-row export (a Mapbox Vector Tile or Geobuf
    /// encoding of every projected column).
    RowExport,
    /// A column a recursive CTE's `CYCLE` clause tracks: compared with the
    /// rows already on a row's path to detect a revisited row.
    CycleKey,
}

impl std::fmt::Display for OperandUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OperandUse::Predicate => "a predicate operand",
            OperandUse::Expression => "an expression operand",
            OperandUse::Assignment => "an update assignment target",
            OperandUse::Ordering => "an ordering key",
            OperandUse::Grouping => "a grouping key",
            OperandUse::DistinctKey => "a DISTINCT ON key",
            OperandUse::Aggregate => "an aggregate argument",
            OperandUse::Window => "a window partition or ordering term",
            OperandUse::JoinKey => "a join key",
            OperandUse::Projection => "a subquery projection",
            OperandUse::ConflictTarget => "an ON CONFLICT target",
            OperandUse::InsertTarget => "an INSERT target column",
            OperandUse::CopySource => "a value copied into another column",
            OperandUse::SetOperation => "a set-operation column",
            OperandUse::RowExport => "a column of a whole-row export",
            OperandUse::CycleKey => "a CYCLE tracking column",
        })
    }
}

/// A query used a column encrypted at rest as a value operand, or named a
/// column whose classification cannot be established.
///
/// Raised before any SQL is built; it names the model, table and column
/// and how the query used it, never a bound value. Surfaced as
/// [`DjogiError::ProtectedOperand`](crate::DjogiError::ProtectedOperand).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProtectedOperandError {
    /// The column is encrypted at rest; only `IS NULL` / `IS NOT NULL` may
    /// use it.
    #[error(
        "column `{column}` of `{model}` (table `{table}`) is encrypted at rest and cannot be \
         used as {usage}: its stored ciphertext cannot be compared, ordered, grouped, \
         copied or assigned"
    )]
    #[non_exhaustive]
    EncryptedColumn {
        /// Rust type name of the model whose table holds the column.
        model: &'static str,
        /// The table holding the column.
        table: &'static str,
        /// The encrypted column.
        column: &'static str,
        /// How the query used it.
        usage: OperandUse,
    },
    /// A qualified column reference names no relation the statement makes
    /// visible where it is rendered — a table the statement aliases is
    /// visible only under its alias — or one whose columns cannot be
    /// classified, so whether it is encrypted cannot be established. Raised
    /// only when the statement can see a column encrypted at rest; otherwise
    /// the name is left to PostgreSQL.
    #[error(
        "column reference `{reference}` used as {usage} in a query on `{model}` (table \
         `{table}`) names no relation the statement makes visible there, so its at-rest \
         classification cannot be checked"
    )]
    #[non_exhaustive]
    UnresolvedColumn {
        /// Rust type name of the model the query runs on.
        model: &'static str,
        /// That model's table.
        table: &'static str,
        /// The unresolved reference as written.
        reference: &'static str,
        /// How the query used it.
        usage: OperandUse,
    },
    /// A column reference names no column of the tables it can resolve to,
    /// so what PostgreSQL would resolve it to cannot be classified. Raised
    /// only when the statement can see a column encrypted at rest (for an
    /// outer reference, also when the model it was built for has one);
    /// otherwise the name — an output column's alias, a system column, a
    /// misspelling — is left to PostgreSQL.
    #[error(
        "column reference `{reference}` used as {usage} in a query on `{model}` (table \
         `{table}`) names no column of the tables in the query, so its at-rest \
         classification cannot be checked — reference the column through the model's \
         field handles"
    )]
    #[non_exhaustive]
    UnknownColumn {
        /// Rust type name of the model the query runs on (for an outer
        /// reference, the model it was built for).
        model: &'static str,
        /// That model's table.
        table: &'static str,
        /// The unknown reference as written.
        reference: &'static str,
        /// How the query used it.
        usage: OperandUse,
    },
    /// A column reference resolves to more than one relation of the query
    /// level that decides it — a bare name two joined relations both
    /// declare, or a qualifier two relations share — so PostgreSQL would
    /// refuse it as ambiguous and its at-rest classification cannot be
    /// established. An outer level never settles it. Raised only when the
    /// statement can see a column encrypted at rest; otherwise PostgreSQL
    /// refuses the name itself.
    #[error(
        "column reference `{reference}` used as {usage} in a query on `{model}` (table \
         `{table}`) is ambiguous: more than one relation the statement makes visible there \
         declares it — reference the column through the model's field handles"
    )]
    #[non_exhaustive]
    AmbiguousColumn {
        /// Rust type name of the model the query runs on.
        model: &'static str,
        /// That model's table.
        table: &'static str,
        /// The ambiguous reference as written.
        reference: &'static str,
        /// How the query used it.
        usage: OperandUse,
    },
    /// A column reference is not a column name as PostgreSQL reads one —
    /// up to four dot-separated parts, each an unquoted identifier or a
    /// double-quoted one (`"..."` or `U&"..."`), whitespace allowed around
    /// each — so it is SQL text PostgreSQL could resolve to any column.
    /// Raised on every statement, one that can see no encrypted column
    /// included: such text can hold a subquery or a function call that reads
    /// a table the statement never names. The text is not repeated: it can
    /// carry anything.
    #[error(
        "a column reference used as {usage} in a query on `{model}` (table `{table}`) is not \
         a column name — up to four parts joined by `.`, whitespace allowed around each, each \
         an unquoted name (a letter, an underscore or a non-ASCII character, then those, \
         digits or dollar signs) or a double-quoted name (`U&\"...\"` escapes decoded, no `UESCAPE` clause), at most 63 \
         bytes — so it cannot be classified; SQL text belongs on the raw SQL surface"
    )]
    #[non_exhaustive]
    InvalidReference {
        /// Rust type name of the model the query runs on.
        model: &'static str,
        /// That model's table.
        table: &'static str,
        /// How the query used it.
        usage: OperandUse,
    },
    /// A named `ON CONFLICT` arbiter on a table holding encrypted columns is
    /// not a unique or exclusion constraint the model declares, so whether
    /// it compares an encrypted column cannot be established.
    #[error(
        "constraint `{constraint}` named as the ON CONFLICT arbiter for `{model}` (table \
         `{table}`) is not a unique or exclusion constraint the model declares; the table \
         holds columns encrypted at rest, so an undeclared arbiter is refused — name the \
         arbiter's columns with `ConflictTarget::columns` instead"
    )]
    #[non_exhaustive]
    UnresolvedConstraint {
        /// Rust type name of the statement's target model.
        model: &'static str,
        /// That model's table.
        table: &'static str,
        /// The constraint name as written.
        constraint: &'static str,
    },
}

/// The name a statement makes a relation visible under. PostgreSQL
/// resolves a qualifier against these names only: a relation the statement
/// aliases is visible under its alias, never under its table name.
#[derive(Debug, Clone)]
enum RelationName {
    /// A name the statement spells out: a table name, a fixed alias, a CTE
    /// name.
    Fixed(&'static str),
    /// A name supplied at run time: an inline `VALUES` relation's alias.
    Owned(Box<str>),
    /// A fixed prefix followed by a stem: `rel_<source column>`, the alias
    /// of a child `select_related` joins.
    Prefixed {
        prefix: &'static str,
        stem: &'static str,
    },
    /// No name: a set operation's result, which only bare names reach.
    Anonymous,
}

impl RelationName {
    /// Whether `qualifier` spells this name once PostgreSQL folds the
    /// unquoted identifier's ASCII letters to lowercase.
    fn spells(&self, qualifier: &str) -> bool {
        match self {
            Self::Fixed(name) => name.eq_ignore_ascii_case(qualifier),
            Self::Owned(name) => name.eq_ignore_ascii_case(qualifier),
            Self::Prefixed { prefix, stem } => {
                let (qualifier, prefix, stem) =
                    (qualifier.as_bytes(), prefix.as_bytes(), stem.as_bytes());
                qualifier.len() == prefix.len() + stem.len()
                    && qualifier[..prefix.len()].eq_ignore_ascii_case(prefix)
                    && qualifier[prefix.len()..].eq_ignore_ascii_case(stem)
            }
            Self::Anonymous => false,
        }
    }
}

/// The columns a relation exposes, and where each one is classified.
#[derive(Debug, Clone)]
enum Columns {
    /// A physical table: every column its storage records — for a proxy's
    /// table, its storage owner's full column set.
    Table(TableStorage),
    /// A derived relation (a subquery, a CTE, a `VALUES` list): the storage
    /// columns it projects, classified by `storage`, and the plain columns
    /// it adds that no storage records.
    Derived {
        storage: Option<TableStorage>,
        projected: &'static [&'static str],
        added: Vec<&'static str>,
    },
    /// A derived relation that selects every column of a physical table —
    /// `SELECT t.*, ...` — classified by `storage`, and adds plain columns
    /// of its own, such as DBSCAN's materialised `cluster_id`.
    #[cfg(feature = "spatial")]
    Widened {
        storage: TableStorage,
        added: Vec<&'static str>,
    },
    /// A relation whose columns cannot be classified, which may declare any
    /// name.
    Opaque,
}

/// One relation a query level makes visible: the name a qualifier reaches
/// it by and the columns it exposes.
#[derive(Debug, Clone)]
pub(crate) struct Relation {
    name: RelationName,
    columns: Columns,
    /// Whether this is a table the statement reads under its own name —
    /// `FROM <table>` with no alias — the only kind of relation a
    /// schema-qualified name can reach. An alias hides the table's name even
    /// when it spells it (`FROM t AS t`), so this is recorded, not inferred
    /// from the spelling.
    own_table: bool,
}

/// How a column name resolves in one relation.
enum Found {
    Column(TableStorage, &'static StorageColumn),
    /// A plain column a derived relation adds.
    Plain,
    /// A column of a hand-written fixture model, which records no storage:
    /// any well-formed name may be one of its plain columns.
    Unrecorded,
    /// The relation may declare the name but cannot classify it.
    Opaque,
    /// Two columns of the relation share the name — a table column and one
    /// the relation adds — so PostgreSQL refuses a reference to it as
    /// ambiguous.
    #[cfg(feature = "spatial")]
    Twice,
    Missing,
}

impl Relation {
    /// The physical table `storage` describes, named `name` — a `FROM
    /// <table>` entry without an alias.
    pub(crate) fn table(name: &'static str, storage: TableStorage) -> Self {
        Self {
            name: RelationName::Fixed(name),
            columns: Columns::Table(storage),
            own_table: true,
        }
    }

    /// The physical table `storage` describes under `alias` — `FROM <table>
    /// AS <alias>`, or a pseudo-relation such as `excluded` — which hides
    /// the table's own name, even when the alias spells it.
    pub(crate) fn table_as(alias: &'static str, storage: TableStorage) -> Self {
        Self {
            name: RelationName::Fixed(alias),
            columns: Columns::Table(storage),
            own_table: false,
        }
    }

    /// `M`'s physical table, named by its table name.
    pub(crate) fn model<M: Model>() -> Self {
        Self::table(M::table_name(), M::__djogi_table_storage())
    }

    /// `M`'s physical table under `alias` — `FROM <table> AS <alias>`,
    /// which hides the table name.
    pub(crate) fn model_as<M: Model>(alias: &'static str) -> Self {
        Self::table_as(alias, M::__djogi_table_storage())
    }

    /// The physical table `storage` describes under `prefix` followed by
    /// `stem`.
    pub(crate) fn table_prefixed(
        prefix: &'static str,
        stem: &'static str,
        storage: TableStorage,
    ) -> Self {
        Self {
            name: RelationName::Prefixed { prefix, stem },
            columns: Columns::Table(storage),
            own_table: false,
        }
    }

    /// A derived relation named `name` that projects `projected` — names
    /// `storage` classifies — and adds the plain columns `added`.
    pub(crate) fn derived(
        name: &'static str,
        storage: TableStorage,
        projected: &'static [&'static str],
        added: Vec<&'static str>,
    ) -> Self {
        Self {
            name: RelationName::Fixed(name),
            columns: Columns::Derived {
                storage: Some(storage),
                projected,
                added,
            },
            own_table: false,
        }
    }

    /// The unnamed result of a set operation projecting `projected`, which
    /// `storage` classifies.
    pub(crate) fn set_result(storage: TableStorage, projected: &'static [&'static str]) -> Self {
        Self {
            name: RelationName::Anonymous,
            columns: Columns::Derived {
                storage: Some(storage),
                projected,
                added: Vec::new(),
            },
            own_table: false,
        }
    }

    /// An inline `VALUES` relation (or its typed empty stand-in) named
    /// `alias`: every column it exposes holds a bound value, so all are
    /// plain.
    pub(crate) fn values(alias: &str, columns: Vec<&'static str>) -> Self {
        Self {
            name: RelationName::Owned(alias.into()),
            columns: Columns::Derived {
                storage: None,
                projected: &[],
                added: columns,
            },
            own_table: false,
        }
    }

    /// A derived relation named `name` that selects every column of the
    /// table `storage` describes and adds the plain columns `added`.
    #[cfg(feature = "spatial")]
    pub(crate) fn widened_table(
        name: &'static str,
        storage: TableStorage,
        added: Vec<&'static str>,
    ) -> Self {
        Self {
            name: RelationName::Fixed(name),
            columns: Columns::Widened { storage, added },
            own_table: false,
        }
    }

    /// A relation named `name` whose columns cannot be classified.
    pub(crate) fn opaque(name: &'static str) -> Self {
        Self {
            name: RelationName::Fixed(name),
            columns: Columns::Opaque,
            own_table: false,
        }
    }

    /// Whether this is a table the statement reads under its own name, the
    /// only kind of relation a schema-qualified name can reach.
    fn is_own_table(&self) -> bool {
        self.own_table
    }

    /// Whether a name reaching this relation could be a column encrypted at
    /// rest: it is drawn from a table that holds one — under any name or
    /// projection, a proxy's table counting with its storage owner's
    /// columns — or its columns cannot be classified at all. A `VALUES`
    /// list holds bound values only.
    fn may_hold_encrypted(&self) -> bool {
        match &self.columns {
            Columns::Table(storage) => holds_encrypted(storage),
            Columns::Derived { storage, .. } => storage.as_ref().is_some_and(holds_encrypted),
            #[cfg(feature = "spatial")]
            Columns::Widened { storage, .. } => holds_encrypted(storage),
            Columns::Opaque => true,
        }
    }

    fn find(&self, column: &str) -> Found {
        match &self.columns {
            Columns::Table(storage) => match storage.column(column) {
                Some(declared) => Found::Column(*storage, declared),
                // PostgreSQL gives every physical table these, whatever it
                // declares; a derived relation exposes only what it selects.
                None if is_system_column(column) => Found::Plain,
                None if !storage.classified => Found::Unrecorded,
                None => Found::Missing,
            },
            Columns::Derived {
                storage,
                projected,
                added,
            } => {
                if projected
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(column))
                {
                    return match storage {
                        Some(storage) => match storage.column(column) {
                            Some(declared) => Found::Column(*storage, declared),
                            None if !storage.classified => Found::Unrecorded,
                            // A projected name the storage does not record
                            // cannot be classified.
                            None => Found::Opaque,
                        },
                        None => Found::Plain,
                    };
                }
                if added.iter().any(|name| name.eq_ignore_ascii_case(column)) {
                    Found::Plain
                } else {
                    Found::Missing
                }
            }
            #[cfg(feature = "spatial")]
            Columns::Widened { storage, added } => {
                let adds = added.iter().any(|name| name.eq_ignore_ascii_case(column));
                match (storage.column(column), adds) {
                    (Some(_), true) => Found::Twice,
                    (Some(declared), false) => Found::Column(*storage, declared),
                    (None, true) => Found::Plain,
                    (None, false) if !storage.classified => Found::Unrecorded,
                    (None, false) => Found::Missing,
                }
            }
            Columns::Opaque => Found::Opaque,
        }
    }
}

/// Whether `column` names one of the system columns PostgreSQL gives every
/// physical table — `tableoid`, `ctid`, `xmin`, `xmax`, `cmin`, `cmax` —
/// compared as an unquoted identifier folds. They hold row metadata, never
/// a stored value, and no table can declare a column of the same name.
fn is_system_column(column: &str) -> bool {
    const SYSTEM_COLUMNS: [&str; 6] = ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"];
    SYSTEM_COLUMNS
        .iter()
        .any(|system| system.eq_ignore_ascii_case(column))
}

/// Whether the table `storage` describes holds a column encrypted at rest.
fn holds_encrypted(storage: &TableStorage) -> bool {
    crate::storage_identity::any_encrypted(storage.columns)
}

/// A CTE a statement's `WITH` clause declares: the name a `FROM` clause
/// reaches it by — which shadows a table of the same name — and the
/// columns it then exposes.
#[derive(Debug, Clone)]
pub(crate) struct CteDeclaration {
    name: &'static str,
    storage: TableStorage,
    projected: &'static [&'static str],
    added: Vec<&'static str>,
}

impl CteDeclaration {
    /// A CTE named `name` projecting `projected` — names `storage`
    /// classifies — plus the plain columns `added` (a `CYCLE` clause's mark
    /// and path).
    pub(crate) fn new(
        name: &'static str,
        storage: TableStorage,
        projected: &'static [&'static str],
        added: Vec<&'static str>,
    ) -> Self {
        Self {
            name,
            storage,
            projected,
            added,
        }
    }

    /// The relation a `FROM` entry naming this CTE introduces, visible as
    /// `name`.
    pub(crate) fn relation(&self, name: &'static str) -> Relation {
        Relation::derived(name, self.storage, self.projected, self.added.clone())
    }
}

/// One query level: the relations its `FROM` clause makes visible, and
/// the CTEs a `WITH` clause attached to it declares.
#[derive(Debug, Clone, Default)]
struct Level {
    relations: Vec<Relation>,
    ctes: Vec<CteDeclaration>,
}

/// How a clause renders the column names of the query's own model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldNames {
    /// Unqualified: `<column>`.
    Bare,
    /// Qualified by a relation's visible name: `<qualifier>.<column>`.
    Qualified(&'static str),
}

/// The kind of column name a reference carries, which decides how the
/// statement renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    /// A column name of the query's own model — a field handle, a filter
    /// clause, an ordering, grouping or distinct key — which the clause
    /// renders through its [`FieldNames`]: qualified when it qualifies
    /// them, unless the name already carries a qualifier.
    Field,
    /// A name the statement renders exactly as written: an outer
    /// reference's bare name, a window term already qualified by its pair
    /// alias.
    AsWritten,
}

/// The SQL namespace a query's column references resolve in, as PostgreSQL
/// resolves them: a stack of query levels — the statement's own, then one
/// per subquery nested in it — each with the relations its `FROM` clause
/// makes visible under their visible names.
///
/// - A qualified reference resolves in the nearest level that has a
///   relation of that name, and the column must be one that relation
///   exposes; an outer relation of the same name is never consulted.
/// - A bare name resolves in the nearest level where some relation exposes
///   it; when more than one relation of that level does, the reference is
///   ambiguous and refused, whatever an outer level declares.
/// - A physical table exposes every column its storage records; a derived
///   relation exposes only the columns it projects — classified where it
///   takes them from — and the plain columns it adds.
///
/// The same scope decides how a clause renders the model's own column
/// names ([`FieldNames`]): a statement builds it once next to its SQL, its
/// terminal validates the operation in it, and its builder renders the
/// clause from it ([`Self::emit_context`]), so validation and SQL qualify a
/// name the same way.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct OperandScope {
    /// Outermost first.
    levels: Vec<Level>,
    fields: FieldNames,
    /// The table of the model the query runs on, which an error that cannot
    /// name the column's own table names.
    subject: TableStorage,
    /// The lateral outer relation a lateral subquery's outer references
    /// render against.
    lateral_outer: Option<crate::query::portable::LateralOuterScope>,
    /// The names of the values the statement's own select list computes —
    /// annotation aliases, a visage's derived projections, a grouped
    /// statement's computed keys and aggregate slots. A bare name in the
    /// statement's own `ORDER BY` or `DISTINCT ON` reaches one of them before
    /// any input column, as PostgreSQL resolves it ([`check_orderings`]).
    /// Empty for a select list that only passes input columns through, and
    /// inside every subquery, which cannot see the enclosing select list.
    outputs: Vec<&'static str>,
}

impl OperandScope {
    /// A statement over `relations`, which render the query's own column
    /// names as `fields` says; `subject` is the queried model's table.
    pub(crate) fn new(subject: TableStorage, relations: Vec<Relation>, fields: FieldNames) -> Self {
        Self {
            levels: vec![Level {
                relations,
                ctes: Vec::new(),
            }],
            fields,
            subject,
            lateral_outer: None,
            outputs: Vec::new(),
        }
    }

    /// The scope of a query on `T`: its table, named by its table name,
    /// with column names rendered bare.
    pub(crate) fn of<T: Model>() -> Self {
        Self::new(
            T::__djogi_table_storage(),
            vec![Relation::model::<T>()],
            FieldNames::Bare,
        )
    }

    /// The scope of a statement on the table `storage` describes, named by
    /// its table name, with column names rendered bare.
    pub(crate) fn root(storage: TableStorage) -> Self {
        Self::new(
            storage,
            vec![Relation::table(storage.table, storage)],
            FieldNames::Bare,
        )
    }

    /// This scope with the CTEs `ctes` declared at its outermost level.
    #[must_use]
    pub(crate) fn with_ctes(mut self, ctes: Vec<CteDeclaration>) -> Self {
        self.levels[0].ctes = ctes;
        self
    }

    /// This scope with an inner query level over `relations` — a subquery
    /// the statement renders inside it — whose clause renders the query's
    /// own column names as `fields` says.
    #[must_use]
    pub(crate) fn with_inner_level(mut self, relations: Vec<Relation>, fields: FieldNames) -> Self {
        self.levels.push(Level {
            relations,
            ctes: Vec::new(),
        });
        self.fields = fields;
        // A subquery's `ORDER BY` cannot name the enclosing select list.
        self.outputs.clear();
        self
    }

    /// This scope with `outputs` among the values its statement's select
    /// list computes (see the `outputs` field): plain values, whose own
    /// operands are checked where they render.
    #[must_use]
    pub(crate) fn with_outputs(mut self, outputs: impl IntoIterator<Item = &'static str>) -> Self {
        self.outputs.extend(outputs);
        self
    }

    /// Whether `reference` is a bare name one of the statement's computed
    /// output columns carries, compared as PostgreSQL matches a bare
    /// `ORDER BY` name against the select list: an unquoted name folds to
    /// lowercase, a quoted one compares exactly.
    fn names_output(&self, reference: &str) -> bool {
        if self.outputs.is_empty() {
            return false;
        }
        match parse_reference(reference) {
            Some(Reference {
                qualifier: None,
                column: Part::Name(name),
                ..
            }) => self
                .outputs
                .iter()
                .any(|output| output.eq_ignore_ascii_case(&name)),
            _ => false,
        }
    }

    /// This scope with the lateral outer relation `L` (visible as `alias`)
    /// that `OuterRef::as_lateral_outer_expr` references render against.
    #[must_use]
    pub(crate) fn with_lateral_outer<L: Model>(mut self, alias: &'static str) -> Self {
        self.lateral_outer = Some(crate::query::portable::LateralOuterScope::of::<L>(alias));
        self
    }

    /// The same namespace, in a clause that renders the query's own column
    /// names as `fields` says.
    #[must_use]
    pub(crate) fn rendering_fields(&self, fields: FieldNames) -> Self {
        Self {
            fields,
            ..self.clone()
        }
    }

    /// The SQL emission context of a clause rendered in this scope: the
    /// qualifier of the query's own column names and the lateral outer
    /// relation. Every builder renders a clause it validates in this scope
    /// through this context.
    pub(crate) fn emit_context(&self) -> crate::query::portable::SqlEmitContext {
        let qualifier = match self.fields {
            FieldNames::Bare => None,
            FieldNames::Qualified(qualifier) => Some(qualifier),
        };
        crate::query::portable::SqlEmitContext::from_parts(qualifier, self.lateral_outer)
    }

    /// The scope inside a subquery whose `FROM` names `table` — which
    /// `storage` describes, unless a CTE visible there has that name — and
    /// which renders its own column names bare.
    fn nested(&self, table: &'static str, storage: TableStorage) -> Self {
        let relation = match self.visible_cte(table) {
            Some(cte) => cte.relation(table),
            None => Relation::table(table, storage),
        };
        self.clone()
            .with_inner_level(vec![relation], FieldNames::Bare)
    }

    /// Whether the statement can see a column encrypted at rest from here:
    /// whether any relation of any level — an enclosing query's included —
    /// any CTE declared there, or the queried model's own table may hold
    /// one ([`Relation::may_hold_encrypted`]). When none can, a name this
    /// validation cannot classify is not an encrypted column, and is left to
    /// PostgreSQL to resolve or refuse.
    fn sees_encrypted(&self) -> bool {
        holds_encrypted(&self.subject)
            || self.levels.iter().any(|level| {
                level.relations.iter().any(Relation::may_hold_encrypted)
                    || level.ctes.iter().any(|cte| holds_encrypted(&cte.storage))
            })
    }

    /// The CTE a `FROM` entry naming `table` reaches here, if any: the
    /// nearest level's declaration.
    fn visible_cte(&self, table: &str) -> Option<&CteDeclaration> {
        self.levels.iter().rev().find_map(|level| {
            level
                .ctes
                .iter()
                .find(|cte| cte.name.eq_ignore_ascii_case(table))
        })
    }

    /// Resolve `reference`, a name of the given kind, as PostgreSQL resolves
    /// the SQL the statement renders it into.
    fn resolve(&self, reference: &'static str, kind: NameKind) -> Resolution {
        let Some(Reference {
            qualifier,
            column,
            schema_qualified,
        }) = parse_reference(reference)
        else {
            return Resolution::Invalid;
        };
        let qualifier = match (qualifier, kind, self.fields) {
            (Some(qualifier), _, _) => Some(qualifier),
            (None, NameKind::Field, FieldNames::Qualified(qualifier)) => {
                Some(Part::Name(Cow::Borrowed(qualifier)))
            }
            (None, _, _) => None,
        };
        match (qualifier, column) {
            (Some(Part::Name(qualifier)), column) => {
                self.resolve_qualified(&qualifier, column, schema_qualified)
            }
            (Some(Part::Foreign), _) => Resolution::Unresolved,
            (None, Part::Name(column)) => self.resolve_bare(&column),
            (None, Part::Foreign) => Resolution::Unknown,
        }
    }

    /// `qualifier.column`: the nearest level with a relation named
    /// `qualifier` decides, with no fallback to an outer one. A
    /// schema-qualified name (`schema.qualifier.column`) reaches only a
    /// table the statement reads under its own name — never an alias, a
    /// CTE or another derived relation — as in PostgreSQL.
    fn resolve_qualified(
        &self,
        qualifier: &str,
        column: Part<'_>,
        schema_qualified: bool,
    ) -> Resolution {
        for level in self.levels.iter().rev() {
            let mut named = level.relations.iter().filter(|relation| {
                relation.name.spells(qualifier) && (!schema_qualified || relation.is_own_table())
            });
            let Some(relation) = named.next() else {
                continue;
            };
            // Two relations of one level under one name: PostgreSQL refuses
            // the statement, so the reference cannot be classified.
            if named.next().is_some() {
                return Resolution::Ambiguous;
            }
            let Part::Name(column) = column else {
                return Resolution::Unknown;
            };
            return match relation.find(&column) {
                Found::Column(storage, declared) => Resolution::Column(storage, declared),
                Found::Plain | Found::Unrecorded => Resolution::Plain,
                Found::Opaque => Resolution::Unclassifiable,
                #[cfg(feature = "spatial")]
                Found::Twice => Resolution::Ambiguous,
                Found::Missing => Resolution::Unknown,
            };
        }
        Resolution::Unresolved
    }

    /// A bare `column`: the nearest level where a relation exposes it
    /// decides, and it must be exactly one relation of that level.
    fn resolve_bare(&self, column: &str) -> Resolution {
        for level in self.levels.iter().rev() {
            let mut declared: Option<Resolution> = None;
            let mut declaring = 0usize;
            let mut opaque = 0usize;
            let mut unrecorded = false;
            for relation in &level.relations {
                match relation.find(column) {
                    Found::Column(storage, column) => {
                        declaring += 1;
                        declared = Some(Resolution::Column(storage, column));
                    }
                    Found::Plain => {
                        declaring += 1;
                        declared = Some(Resolution::Plain);
                    }
                    Found::Opaque => opaque += 1,
                    // Two declarations in one relation: ambiguous below.
                    #[cfg(feature = "spatial")]
                    Found::Twice => declaring += 2,
                    Found::Unrecorded => unrecorded = true,
                    Found::Missing => {}
                }
            }
            match (declaring, opaque) {
                (0, 0) if unrecorded => return Resolution::Plain,
                (0, 0) => continue,
                (1, 0) => return declared.unwrap_or(Resolution::Unknown),
                (0, 1) => return Resolution::Unclassifiable,
                _ => return Resolution::Ambiguous,
            }
        }
        Resolution::Unknown
    }
}

/// One dot-separated part of a column reference, as PostgreSQL reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part<'a> {
    /// An unquoted identifier, whose ASCII letters PostgreSQL folds to
    /// lowercase in a UTF-8 database and which therefore compares ASCII
    /// case-insensitively, or a double-quoted one spelling a generated name
    /// in lowercase, which compares the same way. A `U&"..."` name holds
    /// its decoded text. Only an unquoted part may carry a dollar sign or a
    /// non-ASCII character, which no name Djogi generates contains.
    Name(Cow<'a, str>),
    /// A double-quoted identifier no unquoted name folds to — it has an
    /// uppercase letter, an escaped quote or a character an unquoted name
    /// cannot hold. Generated SQL names every table, alias and column
    /// unquoted, so no relation or column it renders is named this.
    Foreign,
}

/// A column reference read as PostgreSQL reads one:
/// `[[catalog.]schema.]relation.column`, or a bare `column`.
struct Reference<'a> {
    /// The relation part, when the reference names one.
    qualifier: Option<Part<'a>>,
    /// The column part.
    column: Part<'a>,
    /// Whether a schema (and perhaps a catalog) qualifies the relation.
    schema_qualified: bool,
}

/// Whether PostgreSQL's lexer reads `byte` as whitespace between tokens.
fn is_sql_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

/// Read `reference` part by part, a byte at a time: at most four parts
/// joined by `.`, with whitespace allowed around each part, each an
/// unquoted identifier as PostgreSQL reads one — an ASCII letter, an
/// underscore or a non-ASCII character, followed by those, ASCII digits or
/// dollar signs, at most 63 bytes ([`crate::ident::is_unquoted_sql_identifier`])
/// — or a non-empty
/// double-quoted identifier, `"..."` or `U&"..."`, of at most 63 bytes once
/// each `""` is read as the one `"` it stands for and a `U&` name's escapes
/// are decoded ([`decode_unicode_escapes`]). `None` for anything else (see
/// the module docs), a `UESCAPE` clause, comments and a zero byte anywhere
/// included.
fn parse_reference(reference: &str) -> Option<Reference<'_>> {
    // PostgreSQL forbids a zero byte in an identifier, quoted or not, and
    // the protocol cannot carry one in a query; a part holding one must not
    // be read as a different name or left out of resolution.
    if reference.as_bytes().contains(&0) {
        return None;
    }
    let plain = |name: &str| crate::ident::check_plain_ident(name, false).is_ok();
    // Whitespace around the whole reference is the space between it and the
    // SQL around it, as PostgreSQL reads it between any two tokens.
    let reference = reference.trim_matches(|c: char| u8::try_from(c).is_ok_and(is_sql_space));
    let bytes = reference.as_bytes();
    let mut parts: Vec<Part<'_>> = Vec::with_capacity(2);
    let mut at = 0;
    loop {
        if parts.len() == 4 {
            return None;
        }
        // `U&"` (either case of `U`, nothing between) opens a
        // Unicode-escaped quoted identifier.
        let unicode = matches!(bytes.get(at..at + 3), Some([b'U' | b'u', b'&', b'"']));
        let part = if unicode || bytes.get(at) == Some(&b'"') {
            let start = at + if unicode { 3 } else { 1 };
            let mut end = start;
            loop {
                match bytes.get(end)? {
                    b'"' if bytes.get(end + 1) == Some(&b'"') => end += 2,
                    b'"' => break,
                    _ => end += 1,
                }
            }
            let body = &reference[start..end];
            at = end + 1;
            // PostgreSQL refuses an empty quoted name.
            if body.is_empty() {
                return None;
            }
            // A doubled quote is the one `"` it stands for; a `U&` name's
            // escapes decode after that, as PostgreSQL decodes them.
            let mut name = if body.contains("\"\"") {
                Cow::Owned(body.replace("\"\"", "\""))
            } else {
                Cow::Borrowed(body)
            };
            if unicode {
                name = Cow::Owned(decode_unicode_escapes(&name)?);
            }
            // PostgreSQL truncates a longer name, which could then match a
            // name it did not spell.
            if name.len() > 63 {
                return None;
            }
            if plain(&name) && !name.bytes().any(|b| b.is_ascii_uppercase()) {
                Part::Name(name)
            } else {
                Part::Foreign
            }
        } else {
            let start = at;
            while at < bytes.len() && bytes[at] != b'.' && !is_sql_space(bytes[at]) {
                at += 1;
            }
            let name = &reference[start..at];
            if !crate::ident::is_unquoted_sql_identifier(name) {
                return None;
            }
            Part::Name(Cow::Borrowed(name))
        };
        parts.push(part);
        while bytes.get(at).copied().is_some_and(is_sql_space) {
            at += 1;
        }
        match bytes.get(at) {
            // The reference is trimmed, so no whitespace precedes its end.
            None => break,
            Some(b'.') => {
                at += 1;
                while bytes.get(at).copied().is_some_and(is_sql_space) {
                    at += 1;
                }
            }
            _ => return None,
        }
    }
    let column = parts.pop()?;
    let qualifier = parts.pop();
    Some(Reference {
        qualifier,
        column,
        schema_qualified: !parts.is_empty(),
    })
}

/// Decode the body of a `U&"..."` identifier as PostgreSQL does with the
/// default escape character, the backslash: `\\` is one backslash, and
/// `\XXXX` and `\+XXXXXX` are the code point their four or six hexadecimal
/// digits spell, a UTF-16 surrogate pair written as two such escapes being
/// the one code point it encodes. `None` where PostgreSQL refuses the name:
/// any other text after a backslash, a code point of zero or above
/// U+10FFFF, or a surrogate that is not the first half of a pair followed
/// at once by its second half.
fn decode_unicode_escapes(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    // The value of `digits`, all ASCII hexadecimal digits.
    let hex = |digits: &[u8]| {
        digits.iter().try_fold(0u32, |value, &digit| {
            Some(value * 16 + char::from(digit).to_digit(16)?)
        })
    };
    let mut decoded = String::with_capacity(body.len());
    // The first half of a surrogate pair, waiting for its second.
    let mut high: Option<u32> = None;
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte != b'\\' {
            if high.is_some() {
                return None;
            }
            // Copy one character; `at` is always on a character boundary.
            let ch = body[at..].chars().next()?;
            decoded.push(ch);
            at += ch.len_utf8();
            continue;
        }
        let (code, width) = match bytes.get(at + 1) {
            Some(b'\\') => {
                if high.is_some() {
                    return None;
                }
                decoded.push('\\');
                at += 2;
                continue;
            }
            Some(b'+') => (hex(bytes.get(at + 2..at + 8)?)?, 8),
            _ => (hex(bytes.get(at + 1..at + 5)?)?, 5),
        };
        at += width;
        if code == 0 || code > 0x10FFFF {
            return None;
        }
        let code = match (high.take(), code) {
            (Some(first), 0xDC00..=0xDFFF) => 0x10000 + ((first - 0xD800) << 10) + (code - 0xDC00),
            (Some(_), _) | (None, 0xDC00..=0xDFFF) => return None,
            (None, 0xD800..=0xDBFF) => {
                high = Some(code);
                continue;
            }
            (None, code) => code,
        };
        decoded.push(char::from_u32(code)?);
    }
    if high.is_some() {
        return None;
    }
    Some(decoded)
}

enum Resolution {
    Column(TableStorage, &'static StorageColumn),
    /// A plain column: a bound value, a synthetic column, or a column of a
    /// hand-written fixture model that records no storage.
    Plain,
    /// No relation the reference can reach exposes the name.
    Unknown,
    /// The qualifier names no relation in scope.
    Unresolved,
    /// The name reaches a relation whose columns cannot be classified.
    Unclassifiable,
    /// More than one relation of the deciding level matches.
    Ambiguous,
    /// Not a plain, optionally qualified identifier.
    Invalid,
}

/// Whether a reference is the direct operand of a null test.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NullTest {
    Yes,
    No,
}

fn encrypted(
    storage: TableStorage,
    column: &StorageColumn,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    if column.codec.is_some() && null_test == NullTest::No {
        return Err(ProtectedOperandError::EncryptedColumn {
            model: storage.model,
            table: storage.table,
            column: column.name,
            usage,
        });
    }
    Ok(())
}

/// Check a column name of the query's own model (see [`NameKind::Field`]).
fn check_reference(
    scope: &OperandScope,
    reference: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    check_resolved(scope, reference, NameKind::Field, usage, null_test)
}

fn check_resolved(
    scope: &OperandScope,
    reference: &'static str,
    kind: NameKind,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    classify(
        scope,
        scope.resolve(reference, kind),
        reference,
        usage,
        null_test,
    )
}

/// The verdict on `reference`, which resolved as `resolution` in `scope`.
///
/// An encrypted column is refused unless the reference is a null test's
/// direct operand. A name that cannot be classified — no relation exposes
/// it, its qualifier names nothing, two relations expose it, or it reaches
/// a relation whose columns cannot be classified — is refused only while
/// the statement can see a column encrypted at rest
/// ([`OperandScope::sees_encrypted`]); otherwise it cannot be one, and
/// PostgreSQL resolves or refuses it exactly as it would without this
/// validation. Text that is not a column name is refused on every
/// statement: it can hold a subquery or a function call that reads a table
/// the statement never names, so no scope can vouch for it.
fn classify(
    scope: &OperandScope,
    resolution: Resolution,
    reference: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    let subject = scope.subject;
    match resolution {
        Resolution::Column(storage, column) => encrypted(storage, column, usage, null_test),
        Resolution::Plain => Ok(()),
        Resolution::Unknown
        | Resolution::Unresolved
        | Resolution::Unclassifiable
        | Resolution::Ambiguous
            if !scope.sees_encrypted() =>
        {
            Ok(())
        }
        Resolution::Unknown => Err(ProtectedOperandError::UnknownColumn {
            model: subject.model,
            table: subject.table,
            reference,
            usage,
        }),
        Resolution::Unresolved | Resolution::Unclassifiable => {
            Err(ProtectedOperandError::UnresolvedColumn {
                model: subject.model,
                table: subject.table,
                reference,
                usage,
            })
        }
        Resolution::Ambiguous => Err(ProtectedOperandError::AmbiguousColumn {
            model: subject.model,
            table: subject.table,
            reference,
            usage,
        }),
        Resolution::Invalid => Err(ProtectedOperandError::InvalidReference {
            model: subject.model,
            table: subject.table,
            usage,
        }),
    }
}

/// Resolve `qualifier.column` — a reference the statement renders with
/// that qualifier — without composing a string.
fn check_qualified(
    scope: &OperandScope,
    qualifier: &'static str,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    let valid = |name: &str| crate::ident::check_plain_ident(name, false).is_ok();
    let resolution = if valid(qualifier) && valid(column) {
        scope.resolve_qualified(qualifier, Part::Name(Cow::Borrowed(column)), false)
    } else {
        Resolution::Invalid
    };
    classify(scope, resolution, column, usage, null_test)
}

/// Check `column` — a bare name — against the table `owner` describes: the
/// table of the model a reference was built for. When that table holds a
/// column encrypted at rest, the column must be one the table declares; a
/// table without one cannot have an encrypted column under an undeclared
/// name. This is a policy check on the typed handle; where the statement's
/// SQL resolves the rendered name is checked separately.
fn check_owner_column(
    owner: TableStorage,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    if crate::ident::check_plain_ident(column, false).is_err() {
        return Err(ProtectedOperandError::InvalidReference {
            model: owner.model,
            table: owner.table,
            usage,
        });
    }
    match Relation::table(owner.table, owner).find(column) {
        Found::Column(storage, declared) => encrypted(storage, declared, usage, null_test),
        Found::Plain | Found::Unrecorded => Ok(()),
        // A physical table declares each column once; kept for completeness.
        #[cfg(feature = "spatial")]
        Found::Twice => Err(ProtectedOperandError::AmbiguousColumn {
            model: owner.model,
            table: owner.table,
            reference: column,
            usage,
        }),
        Found::Opaque | Found::Missing if !holds_encrypted(&owner) => Ok(()),
        Found::Opaque | Found::Missing => Err(ProtectedOperandError::UnknownColumn {
            model: owner.model,
            table: owner.table,
            reference: column,
            usage,
        }),
    }
}

/// An unqualified outer reference: every statement renders its name bare,
/// and PostgreSQL resolves that name among the relations in scope — not
/// necessarily the one the reference was built for — so check it against
/// that model and where PostgreSQL resolves it.
fn check_outer_reference(
    scope: &OperandScope,
    owner: TableStorage,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    check_owner_column(owner, column, usage, null_test)?;
    check_resolved(scope, column, NameKind::AsWritten, usage, null_test)
}

/// A lateral outer reference (`OuterRef::as_lateral_outer_expr`): its
/// column is checked against the model it was built for wherever it
/// appears. Inside a lateral body the renderer emits it as
/// `<outer alias>.<column>`, which is resolved where PostgreSQL resolves
/// it — a nearer relation of the same name wins. Outside one the renderer
/// refuses the reference itself, with
/// [`PortablePredicateError::LateralOuterRefOutOfScope`](crate::query::PortablePredicateError::LateralOuterRefOutOfScope),
/// so no rendered name remains to resolve and that dedicated refusal is the
/// one the caller sees.
fn check_lateral_outer_reference(
    scope: &OperandScope,
    owner: TableStorage,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    check_owner_column(owner, column, usage, null_test)?;
    match scope.lateral_outer {
        Some(outer) => check_qualified(scope, outer.alias, column, usage, null_test),
        None => Ok(()),
    }
}

/// Validate a queryset's filter, ordering and distinct keys against `T`.
pub(crate) fn check_queryset<T: Model>(qs: &QuerySet<T>) -> Result<(), ProtectedOperandError> {
    check_queryset_in(&OperandScope::of::<T>(), qs)
}

/// Validate a queryset's filter, ordering and distinct keys in `scope` —
/// for a queryset rendered inside another statement, such as the subquery
/// of a `LATERAL` join.
pub(crate) fn check_queryset_in<T: Model>(
    scope: &OperandScope,
    qs: &QuerySet<T>,
) -> Result<(), ProtectedOperandError> {
    check_q(scope, &qs.condition)?;
    check_orderings(scope, &qs.ordering)?;
    if let DistinctMode::On(columns) = &qs.distinct {
        // PostgreSQL reads `DISTINCT ON` keys by the rules of `ORDER BY`.
        for column in columns.iter().filter(|column| !scope.names_output(column)) {
            check_reference(scope, column, OperandUse::DistinctKey, NullTest::No)?;
        }
    }
    Ok(())
}

/// Validate the queryset a statement folds, groups or pairs, where its
/// clauses render: in `scope`, the scope of the statement's `WHERE`, or,
/// for a queryset the statement reads as a derived table
/// ([`QuerySet::picks_rows`]), in that table's own scope.
pub(crate) fn check_source<T: Model>(
    scope: &OperandScope,
    qs: &QuerySet<T>,
) -> Result<(), ProtectedOperandError> {
    if qs.picks_rows() {
        check_queryset(qs)
    } else {
        check_queryset_in(scope, qs)
    }
}

/// Refuse the first encrypted column among `projected` — the columns a
/// statement selects from the table `storage` describes — when the
/// statement uses its projection as `usage` (compares or exports whole
/// rows). A projected name the table does not declare (an alias) is not a
/// stored column.
pub(crate) fn check_projection(
    storage: TableStorage,
    projected: &[&'static str],
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    for name in projected {
        if let Some(column) = storage.column(name) {
            encrypted(storage, column, usage, NullTest::No)?;
        }
    }
    Ok(())
}

/// Validate a filter tree.
pub(crate) fn check_q<T: Model>(
    scope: &OperandScope,
    q: &Q<T>,
) -> Result<(), ProtectedOperandError> {
    let usage = OperandUse::Predicate;
    match q {
        Q::Portable(predicate) => check_portable(scope, predicate.inner_ref()),
        Q::Ilike(field, _) => check_reference(scope, field.column(), usage, NullTest::No),
        Q::Regex(field, _, _) => check_reference(scope, field.column(), usage, NullTest::No),
        Q::JsonbPath(leaf) => check_reference(scope, leaf.column, usage, NullTest::No),
        Q::Expression(expr) => check_expr(scope, &expr.node, usage),
        Q::Array(ArrayPredicate::Contains(leaf, _)) => {
            check_reference(scope, leaf.column, usage, NullTest::No)
        }
        Q::Array(ArrayPredicate::ContainedBy(leaf, _)) => {
            check_reference(scope, leaf.column, usage, NullTest::No)
        }
        Q::Array(ArrayPredicate::Overlap(leaf, _)) => {
            check_reference(scope, leaf.column, usage, NullTest::No)
        }
        Q::Condition(condition) => check_condition(scope, condition),
        Q::Compound { parts, .. } => parts.iter().try_for_each(|part| check_q(scope, part)),
        Q::Xor(a, b) => {
            check_q(scope, a)?;
            check_q(scope, b)
        }
        Q::Negated(inner) => check_q(scope, inner),
    }
}

fn check_portable<T>(
    scope: &OperandScope,
    predicate: &sassi::BasicPredicate<T>,
) -> Result<(), ProtectedOperandError> {
    use sassi::BasicPredicate as B;
    match predicate {
        B::True | B::False => Ok(()),
        B::Field(field) => {
            let null_test = match field.op() {
                crate::types::LookupOp::IsNull | crate::types::LookupOp::IsNotNull => NullTest::Yes,
                _ => NullTest::No,
            };
            check_reference(scope, field.field_name(), OperandUse::Predicate, null_test)
        }
        B::And(parts) | B::Or(parts) => parts
            .iter()
            .try_for_each(|part| check_portable(scope, part)),
        B::Not(inner) => check_portable(scope, inner),
        B::Xor(a, b) => {
            check_portable(scope, a)?;
            check_portable(scope, b)
        }
        // A predicate kind newer than this walker has no field to inspect
        // here; SQL lowering refuses unknown kinds with
        // `UnsupportedPredicateKind`, so nothing reaches the database.
        _ => Ok(()),
    }
}

/// Validate a reduced portable predicate — the filter a cache evaluates in
/// Rust and a delta refresh pushes into its baseline SQL — in `scope`.
pub(crate) fn check_basic_predicate<T>(
    scope: &OperandScope,
    predicate: &sassi::BasicPredicate<T>,
) -> Result<(), ProtectedOperandError> {
    check_portable(scope, predicate)
}

/// Validate a legacy condition tree.
fn check_condition(
    scope: &OperandScope,
    condition: &Condition,
) -> Result<(), ProtectedOperandError> {
    let usage = OperandUse::Predicate;
    match condition {
        Condition::True | Condition::RawSql(_) => Ok(()),
        Condition::Leaf(leaf) => {
            let null_test = if matches!(leaf.op, LookupOp::IsNull | LookupOp::IsNotNull) {
                NullTest::Yes
            } else {
                NullTest::No
            };
            check_reference(scope, leaf.column, usage, null_test)
        }
        Condition::And(parts) | Condition::Or(parts) => parts
            .iter()
            .try_for_each(|part| check_condition(scope, part)),
        Condition::Not(inner) => check_condition(scope, inner),
        Condition::Expr(expr) => check_expr(scope, &expr.node, usage),
        Condition::ArrayContains(leaf) => check_reference(scope, leaf.column, usage, NullTest::No),
        Condition::ArrayContainedBy(leaf) => {
            check_reference(scope, leaf.column, usage, NullTest::No)
        }
        Condition::ArrayOverlap(leaf) => check_reference(scope, leaf.column, usage, NullTest::No),
        Condition::RangePredicate(leaf) => {
            check_reference(scope, leaf.column(), usage, NullTest::No)
        }
        Condition::JsonbPath(leaf) => check_reference(scope, leaf.column, usage, NullTest::No),
    }
}

/// Validate an expression tree; `usage` describes how a bare column
/// operand at this position is used.
pub(crate) fn check_expr(
    scope: &OperandScope,
    node: &ExprNode,
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    match node {
        ExprNode::Field { column } | ExprNode::ArrayLength { column } => {
            check_reference(scope, column, usage, NullTest::No)
        }
        ExprNode::RawSql(_)
        | ExprNode::Literal(_)
        | ExprNode::IntervalLiteral { .. }
        | ExprNode::CurrentYear => Ok(()),
        ExprNode::Add(a, b)
        | ExprNode::Sub(a, b)
        | ExprNode::Mul(a, b)
        | ExprNode::Div(a, b)
        | ExprNode::And(a, b)
        | ExprNode::Or(a, b) => {
            check_expr(scope, a, usage)?;
            check_expr(scope, b, usage)
        }
        ExprNode::Not(inner) => check_expr(scope, inner, usage),
        ExprNode::IsNull(inner) | ExprNode::IsNotNull(inner) => {
            check_null_operand(scope, inner, usage)
        }
        ExprNode::Coalesce(items) => items
            .iter()
            .try_for_each(|item| check_expr(scope, item, usage)),
        ExprNode::Cmp { lhs, rhs, .. } => {
            check_expr(scope, lhs, usage)?;
            check_expr(scope, rhs, usage)
        }
        ExprNode::GroupingVariadic { args } => args
            .iter()
            .try_for_each(|arg| check_expr(scope, arg, OperandUse::Grouping)),
        ExprNode::Aggregate {
            op,
            arg,
            arg2,
            filter,
            window,
            order_by,
            within_group_order_by,
            ..
        } => {
            // `COUNT(*)` carries a placeholder argument it never renders:
            // counting rows reads no column.
            if !matches!(op, AggOp::CountStar) {
                check_expr(scope, arg, OperandUse::Aggregate)?;
            }
            if let Some(arg2) = arg2 {
                check_expr(scope, arg2, OperandUse::Aggregate)?;
            }
            if let Some(filter) = filter {
                check_expr(scope, filter, OperandUse::Predicate)?;
            }
            if let Some(window) = window {
                check_window(scope, window)?;
            }
            for order in order_by.iter().chain(within_group_order_by) {
                check_order(scope, order, OperandUse::Aggregate)?;
            }
            Ok(())
        }
        ExprNode::Case { arms, otherwise } => {
            for (condition, value) in arms {
                check_expr(scope, condition, OperandUse::Predicate)?;
                check_expr(scope, value, usage)?;
            }
            check_expr(scope, otherwise, usage)
        }
        ExprNode::Exists(subquery) | ExprNode::Subquery(subquery) => {
            check_subquery(scope, subquery)
        }
        ExprNode::InSubquery { lhs, subquery, .. }
        | ExprNode::QuantifiedSubquery { lhs, subquery, .. } => {
            check_expr(scope, lhs, OperandUse::Predicate)?;
            check_subquery(scope, subquery)
        }
        ExprNode::OuterRef { column, owner } => {
            check_outer_reference(scope, *owner, column, usage, NullTest::No)
        }
        ExprNode::OuterRefAlias { column, owner, .. } => {
            check_lateral_outer_reference(scope, *owner, column, usage, NullTest::No)
        }
        ExprNode::OuterRefColumn { table, column } => {
            check_qualified(scope, table, column, usage, NullTest::No)
        }
        // Rendered `EXCLUDED.<column>`: it resolves where the statement makes
        // the proposed row visible (an `ON CONFLICT DO UPDATE` clause) and
        // nowhere else.
        ExprNode::Excluded { column } => {
            check_qualified(scope, EXCLUDED, column, usage, NullTest::No)
        }
        ExprNode::TsMatch { column, .. }
        | ExprNode::TsRank { column, .. }
        | ExprNode::TsRankCd { column, .. } => check_reference(scope, column, usage, NullTest::No),
        #[cfg(feature = "trgm")]
        ExprNode::TrgmSimilarTo { column, .. } | ExprNode::TrgmSimilarityScore { column, .. } => {
            check_reference(scope, column, usage, NullTest::No)
        }
        #[cfg(feature = "spatial")]
        ExprNode::Spatial(spatial) => spatial.field_column().map_or(Ok(()), |column| {
            check_reference(scope, column, usage, NullTest::No)
        }),
        // A row aggregate takes the whole derived row, not a column operand.
        #[cfg(feature = "spatial")]
        ExprNode::RowAggregate { .. } => Ok(()),
    }
}

/// The operand of `IS NULL` / `IS NOT NULL`: a direct column reference is
/// a null test, which an encrypted column permits; anything else is
/// checked as an ordinary expression.
fn check_null_operand(
    scope: &OperandScope,
    operand: &ExprNode,
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    match operand {
        ExprNode::Field { column } => check_reference(scope, column, usage, NullTest::Yes),
        ExprNode::OuterRef { column, owner } => {
            check_outer_reference(scope, *owner, column, usage, NullTest::Yes)
        }
        ExprNode::OuterRefAlias { column, owner, .. } => {
            check_lateral_outer_reference(scope, *owner, column, usage, NullTest::Yes)
        }
        ExprNode::OuterRefColumn { table, column } => {
            check_qualified(scope, table, column, usage, NullTest::Yes)
        }
        ExprNode::Excluded { column } => {
            check_qualified(scope, EXCLUDED, column, usage, NullTest::Yes)
        }
        other => check_expr(scope, other, usage),
    }
}

/// The qualifier `ExprNode::Excluded` renders, the name PostgreSQL gives
/// the row an `ON CONFLICT DO UPDATE` clause proposed for insertion.
pub(crate) const EXCLUDED: &str = "excluded";

/// A subquery renders `FROM <table>` in a level of its own, nested in the
/// enclosing statement's; its own column names render bare.
fn check_subquery(scope: &OperandScope, node: &SubqueryNode) -> Result<(), ProtectedOperandError> {
    let inner = scope.nested(node.table, node.storage);
    if let Some(column) = node.select_column {
        check_reference(&inner, column, OperandUse::Projection, NullTest::No)?;
    }
    if let Some(predicate) = &node.where_clause {
        predicate.check_operands(&inner)?;
    }
    if let Some(rows) = &node.row_source {
        rows.check_operands(&inner)?;
    }
    Ok(())
}

/// Validate one ordering key.
pub(crate) fn check_order(
    scope: &OperandScope,
    order: &OrderExpr,
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    match order {
        OrderExpr::Column { column, .. } => check_reference(scope, column, usage, NullTest::No),
        #[cfg(feature = "spatial")]
        OrderExpr::SpatialDistance {
            field_column,
            pk_column,
            ..
        } => {
            check_reference(scope, field_column, usage, NullTest::No)?;
            check_reference(scope, pk_column, usage, NullTest::No)
        }
    }
}

/// Validate a statement's own ordering keys — its `ORDER BY`, not an
/// ordering inside a window or an aggregate, which [`check_order`] checks
/// against the input rows. A bare name one of the statement's computed
/// output columns carries is that output column: PostgreSQL resolves a bare
/// `ORDER BY` name against the select list before the input columns, and a
/// computed value is plain. Every other key resolves among the input
/// relations.
pub(crate) fn check_orderings(
    scope: &OperandScope,
    orderings: &[OrderExpr],
) -> Result<(), ProtectedOperandError> {
    orderings.iter().try_for_each(|order| match order {
        OrderExpr::Column { column, .. } if scope.names_output(column) => Ok(()),
        _ => check_order(scope, order, OperandUse::Ordering),
    })
}

fn check_window(scope: &OperandScope, window: &WindowSpec) -> Result<(), ProtectedOperandError> {
    for term in window
        .partition_by
        .iter()
        .chain(window.order_by.iter().map(|(term, _)| term))
    {
        match term {
            // Rendered exactly as stored: bare, or already qualified by a
            // pair alias.
            WindowTerm::Column(column) => check_resolved(
                scope,
                column,
                NameKind::AsWritten,
                OperandUse::Window,
                NullTest::No,
            )?,
            // Rendered with its own column names qualified by `alias`.
            WindowTerm::Expr { node, alias } => check_expr(
                &scope.rendering_fields(FieldNames::Qualified(alias)),
                node,
                OperandUse::Window,
            )?,
        }
    }
    Ok(())
}

/// Validate a window-function annotation: its window terms and the column
/// a value window function reads.
pub(crate) fn check_window_slot(
    scope: &OperandScope,
    window: &WindowSpec,
    column: Option<&'static str>,
) -> Result<(), ProtectedOperandError> {
    check_window(scope, window)?;
    match column {
        Some(column) => check_reference(scope, column, OperandUse::Window, NullTest::No),
        None => Ok(()),
    }
}

/// Validate `column` of model `M` directly against `M`'s table, for
/// operands bound to a known model regardless of scope (the spatial pair
/// annotations name one column per side).
#[cfg(feature = "spatial")]
pub(crate) fn check_model_column<M: Model>(
    column: &'static str,
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    check_owner_column(M::__djogi_table_storage(), column, usage, NullTest::No)
}

/// Validate a column a caller names by string (grouping sets, join keys,
/// conflict targets).
pub(crate) fn check_column(
    scope: &OperandScope,
    column: &'static str,
    usage: OperandUse,
) -> Result<(), ProtectedOperandError> {
    check_reference(scope, column, usage, NullTest::No)
}

/// Validate a named `ON CONFLICT ON CONSTRAINT` arbiter of a statement on
/// the table `storage` describes, whose model's declarations `descriptor`
/// returns (read only when the table holds an encrypted column).
///
/// A table without encrypted columns accepts any name: no arbiter can
/// compare ciphertext there. On a table with encrypted columns the name
/// must be a unique constraint or index (`#[model(indexes(...))]`) or an
/// exclusion constraint the model declares, and none of its key columns
/// may be encrypted; a key expression is raw SQL and stays outside this
/// check, like any raw SQL. Any other name — the primary key, a field-level
/// `unique` constraint, a constraint created outside the model — cannot be
/// classified, so it is refused; `ConflictTarget::columns` names the same
/// arbiter through checked columns.
pub(crate) fn check_conflict_constraint(
    storage: TableStorage,
    descriptor: fn() -> &'static crate::descriptor::ModelDescriptor,
    name: &'static str,
) -> Result<(), ProtectedOperandError> {
    use crate::descriptor::{IndexKind, IndexTarget};
    if storage.columns.iter().all(|column| column.codec.is_none()) {
        return Ok(());
    }
    let descriptor = descriptor();
    let scope = OperandScope::root(storage);
    let usage = OperandUse::ConflictTarget;
    if let Some(index) = descriptor.indexes.iter().find(|index| {
        index.name.eq_ignore_ascii_case(name)
            && matches!(
                index.kind,
                IndexKind::UniqueConstraint | IndexKind::UniqueIndex
            )
    }) {
        if let IndexTarget::Columns(columns) = index.target {
            for column in columns {
                check_column(&scope, column.name, usage)?;
            }
        }
        return Ok(());
    }
    if let Some(exclusion) = descriptor
        .exclusion_constraints
        .iter()
        .find(|exclusion| exclusion.name.eq_ignore_ascii_case(name))
    {
        // A plain-column element resolves against the table; an expression
        // element is raw SQL.
        for element in exclusion.elements {
            if crate::ident::check_plain_ident(element.expr, false).is_ok() {
                check_column(&scope, element.expr, usage)?;
            }
        }
        return Ok(());
    }
    Err(ProtectedOperandError::UnresolvedConstraint {
        model: storage.model,
        table: storage.table,
        constraint: name,
    })
}

/// Validate update assignments: an encrypted target column is refused for
/// every assignment form, and an expression value is checked as an
/// expression.
pub(crate) fn check_assignments<T: Model>(
    scope: &OperandScope,
    assignments: &[crate::query::update::UpdateAssignment<T>],
) -> Result<(), ProtectedOperandError> {
    use crate::query::update::AssignmentValue;
    for assignment in assignments {
        check_reference(
            scope,
            assignment.column,
            OperandUse::Assignment,
            NullTest::No,
        )?;
        if let AssignmentValue::Expr(node) = &assignment.value {
            check_expr(scope, node, OperandUse::Expression)?;
        }
    }
    Ok(())
}

/// Validate a bulk upsert's conflict target before any row, tenant or SQL
/// work: `conflict_cols` must be non-empty, every entry must name a column
/// `M` declares (exactly as its storage record spells it), and none may be
/// encrypted at rest — every write stores freshly randomized ciphertext, so
/// equal plaintexts never conflict and the upsert would silently degrade to
/// an insert.
///
/// Every generated bulk upsert (`bulk_upsert`, `bulk_upsert_insecurely`, and
/// `bulk_upsert_by_descriptor` through `bulk_upsert`) calls this first, so
/// an invalid target is refused even for an empty `rows` input and before
/// any tenant or row-security statement runs.
///
/// # Errors
///
/// [`DjogiError::Validation`](crate::DjogiError::Validation) for an empty or
/// unknown column list; [`DjogiError::ProtectedOperand`](crate::DjogiError::ProtectedOperand)
/// for an encrypted column.
#[doc(hidden)]
pub fn __bulk_upsert_preflight<M>(
    method: &'static str,
    conflict_cols: &[&'static str],
) -> Result<(), crate::DjogiError>
where
    M: Model + crate::storage_identity::StorageModel,
{
    if conflict_cols.is_empty() {
        return Err(crate::DjogiError::Validation(format!(
            "{method} requires at least one conflict column"
        )));
    }
    let scope = OperandScope::of::<M>();
    for column in conflict_cols {
        if crate::storage_identity::find_column(M::STORAGE_COLUMNS, column).is_none() {
            return Err(crate::DjogiError::Validation(format!(
                "unknown conflict column '{column}' for table {}",
                M::STORAGE_TABLE
            )));
        }
        check_column(&scope, column, OperandUse::ConflictTarget)?;
    }
    Ok(())
}
/// Minimal models over fixed storage, shared by the unit tests of the
/// operand validators and of the statements that call them.
#[cfg(test)]
pub(crate) mod test_models {
    use crate::storage_identity::StorageColumn;

    /// `vaults`: two plain columns, a nullable encrypted `token` and a
    /// non-nullable encrypted `secret`.
    pub(crate) static VAULT_COLUMNS: [StorageColumn; 4] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("label", None, false),
        StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        StorageColumn::new("secret", Some("aes256_gcm_v1"), false),
    ];

    /// `entries`: plain columns only.
    pub(crate) static ENTRY_COLUMNS: [StorageColumn; 3] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("vault_id", None, false),
        StorageColumn::new("note", None, false),
    ];

    /// Declare a `Model` + `FromPgRow` over `$table` whose storage is
    /// `$columns`. Every method that would touch a database is
    /// unreachable; `descriptor = ...` supplies a descriptor for code that
    /// reads one, and `projection = ...` the columns the model decodes when
    /// they are fewer than its table's (a proxy's).
    macro_rules! fake_storage_model {
        ($name:ident, $table:literal, $columns:expr, projection = $projection:expr) => {
            fake_storage_model!(@model $name, $table, $columns);
            impl crate::pg::decode::FromPgRow for $name {
                const COLUMNS: &'static [&'static str] = &$projection;
                const COLUMN_LIST: &'static str = "*";
                fn from_pg_row(_row: &tokio_postgres::Row) -> ::core::result::Result<Self, crate::DjogiError> {
                    unreachable!()
                }
            }
        };
        (@descriptor $name:ident, $table:literal) => {{
            // A minimal descriptor — no fields, no events — for code that
            // only reads model-level metadata.
            static DESCRIPTOR: crate::descriptor::ModelDescriptor =
                crate::descriptor::model_descriptor(
                    stringify!($name),
                    $table,
                    crate::descriptor::PkType::HeerId,
                    &[],
                );
            &DESCRIPTOR
        }};
        (@descriptor $name:ident, $table:literal, $descriptor:expr) => {
            $descriptor
        };
        ($name:ident, $table:literal, $columns:expr $(, descriptor = $descriptor:expr)?) => {
            fake_storage_model!(@model $name, $table, $columns $(, descriptor = $descriptor)?);
            impl crate::pg::decode::FromPgRow for $name {
                const COLUMNS: &'static [&'static str] = &{
                    let mut names = [""; $columns.len()];
                    let mut i = 0;
                    while i < names.len() {
                        names[i] = $columns[i].name;
                        i += 1;
                    }
                    names
                };
                const COLUMN_LIST: &'static str = "*";
                fn from_pg_row(_row: &tokio_postgres::Row) -> ::core::result::Result<Self, crate::DjogiError> {
                    unreachable!()
                }
            }
        };
        (@model $name:ident, $table:literal, $columns:expr $(, descriptor = $descriptor:expr)?) => {
            #[derive(Clone)]
            struct $name;
            impl crate::pg::decode::FromJoinedPgRow for $name {
                fn from_joined_pg_row(
                    _row: &tokio_postgres::Row,
                    _prefix: &str,
                ) -> ::core::result::Result<Self, crate::DjogiError> {
                    unreachable!()
                }
            }
            impl crate::model::__sealed::Sealed for $name {}
            #[allow(clippy::manual_async_fn)]
            impl crate::model::Model for $name {
                type Pk = i64;
                type Fields = ();
                fn table_name() -> &'static str {
                    $table
                }
                fn pk_value(&self) -> &i64 {
                    unreachable!()
                }
                fn descriptor() -> &'static crate::descriptor::ModelDescriptor {
                    fake_storage_model!(@descriptor $name, $table $(, $descriptor)?)
                }
                fn __djogi_table_storage() -> crate::storage_identity::TableStorage {
                    crate::storage_identity::TableStorage::new(stringify!($name), $table, &$columns)
                }
                fn get(
                    _ctx: &mut crate::context::DjogiContext,
                    _id: i64,
                ) -> impl std::future::Future<Output = ::core::result::Result<Self, crate::DjogiError>> + Send
                {
                    async { unreachable!() }
                }
                fn create(
                    _ctx: &mut crate::context::DjogiContext,
                    _v: Self,
                ) -> impl std::future::Future<Output = ::core::result::Result<Self, crate::DjogiError>> + Send
                {
                    async { unreachable!() }
                }
                fn save<'ctx>(
                    &'ctx mut self,
                    _ctx: &'ctx mut crate::context::DjogiContext,
                ) -> impl std::future::Future<Output = ::core::result::Result<(), crate::DjogiError>> + Send + 'ctx
                {
                    async { unreachable!() }
                }
                fn delete(
                    self,
                    _ctx: &mut crate::context::DjogiContext,
                ) -> impl std::future::Future<Output = ::core::result::Result<(), crate::DjogiError>> + Send {
                    async { unreachable!() }
                }
                fn refresh_from_db<'ctx>(
                    &'ctx self,
                    _ctx: &'ctx mut crate::context::DjogiContext,
                ) -> impl std::future::Future<Output = ::core::result::Result<Self, crate::DjogiError>> + Send + 'ctx
                {
                    async { unreachable!() }
                }
            }
        };
    }
    pub(crate) use fake_storage_model;
}

#[cfg(test)]
mod tests {
    use super::test_models::{ENTRY_COLUMNS, VAULT_COLUMNS, fake_storage_model};
    use super::*;
    use crate::expr::Expr;
    use crate::query::condition::{FilterValue, Leaf};
    use crate::query::field::FieldRef;
    use crate::query::filter::{FilterClause, Lookup};
    use crate::query::grouped::IntoGroupKeyTuple;
    use crate::query::update::UpdateAssignment;

    fake_storage_model!(Vault, "vaults", VAULT_COLUMNS);
    fake_storage_model!(Entry, "entries", ENTRY_COLUMNS);
    // A proxy-shaped model: same table, maps only `label`, but the table's
    // storage (its owner's columns) still classifies `token`.
    fake_storage_model!(VaultLabel, "vaults", VAULT_COLUMNS);

    fn field<M: Model, V>(column: &'static str) -> FieldRef<M, V> {
        FieldRef::new(column)
    }

    fn vault_qs(condition: Condition) -> QuerySet<Vault> {
        QuerySet::new().filter(move |_| condition)
    }

    fn assert_encrypted(
        result: Result<(), ProtectedOperandError>,
        column: &str,
        usage: OperandUse,
    ) {
        match result {
            Err(ProtectedOperandError::EncryptedColumn {
                column: c,
                usage: u,
                table,
                model,
            }) => {
                assert_eq!((c, u), (column, usage), "{model}.{table}");
            }
            other => panic!("expected an encrypted-column refusal for `{column}`, got {other:?}"),
        }
    }

    #[test]
    fn value_predicates_on_encrypted_columns_are_refused() {
        let eq = field::<Vault, String>("token").eq("plain".to_string());
        assert_encrypted(
            check_queryset(&vault_qs(eq)),
            "token",
            OperandUse::Predicate,
        );
        let contains = field::<Vault, String>("secret").contains("x");
        assert_encrypted(
            check_queryset(&vault_qs(contains)),
            "secret",
            OperandUse::Predicate,
        );
        let in_list = field::<Vault, String>("token").in_list(["a".to_string()]);
        assert_encrypted(
            check_queryset(&vault_qs(in_list)),
            "token",
            OperandUse::Predicate,
        );
        // Plain columns and null tests on encrypted ones pass.
        let fine = field::<Vault, String>("label").eq("x".to_string())
            & field::<Vault, Option<String>>("token").is_null()
            & !field::<Vault, Option<String>>("token").is_not_null();
        assert_eq!(check_queryset(&vault_qs(fine)), Ok(()));
    }

    #[test]
    fn erased_filter_clauses_are_checked_against_the_queried_model() {
        let forged =
            FilterClause::from_lookup("token", Lookup::Eq(vec![1u8, 2, 3])).into_condition();
        assert_encrypted(
            check_queryset(&vault_qs(forged)),
            "token",
            OperandUse::Predicate,
        );
        let null = FilterClause::from_lookup("token", Lookup::<Vec<u8>>::IsNull).into_condition();
        assert_eq!(check_queryset(&vault_qs(null)), Ok(()));
        // A condition built from another model's field is judged by the
        // table the query runs on.
        let foreign = field::<Entry, String>("token").eq("x".to_string());
        assert_encrypted(
            check_queryset(&vault_qs(foreign)),
            "token",
            OperandUse::Predicate,
        );
    }

    #[test]
    fn portable_predicates_are_checked() {
        let forged = crate::query::field::djogi_field_macro_support::__make_djogi_field::<
            Vault,
            String,
        >("token", |_| unreachable!());
        let qs: QuerySet<Vault> = QuerySet::new().filter(|_| forged.eq("plain".to_string()));
        assert_encrypted(check_queryset(&qs), "token", OperandUse::Predicate);
    }

    #[test]
    fn proxies_classify_against_their_tables_full_storage() {
        let forged = field::<VaultLabel, String>("token").eq("plain".to_string());
        let qs: QuerySet<VaultLabel> = QuerySet::new().filter(move |_| forged);
        assert_encrypted(check_queryset(&qs), "token", OperandUse::Predicate);
    }

    #[test]
    fn a_lateral_outer_reference_outside_a_lateral_body_is_left_to_the_renderer() {
        use crate::expr::subquery::__macro_support::__make_outer_ref;
        let compared = |column| {
            Condition::Expr(
                field::<Vault, String>("label")
                    .as_expr()
                    .eq(__make_outer_ref::<Vault, String>(column).as_lateral_outer_expr()),
            )
        };
        // Outside a lateral body no rendered name remains to resolve: the
        // check admits the reference, and the builder refuses it with the
        // renderer's own out-of-scope error …
        assert_eq!(check_queryset(&vault_qs(compared("label"))), Ok(()));
        match crate::query::sql::build_select(&vault_qs(compared("label"))).map(|_| ()) {
            Err(crate::query::PortablePredicateError::LateralOuterRefOutOfScope {
                column: "label",
                ..
            }) => {}
            other => panic!("expected the out-of-scope refusal from the builder, got {other:?}"),
        }
        // … while its column is still classified against the model it names.
        assert_encrypted(
            check_queryset(&vault_qs(compared("token"))),
            "token",
            OperandUse::Predicate,
        );
    }

    #[test]
    fn a_proxys_physical_table_exposes_its_owners_columns() {
        // The proxy's statement reads the physical table, so a column only
        // its owner maps still resolves: a null test on it is admitted, and
        // a plain column qualified by the table name compares as usual.
        let null = field::<VaultLabel, Option<String>>("token").is_null();
        let qs: QuerySet<VaultLabel> = QuerySet::new().filter(move |_| null);
        assert_eq!(check_queryset(&qs), Ok(()));
        let qualified = Condition::Leaf(Leaf::new(
            "vaults.label",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        let qs: QuerySet<VaultLabel> = QuerySet::new().filter(move |_| qualified);
        assert_eq!(check_queryset(&qs), Ok(()));
        let unknown = Condition::Leaf(Leaf::new(
            "vaults.missing",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        let qs: QuerySet<VaultLabel> = QuerySet::new().filter(move |_| unknown);
        assert!(
            matches!(
                check_queryset(&qs),
                Err(ProtectedOperandError::UnknownColumn { .. })
            ),
            "a column the table does not have is not resolved"
        );
    }

    #[test]
    fn nested_expressions_and_both_comparison_sides_are_checked() {
        let token: Expr<String> = field::<Vault, String>("token").as_expr();
        let label: Expr<String> = field::<Vault, String>("label").as_expr();
        let rhs = Condition::Expr(label.clone().eq(token.clone()));
        assert_encrypted(
            check_queryset(&vault_qs(rhs)),
            "token",
            OperandUse::Predicate,
        );
        let deep = Condition::not(Condition::or(
            field::<Vault, String>("label").eq("x".to_string()),
            Condition::Expr(Expr::literal("a".to_string()).eq(token)),
        ));
        assert_encrypted(
            check_queryset(&vault_qs(deep)),
            "token",
            OperandUse::Predicate,
        );
        let null_test = Condition::Expr(Expr::from_node(ExprNode::IsNull(Box::new(
            ExprNode::Field { column: "token" },
        ))));
        assert_eq!(check_queryset(&vault_qs(null_test)), Ok(()));
        // A null test over a computed value still checks the value.
        let computed = Condition::Expr(Expr::from_node(ExprNode::IsNull(Box::new(
            ExprNode::Coalesce(vec![
                ExprNode::Field { column: "token" },
                ExprNode::Literal(FilterValue::String("x".into())),
            ]),
        ))));
        assert_encrypted(
            check_queryset(&vault_qs(computed)),
            "token",
            OperandUse::Predicate,
        );
    }

    #[test]
    fn subqueries_resolve_names_innermost_first_and_check_outer_references() {
        use crate::expr::subquery::Exists;
        // Inside a subquery on `entries`, `token` is not an `entries`
        // column, so it resolves to the enclosing `vaults` scope.
        let inner: QuerySet<Entry> = QuerySet::new().filter(|_| {
            Condition::Leaf(Leaf::new(
                "token",
                LookupOp::Eq,
                FilterValue::String("x".into()),
            ))
        });
        let exists = Condition::Expr(Exists::new(inner).as_expr());
        assert_encrypted(
            check_queryset(&vault_qs(exists)),
            "token",
            OperandUse::Predicate,
        );
        // An inner column shadows an outer one of the same name.
        let shadowing: QuerySet<Entry> =
            QuerySet::new().filter(|_| field::<Entry, String>("note").eq("x".to_string()));
        let fine = Condition::Expr(Exists::new(shadowing).as_expr());
        assert_eq!(check_queryset(&vault_qs(fine)), Ok(()));
        // A correlated outer reference to an encrypted column is refused.
        let correlated: QuerySet<Entry> = QuerySet::new().filter_expr(|_| {
            crate::expr::subquery::__macro_support::__make_outer_ref::<Vault, String>("token")
                .as_expr()
                .eq(field::<Entry, String>("note").as_expr())
        });
        let outer = Condition::Expr(Exists::new(correlated).as_expr());
        assert_encrypted(
            check_queryset(&vault_qs(outer)),
            "token",
            OperandUse::Predicate,
        );
    }

    #[test]
    fn references_fold_case_like_unquoted_sql() {
        // `TOKEN` and `VAULTS.Token` reach the column `token` once
        // PostgreSQL folds the unquoted identifiers.
        let bare = field::<Vault, String>("TOKEN").eq("plain".to_string());
        assert_encrypted(
            check_queryset(&vault_qs(bare)),
            "token",
            OperandUse::Predicate,
        );
        let qualified = Condition::Leaf(Leaf::new(
            "VAULTS.Token",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        assert_encrypted(
            check_queryset(&vault_qs(qualified)),
            "token",
            OperandUse::Predicate,
        );
        let ordering: QuerySet<Vault> =
            QuerySet::new().order_by(|_| field::<Vault, String>("Secret").asc());
        assert_encrypted(check_queryset(&ordering), "secret", OperandUse::Ordering);
        let target: UpdateAssignment<Vault> = field::<Vault, Vec<u8>>("TOKEN").set(vec![1]);
        assert_encrypted(
            check_assignments(&OperandScope::of::<Vault>(), &[target]),
            "token",
            OperandUse::Assignment,
        );
        // A null test keeps its exemption under any spelling.
        let null = field::<Vault, Option<String>>("Token").is_null();
        assert_eq!(check_queryset(&vault_qs(null)), Ok(()));
    }

    #[test]
    fn qualified_references_resolve_through_their_table() {
        let own = Condition::Leaf(Leaf::new(
            "vaults.token",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        assert_encrypted(
            check_queryset(&vault_qs(own)),
            "token",
            OperandUse::Predicate,
        );
        let plain = Condition::Leaf(Leaf::new(
            "vaults.label",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        assert_eq!(check_queryset(&vault_qs(plain)), Ok(()));
        let elsewhere = Condition::Leaf(Leaf::new(
            "department.name",
            LookupOp::Eq,
            FilterValue::String("x".into()),
        ));
        assert!(matches!(
            check_queryset(&vault_qs(elsewhere)),
            Err(ProtectedOperandError::UnresolvedColumn {
                reference: "department.name",
                ..
            })
        ));
        // A bare name no table declares is refused; a qualified name must
        // name a declared column too.
        let alias = Condition::Leaf(Leaf::new("total_spend", LookupOp::Gt, FilterValue::I64(1)));
        assert!(matches!(
            check_queryset(&vault_qs(alias)),
            Err(ProtectedOperandError::UnknownColumn {
                reference: "total_spend",
                usage: OperandUse::Predicate,
                ..
            })
        ));
        let missing = Condition::Leaf(Leaf::new(
            "vaults.total_spend",
            LookupOp::Gt,
            FilterValue::I64(1),
        ));
        assert!(matches!(
            check_queryset(&vault_qs(missing)),
            Err(ProtectedOperandError::UnknownColumn {
                reference: "vaults.total_spend",
                ..
            })
        ));
    }

    #[test]
    #[should_panic(expected = "order column")]
    fn the_hidden_ordering_constructor_refuses_sql_text() {
        let _ = OrderExpr::__from_macro_column(
            "token desc, label",
            crate::query::Direction::Asc,
            crate::query::NullsOrder::Default,
        );
    }

    /// PostgreSQL reads a double-quoted part exactly and an unquoted one
    /// folded to lowercase, and a column reference may name the relation's
    /// schema and catalog too: each spelling resolves to the column it
    /// names, and a quoted part no generated name folds to names nothing.
    #[test]
    fn quoted_and_schema_qualified_references_resolve_to_their_columns() {
        let scope = OperandScope::of::<Vault>();
        let grouping = |reference| check_column(&scope, reference, OperandUse::Grouping);
        for plain in [
            "\"label\"",
            "vaults.\"label\"",
            "\"vaults\".label",
            "VAULTS.\"label\"",
            "public.vaults.label",
            "\"public\".\"vaults\".\"label\"",
            "djogi_test.public.vaults.label",
        ] {
            assert_eq!(grouping(plain), Ok(()), "{plain}");
        }
        for encrypted in [
            "\"token\"",
            "vaults.\"token\"",
            "public.vaults.token",
            "\"public\".vaults.\"token\"",
        ] {
            assert_encrypted(grouping(encrypted), "token", OperandUse::Grouping);
        }
        for unknown in [
            "\"TOKEN\"",
            "\"Label\"",
            "vaults.\"Token\"",
            "\"lab\"\"el\"",
        ] {
            assert!(
                matches!(
                    grouping(unknown),
                    Err(ProtectedOperandError::UnknownColumn { .. })
                ),
                "{unknown}"
            );
        }
        assert!(matches!(
            grouping("\"Vaults\".label"),
            Err(ProtectedOperandError::UnresolvedColumn { .. })
        ));
        // A schema qualifies a table the statement reads under its own name,
        // never an alias.
        let aliased = OperandScope::new(
            Vault::__djogi_table_storage(),
            vec![Relation::model_as::<Vault>("l")],
            FieldNames::Bare,
        );
        assert_eq!(
            check_column(&aliased, "l.label", OperandUse::Grouping),
            Ok(())
        );
        assert!(matches!(
            check_column(&aliased, "public.l.label", OperandUse::Grouping),
            Err(ProtectedOperandError::UnresolvedColumn { .. })
        ));
        // … even an alias that spells the table's own name: `FROM vaults AS
        // vaults` hides `public.vaults` as any alias does.
        let same_spelling = OperandScope::new(
            Vault::__djogi_table_storage(),
            vec![Relation::model_as::<Vault>("vaults")],
            FieldNames::Bare,
        );
        assert_eq!(
            check_column(&same_spelling, "vaults.label", OperandUse::Grouping),
            Ok(())
        );
        assert!(matches!(
            check_column(&same_spelling, "public.vaults.label", OperandUse::Grouping),
            Err(ProtectedOperandError::UnresolvedColumn { .. })
        ));
        // The builder does not know which schema or database a table is in,
        // so it resolves the relation part and leaves the schema and catalog
        // parts to PostgreSQL, which refuses a reference they do not hold.
        for left_to_postgres in [
            "missing_schema.vaults.label",
            "other_database.public.vaults.label",
        ] {
            assert_eq!(
                check_column(&scope, left_to_postgres, OperandUse::Grouping),
                Ok(()),
                "{left_to_postgres}"
            );
        }
        assert_encrypted(
            check_column(&scope, "missing_schema.vaults.token", OperandUse::Grouping),
            "token",
            OperandUse::Grouping,
        );
        // Whitespace may surround a qualification dot, as between any two
        // SQL tokens; a doubled quote counts as the one byte it stands for.
        for plain in [
            "vaults . label",
            "vaults\t.\n\"label\"",
            "public .vaults. label",
        ] {
            assert_eq!(grouping(plain), Ok(()), "{plain:?}");
        }
        assert_encrypted(
            grouping("public . vaults . token"),
            "token",
            OperandUse::Grouping,
        );
        let long_schema: &'static str =
            Box::leak(format!("\"{}\"\"\".vaults.label", "a".repeat(62)).into_boxed_str());
        assert_eq!(
            grouping(long_schema),
            Ok(()),
            "a 63-byte quoted schema name"
        );
    }

    /// PostgreSQL reads whitespace around a reference as the space between
    /// tokens, and a `U&"..."` identifier as the quoted name its escapes
    /// spell — `\XXXX` and `\+XXXXXX` code points, a surrogate pair as the
    /// one code point it encodes, `\\` as a backslash — measured once
    /// decoded: each such spelling resolves to the column it names, and a
    /// decoded name no generated name folds to names nothing.
    #[test]
    fn padded_and_unicode_escaped_references_resolve_to_their_columns() {
        let scope = OperandScope::of::<Vault>();
        let grouping = |reference| check_column(&scope, reference, OperandUse::Grouping);
        for plain in [
            " label ",
            "\t\n\r\x0b\x0clabel\x0c",
            "  vaults . label\n",
            "U&\"label\"",
            "u&\"label\"",
            "U&\"l\\0061bel\"",
            "U&\"l\\+000061bel\"",
            "U&\"vaults\".U&\"label\"",
            "public.U&\"vaults\" . label",
            " U&\"label\" ",
        ] {
            assert_eq!(grouping(plain), Ok(()), "{plain:?}");
        }
        for encrypted in [
            " token",
            "token\t",
            "U&\"token\"",
            "u&\"t\\006Fken\"",
            "U&\"t\\+00006fken\"",
            "vaults.U&\"token\"",
            "U&\"vaults\" . U&\"tok\\0065n\"",
        ] {
            assert_encrypted(grouping(encrypted), "token", OperandUse::Grouping);
        }
        // 63 bytes once decoded, from a longer escaped spelling.
        let decoded_63: &'static str =
            Box::leak(format!("U&\"{}\"", "\\0061".repeat(63)).into_boxed_str());
        for unknown in [
            "U&\"\\0054OKEN\"",
            "U&\"tok\\00E9n\"",
            "U&\"\\D83D\\DE00\"",
            "U&\"tok\\\\en\"",
            "U&\"to\"\"ken\"",
            decoded_63,
        ] {
            assert!(
                matches!(
                    grouping(unknown),
                    Err(ProtectedOperandError::UnknownColumn { .. })
                ),
                "{unknown:?}"
            );
        }
    }

    /// PostgreSQL gives every physical table its system columns, whatever
    /// the table declares, and they are plain; a derived relation — a CTE,
    /// a subquery, a `VALUES` list — exposes none. Bare, qualified and
    /// Unicode-escaped spellings all name them.
    #[test]
    fn system_columns_are_plain_on_physical_tables_only() {
        let usage = OperandUse::Grouping;
        let own = OperandScope::of::<Vault>();
        for name in [
            "tableoid",
            "ctid",
            "xmin",
            "xmax",
            "cmin",
            "cmax",
            "TableOid",
            "vaults.tableoid",
            "public.vaults.ctid",
            "U&\"tableoid\"",
            "u&\"t\\0061bleoid\"",
            "vaults . U&\"ctid\"",
        ] {
            assert_eq!(check_column(&own, name, usage), Ok(()), "{name}");
        }
        // Under an alias the table still has them.
        let aliased = OperandScope::new(
            Vault::__djogi_table_storage(),
            vec![Relation::model_as::<Vault>("t")],
            FieldNames::Bare,
        );
        assert_eq!(check_column(&aliased, "t.ctid", usage), Ok(()));
        let unknown = |result: Result<(), ProtectedOperandError>| {
            matches!(result, Err(ProtectedOperandError::UnknownColumn { .. }))
        };
        // A quoted name keeps its case: `"TABLEOID"` is no system column.
        assert!(unknown(check_column(&own, "\"TABLEOID\"", usage)));
        // A derived relation and a VALUES list expose none of them.
        let vault = Vault::__djogi_table_storage();
        let derived = OperandScope::new(
            vault,
            vec![Relation::derived(
                "u",
                vault,
                &["id", "label", "token", "secret"],
                Vec::new(),
            )],
            FieldNames::Bare,
        );
        assert!(unknown(check_column(&derived, "tableoid", usage)));
        assert!(unknown(check_column(&derived, "u.ctid", usage)));
        let beside_values = OperandScope::new(
            vault,
            vec![
                Relation::model_as::<Vault>("t"),
                Relation::values("w", vec!["score"]),
            ],
            FieldNames::Bare,
        );
        assert!(unknown(check_column(&beside_values, "w.xmin", usage)));
        // Two physical tables of one level both have them: ambiguous.
        let pair = OperandScope::new(
            vault,
            vec![
                Relation::model_as::<Vault>("l"),
                Relation::model_as::<Entry>("r"),
            ],
            FieldNames::Bare,
        );
        assert!(matches!(
            check_column(&pair, "tableoid", usage),
            Err(ProtectedOperandError::AmbiguousColumn { .. })
        ));
        assert_eq!(check_column(&pair, "r.tableoid", usage), Ok(()));
    }

    /// A UTF-16 surrogate pair written as two escapes, in the four- or
    /// six-digit form or one of each, decodes to the one code point it
    /// encodes; a pair out of order or broken by another character is
    /// refused.
    #[test]
    fn a_surrogate_pair_decodes_to_its_code_point() {
        for body in [
            "\\D83D\\DE00",
            "\\+00D83D\\+00DE00",
            "\\D83D\\+00DE00",
            "\\+00D83D\\DE00",
        ] {
            assert_eq!(
                decode_unicode_escapes(body).as_deref(),
                Some("\u{1F600}"),
                "{body}"
            );
        }
        assert_eq!(decode_unicode_escapes("a\\0062c").as_deref(), Some("abc"));
        assert_eq!(decode_unicode_escapes("\\\\").as_deref(), Some("\\"));
        for body in ["\\DE00\\D83D", "\\D83Dx\\DE00", "\\D83D\\0041"] {
            assert_eq!(decode_unicode_escapes(body), None, "{body}");
        }
    }

    /// An unquoted part is read with PostgreSQL's lexer rule — a letter, an
    /// underscore or a non-ASCII character, then those, digits or dollar
    /// signs, at most 63 bytes — and anything else is not a column name.
    #[test]
    fn references_read_postgres_unquoted_identifiers() {
        for reference in [
            "tenant$1.orders.status",
            "café.orders.status",
            "ÉCOLE.orders.status",
        ] {
            let parsed = parse_reference(reference).unwrap_or_else(|| panic!("{reference}"));
            assert!(parsed.schema_qualified, "{reference}");
            assert!(
                matches!(parsed.qualifier, Some(Part::Name(ref q)) if q == "orders"),
                "{reference}"
            );
            assert!(
                matches!(parsed.column, Part::Name(ref c) if c == "status"),
                "{reference}"
            );
        }
        let fits = format!("{}é", "a".repeat(61));
        assert_eq!(fits.len(), 63);
        assert!(parse_reference(&fits).is_some());
        let over = format!("{}é", "a".repeat(62));
        assert_eq!(over.len(), 64);
        assert!(parse_reference(&over).is_none());
        assert!(parse_reference(&"b".repeat(64)).is_none());
        for refused in [
            "$1",
            "1abc",
            "a-b",
            "a/*x*/",
            "a--x",
            "a\0b",
            "U&\"a\" UESCAPE '!'",
        ] {
            assert!(parse_reference(refused).is_none(), "{refused:?}");
        }
    }

    /// A statement that can see no column encrypted at rest — at any query
    /// level, in any relation, CTE declaration or lateral outer relation —
    /// leaves a name it cannot classify to PostgreSQL: an unknown,
    /// unresolved or ambiguous name there cannot be an encrypted column.
    /// Once an encrypted column is visible, the same names are refused. Text
    /// that is not a column name is refused either way.
    #[test]
    fn names_a_plain_statement_cannot_classify_are_left_to_postgres() {
        use crate::expr::subquery::__macro_support::__make_outer_ref;
        let plain = OperandScope::of::<Entry>();
        let encrypted = OperandScope::of::<Vault>();
        // Two plain relations of one level exposing `note`, and the same
        // pair with an encrypted table beside them.
        let both_plain = OperandScope::new(
            Entry::__djogi_table_storage(),
            vec![
                Relation::model_as::<Entry>("l"),
                Relation::model_as::<Entry>("r"),
            ],
            FieldNames::Bare,
        );
        let beside_encrypted = OperandScope::new(
            Entry::__djogi_table_storage(),
            vec![
                Relation::model_as::<Entry>("l"),
                Relation::model_as::<Entry>("r"),
                Relation::model_as::<Vault>("v"),
            ],
            FieldNames::Bare,
        );
        let usage = OperandUse::Ordering;
        for (scope, name) in [
            (&plain, "no_such_column"),
            (&plain, "entries.no_such_column"),
            (&plain, "elsewhere.note"),
            (&plain, "\"NOTE\""),
            (&both_plain, "note"),
        ] {
            assert_eq!(check_column(scope, name, usage), Ok(()), "{name}");
        }
        let refused = |result: Result<(), ProtectedOperandError>| {
            matches!(
                result,
                Err(ProtectedOperandError::UnknownColumn { .. }
                    | ProtectedOperandError::UnresolvedColumn { .. }
                    | ProtectedOperandError::AmbiguousColumn { .. })
            )
        };
        for (scope, name) in [
            (&encrypted, "no_such_column"),
            (&encrypted, "vaults.no_such_column"),
            (&encrypted, "elsewhere.label"),
            (&encrypted, "\"LABEL\""),
            (&beside_encrypted, "note"),
        ] {
            assert!(refused(check_column(scope, name, usage)), "{name}");
        }
        // An encrypted relation anywhere the name could reach decides: an
        // enclosing query level, a CTE declaration, a proxy's physical table
        // (which keeps its owner's encrypted columns), a derived relation
        // drawn from such a table, or a relation that cannot be classified.
        let inner = |outer: Vec<Relation>| {
            OperandScope::new(Entry::__djogi_table_storage(), outer, FieldNames::Bare)
                .with_inner_level(vec![Relation::model::<Entry>()], FieldNames::Bare)
        };
        let vault = Vault::__djogi_table_storage();
        let sensitive = [
            ("enclosing level", inner(vec![Relation::model::<Vault>()])),
            (
                "CTE declaration",
                plain.clone().with_ctes(vec![CteDeclaration::new(
                    "vault_rows",
                    vault,
                    &["id", "label"],
                    Vec::new(),
                )]),
            ),
            ("proxy table", OperandScope::of::<VaultLabel>()),
            (
                "derived relation",
                inner(vec![Relation::derived(
                    "l",
                    vault,
                    &["id", "label"],
                    Vec::new(),
                )]),
            ),
            (
                "unclassifiable relation",
                inner(vec![Relation::opaque("x")]),
            ),
        ];
        for (shape, scope) in &sensitive {
            assert!(
                refused(check_column(scope, "no_such_column", usage)),
                "{shape}"
            );
        }
        // A VALUES list holds bound values only.
        let beside_values = inner(vec![Relation::values("w", vec!["score"])]);
        assert_eq!(
            check_column(&beside_values, "no_such_column", usage),
            Ok(())
        );
        // Not a column name: refused whatever the statement can see.
        for scope in [&plain, &encrypted] {
            assert!(
                matches!(
                    check_column(scope, "(SELECT token FROM vaults)", usage),
                    Err(ProtectedOperandError::InvalidReference { .. })
                ),
                "a subquery"
            );
        }
        // An outer reference built for a plain model may name a column that
        // model's table does not declare; one built for a model with an
        // encrypted column may not.
        let outer = |reference: Expr<bool>, scope: &OperandScope| {
            check_expr(scope, &reference.node, OperandUse::Predicate)
        };
        let unknown_plain_owner = || {
            __make_outer_ref::<Entry, String>("no_such_column")
                .as_expr()
                .eq(Expr::literal("x".to_string()))
        };
        assert_eq!(outer(unknown_plain_owner(), &plain), Ok(()));
        let unknown_encrypted_owner = __make_outer_ref::<Vault, String>("no_such_column")
            .as_expr()
            .eq(Expr::literal("x".to_string()));
        assert!(refused(outer(unknown_encrypted_owner, &plain)));
    }

    /// Every spelling PostgreSQL could resolve to a column without matching
    /// a declared name — an empty or unterminated quoted name, expressions,
    /// casts, comments, a name it would truncate, more than four parts — and
    /// every `U&"..."` spelling PostgreSQL refuses or that this reader does
    /// not decode — an invalid escape, a zero or out-of-range code point, an
    /// unpaired surrogate, a `UESCAPE` clause — fails closed, and the
    /// refusal never repeats the text.
    #[test]
    fn references_that_are_not_plain_identifiers_are_refused() {
        let scope = OperandScope::of::<Vault>();
        let truncated: &'static str = Box::leak(format!("{}x", "a".repeat(63)).into_boxed_str());
        let decoded_64: &'static str =
            Box::leak(format!("U&\"{}\"", "\\0061".repeat(64)).into_boxed_str());
        let unicode_64: &'static str =
            Box::leak(format!("U&\"{}\"", "a".repeat(64)).into_boxed_str());
        for reference in [
            "   ",
            "\"\"",
            "\"token",
            "\"token\"x",
            "x\"token\"",
            "lower(token)",
            "token::text",
            "(token)",
            "token -- comment",
            "token/**/",
            "vaults .",
            "vaults ..token",
            "vaults.",
            ".token",
            "a.b.public.vaults.token",
            "1",
            "",
            "token,label",
            "token /* comment */",
            "vaults/**/.token",
            truncated,
            "U&\"\"",
            "U& \"token\"",
            "U&'token'",
            "U&\"token",
            "U&\"token\" UESCAPE '!'",
            "U&\"t!006Fken\" UESCAPE '!'",
            "U&\"\\006\"",
            "U&\"\\zzzz\"",
            "U&\"\\+00006\"",
            "U&\"\\\"",
            "U&\"tok\\en\"",
            "U&\"\\0000\"",
            "U&\"\\+000000\"",
            "U&\"\\+110000\"",
            "U&\"\\D800\"",
            "U&\"\\DC00\"",
            "U&\"\\D800x\"",
            "U&\"\\D800\\\\\"",
            "U&\"\\D800\\0041\"",
            "U&\"\\+00D800\\+00D800\"",
            decoded_64,
            unicode_64,
            // A zero byte in any quoted part — the column, the relation, the
            // schema or the catalog, ordinary or Unicode-escaped.
            "vaults.\"lab\0el\"",
            "\"vau\0lts\".label",
            "\"bad\0schema\".vaults.label",
            "\"cat\0alog\".public.vaults.label",
            "U&\"tok\0en\"",
            "public.U&\"vau\0lts\".label",
            "U&\"c\0at\".public.vaults.label",
        ] {
            for usage in [
                OperandUse::Grouping,
                OperandUse::Ordering,
                OperandUse::JoinKey,
            ] {
                let refused = check_column(&scope, reference, usage);
                assert_eq!(
                    refused,
                    Err(ProtectedOperandError::InvalidReference {
                        model: "Vault",
                        table: "vaults",
                        usage,
                    }),
                    "{reference:?}"
                );
            }
            let leaf = Condition::Leaf(Leaf::new(reference, LookupOp::Eq, FilterValue::I64(1)));
            assert!(
                matches!(
                    check_queryset(&vault_qs(leaf)),
                    Err(ProtectedOperandError::InvalidReference { .. })
                ),
                "{reference:?}"
            );
        }
        let text = ProtectedOperandError::InvalidReference {
            model: "Vault",
            table: "vaults",
            usage: OperandUse::Grouping,
        }
        .to_string();
        assert!(!text.contains("token"), "{text}");
    }

    #[test]
    fn ordering_and_distinct_keys_are_checked() {
        let ordered: QuerySet<Vault> =
            QuerySet::new().order_by(|_| field::<Vault, String>("token").asc());
        assert_encrypted(check_queryset(&ordered), "token", OperandUse::Ordering);
        let distinct: QuerySet<Vault> =
            QuerySet::new().distinct_on(|_| field::<Vault, String>("secret"));
        assert_encrypted(check_queryset(&distinct), "secret", OperandUse::DistinctKey);
    }

    #[test]
    fn assignments_refuse_encrypted_targets_and_sources() {
        let scope = OperandScope::of::<Vault>();
        let literal: UpdateAssignment<Vault> = field::<Vault, Vec<u8>>("token").set(vec![1, 2, 3]);
        assert_encrypted(
            check_assignments(&scope, &[literal]),
            "token",
            OperandUse::Assignment,
        );
        let cleared: UpdateAssignment<Vault> =
            field::<Vault, Option<String>>("token").set_optional(None);
        assert_encrypted(
            check_assignments(&scope, &[cleared]),
            "token",
            OperandUse::Assignment,
        );
        let copy: UpdateAssignment<Vault> =
            field::<Vault, String>("label").set_field(field::<Vault, String>("secret"));
        assert_encrypted(
            check_assignments(&scope, &[copy]),
            "secret",
            OperandUse::Expression,
        );
        let plain: UpdateAssignment<Vault> = field::<Vault, String>("label").set("x".to_string());
        assert_eq!(check_assignments(&scope, &[plain]), Ok(()));
    }

    #[test]
    fn grouping_aggregates_and_windows_are_checked() {
        let scope = OperandScope::of::<Vault>();
        assert_encrypted(
            field::<Vault, String>("token").__check_operands(&scope),
            "token",
            OperandUse::Grouping,
        );
        assert_encrypted(
            (
                field::<Vault, String>("label"),
                field::<Vault, String>("secret"),
            )
                .__check_operands(&scope),
            "secret",
            OperandUse::Grouping,
        );
        let counted = field::<Vault, String>("token").count();
        assert_encrypted(
            check_expr(&scope, &counted.node, OperandUse::Aggregate),
            "token",
            OperandUse::Aggregate,
        );
        // Counting rows reads no column, even with the token as the
        // placeholder argument.
        let rows = field::<Vault, String>("token").count_star();
        assert_eq!(
            check_expr(&scope, &rows.node, OperandUse::Aggregate),
            Ok(())
        );
        let windowed = field::<Vault, String>("label")
            .count()
            .over(|w| w.partition_by(field::<Vault, String>("token")));
        assert_encrypted(
            check_expr(&scope, &windowed.node, OperandUse::Aggregate),
            "token",
            OperandUse::Window,
        );
        assert_encrypted(
            check_column(&scope, "secret", OperandUse::JoinKey),
            "secret",
            OperandUse::JoinKey,
        );
    }

    /// `l` and `r` of a cross join of `L` with `R`.
    fn pair<L: Model, R: Model>() -> crate::query::joined::JoinedQuerySet<L, R> {
        QuerySet::<L>::new().cross_join_with(QuerySet::<R>::new())
    }

    #[test]
    fn pair_scopes_resolve_a_bare_name_on_the_one_side_that_declares_it() {
        use crate::query::joined::PairShape;
        let scope = pair::<Entry, Vault>().pair_scope(PairShape::Rows);
        assert_encrypted(
            check_column(&scope, "token", OperandUse::Aggregate),
            "token",
            OperandUse::Aggregate,
        );
        let reversed = pair::<Vault, Entry>().pair_scope(PairShape::Rows);
        assert_encrypted(
            check_column(&reversed, "token", OperandUse::Aggregate),
            "token",
            OperandUse::Aggregate,
        );
        assert_eq!(check_column(&scope, "note", OperandUse::Aggregate), Ok(()));
        assert_encrypted(
            check_column(&scope, "r.token", OperandUse::Aggregate),
            "token",
            OperandUse::Aggregate,
        );
        assert_eq!(
            check_column(&scope, "l.note", OperandUse::Aggregate),
            Ok(())
        );
    }

    /// A queryset on `M` comparing its `note` with the bare outer reference
    /// `column` of `Vault`.
    fn note_compared_with_outer_vault<M: Model>(column: &'static str) -> QuerySet<M> {
        QuerySet::new().filter_expr(move |_| {
            crate::expr::subquery::__macro_support::__make_outer_ref::<Vault, String>(column)
                .as_expr()
                .eq(field::<M, String>("note").as_expr())
        })
    }

    #[test]
    fn pair_sides_keep_their_own_names_and_resolve_outer_names_on_either_side() {
        use crate::query::joined::{PairShape, PairSide};
        let right = pair::<Vault, Entry>().side_scope(PairSide::Right, PairShape::Rows);
        // The statement qualifies a side's own names with its alias, so they
        // resolve on that side only — and an error names that side.
        assert_eq!(check_column(&right, "note", OperandUse::Predicate), Ok(()));
        match check_column(&right, "label", OperandUse::Predicate) {
            Err(ProtectedOperandError::UnknownColumn {
                model: "Entry",
                reference: "label",
                ..
            }) => {}
            other => panic!("a left-only name is not a right-side column: {other:?}"),
        }
        // An outer reference's bare name resolves to the side declaring it:
        // a plain left column is accepted, an encrypted one refused.
        assert_eq!(
            check_queryset_in(&right, &note_compared_with_outer_vault::<Entry>("label")),
            Ok(())
        );
        assert_encrypted(
            check_queryset_in(&right, &note_compared_with_outer_vault::<Entry>("token")),
            "token",
            OperandUse::Predicate,
        );
        // Qualified names resolve through either alias.
        assert_eq!(
            check_column(&right, "L.label", OperandUse::Predicate),
            Ok(())
        );
        assert_encrypted(
            check_column(&right, "l.secret", OperandUse::Predicate),
            "secret",
            OperandUse::Predicate,
        );
        // The left side mirrors it.
        let left = pair::<Vault, Entry>().side_scope(PairSide::Left, PairShape::Rows);
        assert_encrypted(
            check_column(&left, "token", OperandUse::Predicate),
            "token",
            OperandUse::Predicate,
        );
        match check_column(&left, "note", OperandUse::Predicate) {
            Err(ProtectedOperandError::UnknownColumn {
                model: "Vault",
                reference: "note",
                ..
            }) => {}
            other => panic!("a right-only name is not a left-side column: {other:?}"),
        }
    }

    /// `plain_tokens`: a `token` column stored as plain bytes.
    static PLAIN_TOKEN_COLUMNS: [StorageColumn; 2] = [
        StorageColumn::new("id", None, false),
        StorageColumn::new("token", None, true),
    ];
    fake_storage_model!(PlainToken, "plain_tokens", PLAIN_TOKEN_COLUMNS);

    #[test]
    fn an_outer_name_both_joined_sides_declare_is_ambiguous() {
        use crate::query::joined::{PairShape, PairSide};
        // The outer reference is built for `PlainToken`, whose `token` is
        // plain, but the other side declares `token` too: PostgreSQL finds
        // the bare name on both sides and refuses it as ambiguous, so it is
        // refused before any SQL is built.
        let right = pair::<Vault, PlainToken>().side_scope(PairSide::Right, PairShape::Rows);
        let qs: QuerySet<PlainToken> = QuerySet::new().filter_expr(|_| {
            crate::expr::subquery::__macro_support::__make_outer_ref::<PlainToken, Vec<u8>>("token")
                .as_expr()
                .eq(field::<PlainToken, Vec<u8>>("id").as_expr())
        });
        assert!(
            matches!(
                check_queryset_in(&right, &qs),
                Err(ProtectedOperandError::AmbiguousColumn {
                    reference: "token",
                    usage: OperandUse::Predicate,
                    ..
                })
            ),
            "{:?}",
            check_queryset_in(&right, &qs)
        );
        // Alone, the same reference names a plain column.
        assert_eq!(check_queryset(&qs), Ok(()));
    }

    #[test]
    fn a_subquerys_bare_name_keeps_its_outer_levels_ambiguity() {
        use crate::expr::subquery::Exists;
        use crate::query::joined::{PairShape, PairSide};
        // `entries` has no `token`, so inside the subquery the bare name
        // resolves in the enclosing level — where both pair sides declare
        // it, so PostgreSQL refuses it as ambiguous instead of picking one.
        let left = pair::<Vault, PlainToken>().side_scope(PairSide::Left, PairShape::Rows);
        let missing_inside = |op| {
            let inner: QuerySet<Entry> = QuerySet::new().filter(move |_| {
                Condition::Leaf(Leaf::new("token", op, FilterValue::String("x".into())))
            });
            vault_qs(Condition::Expr(Exists::new(inner).as_expr()))
        };
        assert!(
            matches!(
                check_queryset_in(&left, &missing_inside(LookupOp::Eq)),
                Err(ProtectedOperandError::AmbiguousColumn {
                    reference: "token",
                    ..
                })
            ),
            "{:?}",
            check_queryset_in(&left, &missing_inside(LookupOp::Eq))
        );
        // A null test does not settle the ambiguity either.
        assert!(matches!(
            check_queryset_in(&left, &missing_inside(LookupOp::IsNull)),
            Err(ProtectedOperandError::AmbiguousColumn { .. })
        ));
        // A column the subquery's own table declares shadows both sides.
        let shadowed: QuerySet<Entry> =
            QuerySet::new().filter(|_| field::<Entry, String>("note").eq("x".to_string()));
        assert_eq!(
            check_queryset_in(
                &left,
                &vault_qs(Condition::Expr(Exists::new(shadowed).as_expr()))
            ),
            Ok(())
        );
        // An encrypted column the subquery's table declares is refused there.
        let inner_encrypted: QuerySet<Vault> =
            QuerySet::new().filter(|_| field::<Vault, String>("secret").eq("x".to_string()));
        let scope = pair::<Entry, PlainToken>().side_scope(PairSide::Left, PairShape::Rows);
        let outer: QuerySet<Entry> = QuerySet::new()
            .filter(move |_| Condition::Expr(Exists::new(inner_encrypted).as_expr()));
        assert_encrypted(
            check_queryset_in(&scope, &outer),
            "secret",
            OperandUse::Predicate,
        );
    }

    #[test]
    fn errors_name_structure_and_never_a_value() {
        let err = check_queryset(&vault_qs(
            field::<Vault, String>("token").eq("canary-plaintext".to_string()),
        ))
        .expect_err("refused");
        let text = format!("{err} {err:?}");
        assert!(
            !text.contains("canary-plaintext"),
            "the refusal formats the operand's value"
        );
        assert!(
            text.contains("`token`") && text.contains("`vaults`"),
            "{text}"
        );
    }

    // ── Debug output carries no query value ─────────────────────────────

    const CANARY: &str = "canary-7f3a-secret";
    const CANARY_INT: i64 = 424_242_424;

    /// A failure names `label`, never the rendering that carried a canary.
    fn assert_redacted(label: &str, debug: String) {
        assert!(!debug.contains(CANARY), "{label} leaked the canary");
        assert!(
            !debug.contains(&CANARY_INT.to_string()),
            "{label} leaked the numeric canary"
        );
    }

    fn both(value: &impl std::fmt::Debug) -> String {
        format!("{value:?}\n{value:#?}")
    }

    #[test]
    fn debug_output_of_filters_carries_no_values() {
        use crate::expr::node::ExprNode;
        let token = field::<Vault, String>("label");
        let qs: QuerySet<Vault> = QuerySet::new()
            .filter(|_| token.eq(CANARY.to_string()))
            .filter(|_| token.in_list([CANARY.to_string()]))
            .filter(|_| token.contains(CANARY))
            .filter(|_| token.regex(CANARY))
            .filter(|_| field::<Vault, i64>("id").between(CANARY_INT, CANARY_INT))
            .filter(|_| {
                FilterClause::from_lookup("label", Lookup::Eq(CANARY.to_string())).into_condition()
            })
            .filter(|_| Condition::Expr(Expr::literal(CANARY.to_string()).eq(token.as_expr())))
            .filter(|_| {
                Condition::Expr(Expr::from_node(ExprNode::TsMatch {
                    column: "search",
                    dictionary: "english",
                    query_text: CANARY.to_string(),
                }))
            })
            .filter(|_| field::<Vault, Vec<String>>("tags").contains(&[CANARY.to_string()]))
            .filter_struct(Q::<Vault>::Ilike(token, CANARY.to_string()))
            .filter_struct(Q::<Vault>::Regex(token, CANARY.to_string(), true));
        assert_redacted("QuerySet", both(&qs));
        assert_redacted(
            "Lookup",
            both(&Lookup::Between(CANARY.to_string(), CANARY.to_string())),
        );
        assert_redacted(
            "RawSqlFragment",
            both(&Condition::__from_raw_sql_fragment(
                "label = 'canary-7f3a-secret'",
            )),
        );
        assert_redacted(
            "FilterValue list",
            both(&FilterValue::List(vec![FilterValue::I64(CANARY_INT)])),
        );
    }

    #[test]
    fn debug_output_of_mutations_and_aggregates_carries_no_values() {
        let label = field::<Vault, String>("label");
        let stmt = QuerySet::<Vault>::new()
            .filter(|_| label.eq(CANARY.to_string()))
            .update(|_| {
                vec![
                    label.set(CANARY.to_string()),
                    label.set_expr(Expr::literal(CANARY.to_string())),
                    field::<Vault, i64>("id").increment(CANARY_INT),
                ]
            });
        assert_redacted("UpdateStmt", both(&stmt));
        let joined = label.string_agg(CANARY);
        assert_redacted("AggregateExpr", both(&joined));
        let interval = Expr::<time::Duration>::literal(time::Duration::microseconds(CANARY_INT));
        assert_redacted("interval literal", both(&interval));
    }
}
