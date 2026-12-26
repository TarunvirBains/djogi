# Proxy Models

> **Phase**: 8 Cluster 8β — Proxy + Computed Properties
> **Status**: v0.1.0
> **Spec anchor**: `docs/spec/implementation-plan.md` §628

A **proxy model** is a Rust struct that shares its database table with another
("parent") model but exposes its own CRUD surface, default ordering, default
filter, and per-type lifecycle hooks. Proxies are the right shape when you
want to model a behavioural slice of a base table — "active vehicles", "soft-
deleted users", "archived orders" — without copying every field declaration
or maintaining a separate table.

This guide covers:

- When to reach for a proxy versus a regular model with `.filter(...)`.
- The `#[model(proxy_for, default_filter, default_order)]` attribute set.
- How proxy querysets compose with adopter-side `.filter(...)` /
  `.order_by(...)` calls.
- The migration-differ schema-passthrough behaviour (proxies do not emit
  DDL).
- Constraints adopters must respect.

## When to use a proxy model

Reach for a proxy when **all four** apply:

1. The behavioural slice has a stable name worth modelling at the type level
   (`ActiveVehicle`, not `Vehicle::objects().filter(|f| f.active().eq(true))`
   sprinkled across the codebase).
2. The slice always applies — every query against `ActiveVehicle` should
   include the `active = TRUE` filter; forgetting the filter would be a
   correctness bug, not a feature.
3. The slice is invariant in scope — the filter does not depend on the
   adopter, request context, or runtime state. Use a regular `.filter(...)`
   call when the predicate carries an `Arc<AuthContext>` or similar.
4. You want per-type lifecycle hooks (`before_create`, `after_save`, etc.)
   that fire for the slice but not for the parent — for example, `ActiveVehicle`
   may carry an audit-log hook that `Vehicle` itself does not.

If any of those conditions fail, prefer a regular `.filter(...)` call at the
query site over a proxy declaration.

## Declaring a proxy

The parent model is a regular `#[model(...)]` declaration:

```rust
use djogi::prelude::*;

#[model(table = "vehicles")]
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub make: String,
    pub model: String,
    pub price: i64,
    pub active: bool,
    pub archived: bool,
}
```

The proxy declares the **same** table name + a `proxy_for = ParentType`
attribute. `ParentType` is a single type name in scope — the parent itself,
or an import or type alias of it (`use fleet::Vehicle as Base;`,
`type Base = fleet::Vehicle;`); the proxy records the model the name
resolves to. `proxy_for = Self`, or the proxy's own type name, is refused:
a proxy maps another model's table. Field declarations mirror the parent (proxies and parents share
storage; the field shape must match):

```rust
#[model(
    table = "vehicles",
    proxy_for = Vehicle,
    default_filter = |f| f.active.eq(true),
    default_order = [(price, Desc)],
)]
#[derive(Debug, Clone)]
pub struct ActiveVehicle {
    pub make: String,
    pub model: String,
    pub price: i64,
    pub active: bool,
    pub archived: bool,
}
```

Two attributes drive proxy behaviour:

- **`default_filter = |f| ...`** — a closure returning a filter
  predicate over the model's field accessors. AND-composed into every
  `QuerySet<ProxyModel>` on construction.
- **`default_order = [(field, Asc|Desc), ...]`** — ordering applied to every
  freshly constructed queryset. Adopter `.order_by(...)` calls **append**,
  not replace (matching the existing queryset convention; one rule for every
  queryset shape).

Both are optional — declaring `proxy_for = Parent` without either is valid
(useful when you only want per-type hooks).

## What's allowed in `default_filter`

The closure body parses through a closed grammar at macro-expand time. The
v0.1.0 surface accepts:

