//! Storage identity of `#[model]` types.
//!
//! # What
//!
//! An encrypted-at-rest column authenticates its ciphertext under an
//! identity — the pair of the **storage owner**'s Rust type name and the
//! column name — which the AEAD codec binds both into the per-column subkey
//! and into the additional authenticated data. Every model that reads or
//! writes the same bytes must use the same identity:
//!
//! - an ordinary model owns its table, so its own type name is the owner;
//! - a proxy (`#[model(proxy_for = Parent)]`) shares its parent's table, so
//!   it inherits the parent's owner — transitively, the root of the proxy
//!   chain.
//!
//! `#[model]` implements [`StorageModel`] for every model, so the owner,
//! the table, and each column's at-rest classification are compile-time
//! constants. A proxy's expansion checks — at compile time — that it shares
//! its parent's table and that every column it declares exists on the
//! parent with the same codec (and, for an encrypted column, the same
//! nullability). A proxy therefore cannot read or write a parent's
//! encrypted column as plain bytes, and decodes the parent's ciphertext
//! under the identity it was written with.
//!
//! [`validate_storage_registry`] covers what one model's expansion cannot
//! see: two distinct models registering the same type name (which would
//! share an owner identity), two non-proxy models mapping one table — in
//! any apps, since generated SQL names tables unqualified — (each would
//! claim the table's storage, so one could read the other's encrypted
//! column as plain bytes), a model mapping an events model's outbox table,
//! proxies whose parent is not registered or whose chain loops, and proxies
//! whose descriptors disagree with their root's at-rest columns. It runs
//! when a [`crate::DjogiPool`] is built and when migrations project the
//! registered models.
//!
//! # Where
//!
//! Adopters never implement or name these items; they are emitted by
//! `#[model]` and reached by macro-generated code through
//! `::djogi::__private`.

use std::collections::BTreeMap;

use crate::descriptor::ModelDescriptor;

/// Compile-time storage facts every `#[model]` type carries.
///
/// Macro support: `#[model]` supplies the supported implementation, and a
/// hand-written impl is outside the supported surface — Djogi trusts the
/// table, owner, encryption and event facts it states. Generated encode /
/// decode calls pass
/// [`StorageModel::STORAGE_OWNER`] as the model half of an encrypted
/// column's identity.
#[doc(hidden)]
pub trait StorageModel {
    /// The model's own Rust type name, exactly as its
    /// [`ModelDescriptor::type_name`](crate::descriptor::ModelDescriptor::type_name)
    /// records it: the identity other models' metadata refers to it by. A
    /// proxy's descriptor records its parent through this constant of the
    /// type its `proxy_for` names, so an import or type alias of the parent
    /// records the parent model rather than the alias.
    const TYPE_NAME: &'static str;
    /// Rust type name of the model that owns the table's storage identity —
    /// the model itself, or for a proxy the root of its proxy chain.
    const STORAGE_OWNER: &'static str;
    /// SQL table the model reads and writes.
    const STORAGE_TABLE: &'static str;
    /// Every column the model declares, framework columns first.
    const STORAGE_COLUMNS: &'static [StorageColumn];
    /// Every column of the model's table as its storage owner declares
    /// them. The model's own [`StorageModel::STORAGE_COLUMNS`] for a
    /// storage owner; a proxy inherits its parent's (transitively its
    /// owner's), which can include columns the proxy does not map.
    const TABLE_COLUMNS: &'static [StorageColumn] = Self::STORAGE_COLUMNS;
    /// Whether the table's storage owner publishes outbox events
    /// (`#[model(events)]`). The model's own declaration for a storage
    /// owner; a proxy inherits its parent's (transitively its owner's). A
    /// proxy cannot declare events itself, and refuses every write when
    /// this is `true`: it could not build the owner's event.
    const STORAGE_EVENTS: bool;
    /// The columns this model declares a redaction policy on. A visage
    /// cannot embed the whole model when there are any, and a proxy must
    /// declare a policy on each of them that it maps.
    const REDACTED_COLUMNS: &'static [&'static str] = &[];
    /// The redaction policies that hold on this model's columns: its own
    /// [`StorageModel::REDACTED_COLUMNS`] and, for a proxy, those of the
    /// models it proxies, which can cover columns it does not map.
    const REDACTIONS: &'static Redactions = &Redactions::new(Self::REDACTED_COLUMNS, None);
    /// Whether Djogi may cache the model's decoded rows:
    /// [`crate::cache::classification::Eligible`] for a model with a primary
    /// key that maps no field encrypted at rest,
    /// [`crate::cache::classification::Ineligible`] otherwise.
    /// [`CacheEligible`](crate::cache::CacheEligible) follows from it.
    type CacheClassification;
    /// Whether the model builds outbox events of its own:
    /// [`crate::outbox::classification::Publishes`] for a storage owner with
    /// a primary key that declares `#[model(events)]`,
    /// [`crate::outbox::classification::Silent`] otherwise — every proxy
    /// included, since a proxy cannot build its owner's event. Only a
    /// `Publishes` model can implement
    /// [`EventPayload`](crate::outbox::EventPayload).
    type EventClassification;
}

