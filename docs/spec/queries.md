> [Back to README](../../README.md) | [All Specs](./index.md)

# The Query API

## 5. The Query API

The query layer is not only a convenience surface. It is part of Djogi's performance contract.

For common production workloads, the efficient Postgres form should be expressible in Djogi itself: explicit eager loading, set-based updates, expression-backed writes, locking, aggregation, typed result shaping, and Postgres-native operators. Raw SQL remains the escape hatch for uncommon SQL shape, not the normal way to recover performance lost to the ORM.

### 5.1 Await Strategy

In application code, `.await` is required and explicit — standard Rust async, no surprises.

In the planned shell (not available in this release), all terminal methods block transparently via an internal `block_on`. No `.await`, no async ceremony. The developer writes the same API in both contexts; the shell just removes the noise.

### 5.2 Instance Operations
```rust
// Fetch by PK
let mut car = Vehicle::get(&mut ctx, id).await?;

// Mutate and persist
car.gas_fill = 70;
car.save(&mut ctx).await?;

// Delete
car.delete(&mut ctx).await?;

// Create — struct is the input, framework populates id/created_at/updated_at
let car = Vehicle::create(&mut ctx, Vehicle {
    make: "Toyota".into(),
    model_name: "Camry".into(),
    gas_fill: 50,
    active: true,
    ..Default::default()    // framework fields — ignored on input
}).await?;
```
### 5.3 QuerySet — Lazy Builder

`QuerySet<T>` accumulates filters and options. Nothing hits the database until a terminal method is called.
```rust
let results = Vehicle::objects()
    .filter(|f| f.gas_fill().gte(69))
    .order_by(|f| f.gas_fill().desc())
    .limit(10)
    .fetch_all(&mut ctx).await?;
```
QuerySets are cheap to clone and compose:
```rust
let active = Vehicle::objects().filter(|f| f.active().eq(true));

let cheap = active.clone().filter(|f| f.price().lte(20_000)).fetch_all(&mut ctx).await?;
let fast  = active.clone().filter(|f| f.horsepower().gte(300)).fetch_all(&mut ctx).await?;
```

The query builder must make query count and SQL shape predictable. Djogi does not hide lazy loading behind field access; relation loading is always explicit (`fetch`, `prefetch`, `select_related`). If a query performs extra round trips, those round trips must be visible in the API surface.
### 5.4 Field Condition Methods

| Method | SQL equivalent |
|---|---|
| `.eq(val)` | `= $n` |
| `.neq(val)` | `!= $n` |
| `.gte(val)` | `>= $n` |
| `.gt(val)` | `> $n` |
| `.lte(val)` | `<= $n` |
| `.lt(val)` | `< $n` |
| `.in_list(vals)` | `IN ($n, ...)` |
| `.is_null()` | `IS NULL` |
| `.contains(s)` | `ILIKE '%s%'` |
| `.starts_with(s)` | `ILIKE 's%'` |
| `.between(a, b)` | `BETWEEN $n AND $m` |

Conditions are combinable inline:
```rust
.filter(|f| f.gas_fill().gte(50) & f.active().eq(true))
.filter(|f| f.make().eq("Toyota".to_string()) | f.make().eq("Honda".to_string()))
```
### 5.5 Programmatic Filter API

For dynamic construction and shell use where closures are unavailable:
```rust
let filter = VehicleFilter::new()
    .gas_fill(Gte(69))
    .active(Eq(true));

Vehicle::objects()
    .filter_struct(filter)
    .fetch_all(&mut ctx).await?;
```
### 5.6 Underlying Engine — Native `ConditionBuilder` over `SqlAccumulator`

`QuerySet<T>` compiles its `Condition` tree into SQL via Djogi's own internal `ConditionBuilder`, which writes through `pg::accumulator::SqlAccumulator` — a thin owned-strings + bound-values pair handed to `tokio_postgres::Client::query` at terminal time. The framework does not depend on any third-party query-building crate; this layer is owned entirely by Djogi.

The typed `ConditionBuilder` shape is built on `tokio-postgres + deadpool-postgres + postgres-types`, not a third-party query-builder crate.

| Layer | What it does |
|---|---|
| `QuerySet<T>` + filter closures | Developer-facing API; accumulates a typed `Condition` tree |
| `Condition` → `ConditionBuilder` | Djogi-internal: walks the tree, emits `push_sql` / `push_bind` calls onto a `pg::accumulator::SqlAccumulator` with correct `$n` numbering |
| `SqlAccumulator` | Owns the raw SQL string + the `Vec<Box<dyn ToSql + Sync + Send>>` bound-values buffer, and records where each placeholder is. Composing two queries renumbers only those positions, so other text such as `'$1'` or `tenant$1` is never changed |
| `tokio_postgres::Client::query` | Executes the built query; rows decode through `FromPgRow` into the model type |

