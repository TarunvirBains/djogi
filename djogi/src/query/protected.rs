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
//! Every query terminal validates its complete operation — filter,
//! ordering, distinct keys, assignments, grouping keys, aggregates, join
//! keys and subqueries — before it builds SQL, sets the tenant, or returns
//! early for an empty input or a [`QuerySet::none`](crate::query::QuerySet::none)
//! queryset, and the `WHERE` emitter checks the filter again as it renders
//! it. A rejected operation fails with
//! [`DjogiError::ProtectedOperand`](crate::DjogiError::ProtectedOperand) and
//! sends nothing to the database.
//!
//! # Resolving a reference
//!
//! Column references are resolved the way PostgreSQL resolves the SQL they
//! are emitted into, against the query's scope: every table of the statement
//! the reference is rendered into — the model the query runs on and,
//! depending on the statement, the outer relation of a lateral join, the
//! other side of a pair join, the children `select_related` joins, the
//! region `group_by_region` joins or a `MERGE` source — and, inside a
//! subquery, the subquery's model nested within them. A terminal validates
//! its operation in that scope, and the `WHERE` emitter re-checks the filter
//! in the same scope as it renders it, so the two accept exactly the same
//! references. Generated SQL names columns, tables and aliases unquoted, and
//! PostgreSQL folds an unquoted identifier's ASCII letters to lowercase, so
//! every name compares ASCII case-insensitively: `TOKEN` refers to the
//! column `token`.
//!
//! - Every reference must have the shape generated SQL addresses unquoted:
//!   a name — an ASCII letter or underscore followed by ASCII letters,
//!   digits or underscores, at most 63 bytes — optionally qualified by one
//!   such name. Anything else (whitespace, quotes, an expression, a cast, a
//!   comment, a longer name PostgreSQL would truncate) is SQL text, not a
//!   column name, and fails closed with
//!   [`ProtectedOperandError::InvalidReference`]: PostgreSQL could resolve
//!   it to a column the comparison below never saw. Arbitrary SQL belongs
//!   on the raw SQL surface.
//! - A bare name resolves as the statement renders it. A column name of the
//!   query's own model that the statement qualifies with its table or alias
//!   (a pair side, a query rendered with `select_related` or
//!   `group_by_region` joins, a `MERGE` target) resolves there only. Any
//!   other bare name resolves innermost-first — the first table in scope
//!   that declares the column decides its classification — and among tables
//!   joined at one level, where PostgreSQL requires a single declaring
//!   table, it is checked against every table that declares it, an
//!   encrypted declaration first. A name no table in scope declares fails
//!   closed with [`ProtectedOperandError::UnknownColumn`]: every operand the
//!   typed surface builds names a declared column, and a synthetic column a
//!   table physically holds — the tsvector `#[model(fts = ...)]` generates —
//!   is listed among the table's columns.
//! - A qualified name (`table.column`, or `alias.column`) resolves through
//!   the table or alias it names, and the column must be one that table
//!   declares. A qualifier naming nothing in scope fails closed with
//!   [`ProtectedOperandError::UnresolvedColumn`]: the reference cannot be
//!   classified, so it is not trusted.
//! - An outer reference carries the model it was built for and is
//!   classified against that model's table as well; it must name a column
//!   of that table. Its name is rendered bare, so it is also classified
//!   where PostgreSQL resolves it, which can be any table in scope — the
//!   outer relation of a lateral join, the other side of a pair join, a
//!   joined child or region.
//!
//! A table's classification comes from its `#[model]` storage record —
//! for a proxy, its storage owner's full column set — so a column the
//! queried model does not itself map is still known to be encrypted.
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
    /// An `ORDER BY` key.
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
    /// A qualified column reference names a table or alias outside the
    /// query, so whether it is encrypted cannot be established.
    #[error(
        "column reference `{reference}` used as {usage} in a query on `{model}` (table \
         `{table}`) names a table outside the query, so its at-rest classification \
         cannot be checked"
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
    /// so what PostgreSQL would resolve it to cannot be classified.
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
    /// A column reference is not a plain, optionally qualified identifier,
    /// so it is SQL text PostgreSQL could resolve to any column. The text is
    /// not repeated: it can carry anything.
    #[error(
        "a column reference used as {usage} in a query on `{model}` (table `{table}`) is not \
         a plain identifier — an ASCII letter or underscore followed by ASCII letters, digits \
         or underscores, at most 63 bytes, optionally qualified by one such name — so it \
         cannot be classified; SQL text belongs on the raw SQL surface"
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