/// The redacted columns of a model and of the models it proxies, nearest
/// first. A proxy's list cannot be concatenated with its parent's in a
/// constant, so they are linked.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct Redactions {
    columns: &'static [&'static str],
    inherited: Option<&'static Redactions>,
}

impl Redactions {
    /// The redacted `columns` of one model, ahead of the ones it `inherited`.
    pub const fn new(
        columns: &'static [&'static str],
        inherited: Option<&'static Redactions>,
    ) -> Self {
        Self { columns, inherited }
    }

    /// Whether any model in the list redacts the column `name`.
    const fn covers(&self, name: &str) -> bool {
        contains(self.columns, name)
            || match self.inherited {
                Some(inherited) => inherited.covers(name),
                None => false,
            }
    }

    /// Whether no model in the list redacts anything.
    const fn is_empty(&self) -> bool {
        self.columns.is_empty()
            && match self.inherited {
                Some(inherited) => inherited.is_empty(),
                None => true,
            }
    }
}

/// The storage a query on one model addresses: the model's Rust type name,
/// its table, the at-rest classification of every column of that table
/// ([`StorageModel::TABLE_COLUMNS`]) and the table's storage owner.
///
/// Produced by `Model::__djogi_table_storage`, which `#[model]` overrides;
/// query validation resolves column references against it so a query value
/// naming an encrypted column is refused before any SQL is built, and
/// operations on the table as a whole (such as releasing its quarantined
/// outbox rows) check that they run on the table's storage owner.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableStorage {
    /// Rust type name of the model the query runs on.
    pub model: &'static str,
    /// SQL table the model reads and writes.
    pub table: &'static str,
    /// Every column of the table, with its at-rest classification.
    pub columns: &'static [StorageColumn],
    /// Rust type name of the table's storage owner
    /// ([`StorageModel::STORAGE_OWNER`]): `model` itself for a model that
    /// owns its table, the root of the proxy chain for a proxy.
    pub owner: &'static str,
    /// Whether the storage owner publishes outbox events
    /// ([`StorageModel::STORAGE_EVENTS`]).
    pub owner_events: bool,
    /// Whether `columns` lists every column of the table. `true` for every
    /// `#[model]`-generated record. `false` only for the record of a
    /// hand-written `Model` impl that declares no storage — outside the
    /// supported surface; Djogi's own test fixtures use them: such a model
    /// has no generated codec, and a reference to it cannot be resolved
    /// against a column list, so operand validation treats every name as a
    /// plain column of it.
    pub classified: bool,
}

impl TableStorage {
    /// Construct the storage record of a model that owns its table.
    #[doc(hidden)]
    pub const fn new(
        model: &'static str,
        table: &'static str,
        columns: &'static [StorageColumn],
    ) -> Self {
        Self {
            model,
            table,
            columns,
            owner: model,
            owner_events: false,
            classified: true,
        }
    }

    /// The record of a model that declares no storage — the default of
    /// `Model::__djogi_table_storage`, reached only by hand-written `Model`
    /// impls. See [`Self::classified`].
    #[doc(hidden)]
    pub const fn unclassified(model: &'static str, table: &'static str) -> Self {
        Self {
            classified: false,
            ..Self::new(model, table, &[])
        }
    }

    /// The same record with the table's storage owner — the model itself,
    /// or the root of a proxy's chain — and whether that owner publishes
    /// outbox events.
    #[doc(hidden)]
    #[must_use]
    pub const fn owned_by(self, owner: &'static str, owner_events: bool) -> Self {
        Self {
            owner,
            owner_events,
            ..self
        }
    }

    /// The declared column `name` refers to. Generated SQL names columns
    /// unquoted, so PostgreSQL folds a reference's ASCII letters to
    /// lowercase before resolving it; declared names are lowercase, so the
    /// lookup compares ASCII case-insensitively.
    pub(crate) fn column(&self, name: &str) -> Option<&'static StorageColumn> {
        self.columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    }

    /// Whether `qualifier` names this table, compared the way PostgreSQL
    /// folds an unquoted identifier.
    pub(crate) fn is_named(&self, qualifier: &str) -> bool {
        self.table.eq_ignore_ascii_case(qualifier)
    }
}