- Field accessors `f.<column>` (single-segment ident; the binding identifier
  matches the closure's parameter name).
- Comparison predicates: `eq`, `neq`, `gt`, `gte`, `lt`, `lte`.
- Null predicates: `is_null`, `is_not_null`.
- Range predicates: `between(lo, hi)`.
- Boolean combinators: `.and_with(...)`, `.or_with(...)`.
- Inline literals: `bool`, integer, float, string, the keyword `null`.

Anything outside this grammar — runtime variables, function calls,
unrecognised methods — surfaces a span-precise compile error pointing at the
offending node. The compile error suggests implementing
`Model::default_filter_condition` by hand, which is not possible: `#[model]`
already writes the whole `impl Model`.

The closed grammar is intentionally narrow. Use an inline literal, or apply
a runtime value with `.filter(...)` where you build the query.

### Column references must be declared

`default_filter` and `default_order` are lowered to SQL when the proxy
expands — the closure is never compiled — so every column they name is
checked against the proxy's own fields (plus `id`, `created_at`, and
`updated_at`). A column the proxy does not declare, or a spelling that differs
from the declaration only by case, is a compile error on the reference. A raw
identifier field such as `r#type` is referenced as `(r#type, Asc)` in
`default_order`; `default_filter` cannot reference it, because the filter is
SQL text the encrypted-column operand check does not read — apply such a
condition with `.filter(...)` where the queryset is built.

## What `default_order` accepts

A non-empty list of `(field_ident, Asc|Desc)` tuples. The list parses as a
literal Rust array expression:

```rust
default_order = [(price, Desc), (created_at, Asc)],
```