Developers can drop down to Djogi's raw SQL helpers for queries that exceed the `QuerySet` surface, but this is an explicit bypass that must be justified at the call site:
```rust
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#234): typed QuerySet does not expose this bespoke predicate shape.
async fn toyota_with_fill(ctx: &mut DjogiContext) -> djogi::Result<Vec<Vehicle>> {
let rows = ctx.raw_query::<Vehicle>(
    "SELECT * FROM vehicles WHERE make = $1 AND gas_fill > $2",
    &[&"Toyota", &50_i32],
).await?;
Ok(rows)
}
```

For shapes outside the typed `FromPgRow` decoder (recursive CTEs, custom row tuples, scalar aggregates), `ctx.raw_scalar`, `ctx.raw_fetch_one`, and the other `RawAccessExt` helpers cover the remaining cases. Direct `tokio_postgres::Client` access is not a public `DjogiContext` API.

### 5.7 Typed INSERT ... SELECT

Adopter shape — copy rows from one model's queryset into another model's
table, with closure-built column mappings:

```rust
use djogi::prelude::*;

// Archive completed orders into an archive table.
CompletedOrder::objects()
    .filter(|f| f.completed_at().lt(cutoff))
    .insert_into::<OrderArchive, _, _>(|target, source| vec![
        target.original_id().copy_from(source.id().as_insert_source()),
        target.title().copy_from(source.title().as_insert_source()),
        target.completed_at().copy_from(source.completed_at().as_insert_source()),
        // A constant column on every archived row. `InsertSelectSource::literal`
        // is polymorphic in the source model; `S` is inferred from the closure
        // return type as the enclosing source model.
        target.status().copy_from(InsertSelectSource::literal("ARCHIVED".to_string())),
    ])
    .execute(&mut ctx).await?;
```

Contract:

- The closure receives `(T::Fields, S::Fields)` and returns one or more
  [`InsertSelectColumn<S, T>`]s via
  `target_field.copy_from(source_operand)`, where `source_operand` is an
  [`InsertSelectSource<S, V>`] built from `source.col().as_insert_source()`
  or [`InsertSelectSource::literal(...)`]. Each mapping pins the target
  column's `V` to the source operand's `V` at compile time — a type
  mismatch fails to compile rather than producing a runtime Postgres type
  error.
- Source/target identity is type-checked: passing a target-side field
  where a source-side operand is required (or vice-versa) is rejected
  by the type system at the closure-return inference step, not the
  runtime emitter. See the pinned compile-fail fixtures under
  `djogi/tests/compile_fail/insert_select_*` for the negative cases.
- The target's framework columns (`id`, `created_at`, `updated_at`) are
  populated by their column-level `DEFAULT` clauses — the emitter never
  names them unless the closure explicitly maps them. Matches
  `Model::create`'s contract.
- The terminal returns the affected row count.
- WHERE / ORDER BY / LIMIT / OFFSET on the source are emitted into the
  SELECT side; `QuerySet::none()` short-circuits to `Ok(0)`.
- The terminal returns `DjogiError::Validation` when the source carries
  state that cannot be safely represented in INSERT...SELECT
  (`prefetch`, `select_related`, `cache`, a non-default `LockMode`, or
  a non-default `DistinctMode`).