/// At-rest classification of one declared column.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageColumn {
    /// SQL column name.
    pub name: &'static str,
    /// At-rest codec identifier, or `None` for a plain column.
    pub codec: Option<&'static str>,
    /// `true` when the column is nullable.
    pub nullable: bool,
}

impl StorageColumn {
    /// Construct a column record (macro-emitted code uses this so the
    /// record can gain fields without breaking expansion).
    #[doc(hidden)]
    pub const fn new(name: &'static str, codec: Option<&'static str>, nullable: bool) -> Self {
        Self {
            name,
            codec,
            nullable,
        }
    }
}

/// Byte-wise string equality usable in `const` evaluation.
#[doc(hidden)]
pub const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Whether `names` contains `name`, usable in `const` evaluation.
#[doc(hidden)]
pub const fn contains(names: &[&str], name: &str) -> bool {
    let mut i = 0;
    while i < names.len() {
        if str_eq(names[i], name) {
            return true;
        }
        i += 1;
    }
    false
}

/// Codec-identifier equality usable in `const` evaluation (`None` equals
/// only `None`).
#[doc(hidden)]
pub const fn codec_eq(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => str_eq(a, b),
        _ => false,
    }
}

/// The column named `name` in `columns`, usable in `const` evaluation.
#[doc(hidden)]
pub const fn find_column(columns: &[StorageColumn], name: &str) -> Option<StorageColumn> {
    let mut i = 0;
    while i < columns.len() {
        if str_eq(columns[i].name, name) {
            return Some(columns[i]);
        }
        i += 1;
    }
    None
}

/// Whether any of `columns` is encrypted at rest, usable in `const`
/// evaluation.
#[doc(hidden)]
pub const fn any_encrypted(columns: &[StorageColumn]) -> bool {
    let mut i = 0;
    while i < columns.len() {
        if columns[i].codec.is_some() {
            return true;
        }
        i += 1;
    }
    false
}