Empty arrays (`default_order = []`) are rejected at parse time — silently
emitting no override would surface as adopter confusion ("why did my
`default_order` disappear?"). Either provide at least one entry or omit the
attribute entirely.

`Asc` / `Desc` are bare identifiers (no string literals); `NullsOrder` is
fixed at the Postgres default for v0.1.0. Override per-call via the regular
`OrderExpr::nulls_first()` / `nulls_last()` modifiers when needed.

## Composition with adopter `.filter(...)` / `.order_by(...)`

The proxy default filter is the **prefix** that no adopter call can drop:

```rust
ActiveVehicle::objects()
    .filter(|f| f.price().gte(50000))
    .fetch_all(&mut ctx).await?;

// Emits SQL roughly:
//   SELECT ... FROM vehicles WHERE ((active = TRUE) AND price >= $1)
//   ORDER BY price DESC
```

The proxy default ordering is the **prefix** to which adopter `.order_by(...)`
calls append:

```rust
ActiveVehicle::objects()
    .order_by(|f| f.id().asc())
    .fetch_all(&mut ctx).await?;

// Emits SQL roughly:
//   SELECT ... FROM vehicles WHERE (active = TRUE)
//   ORDER BY price DESC, id ASC
```

The append rule keeps one consistent ordering rule across every queryset
shape (proxy or non-proxy) — adopters never need to remember whether their
`.order_by(...)` replaces or composes.

## Relations that point at a proxy

`prefetch`, `select_related` and the accessors of `many_to_many!` and the
reverse macros apply the proxy's `default_filter` to the rows they load. For a
`ForeignKey<ActiveVehicle>` that points at an inactive vehicle,
`row.get(...)` returns `None`, as for a missing row.

`ActiveVehicle::get(...)`, `refresh_from_db` and `ForeignKey::fetch` read one
row by its primary key and do **not** apply the default filter.

## Bulk operations

`ActiveVehicle::objects().delete()` AND-composes the default filter into the
DELETE's WHERE clause:

```sql
DELETE FROM vehicles WHERE (active = TRUE)
```

Per [Decision D5](../spec/decisions.md), there is **no runtime warning** on
proxy bulk-delete — the proxy filter scopes the operation correctly by
construction. Adopters who want to bypass the proxy filter and operate on the
parent table use `Vehicle::objects().delete()` directly.

The same scoping applies to queryset updates. `bulk_upsert` is an
`INSERT ... ON CONFLICT` statement and does **not** apply the default filter.

## Migration-differ behaviour (schema-passthrough)

Proxy descriptors are **skipped** from migration-differ DDL emission. The
parent model owns the table; the proxy contributes no separate `CREATE TABLE`,
no separate indexes, no separate FK constraints. Two proxies of the same
parent coexist without surfacing duplicate-table-in-bucket collisions.

### Constraint: tables must match

The proxy's `table = "..."` declaration must match the parent's `table` value.
Every `#[model]` exposes its table and columns as compile-time storage
metadata, so a proxy whose table differs from its parent's fails to compile,
with the error on its `proxy_for` value. Building a `DjogiPool` and
projecting migrations repeat the check across the registered models.

### Constraint: field shapes must match

Proxies share storage with their parent. Every column a proxy declares must
exist on the parent — a proxy cannot map a column of a different table — and
must declare the same at-rest codec as the parent's column; an encrypted
column must also have the same nullability. A violation fails to compile,
with the error on the proxy's field. Encrypted columns encode and decode
under the parent's storage identity (for a chain of proxies, the root
parent's), so the proxy and the parent read each other's ciphertext; see
[Encrypted at rest](encrypted-at-rest.md#proxies-share-their-parents-storage-identity).

A proxy must repeat its parent's policy, or it does not compile: each column
the parent declares with a
[redaction policy](protected-fields.md#redaction-policies) needs a policy on
the proxy's field too.

Rust types are not compared across the two declarations: if the parent
declares `pub price: i64` and the proxy declares `pub price: f64`, the
resulting `FromPgRow` decoding fails at runtime. Keep the field types
identical between proxy and parent.

## Events

A proxy shares its parent's table, and the table's outbox with it, so the
event policy is the storage owner's — the root model of the chain. A proxy
cannot declare `#[model(events)]` or `#[field(outbox = "...")]`; declare
them on the owner. When the owner publishes events, the proxy cannot build
the owner's event from its own columns, so every write through it is
refused with `DjogiError::ProxyEventWrite` before any SQL (and
`INSERT ... SELECT` / `MERGE` into it with `DjogiError::EventWriteUnsupported`);
write those rows through the owner. Queries through the proxy are
unaffected. See [Transactional Outbox](./outbox.md#proxies-follow-their-tables-owner).

## Composition with `#[model(soft_deletable)]` / `#[model(auditable)]`

**`#[model(soft_deletable)]`.** A model declared `soft_deletable` excludes
deleted rows from `objects()` automatically. A proxy does not inherit this
from its parent: declare `soft_deletable` on the proxy too, and its
`default_filter` and the `deleted_at IS NULL` filter are both applied.
`objects_including_deleted()` drops only the soft-delete filter.

**`#[model(auditable)]` populator behaviour:** the parent's auditable
composition populator fires; the proxy's per-type lifecycle hooks (if any)
fire alongside in the normal hook sequence.

## Constraints summary

- The proxy's `table = "..."` MUST match the parent's (compile error
  otherwise).
- A table has exactly one non-proxy model, across every app. A second model
  over the same table MUST be declared with `proxy_for`; building a
  `DjogiPool` or projecting migrations rejects two independent models on one
  table even when they belong to different apps, because generated SQL names
  tables unqualified and nothing routes a model's queries to its app's
  database.
- Every column the proxy declares MUST exist on the parent with the same
  at-rest codec, and an encrypted column with the same nullability (compile
  error otherwise). Field types SHOULD match the parent's (mismatched types
  fail decode).
- A column the parent declares with a redaction policy MUST declare one on the
  proxy too (compile error otherwise).
- `default_filter` accepts only inline-literal RHS (bool / integer / float /
  string / `null`); a runtime value goes in a `.filter(...)` call
  instead.
- `default_order` requires a non-empty array if present.
- A proxy cannot declare `events` or `#[field(outbox = "...")]`, and refuses
  every write when its storage owner publishes events.
- Generic proxies (`#[model(proxy_for = Vehicle<T>)]`) are not yet
  supported — concrete-type proxies only in v0.1.0.

## Related documents

- [Models](models.md) — base `#[model(...)]` attribute reference.
- [Queries](queries.md) — `QuerySet<T>` API, `.filter(...)`, `.order_by(...)`.
- [Hooks and Composition](./hooks.md) — `#[model(auditable)]`, `#[model(soft_deletable)]`, `ModelHooks`.