/// One table in a query's scope.
#[derive(Debug, Clone, Copy)]
struct Frame {
    storage: TableStorage,
    /// The alias the statement names the table by, besides its table name.
    alias: Option<Alias>,
}

impl Frame {
    /// A table the statement names by its table name only.
    const fn table(storage: TableStorage) -> Self {
        Self {
            storage,
            alias: None,
        }
    }

    /// A table the statement names by `alias`.
    const fn aliased(storage: TableStorage, alias: Alias) -> Self {
        Self {
            storage,
            alias: Some(alias),
        }
    }

    /// Whether `qualifier` names this table or its alias. Qualifiers are
    /// emitted unquoted, so they compare ASCII case-insensitively.
    fn is_named(&self, qualifier: &str) -> bool {
        self.storage.is_named(qualifier) || self.alias.is_some_and(|alias| alias.spells(qualifier))
    }
}

/// The alias a statement gives a table: a fixed name (`l`, `tgt`), or a
/// fixed prefix followed by a column name (`rel_<column>`, the alias of a
/// child `select_related` joins).
#[derive(Debug, Clone, Copy)]
struct Alias {
    prefix: &'static str,
    name: &'static str,
}

impl Alias {
    const fn named(name: &'static str) -> Self {
        Self { prefix: "", name }
    }

    /// Whether `qualifier` spells this alias, compared the way PostgreSQL
    /// folds an unquoted identifier.
    fn spells(&self, qualifier: &str) -> bool {
        let (qualifier, prefix, name) = (
            qualifier.as_bytes(),
            self.prefix.as_bytes(),
            self.name.as_bytes(),
        );
        qualifier.len() == prefix.len() + name.len()
            && qualifier[..prefix.len()].eq_ignore_ascii_case(prefix)
            && qualifier[prefix.len()..].eq_ignore_ascii_case(name)
    }
}

/// How a name the statement renders unqualified resolves among the tables
/// in scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bare {
    /// Innermost table first, as PostgreSQL resolves names in nested
    /// queries.
    InnermostFirst,
    /// The tables are joined at one level — the two sides of a pair join,
    /// a query and the children `select_related` joins to it, a query and
    /// the region `group_by_region` joins to it, a `MERGE` target and its
    /// source — where PostgreSQL resolves an unqualified name to the one
    /// table that declares it. The name is checked against every table
    /// that declares it, an encrypted declaration first.
    EverySide,
}

/// The kind of column name a reference carries, which decides how the
/// statement renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    /// A column of the query's own model — a field handle, a filter
    /// clause, an ordering, grouping or distinct key. A statement that
    /// qualifies these names renders `<table or alias>.<column>`, so the
    /// name resolves only in that table ([`OperandScope::fields_in`]).
    Field,
    /// The name of an outer reference (`OuterRef::as_expr`), which every
    /// statement renders unqualified, so PostgreSQL resolves it among all
    /// the tables in scope.
    Unqualified,
}

/// The tables a query's column references can resolve to, outermost first:
/// every table of the statement the query's filter, ordering and keys are
/// rendered into, and inside a subquery the subquery's table nested within
/// them.
///
/// A terminal validates its operation in the scope of the statement it
/// builds, and the `WHERE` emitter re-checks the filter in that same scope
/// as it renders it, so the two accept exactly the same references.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct OperandScope {
    frames: Vec<Frame>,
    /// The table the statement qualifies the query's own column names with,
    /// when it qualifies them — a pair side's alias, a joined query's table,
    /// a `MERGE` target's alias. Such a name resolves only there. `None`
    /// when the statement renders them bare.
    fields_in: Option<usize>,
    /// The table of the model the query runs on, which an error that cannot
    /// name the column's own table names.
    subject: usize,
    bare: Bare,
}