/// What attribute SQL that only names stored data names, as `#[model]`
/// parsed it. Names are spelled as PostgreSQL resolves them: an unquoted
/// identifier folded to lowercase, a quoted one unescaped, both cut to
/// PostgreSQL's length limit.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageReference {
    /// An unqualified name: a column, or the table's whole row when no
    /// column has the name.
    Name(&'static str),
    /// A column named through a qualifier.
    Column(&'static str),
    /// Every column of a row (`vaults.*`).
    WholeRow,
    /// `(row).member` or `member(row)`: a column of `row`, or a cast when
    /// `row` is itself a column.
    Member {
        /// The name before the dot, or the function's argument.
        row: &'static str,
        /// The name after the dot, or the function's name.
        member: &'static str,
        /// Whether `member` names a type, so that it casts a column.
        converts: bool,
    },
    /// The SQL holds a Unicode-escaped identifier, which was not decoded.
    UnicodeEscaped,
}

/// Whether `reference` returns the stored bytes of an encrypted column of
/// `table`, usable in `const` evaluation. `columns` are the storage owner's
/// ([`StorageModel::TABLE_COLUMNS`]).
///
/// The qualifier of a [`StorageReference::Column`] is not compared: the SQL
/// runs under whatever alias a statement gives the table, so any qualified
/// name of an encrypted column counts. [`StorageReference::UnicodeEscaped`]
/// counts whenever the table holds an encrypted column.
#[doc(hidden)]
pub const fn reads_encrypted(
    table: &str,
    columns: &[StorageColumn],
    reference: StorageReference,
) -> bool {
    match reference {
        StorageReference::Name(name) => match find_column(columns, name) {
            Some(column) => column.codec.is_some(),
            // PostgreSQL folds the table's unquoted name in generated SQL.
            None => table.eq_ignore_ascii_case(name) && any_encrypted(columns),
        },
        StorageReference::Column(name) => is_encrypted(columns, name),
        StorageReference::WholeRow | StorageReference::UnicodeEscaped => any_encrypted(columns),
        StorageReference::Member {
            row,
            member,
            converts,
        } => match find_column(columns, row) {
            // A member that is not a cast is a function computing a value.
            Some(column) => column.codec.is_some() && converts,
            None => is_encrypted(columns, member),
        },
    }
}

/// Whether `reference` returns the stored value of a column of `table` that
/// `redactions` covers, usable in `const` evaluation. Names resolve as in
/// [`reads_encrypted`], against the same `columns`.
#[doc(hidden)]
pub const fn reads_redacted(
    table: &str,
    columns: &[StorageColumn],
    redactions: &Redactions,
    reference: StorageReference,
) -> bool {
    match reference {
        StorageReference::Name(name) => match find_column(columns, name) {
            Some(_) => redactions.covers(name),
            None => table.eq_ignore_ascii_case(name) && !redactions.is_empty(),
        },
        StorageReference::Column(name) => redactions.covers(name),
        StorageReference::WholeRow | StorageReference::UnicodeEscaped => !redactions.is_empty(),
        StorageReference::Member {
            row,
            member,
            converts,
        } => match find_column(columns, row) {
            Some(_) => redactions.covers(row) && converts,
            None => redactions.covers(member),
        },
    }
}

/// Whether `columns` holds an encrypted column named `name`.
const fn is_encrypted(columns: &[StorageColumn], name: &str) -> bool {
    match find_column(columns, name) {
        Some(column) => column.codec.is_some(),
        None => false,
    }
}

/// A registry-wide storage identity conflict found by
/// [`validate_storage_registry`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StorageIdentityError {
    /// Two distinct models register the same Rust type name. The type name
    /// is the owner half of every encrypted column's identity and the key
    /// relation targets resolve through, so it must be unique.
    #[error(
        "two distinct `#[model]`s register the Rust type name `{type_name}` (tables \
         `{first_table}` and `{second_table}`); the type name identifies the model's \
         storage and must be unique — rename one of the structs"
    )]
    DuplicateTypeName {
        /// The repeated type name.
        type_name: &'static str,
        /// Table of the first registration.
        first_table: &'static str,
        /// Table of the second registration.
        second_table: &'static str,
    },
    /// Two distinct non-proxy models map the same table — in the same app
    /// or in different ones. Generated SQL names a table unqualified, on
    /// whatever database the context's pool connects to, so both would
    /// address one physical table: each would claim to own its storage,
    /// their encrypted columns would authenticate under different
    /// identities, and a model declaring an encrypted column as a plain
    /// field would read and write its ciphertext as ordinary bytes.
    #[error(
        "`#[model]`s `{first}` and `{second}` both map table `{table}`; a table has \
         exactly one storage owner across every app, because generated SQL names tables \
         unqualified — declare the other model with `#[model(proxy_for = ...)]` so it \
         shares the owner's storage, or give it a table of its own"
    )]
    SharedTable {
        /// The table both models map.
        table: &'static str,
        /// The first model's type name.
        first: &'static str,
        /// The second model's type name.
        second: &'static str,
    },
    /// A model maps the `<table>_outbox` table the framework creates and
    /// writes for an events model (`#[model(events)]`). The outbox table is
    /// framework-owned: a model over it could read every queued payload and
    /// insert rows the relay would publish.
    #[error(
        "`#[model]` `{model}` maps table `{table}`, which is the outbox table of the events \
         model `{events_model}`; outbox tables are owned by the framework — give `{model}` \
         a different table"
    )]
    OutboxTableCollision {
        /// The table the model maps.
        table: &'static str,
        /// The model mapping the outbox table.
        model: &'static str,
        /// The events model the outbox table belongs to.
        events_model: &'static str,
    },
    /// A proxy's parent is not a registered model. The parent is recorded
    /// as the model its `proxy_for` type resolves to, so this means that
    /// model is not registered in this binary.
    #[error(
        "proxy model `{proxy}` names `{parent}` as its parent, which is not a registered model"
    )]
    UnknownProxyParent {
        /// The proxy's type name.
        proxy: &'static str,
        /// The unregistered parent type name.
        parent: &'static str,
    },
    /// Following `proxy_for` from a proxy never reaches a non-proxy model.
    #[error("proxy model `{proxy}` belongs to a proxy chain that never reaches a non-proxy model")]
    ProxyCycle {
        /// A proxy on the cycle.
        proxy: &'static str,
    },
    /// A proxy declares a different table than its storage owner.
    #[error(
        "proxy model `{proxy}` declares table `{proxy_table}`, but its storage owner \
         `{owner}` uses table `{owner_table}`"
    )]
    ProxyTableMismatch {
        /// The proxy's type name.
        proxy: &'static str,
        /// The proxy's declared table.
        proxy_table: &'static str,
        /// The storage owner's type name.
        owner: &'static str,
        /// The storage owner's table.
        owner_table: &'static str,
    },
    /// A proxy declares a column whose at-rest classification differs from
    /// its storage owner's column, or that the owner does not declare.
    #[error(
        "proxy model `{proxy}` declares column `{column}` with at-rest codec {proxy_codec:?} \
         and nullable = {proxy_nullable}, but its storage owner `{owner}` declares \
         {owner_column}"
    )]
    ProxyColumnMismatch {
        /// The proxy's type name.
        proxy: &'static str,
        /// The column name.
        column: &'static str,
        /// The proxy's codec for the column.
        proxy_codec: Option<&'static str>,
        /// The proxy's nullability for the column.
        proxy_nullable: bool,
        /// The storage owner's type name.
        owner: &'static str,
        /// The owner's declaration, rendered for the message.
        owner_column: String,
    },
}