`VALUES` inline relations as join sources are presently not supported by this
surface. For `MERGE INTO ... USING ...`, use the typed MERGE surface described
in [5.8 Typed MERGE INTO](#58-typed-merge-into).

### 5.7a PG18 OLD/NEW RETURNING

PostgreSQL 18 added `OLD`/`NEW` aliases in `RETURNING` clauses for `UPDATE` and `DELETE`. Djogi exposes this through:

- `Model::update_returning_pair(self, ctx) -> Result<ReturningPair<Self>>` — consuming update that returns both pre- and post-update row snapshots in a single round-trip.
- `UpdateStmt::execute_returning_pairs(ctx) -> Result<Vec<ReturningPair<T>>>` — bulk update returning one pair per affected row.
- `Model::delete_returning(self, ctx) -> Result<Self>` — consuming delete that returns the pre-delete DB snapshot.
- `QuerySet::delete_returning(ctx) -> Result<Vec<T>>` — bulk delete returning one snapshot per deleted row.

`ReturningPair<T>` has `pub old: T` and `pub new: T`. Both are non-null, fully-typed model instances decoded from the database using `FromJoinedPgRow` with the reserved `__djogi_old__` / `__djogi_new__` prefixes.

**Requires PostgreSQL 18 or later.** No fallback or polyfill is provided; Djogi's floor (PostgreSQL 19) always provides it.

**Bulk memory warning.** `execute_returning_pairs` and `QuerySet::delete_returning` materialize one value per affected row. Apply `.filter(...)` to narrow the queryset before calling these terminals on large tables.

**INSERT** — `create` already returns the DB post-image; no pair type is needed. PG `OLD` is normally NULL for a simple INSERT.

**MERGE** — MERGE result hydration is presently not supported. `ReturningPair<T>` is intentionally non-optional to preserve UPDATE ergonomics.

### 5.7b VALUES Inline-Relation Joins

`InlineValues<Row>` holds a typed `Vec<Row>` of tuple data computed in Rust.
`QuerySet<T>::join_values` / `left_join_values` join it against the model
table with a structured, typed `ON` predicate via `FieldRef::eq_values` /
`DjogiField::eq_values`. `QuerySet<T>::cross_join_values` is the explicit
cartesian-product sibling when no `ON` predicate is desired.

SQL shape:

```sql
SELECT
    __djogi_m.<col>  AS <col>, ...,       -- T's COLUMN_LIST
    <alias>.<vcol_0> AS __djogi_values_0, -- projected values cols
    ...
FROM <table> AS __djogi_m
INNER JOIN (VALUES
    ($1::BIGINT, $2::DOUBLE PRECISION),   -- first row: per-column casts
    ($3, $4)                              -- subsequent rows: bare
) AS <alias>(<vcol_0>, ...)
  ON __djogi_m.<model_col> = <alias>.<vcol_0>
[WHERE __djogi_m.<filter_col> op $n]
[ORDER BY ...] [LIMIT $n] [OFFSET $n]
```

Key design properties:

- No implicit `ON TRUE` / cartesian join.  The predicate is always explicit
  on `join_values` / `left_join_values`; explicit cartesian products use
  `cross_join_values`.
- All row data binds through `SqlAccumulator::push_bind`; alias and column
  identifiers are validated with `check_user_supplied_ident` at construction.
- First-row placeholders are cast (`$1::BIGINT`) so Postgres can infer column
  types even for otherwise ambiguous NULL rows.
- Empty `InlineValues` short-circuits on inner join (no DB round-trip) and
  returns typed NULLs for the values side on left join.
- Unsupported left-queryset state (`prefetch`, `select_related`, `cache`,
  row locks, non-default `distinct`) returns `DjogiError::Validation`.
- `left_join_values` uses a framework-owned presence sentinel column to
  distinguish "no match" from "matched row with nullable columns". Result
  shape is pair-based: multiple matching VALUES rows produce multiple
  `(T, Option<Row>)` pairs for the same left row.
- Tuple rows arity 1–6.  Supported scalars: standard integers (incl. widened
  `i8/u8/u16/u32/u64`), floats, `bool`, `Decimal`, `Uuid`, `HeerId`,
  `HeerIdDesc`, `RanjId`, `RanjIdDesc`, `DateTime`, `Date`, `Time`,
  `PrimitiveDateTime`, `Interval`, `Vec<u8>`, and `Option<T>` for each.

Entry points:

- `join_values(...) -> Vec<(T, Row)>` — INNER JOIN against the inline relation.
- `left_join_values(...) -> Vec<(T, Option<Row>)>` — LEFT JOIN; unmatched rows
  decode as `None`.
- `cross_join_values(...) -> Vec<(T, Row)>` — explicit cartesian join with no
  `ON` predicate.

Adoption note: very large client-side value lists should be loaded into a
temporary/staging table instead of sent as `VALUES`; Postgres planning cost
grows with `VALUES` size.  Keep per-query VALUES under ~1 000 rows as a rule
of thumb.  The framework rejects lists where `rows × arity > 65 535`
(Postgres parameter ceiling) and also rejects terminals whose extra filter /
pagination binds would push the final query above that ceiling.

### 5.8 Typed MERGE INTO

Adopter shape — perform upserts, "update if changed" guards, or soft-deletions
using a single statement that synchronizes a source relation into a target table:

```rust
use djogi::prelude::*;

source_qs.merge_into::<Target, _, _>(|target, source| {
    target.external_id().merge_on_eq(source.external_id())
})
.when_matched_and_update(Some(
    Target::fields().payload().is_distinct_from_source(Source::fields().payload())
), vec![
    Target::fields().payload().merge_copy_from(Source::fields().payload()),
])
.when_not_matched_then_insert(None, vec![
    Target::fields().external_id().merge_insert_from(Source::fields().external_id()),
    Target::fields().payload().merge_insert_from(Source::fields().payload()),
])
.execute(&mut ctx).await?;
```

Contract:

- The entry point `merge_into` receives a closure `(T::Fields, S::Fields)` and
  returns one or more join conditions via `target.col().merge_on_eq(source.col())`.
- `WHEN MATCHED [AND condition] THEN UPDATE SET ...` allows updating the matched
  target row using source values, literal values, or target-field expressions.
- `WHEN NOT MATCHED [BY TARGET] [AND condition] THEN INSERT (...) VALUES (...)`
  allows inserting a new row when the source row has no target counterpart.
  Conditions on this branch are source-only; use source-side condition builders
  such as `Source::fields().payload().merge_source_eq_value("new")`.
- `WHEN MATCHED [AND condition] THEN DELETE` removes the target row.
- `WHEN NOT MATCHED BY SOURCE [AND condition] THEN [UPDATE | DELETE]` allows
  acting on target rows that have no source counterpart. PostgreSQL introduced
  this `BY SOURCE` form in 17; Djogi's supported PostgreSQL floor is 19.
- **Auto-stamping**: `UPDATE` actions automatically append `updated_at = now()`.
- **Validations**:
  - Rejects `source.none()` (structural empty) by default if `BY SOURCE` branches
    exist to prevent unintentional broad updates.
  - `BY SOURCE` predicates are constrained to target-only fields (use
    `merge_target_*` builders such as `merge_target_eq_value(true)`).
  - Rejects source state that cannot be safely represented (`prefetch`,
    `select_related`, `cache`, `lock`, `distinct`).
  - Rejects manual assignment to `updated_at` and duplicate target columns.
- **Convenience**: `when_matched_update_changed(updates)` automatically builds
  an `IS DISTINCT FROM` condition for the mapped columns.

### 5.9 Performance Contract

The query API is expected to support efficient Postgres forms for the workload shapes Djogi targets. That means:

- expression-backed filtering and updates via typed `Expr<V>` handles are
  part of the framework
- aggregation, subqueries, locking, and typed result shaping are part of normal ORM work, not exceptional edge cases
- explicit eager loading must keep query counts understandable and avoid hidden N+1 behavior
- large-result evaluation must eventually support streaming/chunking rather than requiring full materialization
- generated SQL must remain inspectable, and `EXPLAIN` support belongs in the public query surface

This contract is why Djogi owns its `ConditionBuilder` and later expression IR directly instead of treating advanced query power as an optional wrapper around raw SQL.

### 5.10 Pair-Tuple Window Functions — Expr Support and V1 Restrictions

The pair-tuple annotation surface (`JoinedQuerySet::annotate`) supports
window functions (`RowNumber`, `Rank`, `DenseRank`) with both
column-reference-based and expression-based partition/order keys:

- **Column references:** `partition_by_pair(side, field)`,
  `order_by_pair_asc(side, field)`, `order_by_pair_desc(side, field)`.
- **Expressions:** `partition_by_pair_expr(side, expr)`,
  `order_by_pair_expr_asc(side, expr)`,
  `order_by_pair_expr_desc(side, expr)`.

**V1 architectural restriction (permanent):** Expressions passed to
`*_pair_expr` methods must reference fields from the declared side only.
Cross-pair arithmetic (e.g., `l.score / r.score`) requires
`ExprNode::PairField`, which is not implemented in v0.1.0 and has no
planned implementation timeline. The restriction is architectural — no
compile-time guard is possible — because the expression is evaluated in a
single-side `SqlEmitContext::joined(<alias>)`, and referencing the other
side's alias produces a Postgres `42P01 missing FROM-clause` error at
execute time.

Additional v0.1.0 restrictions on the expression path:

- `#[computed]` fields are unsupported — the macro-emitted computed-field
  SQL is not available inside the `Expr<V>` node structure.
- `RawSql` expressions are unsupported — the arbitrary SQL string cannot
  be projected through the side-alias context.
- Nodes that are not alias-safe — aggregates, subqueries, full-text-search
  functions (`TsRank`, `TsRankCd`, `TsMatch`), `ArrayLength`, raw SQL
  fragments, spatial expressions, `RowAggregate`, outer-ref nodes, and
  `Excluded` — are rejected at **fetch time** with `DjogiError::Validation`
  via `is_allowed_window_expr_node`. The builders (`partition_by_pair_expr`,
  `order_by_pair_expr_asc`, `order_by_pair_expr_desc`) are infallible
  (`-> Self`) and never panic. Rejection is uniform across debug and release
  builds. The accepted set is: field references, literals, arithmetic
  (`Add`, `Sub`, `Mul`, `Div`), boolean operations (`And`, `Or`, `Not`),
  `IsNull`/`IsNotNull`, `Coalesce`, `Cmp`, `Case` (over accepted nodes),
  and trgm similarity expressions (`TrgmSimilarTo`, `TrgmSimilarityScore`)
  when the `trgm` feature is enabled.