impl OperandScope {
    /// The scope of a query on `T`.
    pub(crate) fn of<T: Model>() -> Self {
        Self::root(T::__djogi_table_storage())
    }

    /// The scope of a query on the table `storage` describes.
    pub(crate) fn root(storage: TableStorage) -> Self {
        Self {
            frames: vec![Frame::table(storage)],
            fields_in: None,
            subject: 0,
            bare: Bare::InnermostFirst,
        }
    }

    /// The two sides of a pair join of `L` (alias `left_alias`) with `R`
    /// (alias `right_alias`).
    fn pair_frames<L: Model, R: Model>(
        left_alias: &'static str,
        right_alias: &'static str,
    ) -> Vec<Frame> {
        vec![
            Frame::aliased(L::__djogi_table_storage(), Alias::named(left_alias)),
            Frame::aliased(R::__djogi_table_storage(), Alias::named(right_alias)),
        ]
    }

    /// The scope of an expression over a pair join of `L` (alias
    /// `left_alias`) with `R` (alias `right_alias`) — a pair aggregate or
    /// annotation built from either side's fields, whose names the
    /// statement renders bare, so each is checked against every side.
    pub(crate) fn pair<L: Model, R: Model>(
        left_alias: &'static str,
        right_alias: &'static str,
    ) -> Self {
        Self {
            frames: Self::pair_frames::<L, R>(left_alias, right_alias),
            fields_in: None,
            subject: 0,
            bare: Bare::EverySide,
        }
    }

    /// The scope of one side's queryset in a pair join of `L` (alias
    /// `left_alias`) with `R` (alias `right_alias`). The statement renders
    /// the side's own column names qualified by its alias, so they resolve
    /// on that side only; an outer reference's name is rendered bare and
    /// resolves to whichever side declares it.
    pub(crate) fn pair_side<L: Model, R: Model>(
        left_alias: &'static str,
        right_alias: &'static str,
        side: crate::query::joined::PairSide,
    ) -> Self {
        let at = match side {
            crate::query::joined::PairSide::Left => 0,
            crate::query::joined::PairSide::Right => 1,
        };
        Self {
            frames: Self::pair_frames::<L, R>(left_alias, right_alias),
            fields_in: Some(at),
            subject: at,
            bare: Bare::EverySide,
        }
    }

    /// The scope of a `MERGE` into `T` (alias `target_alias`) from a
    /// source relation over `S` (alias `source_alias`). The statement
    /// renders a target field as `<target_alias>.<column>`, and source
    /// columns are referenced only through `source_alias`.
    pub(crate) fn merge<T: Model, S: Model>(
        target_alias: &'static str,
        source_alias: &'static str,
    ) -> Self {
        Self {
            frames: vec![
                Frame::aliased(T::__djogi_table_storage(), Alias::named(target_alias)),
                Frame::aliased(S::__djogi_table_storage(), Alias::named(source_alias)),
            ],
            fields_in: Some(0),
            subject: 0,
            bare: Bare::EverySide,
        }
    }

    /// The scope inside a `LATERAL` subquery on `R` joined to an outer
    /// relation over `L` (alias `outer_alias`): a bare name resolves to
    /// `R` first and then to the outer relation, which a lateral subquery
    /// can reference.
    pub(crate) fn lateral<L: Model, R: Model>(outer_alias: &'static str) -> Self {
        Self {
            frames: vec![
                Frame::aliased(L::__djogi_table_storage(), Alias::named(outer_alias)),
                Frame::table(R::__djogi_table_storage()),
            ],
            fields_in: None,
            subject: 0,
            bare: Bare::InnermostFirst,
        }
    }