/// Validate the storage identity of every registered model.
///
/// Rejects two distinct descriptors with the same `type_name` (the same
/// descriptor passed twice is accepted), two distinct non-proxy models that
/// map the same table (a table has one storage owner; other models share it
/// as proxies), a model that maps an events model's framework-owned
/// `<table>_outbox` table, a proxy whose parent is unknown or whose chain
/// does not end at a non-proxy model, and a proxy whose table or declared
/// columns disagree with its storage owner's: every proxy column must exist
/// on the owner with the same codec, and an encrypted column must also
/// agree on nullability.
///
/// # Physical table identity
///
/// Table names compare as PostgreSQL compares the unquoted names generated
/// SQL uses: ASCII case-insensitively. Apps do not partition them. An app
/// owns a migration directory, not a schema — its tables are created on
/// the search path like every other — and its database target decides only
/// where its migrations apply: nothing routes a model's queries to that
/// database, so a context addresses every model's table on the one database
/// its pool connects to. Two models in different apps, or in apps with
/// different database targets, therefore still address one physical table
/// and are refused like two models of one app.
///
/// # Errors
///
/// Returns the first [`StorageIdentityError`] found: duplicate type names in
/// registration order, then the table and proxy checks in type-name order.
pub fn validate_storage_registry<'a, I>(models: I) -> Result<(), StorageIdentityError>
where
    I: IntoIterator<Item = &'a ModelDescriptor>,
{
    let models: Vec<&'a ModelDescriptor> = models.into_iter().collect();
    let mut by_name: BTreeMap<&'static str, &'a ModelDescriptor> = BTreeMap::new();
    for m in &models {
        if let Some(prev) = by_name.get(m.type_name) {
            if !std::ptr::eq(*prev, *m) {
                return Err(StorageIdentityError::DuplicateTypeName {
                    type_name: m.type_name,
                    first_table: prev.table_name,
                    second_table: m.table_name,
                });
            }
            continue;
        }
        by_name.insert(m.type_name, m);
    }

    // Keyed by the folded table name alone: see "Physical table identity".
    let mut owners: BTreeMap<String, &'a ModelDescriptor> = BTreeMap::new();
    for owner in by_name.values().filter(|m| m.proxy_for.is_none()) {
        if let Some(first) = owners.insert(owner.table_name.to_ascii_lowercase(), owner) {
            return Err(StorageIdentityError::SharedTable {
                table: owner.table_name,
                first: first.type_name,
                second: owner.type_name,
            });
        }
    }
    for events in by_name.values().filter(|m| m.has_outbox) {
        let outbox = crate::migrate::naming::outbox_table_name(events.table_name);
        if let Some(model) = owners.get(&outbox.to_ascii_lowercase()) {
            return Err(StorageIdentityError::OutboxTableCollision {
                table: model.table_name,
                model: model.type_name,
                events_model: events.type_name,
            });
        }
    }

    for proxy in by_name.values() {
        if proxy.proxy_for.is_none() {
            continue;
        }
        let owner = storage_owner(proxy, &by_name)?;
        if proxy.table_name != owner.table_name {
            return Err(StorageIdentityError::ProxyTableMismatch {
                proxy: proxy.type_name,
                proxy_table: proxy.table_name,
                owner: owner.type_name,
                owner_table: owner.table_name,
            });
        }
        for field in proxy.fields {
            let proxy_codec = field.protected.and_then(|p| p.codec);
            let owner_field = owner.fields.iter().find(|f| f.name == field.name);
            let consistent = match owner_field {
                None => false,
                Some(owner_field) => {
                    let owner_codec = owner_field.protected.and_then(|p| p.codec);
                    owner_codec == proxy_codec
                        && (proxy_codec.is_none() || owner_field.nullable == field.nullable)
                }
            };
            if !consistent {
                let owner_column = match owner_field {
                    None => "no such column".to_owned(),
                    Some(f) => format!(
                        "it with at-rest codec {:?} and nullable = {}",
                        f.protected.and_then(|p| p.codec),
                        f.nullable
                    ),
                };
                return Err(StorageIdentityError::ProxyColumnMismatch {
                    proxy: proxy.type_name,
                    column: field.name,
                    proxy_codec,
                    proxy_nullable: field.nullable,
                    owner: owner.type_name,
                    owner_column,
                });
            }
        }
    }
    Ok(())
}