    /// The scope of a query on `T` rendered with the children `paths`
    /// joins (`QuerySet::select_related`): `T` named by its table, which
    /// the statement qualifies `T`'s column names with, and each child by
    /// the alias its join gives it. An outer reference's name resolves to
    /// whichever of them declares it.
    pub(crate) fn select_related<T: Model>(
        paths: &[crate::relation::select_related::ErasedSelectRelated],
    ) -> Self {
        let mut frames = Vec::with_capacity(1 + paths.len());
        frames.push(Frame::table(T::__djogi_table_storage()));
        frames.extend(paths.iter().map(|path| {
            Frame::aliased(
                (path.child_storage)(),
                Alias {
                    prefix: crate::relation::select_related::CHILD_ALIAS_PREFIX,
                    name: path.source_column,
                },
            )
        }));
        Self {
            frames,
            fields_in: Some(0),
            subject: 0,
            bare: Bare::EverySide,
        }
    }

    /// The scope of a query on `T` (alias `data_alias`) rendered joined
    /// with the region table `region` describes (alias `region_alias`), as
    /// `QuerySet::group_by_region` renders it. The statement qualifies
    /// `T`'s column names with `data_alias`; an outer reference's name
    /// resolves to whichever of the two declares it.
    #[cfg(feature = "spatial")]
    pub(crate) fn region_join<T: Model>(
        data_alias: &'static str,
        region: TableStorage,
        region_alias: &'static str,
    ) -> Self {
        Self {
            frames: vec![
                Frame::aliased(T::__djogi_table_storage(), Alias::named(data_alias)),
                Frame::aliased(region, Alias::named(region_alias)),
            ],
            fields_in: Some(0),
            subject: 0,
            bare: Bare::EverySide,
        }
    }

    /// The scope inside a subquery on `storage`, whose own column names the
    /// statement renders bare.
    fn nested(&self, storage: TableStorage) -> Self {
        let mut frames = self.frames.clone();
        frames.push(Frame::table(storage));
        Self {
            frames,
            fields_in: None,
            subject: self.subject,
            bare: Bare::InnermostFirst,
        }
    }

    /// The outermost table: the target of the statement.
    fn root_storage(&self) -> TableStorage {
        self.frames[0].storage
    }

    /// The table of the model the query runs on.
    fn subject_storage(&self) -> TableStorage {
        self.frames[self.subject].storage
    }

    /// Resolve `reference`, a name of the given kind, as PostgreSQL would
    /// resolve it where the statement renders it.
    fn resolve(&self, reference: &'static str, kind: NameKind) -> Resolution {
        let Some((qualifier, column)) = parse_reference(reference) else {
            return Resolution::Invalid;
        };
        if let Some(qualifier) = qualifier {
            let Some(frame) = self
                .frames
                .iter()
                .rev()
                .find(|frame| frame.is_named(qualifier))
            else {
                return Resolution::Unresolved;
            };
            return frame_column(&frame.storage, column);
        }
        let frames = match (kind, self.fields_in) {
            (NameKind::Field, Some(at)) => &self.frames[at..=at],
            _ => &self.frames[..],
        };
        let mut declaring =
            frames
                .iter()
                .rev()
                .filter_map(|frame| match frame_column(&frame.storage, column) {
                    Resolution::Unknown => None,
                    resolved => Some(resolved),
                });
        let resolved = if self.bare == Bare::EverySide {
            // Prefer a side that declares the name encrypted.
            let all: Vec<Resolution> = declaring.collect();
            let encrypted = all
                .iter()
                .position(|r| matches!(r, Resolution::Column(_, c) if c.codec.is_some()));
            match encrypted {
                Some(at) => all.into_iter().nth(at),
                None => all.into_iter().next(),
            }
        } else {
            declaring.next()
        };
        resolved.unwrap_or(Resolution::Unknown)
    }
}