/// Follow `proxy_for` from `model` to the non-proxy model owning its
/// storage. Bounded by the registry size, so a cycle is reported instead of
/// looping.
fn storage_owner<'a>(
    model: &'a ModelDescriptor,
    by_name: &BTreeMap<&'static str, &'a ModelDescriptor>,
) -> Result<&'a ModelDescriptor, StorageIdentityError> {
    let mut current = model;
    for _ in 0..=by_name.len() {
        let Some(parent) = current.proxy_for else {
            return Ok(current);
        };
        current = by_name
            .get(parent)
            .copied()
            .ok_or(StorageIdentityError::UnknownProxyParent {
                proxy: current.type_name,
                parent,
            })?;
    }
    Err(StorageIdentityError::ProxyCycle {
        proxy: model.type_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::{
        FieldDescriptor, FieldSqlType, PkType, ProtectedFieldMetadata, RedactionPolicy,
        RetentionLabel, Sensitivity, field_descriptor, model_descriptor,
    };

    const ENCRYPTED: Option<ProtectedFieldMetadata> = Some(ProtectedFieldMetadata {
        sensitivity: Sensitivity::Secret,
        rationale: "test",
        redaction: RedactionPolicy::None,
        codec: Some("aes256_gcm_v1"),
        retention: RetentionLabel::Standard,
    });

    const fn encrypted(name: &'static str, nullable: bool) -> FieldDescriptor {
        FieldDescriptor {
            protected: ENCRYPTED,
            ..field_descriptor(name, FieldSqlType::Bytea, nullable)
        }
    }

    const fn plain(name: &'static str, nullable: bool) -> FieldDescriptor {
        field_descriptor(name, FieldSqlType::Bytea, nullable)
    }

    static OWNER_FIELDS: [FieldDescriptor; 2] = [encrypted("token", true), plain("label", false)];
    static VIEW_FIELDS: [FieldDescriptor; 1] = [encrypted("token", true)];
    static RAW_VIEW_FIELDS: [FieldDescriptor; 1] = [plain("token", true)];
    static NOT_NULL_VIEW_FIELDS: [FieldDescriptor; 1] = [encrypted("token", false)];
    static UNKNOWN_COLUMN_FIELDS: [FieldDescriptor; 1] = [plain("missing", false)];
    static PLAIN_NULLABILITY_FIELDS: [FieldDescriptor; 1] = [plain("label", true)];

    fn model(
        type_name: &'static str,
        table: &'static str,
        proxy_for: Option<&'static str>,
        fields: &'static [FieldDescriptor],
    ) -> ModelDescriptor {
        ModelDescriptor {
            proxy_for,
            ..model_descriptor(type_name, table, PkType::HeerId, fields)
        }
    }

    #[test]
    fn reads_redacted_covers_the_whole_proxy_chain() {
        use StorageReference as R;
        const COLUMNS: &[StorageColumn] = &[
            StorageColumn::new("id", None, false),
            StorageColumn::new("label", None, false),
            StorageColumn::new("email", None, false),
            StorageColumn::new("note", None, false),
        ];
        const OWNER: &Redactions = &Redactions::new(&["email"], None);
        const PROXY: &Redactions = &Redactions::new(&[], Some(OWNER));
        const GUARDED: &Redactions = &Redactions::new(&["note"], Some(PROXY));
        const NONE: &Redactions = &Redactions::new(&[], None);
        let member = |row, member| R::Member {
            row,
            member,
            converts: matches!(member, "text" | "varchar" | "bytea"),
        };
        for (reference, expected) in [
            (R::Name("email"), true),
            (R::Column("email"), true),
            (R::Name("label"), false),
            (R::Column("label"), false),
            (R::Name("EMAIL"), false),
            (R::Name("owners"), true),
            (R::Name("other"), false),
            (R::WholeRow, true),
            (R::UnicodeEscaped, true),
            (member("owners", "email"), true),
            (member("owners", "label"), false),
            (member("email", "text"), true),
            (member("email", "length"), false),
            (member("label", "text"), false),
        ] {
            for redactions in [OWNER, PROXY, GUARDED] {
                assert_eq!(
                    reads_redacted("Owners", COLUMNS, redactions, reference),
                    expected,
                    "{reference:?} {redactions:?}"
                );
            }
            assert!(
                !reads_redacted("Owners", COLUMNS, NONE, reference),
                "{reference:?} without a redaction policy"
            );
        }
        assert!(reads_redacted("owners", COLUMNS, GUARDED, R::Name("note")));
        assert!(!reads_redacted("owners", COLUMNS, PROXY, R::Name("note")));
    }

    #[test]
    fn reads_encrypted_resolves_names_against_the_tables_columns() {
        use StorageReference as R;
        const COLUMNS: &[StorageColumn] = &[
            StorageColumn::new("id", None, false),
            StorageColumn::new("label", None, false),
            StorageColumn::new("name", Some("aes256_gcm_v1"), false),
            StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        ];
        const PLAIN: &[StorageColumn] = &[StorageColumn::new("label", None, false)];
        let member = |row, member| R::Member {
            row,
            member,
            converts: matches!(member, "text" | "varchar" | "bytea"),
        };
        for (reference, expected) in [
            (R::Name("token"), true),
            (R::Column("token"), true),
            (R::Name("label"), false),
            (R::Column("label"), false),
            // A quoted name keeps its case, and no column is spelled so.
            (R::Name("TOKEN"), false),
            // The whole row, named by its table.
            (R::Name("vaults"), true),
            (R::Column("vaults"), false),
            (R::Name("other"), false),
            (R::WholeRow, true),
            (R::UnicodeEscaped, true),
            // A member of a row, under the table's name or an alias.
            (member("vaults", "token"), true),
            (member("v", "token"), true),
            (member("vaults", "label"), false),
            // A cast of a column, or a function computing from it.
            (member("token", "text"), true),
            (member("token", "octet_length"), false),
            (member("label", "text"), false),
            // `name` is both a string type and an encrypted column here.
            (member("vaults", "name"), true),
            (member("label", "name"), false),
        ] {
            assert_eq!(
                reads_encrypted("Vaults", COLUMNS, reference),
                expected,
                "{reference:?}"
            );
            assert!(
                !reads_encrypted("Vaults", PLAIN, reference),
                "{reference:?} on a table without encrypted columns"
            );
        }
        // A column that shares the table's name is the column.
        const SAME_NAME: &[StorageColumn] = &[
            StorageColumn::new("vaults", None, false),
            StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        ];
        assert!(!reads_encrypted("vaults", SAME_NAME, R::Name("vaults")));
    }

    #[test]
    fn str_and_codec_equality_are_exact() {
        assert!(str_eq("token", "token"));
        assert!(!str_eq("token", "Token"));
        assert!(!str_eq("token", "tokens"));
        assert!(codec_eq(None, None));
        assert!(codec_eq(Some("aes256_gcm_v1"), Some("aes256_gcm_v1")));
        assert!(!codec_eq(Some("aes256_gcm_v1"), None));
        let columns = [
            StorageColumn::new("id", None, false),
            StorageColumn::new("token", Some("aes256_gcm_v1"), true),
        ];
        assert_eq!(
            find_column(&columns, "token"),
            Some(StorageColumn::new("token", Some("aes256_gcm_v1"), true))
        );
        assert_eq!(find_column(&columns, "missing"), None);
        assert!(any_encrypted(&columns));
        assert!(!any_encrypted(&columns[..1]));
    }

    #[test]
    fn consistent_owner_and_proxies_validate() {
        let owner = model("Secret", "secrets", None, &OWNER_FIELDS);
        let view = model("SecretView", "secrets", Some("Secret"), &VIEW_FIELDS);
        let nested = model("SecretNested", "secrets", Some("SecretView"), &VIEW_FIELDS);
        // A plain column may differ in nullability on a proxy (a proxy can
        // narrow a nullable column it filters on).
        let narrowing = model(
            "SecretLabel",
            "secrets",
            Some("Secret"),
            &PLAIN_NULLABILITY_FIELDS,
        );
        assert_eq!(
            validate_storage_registry([&owner, &view, &nested, &narrowing, &owner]),
            Ok(()),
            "the same descriptor registered twice is not a duplicate"
        );
    }

    #[test]
    fn distinct_models_sharing_a_type_name_are_rejected_even_on_one_table() {
        let first = model("Secret", "secrets", None, &OWNER_FIELDS);
        let second = model("Secret", "secrets", None, &RAW_VIEW_FIELDS);
        assert_eq!(
            validate_storage_registry([&first, &second]),
            Err(StorageIdentityError::DuplicateTypeName {
                type_name: "Secret",
                first_table: "secrets",
                second_table: "secrets",
            })
        );
    }

    #[test]
    fn separate_models_cannot_own_one_table() {
        let owner = model("Secret", "secrets", None, &OWNER_FIELDS);
        // A plain model over the encrypted table would read `token` as
        // ordinary bytes; any second non-proxy owner is refused, whatever
        // its columns and however its table name is spelled. Models are
        // checked in type-name order, so `Secret` is reported second.
        for other in [
            model("RawSecret", "secrets", None, &RAW_VIEW_FIELDS),
            model("OtherSecret", "Secrets", None, &VIEW_FIELDS),
        ] {
            assert_eq!(
                validate_storage_registry([&owner, &other]),
                Err(StorageIdentityError::SharedTable {
                    table: "secrets",
                    first: other.type_name,
                    second: "Secret",
                }),
            );
        }
        // Proxies share the owner's table by design.
        let view = model("SecretView", "secrets", Some("Secret"), &VIEW_FIELDS);
        assert_eq!(validate_storage_registry([&owner, &view]), Ok(()));
    }

    /// Generated SQL names a table unqualified, on whatever database the
    /// context's pool connects to: apps own migration directories, not
    /// schemas, and nothing routes a model's queries to its app's database.
    /// So a table name has one storage owner across every app.
    #[test]
    fn apps_do_not_partition_table_ownership() {
        let in_app = |app: Option<&'static str>, type_name: &'static str| ModelDescriptor {
            app,
            ..model(type_name, "secrets", None, &RAW_VIEW_FIELDS)
        };
        // `billing` shares the owner's database target; `audit` names
        // another one; the owner itself is in the synthetic global bucket
        // or an explicitly assigned app.
        for owner_app in [None, Some("vaults")] {
            let owner = ModelDescriptor {
                app: owner_app,
                ..model("Secret", "secrets", None, &OWNER_FIELDS)
            };
            for other in [
                in_app(Some("billing"), "BillingSecret"),
                in_app(Some("audit"), "AuditSecret"),
                in_app(None, "GlobalSecret"),
            ] {
                if other.app == owner.app {
                    continue;
                }
                assert_eq!(
                    validate_storage_registry([&owner, &other]),
                    Err(StorageIdentityError::SharedTable {
                        table: "secrets",
                        first: other.type_name,
                        second: "Secret",
                    }),
                    "{:?} vs {:?}",
                    owner.app,
                    other.app,
                );
            }
        }
    }

    #[test]
    fn a_model_cannot_map_an_events_models_outbox_table() {
        let events = ModelDescriptor {
            has_outbox: true,
            ..model("Secret", "secrets", None, &OWNER_FIELDS)
        };
        for table in ["secrets_outbox", "SECRETS_Outbox"] {
            let squatter = ModelDescriptor {
                app: Some("billing"),
                ..model("OutboxReader", table, None, &RAW_VIEW_FIELDS)
            };
            assert_eq!(
                validate_storage_registry([&events, &squatter]),
                Err(StorageIdentityError::OutboxTableCollision {
                    table,
                    model: "OutboxReader",
                    events_model: "Secret",
                }),
            );
        }
        // Without events the table has no outbox to collide with.
        let quiet = model("Secret", "secrets", None, &OWNER_FIELDS);
        let other = model("SecretsOutbox", "secrets_outbox", None, &RAW_VIEW_FIELDS);
        assert_eq!(validate_storage_registry([&quiet, &other]), Ok(()));
    }

    #[test]
    fn proxies_must_match_their_owner() {
        let owner = model("Secret", "secrets", None, &OWNER_FIELDS);
        let cases: [(ModelDescriptor, &str); 5] = [
            (
                model("Raw", "secrets", Some("Secret"), &RAW_VIEW_FIELDS),
                "at-rest codec None",
            ),
            (
                model("NotNull", "secrets", Some("Secret"), &NOT_NULL_VIEW_FIELDS),
                "nullable = false",
            ),
            (
                model("Unknown", "secrets", Some("Secret"), &UNKNOWN_COLUMN_FIELDS),
                "no such column",
            ),
            (
                model("Elsewhere", "other_table", Some("Secret"), &VIEW_FIELDS),
                "declares table `other_table`",
            ),
            (
                model("Orphan", "secrets", Some("Missing"), &VIEW_FIELDS),
                "not a registered model",
            ),
        ];
        for (proxy, needle) in &cases {
            let err = validate_storage_registry([&owner, proxy])
                .expect_err(proxy.type_name)
                .to_string();
            assert!(err.contains(needle), "{}: {err}", proxy.type_name);
        }
    }

    #[test]
    fn proxy_cycles_are_rejected() {
        let a = model("LoopA", "loops", Some("LoopB"), &VIEW_FIELDS);
        let b = model("LoopB", "loops", Some("LoopA"), &VIEW_FIELDS);
        assert!(matches!(
            validate_storage_registry([&a, &b]),
            Err(StorageIdentityError::ProxyCycle { .. })
        ));
    }
}