/// How `column` resolves in one table's storage.
fn frame_column(storage: &TableStorage, column: &str) -> Resolution {
    match storage.column(column) {
        Some(declared) => Resolution::Column(*storage, declared),
        // A hand-written fixture model lists no columns and can hold no
        // ciphertext: any well-formed name is one of its plain columns.
        None if !storage.classified => Resolution::Unclassified,
        None => Resolution::Unknown,
    }
}

/// `reference` split into its optional qualifier and its column, when both
/// have the shape generated SQL addresses unquoted (see the module docs).
fn parse_reference(reference: &str) -> Option<(Option<&str>, &str)> {
    let plain = |name: &str| crate::ident::check_plain_ident(name, false).is_ok();
    match reference.split_once('.') {
        Some((qualifier, column)) => {
            (plain(qualifier) && plain(column)).then_some((Some(qualifier), column))
        }
        None => plain(reference).then_some((None, reference)),
    }
}

enum Resolution {
    Column(TableStorage, &'static StorageColumn),
    /// A column of a table that lists no storage (a hand-written fixture).
    Unclassified,
    /// No table in scope declares the name.
    Unknown,
    /// The qualifier names nothing in scope.
    Unresolved,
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
    let subject = scope.subject_storage();
    match scope.resolve(reference, kind) {
        Resolution::Column(storage, column) => encrypted(storage, column, usage, null_test),
        Resolution::Unclassified => Ok(()),
        Resolution::Unknown => Err(ProtectedOperandError::UnknownColumn {
            model: subject.model,
            table: subject.table,
            reference,
            usage,
        }),
        Resolution::Unresolved => Err(ProtectedOperandError::UnresolvedColumn {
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

/// Check `column` — a bare name — against the table `owner` describes: the
/// table of the model a reference was built for, or the table a qualifier
/// named. The column must be one that table declares.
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
    match frame_column(&owner, column) {
        Resolution::Column(storage, declared) => encrypted(storage, declared, usage, null_test),
        Resolution::Unclassified => Ok(()),
        _ => Err(ProtectedOperandError::UnknownColumn {
            model: owner.model,
            table: owner.table,
            reference: column,
            usage,
        }),
    }
}

/// An unqualified outer reference: every statement renders its name bare,
/// and PostgreSQL resolves that name among all the tables in scope — not
/// necessarily the one the reference was built for — so check it against
/// that model and as PostgreSQL resolves it.
fn check_outer_reference(
    scope: &OperandScope,
    owner: TableStorage,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    check_owner_column(owner, column, usage, null_test)?;
    check_resolved(scope, column, NameKind::Unqualified, usage, null_test)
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
        for column in columns {
            check_reference(scope, column, OperandUse::DistinctKey, NullTest::No)?;
        }
    }
    Ok(())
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
        // Emitted qualified by the lateral outer alias, so it resolves to
        // the model it was built for and nothing else.
        ExprNode::OuterRefAlias { column, owner, .. } => {
            check_owner_column(*owner, column, usage, NullTest::No)
        }
        ExprNode::OuterRefColumn { table, column } => {
            check_qualified(scope, table, column, usage, NullTest::No)
        }
        // `EXCLUDED.column` names the row proposed for the statement's
        // target table, the outermost table in scope.
        ExprNode::Excluded { column } => {
            check_owner_column(scope.root_storage(), column, usage, NullTest::No)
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
            check_owner_column(*owner, column, usage, NullTest::Yes)
        }
        ExprNode::OuterRefColumn { table, column } => {
            check_qualified(scope, table, column, usage, NullTest::Yes)
        }
        other => check_expr(scope, other, usage),
    }
}

/// Resolve `table.column` without composing a string.
fn check_qualified(
    scope: &OperandScope,
    table: &'static str,
    column: &'static str,
    usage: OperandUse,
    null_test: NullTest,
) -> Result<(), ProtectedOperandError> {
    let Some(frame) = scope
        .frames
        .iter()
        .rev()
        .find(|frame| frame.is_named(table))
    else {
        let subject = scope.subject_storage();
        return Err(ProtectedOperandError::UnresolvedColumn {
            model: subject.model,
            table: subject.table,
            reference: column,
            usage,
        });
    };
    check_owner_column(frame.storage, column, usage, null_test)
}

fn check_subquery(scope: &OperandScope, node: &SubqueryNode) -> Result<(), ProtectedOperandError> {
    let inner = scope.nested(node.storage);
    if let Some(column) = node.select_column {
        check_reference(&inner, column, OperandUse::Projection, NullTest::No)?;
    }
    if let Some(predicate) = &node.where_clause {
        predicate.check_operands(&inner)?;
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

/// Validate a list of ordering keys.
pub(crate) fn check_orderings(
    scope: &OperandScope,
    orderings: &[OrderExpr],
) -> Result<(), ProtectedOperandError> {
    orderings
        .iter()
        .try_for_each(|order| check_order(scope, order, OperandUse::Ordering))
}

fn check_window(scope: &OperandScope, window: &WindowSpec) -> Result<(), ProtectedOperandError> {
    for term in window
        .partition_by
        .iter()
        .chain(window.order_by.iter().map(|(term, _)| term))
    {
        match term {
            WindowTerm::Column(column) => {
                check_reference(scope, column, OperandUse::Window, NullTest::No)?
            }
            WindowTerm::Expr { node, .. } => check_expr(scope, node, OperandUse::Window)?,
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
    /// reads one.
    macro_rules! fake_storage_model {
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
            #[derive(Clone)]
            struct $name;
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

    /// Every spelling PostgreSQL could resolve to a column without matching
    /// a declared name — whitespace, quotes, expressions, casts, comments,
    /// a name it would truncate, a doubly qualified name — fails closed,
    /// and the refusal never repeats the text.
    #[test]
    fn references_that_are_not_plain_identifiers_are_refused() {
        let scope = OperandScope::of::<Vault>();
        let truncated: &'static str = Box::leak(format!("{}x", "a".repeat(63)).into_boxed_str());
        for reference in [
            "token ",
            " token",
            "\"token\"",
            "\"TOKEN\"",
            "lower(token)",
            "token::text",
            "(token)",
            "token -- comment",
            "token/**/",
            "vaults . token",
            "vaults.\"token\"",
            "public.vaults.token",
            "1",
            "",
            "token,label",
            "U&\"token\"",
            truncated,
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

    #[test]
    fn pair_scopes_check_a_bare_name_against_both_sides() {
        let scope = OperandScope::pair::<Entry, Vault>("l", "r");
        assert_encrypted(
            check_column(&scope, "token", OperandUse::Aggregate),
            "token",
            OperandUse::Aggregate,
        );
        let reversed = OperandScope::pair::<Vault, Entry>("l", "r");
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
        use crate::query::joined::PairSide;
        let right = OperandScope::pair_side::<Vault, Entry>("l", "r", PairSide::Right);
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
        let left = OperandScope::pair_side::<Vault, Entry>("l", "r", PairSide::Left);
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
    fn an_outer_name_declared_on_both_joined_sides_is_checked_against_each() {
        use crate::query::joined::PairSide;
        // The outer reference is built for `PlainToken`, whose `token` is
        // plain, but the other side declares `token` encrypted: PostgreSQL
        // would find the bare name on both sides, so the encrypted
        // declaration decides and the reference is refused.
        let right = OperandScope::pair_side::<Vault, PlainToken>("l", "r", PairSide::Right);
        let qs: QuerySet<PlainToken> = QuerySet::new().filter_expr(|_| {
            crate::expr::subquery::__macro_support::__make_outer_ref::<PlainToken, Vec<u8>>("token")
                .as_expr()
                .eq(field::<PlainToken, Vec<u8>>("id").as_expr())
        });
        assert_encrypted(
            check_queryset_in(&right, &qs),
            "token",
            OperandUse::Predicate,
        );
        // Alone, the same reference names a plain column.
        assert_eq!(check_queryset(&qs), Ok(()));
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
