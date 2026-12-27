> [Back to README](../../README.md) | [All Guides](./index.md)

# Queries

`QuerySet<T>` is Djogi's lazy typed query builder. A queryset accumulates
filters, ordering, distinct mode, and pagination without touching the
database; only terminal methods (`fetch_all`, `count`, `update`, …) emit
SQL and execute it against a `&mut DjogiContext`.

`QuerySet<T>` is designed for production workloads. Raw SQL remains available
as an escape hatch for query shapes the typed API doesn't yet cover.

---

## `Model::objects()`

Every `#[model]`-annotated struct gains an `objects()` default method that
returns an empty `QuerySet<T>`:

```rust
use djogi::prelude::*;

let qs: QuerySet<Post> = Post::objects();
// Nothing has hit the database — `QuerySet` is a structural builder.
```

`objects()` is the only constructor you need. `QuerySet::<T>::new()` also
compiles (it is what `objects()` delegates to) but reads less clearly at
the call site.

Every builder method consumes `self` and returns `Self`. Cloning a
queryset is cheap — the condition tree and ordering list are structural
vectors with no owned SQL buffer — so an `if`/`else` branch that reuses
a partially-built queryset is idiomatic:

```rust
let base = Post::objects().filter(|f| f.published().eq(true));
let qs = if show_archive {
    base.clone().order_by(|f| f.view_count().desc())
} else {
    base.clone().order_by(|f| f.created_at().desc()).limit(20)
};
```

---

## Filters

`.filter(|f| ...)` AND-s a closure's return value onto the accumulating
condition tree. The closure receives a default-constructed `T::Fields`
(a ZST) whose methods return typed `DjogiField<T, V>` handles:

```rust
Post::objects()
    .filter(|f| f.published().eq(true))
    .filter(|f| f.view_count().gte(100))
    // published = $1 AND view_count >= $2
```

Each lookup method consumes the field handle and returns one predicate leaf.
The handle is `Copy`, so the same one can be used twice in one closure:

```rust
Post::objects().filter(|f| {
    let v = f.view_count();
    v.gte(10) & v.lte(100)
    // view_count >= $1 AND view_count <= $2
});
```

Predicates combine with `&` and `|`. Predicates that are already `Condition`
values (for example the spatial `within_km`) also have the fluent `and_with` /
`or_with` methods and the prefix forms `Condition::and(a, b)` /
`Condition::or(a, b)`.

### `.exclude(|f| ...)` — negation

`.exclude(|f| ...)` is the logical inverse of `.filter` — the inner
condition is wrapped in SQL `NOT` and AND-ed onto the tree:

```rust
Post::objects().exclude(|f| f.title().eq("draft".to_string()))
// NOT (title = $1)
```

### Lookup methods

The typed closure surface exposes the following lookups. The
`{Model}Fields` ZST received by the closure returns
`DjogiField<T, V>` handles; the `DjogiField` API wraps the inner
`FieldRef<T, V>` and exposes the portable (cache-binding eligible)
variants alongside it. Non-string methods are available on any `V`;
string-only methods require `V = String`.

| Method | SQL | Applies to |
|---|---|---|
| `.eq(v)` | `col = $1` | any `V: IntoFilterValue` |
| `.neq(v)` | `col <> $1` | any |
| `.gt(v)` / `.gte(v)` | `col > $1` / `col >= $1` | any |
| `.lt(v)` / `.lte(v)` | `col < $1` / `col <= $1` | any |
| `.between(a, b)` | `col BETWEEN $1 AND $2` | any |
| `.in_(it)` | `col IN ($1, $2, …)`; empty → `FALSE` | any; portable / cache-binding eligible; accepts `IntoIterator<Item = V>` |
| `.not_in(it)` | `col NOT IN (…)`; empty → `TRUE` | any; portable / cache-binding eligible |
| `.explicit_pg_predicate().in_list(it)` | `col IN ($1, $2, …)`; empty → `FALSE` | any; non-portable (raw `Condition`); accepts `IntoIterator<Item = V>` |
| `.explicit_pg_predicate().not_in_list(it)` | `col NOT IN (…)`; empty → `TRUE` | any; non-portable (raw `Condition`) |
| `.is_null()` / `.is_not_null()` | `col IS [NOT] NULL` | directly on `Option<T>` columns of a portable type; any column through `.explicit_pg_predicate()` |
| `.iexact(s)` | `LOWER(col) = LOWER($1)` | `V = String` only; takes `&str` |
| `.contains(s)` / `.icontains(s)` | `col ILIKE '%…%'` | `V = String` only |
| `.starts_with(s)` / `.istarts_with(s)` | `col ILIKE '…%'` | `V = String` only |
| `.ends_with(s)` / `.iends_with(s)` | `col ILIKE '%…'` | `V = String` only |
| `.explicit_pg_predicate().regex(s)` | `col ~ $1` — Postgres POSIX regex operator | `V = String` only |
| `.explicit_pg_predicate().iregex(s)` | `col ~* $1` — case-insensitive Postgres POSIX regex | `V = String` only |

`contains` / `starts_with` / `ends_with` escape `%`, `_`, and `\` in the
user input before wrapping with the appropriate prefix/suffix `%` — a
search for `"50%"` matches the literal sequence, not "50 followed by
anything".

`regex` and `iregex` are Postgres features, not Rust ones — `s` is a
Postgres POSIX regex pattern (the same syntax accepted by the `~` and
`~*` SQL operators), evaluated entirely server-side. Djogi never
links a Rust regex engine; the `regex` rule in
[`docs/spec/decisions.md`](../spec/decisions.md) carves out the
Postgres-side `~` / `~*` operators because they are SQL operators
exposed through the typed query API. For literal-substring matching,
prefer `contains` — it escapes `%`, `_`, and `\` and is cheaper to
plan. Reach for `regex` only when the predicate genuinely needs
alternation, anchors, or character classes.

Non-string columns do not resolve the string-only methods — calling
`age.contains(...)` on an `i64` column is a compile error with a localized
"no method named `contains`" message. The type system is the
documentation.

---

## Ordering

`.order_by(|f| ...)` accumulates ordering expressions. Successive calls
**stack** (Django semantics) — they do not replace:

```rust
Post::objects()
    .order_by(|f| f.published().desc())
    .order_by(|f| f.view_count().asc())
    // ORDER BY published DESC, view_count ASC
```

This means library code can add a stable tiebreaker without clobbering
the caller's primary sort key. If you need replace semantics, build the
queryset in one chain rather than calling `order_by` twice.

The closure returns either a single `OrderExpr` (`f.col().asc()` /
`f.col().desc()`) or a `Vec<OrderExpr>` (`vec![f.a().desc(), f.b().asc()]`).

### NULL positioning

`.asc()` / `.desc()` leave NULL positioning at the Postgres default
(NULLS LAST for ASC, NULLS FIRST for DESC). `.nulls_first()` /
`.nulls_last()` force the modifier explicitly:

```rust
Post::objects()
    .order_by(|f| f.view_count().asc().nulls_first())
    // ORDER BY view_count ASC NULLS FIRST
```

---

## Pagination

`.limit(n: u64)` and `.offset(n: u64)` set the SQL `LIMIT` / `OFFSET`.
Both take `u64` so negative values cannot be constructed; the builder
stores them as `Option<i64>` to match Postgres' `BIGINT` bind type and
panics if `n` exceeds `i64::MAX`, in debug and release builds.

```rust
Post::objects()
    .order_by(|f| f.created_at().desc())
    .limit(20)
    .offset(40)
```

`.limit(n)` and `.offset(n)` replace any prior value — calling them
twice does not stack, only `.order_by` does.

---

## Distinct

`.distinct()` emits plain `SELECT DISTINCT *`:

```rust
Post::objects().distinct().fetch_all(&mut ctx).await?;
// SELECT DISTINCT * FROM posts
```

`.distinct_on(|f| ...)` emits Postgres' `SELECT DISTINCT ON (cols...)`
— keeps the first row per `(cols...)` tuple according to the query's
`ORDER BY`. The closure returns a single `FieldRef` or a tuple of up to
six `FieldRef`s:

```rust
Post::objects()
    .distinct_on(|f| f.author_id())
    .order_by(|f| vec![f.author_id().asc(), f.created_at().desc()])
    // SELECT DISTINCT ON (author_id) * FROM posts
    // ORDER BY author_id ASC, created_at DESC
```

Both forms override any prior `.distinct` / `.distinct_on`.

`.count()` on a `distinct_on` queryset wraps the query in a subquery
(`SELECT COUNT(*) FROM (SELECT DISTINCT ON ...)`) so the count reflects
the deduplicated row set, not the raw one.

### With annotations, aggregates and groups

`.annotate(...)` computes its values over every row the filter accepts.
Duplicates are removed next, and `limit` / `offset` page what is left:

```rust
// One row per status: the largest order, plus the total of all orders.
let rows: Vec<(Order, i64)> = Order::objects()
    .distinct_on(|f| f.status())
    .order_by(|f| vec![f.status().asc(), f.amount().desc()])
    .annotate(|f| f.amount().sum())
    .fetch_all(&mut ctx)
    .await?;
// SELECT DISTINCT ON (status) t.id, ..., (SUM(amount) OVER ())::BIGINT AS __djogi_agg_0
// FROM orders AS t ORDER BY status ASC, amount DESC
```

`.qualify(...)` filters that page by a window annotation. Every `.qualify`
condition must hold, as with `.filter`.

`.aggregate(...)`, `.group_by(...)`, `self_pairs()` / `cross_join_with(...)`,
`.in_bulk(...)` and subqueries read only the rows the queryset returns.
`distinct`, `limit`, `offset` and row locks apply first, in a derived table:

```rust
// The sum of the two largest orders.
let top_two: i64 = Order::objects()
    .order_by(|f| f.amount().desc())
    .limit(2)
    .aggregate(|f| f.amount().sum())
    .fetch_one(&mut ctx)
    .await?;
// SELECT (SUM(amount))::BIGINT
// FROM (SELECT * FROM orders ORDER BY amount DESC LIMIT $1) AS orders
```

After `limit`, `offset`, `distinct` or a row lock the groups are built from
that derived table, so `group_by(|f| f.id())` no longer lets the grouped
`order_by` and `having` name the model's other columns (SQLSTATE `42803`). Add
those columns to the group key.

`.count()` and `.exists()` ignore `limit`, `offset`, `order_by` and row
locks: they answer for every match, not for one page.

The VALUES joins (`join_values`, `left_join_values`, `cross_join_values`) are
different: they refuse `distinct` and row locks, and `limit` / `offset` page
the joined pairs.

`prefetch`, `select_related` and `cache` decide what is loaded beside a
row. They have no effect on a query that returns something else, such as an
aggregate, or on `.annotate(...)` and pair queries.

PostgreSQL rejects these combinations:

- an ordering that does not start with the `distinct_on` keys, including the
  `default_order` of a proxy model (SQLSTATE `42P10`);
- a row lock together with `distinct` or `distinct_on`, under `aggregate`,
  `group_by` and in a subquery as for `fetch_all` (`0A000`);
- plain `distinct()` with `order_by_distance`, because `SELECT DISTINCT` orders
  only by selected columns (`42P10`).

---

## Row-level locking

Djogi surfaces Postgres' two row-lock families on every queryset.
Builder methods are last-call-wins and `must_use` — chaining them
without a terminal silently drops the lock.

| Builder | SQL tail | Lock kind | Contention behaviour |
|---|---|---|---|
| `.select_for_update()` | `FOR UPDATE` | exclusive | blocks until released |
| `.nowait()` | `FOR UPDATE NOWAIT` | exclusive | fails fast with `DjogiError::LockConflict` |
| `.skip_locked()` | `FOR UPDATE SKIP LOCKED` | exclusive | silently omits locked rows |
| `.select_for_share()` | `FOR SHARE` | shared | blocks writers, allows peer readers |
| `.for_share_nowait()` | `FOR SHARE NOWAIT` | shared | fails fast with `DjogiError::LockConflict` |
| `.for_share_skip_locked()` | `FOR SHARE SKIP LOCKED` | shared | silently omits exclusively-locked rows |

Pick **FOR UPDATE** when this session intends to write the row after
reading it (the canonical "read-then-write within one transaction"
pattern). Pick **FOR SHARE** when several sessions need to lock the
row against writers but tolerate each other reading concurrently
(typical for two services that each verify a balance before routing
a transfer).

```rust
// Exclusive: claim a job for processing.
let job = Job::objects()
    .filter(|f| f.status().eq(JobStatus::Pending))
    .order_by(|f| f.created_at().asc())
    .limit(1)
    .select_for_update()
    .skip_locked() // skip jobs another worker has already claimed
    .first(&mut tx)
    .await?;

// Shared: every checker locks the row against writers but not each other.
let balance = Account::objects()
    .filter(|f| f.id().eq(account_id))
    .select_for_share()
    .fetch_one(&mut tx)
    .await?;
```

### Pool-backed locks release immediately — wrap in `atomic`

Every row-level lock is scoped to the active transaction. A
pool-backed `DjogiContext` auto-commits each statement, so a lock
acquired on a pool-backed context releases the instant the implicit
transaction closes — **no mutual exclusion** between the fetch and any
follow-up step. Wrap correctness-sensitive lock chains in
`djogi::transaction::atomic` so the lock survives the read-then-decide
window.

### Contention modifiers are family-specific

`.nowait()` and `.skip_locked()` historically imply `FOR UPDATE` and
always set the FOR UPDATE family of variants — calling either after
`.select_for_share()` silently swaps the base lock back to FOR UPDATE.
For FOR SHARE contention semantics, use the dedicated
`.for_share_nowait()` / `.for_share_skip_locked()` methods. Mixing
families (e.g. `.select_for_update().for_share_nowait()`) is also
last-call-wins — the second call sets the lock outright.

---

## Terminal methods

Terminal methods consume the queryset, emit SQL via the framework's
`SqlAccumulator` (positional `$n` parameters over `tokio-postgres`),
and execute against a caller-provided `&mut DjogiContext`. The
context unifies pool and transaction handling: construct one with
`DjogiContext::from_pool(pool)` for pool-backed use, or pass the
context an enclosing transaction scope hands you.

| Method | Returns | Notes |
|---|---|---|
| `.fetch_all(&mut ctx)` | `Result<Vec<T>, DjogiError>` | Every matching row. Requires `T: FromPgRow`. |
| `.fetch_one(&mut ctx)` | `Result<T, DjogiError>` | Exactly one — zero rows → `NotFound`; two or more → `MultipleObjects`. Uses `LIMIT 2` to avoid a `COUNT(*)` round trip. |
| `.first(&mut ctx)` | `Result<Option<T>, DjogiError>` | `LIMIT 1`; returns `None` when no row matches. Pair with `.order_by(...)` for a deterministic choice. |
| `.count(&mut ctx)` | `Result<i64, DjogiError>` | `SELECT COUNT(*) …` (or subquery-wrapped when `distinct_on` is set). |
| `.exists(&mut ctx)` | `Result<bool, DjogiError>` | `SELECT EXISTS(SELECT 1 … LIMIT 1)` — stops scanning at the first match. |

### `fetch_one` exact-one contract

`fetch_one` overrides any user-supplied `limit` with `LIMIT 2`. The
two-element case maps to `DjogiError::MultipleObjects` with a sentinel
`count_seen = 2` — the value is "at least 2", not the true matching-row
count (the cap is intentional; callers who need the precise count call
`.count()` separately).

When you want "any row that matches" rather than "the unique row that
matches", use `.first(...)`.

---

## `.none()` — short-circuit

`queryset.none()` returns a queryset with no rows: the terminals below
return the empty result **without issuing any SQL**. Any filters, ordering
or limits already chained are discarded, and nothing chained afterwards
brings rows back.

Where a `none()` queryset is part of a statement that still runs, it
contributes no row: `stream` yields nothing, `.aggregate(...)` returns the
aggregate of an empty input (`0` for a count, `NULL` for a sum),
`.group_by(...)` returns no group, `Exists` is false, a lateral join finds
no match, a tree query reaches nothing, `materialize_closure` writes nothing, and `group_by_region` puts every row
in the `None` bucket.

```rust
let qs = if user.is_authenticated {
    Post::objects().filter(|f| f.published().eq(true))
} else {
    Post::objects().none()
};
qs.fetch_all(&mut ctx).await?;  // returns `Ok(vec![])` on the `none()` branch
```

Short-circuit identities per terminal:

| Terminal | Short-circuit return |
|---|---|
| `fetch_all` | `Ok(vec![])` |
| `fetch_one` | `Err(DjogiError::NotFound { .. })` |
| `first` | `Ok(None)` |
| `count` | `Ok(0)` |
| `exists` | `Ok(false)` |
| `update(...).execute(...)` | `Ok(0)` |
| `delete(...)` | `Ok(0)` |

---

## Programmatic filters — `{Model}Filter`

The closure API is the preferred user surface, but three callers cannot
write a Rust closure at compile time:

- The planned Rhai **shell** — no Rust closures.
- The planned admin UI — filter criteria will arrive over HTTP as `(column, op, value)` triples.
- Dynamic assemblers — search/export jobs built from a config file.

The `#[model(table = "...")]` attribute macro emits a `{Model}Filter`
struct alongside `{Model}Fields`. Each setter takes a `Lookup<V>` whose
`V` is pinned to the column's declared Rust type:

```rust
use djogi::prelude::*;

let filter = PostFilter::new()
    .published(Lookup::Eq(true))
    .view_count(Lookup::Gte(50i32))
    .title(Lookup::Contains("rust".to_string()));

let rows = Post::objects()
    .filter_struct(filter)
    .fetch_all(&mut ctx)
    .await?;
```

`Lookup<V>` variants: `Eq`, `Neq`, `Gt`, `Gte`, `Lt`, `Lte`, `In(Vec<V>)`,
`NotIn(Vec<V>)`, `IsNull`, `IsNotNull`, `Contains(String)`,
`StartsWith(String)`, `EndsWith(String)`, `Between(V, V)`,
`Regex(String)`, `IRegex(String)`. `Contains` / `StartsWith` / `EndsWith`
map to the case-insensitive `ILIKE` operators, matching the closure API's
default. `Regex(String)` routes to the Postgres `~` operator
(case-sensitive POSIX regex, server-side — see the closure-API `.regex`
notes above for the Postgres-feature framing). `IRegex(String)` routes to
the Postgres `~*` operator (case-insensitive POSIX regex, server-side —
same Postgres-feature framing as `Regex`; see the closure-API `.iregex`
notes above).

`Lookup` is `#[non_exhaustive]` — new variants are added as needed without
a breaking change.

### Null checks on nullable columns

For every nullable column (declared `Option<T>`) the macro also emits two
value-free setters — `<field>_is_null()` and `<field>_is_not_null()` — the
supported way to express `IS NULL` / `IS NOT NULL` through `{Model}Filter`:

```rust
let filter = PostFilter::new()
    .score_is_null()          // score IS NULL
    .published(Lookup::Eq(true));

let filter = PostFilter::new().score_is_not_null();  // score IS NOT NULL
```

These select the same rows as the closure API's
`f.score().explicit_pg_predicate().is_null()` / `.is_not_null()` and
work on **any** nullable column — including those whose inner type does not
implement `IntoFilterValue` (`Option<Jsonb<T>>`, `Option<GeoPoint>`, user
newtypes). Prefer them over passing `Lookup::IsNull` to the generic setter:
the generic setter pins its value type to the column's declared type, so
`PostFilter::new().score(Lookup::IsNull)` does **not** compile for an
`Option<i32>` column (`Option<i32>` has no `IntoFilterValue` impl). The
`<field>_is_null()` setter is emitted only for nullable columns; a
non-`Option` column has no such method.

> **Name-collision suppression:** if a generated helper name would collide
> with another field's setter (for example, a model has both `flag: Option<bool>`
> and `flag_is_null: bool`), the conflicting helper is silently suppressed to
> preserve a valid struct API. In that case use the closure-based filter API
> instead: `.filter(|f| f.flag().explicit_pg_predicate().is_null())`. That form
> works for every nullable column; plain `f.flag().is_null()` also works for
> portable types such as `Option<bool>`, but not for `Option<Jsonb<T>>`.

`filter_struct` preserves the same database result semantics as the same set
of lookups expressed as `.filter(|f| ...)`. For cache and refresh admission,
generated filters keep their stored `FilterClause` vector as the single source
of truth and lazily reconstruct portable Q leaves for conservative
bool/string equality and membership clauses. Unsupported fields, wrapped or
optional bool/string fields, value-shape mismatches, JSONB, spatial, FTS,
regex, and string pattern lookups such as `Contains` / `StartsWith` /
`EndsWith` stay on the SQL-only `Q::Condition` fallback path.

Cache and refresh filtering remain all-or-nothing: if a generated filter mixes
portable clauses with any fallback clause, the whole query is rejected by the
portable pushdown gate and runs through the normal database path.

Empty filters (`PostFilter::new()` with no setters) short-circuit:
`filter_struct(empty)` is a no-op. Single portable clauses remain one Q leaf;
single fallback clauses unwrap to a plain SQL condition rather than a
one-element `And`.

---

## Bulk update and delete

### `update(|f| f.col().set(v)).execute(&mut ctx)`

`.update(...)` builds a pending `UpdateStmt<T>`; the actual `UPDATE`
runs when the caller invokes `.execute(&mut ctx)`. The closure returns a
single `UpdateAssignment<M>` or a `Vec<UpdateAssignment<M>>` built via
`FieldRef::set`:

```rust
let n = Post::objects()
    .filter(|f| f.published().eq(true))
    .update(|f| f.view_count().set(999i32))
    .execute(&mut ctx)
    .await?;
// UPDATE posts SET view_count = $1, updated_at = now() WHERE published = $2
```

Djogi sets `updated_at` automatically on every bulk update, just as
`save()` does. Assign each business column once and omit `updated_at`.
Both `execute` and `execute_returning_pairs` reject duplicate targets
and explicit assignments to `updated_at` with `DjogiError::Validation`
before sending a query. This check also applies to `QuerySet::none()`.

The returned count is `u64` — `tokio_postgres::Client::execute`'s
rows-affected return value passed through unchanged.

For macro-backed models with a registered Punnu, bulk updates executed inside
a transaction-backed context collect affected primary keys internally and
enqueue one cache invalidation callback via `ctx.on_commit(...)`. Warmed Punnu
entries are evicted after the surrounding transaction commits and are preserved
when the transaction rolls back.

The public return type remains `u64`; primary-key collection is an internal
implementation detail. Pool-backed `.execute(&mut ctx)` calls keep the fast
row-count path and do not perform rollback-aware bulk cache invalidation. Wrap
the bulk update in `djogi::transaction::atomic(...)` when cache invalidation
must be coordinated with commit/rollback behavior.

> **Memory note — unbounded PK materialization.** When the bulk-update gate fires
> (transaction-backed context + Punnu registered), `.execute()` issues
> `UPDATE ... RETURNING id` and loads **all affected primary keys** into memory
> before returning the row count. For updates touching millions of rows, this
> allocation is proportional to the matched set. Use a scoped filter or batch the
> update in smaller `QuerySet` slices when the matched set is unbounded.

Empty-assignment short-circuit: `filter(...).update(|_| vec![])` returns
`Ok(0)` without issuing SQL. An `UPDATE ... SET` with no assignments is
a Postgres syntax error, so the short-circuit is load-bearing.

#### Expression-backed SET

Three convenience forms avoid writing out the full `set_expr(field.as_expr() + ...)` pattern:

**`field.set_expr(Expr<V>)`** — full expression IR:

```rust
// col = col + 1 (explicit IR form)
Post::objects()
    .filter(|f| f.id().eq(post_id))
    .update(|f| f.view_count().set_expr(
        f.view_count().as_expr() + Expr::literal(1i32)
    ))
    .execute(&mut ctx).await?;
```

**`field.set_field(other)`** — column-to-column copy (`SET self = other`):

```rust
// Reset working_balance to confirmed_balance on reconciliation.
Account::objects()
    .filter(|f| f.needs_reset().eq(true))
    .update(|f| f.working_balance().set_field(f.confirmed_balance()))
    .execute(&mut ctx).await?;
```

**`field.increment(amount)` / `field.decrement(amount)`** — numeric add/subtract:

```rust
// Atomically bump the view counter.
Post::objects()
    .filter(|f| f.id().eq(post_id))
    .update(|f| f.view_count().increment(1i32))
    .execute(&mut ctx).await?;

// Deduct a withdrawal from the account balance.
Account::objects()
    .filter(|f| f.id().eq(account_id))
    .update(|f| f.balance().decrement(withdrawal_amount))
    .execute(&mut ctx).await?;
```

`increment` and `decrement` are restricted to Djogi-blessed numeric types (`i16`,
`i32`, `i64`, `f32`, `f64`, `time::Duration`) — calling them on a `String` or
`bool` column is a compile error.

For SQL the expression builder cannot express, reach for the raw escape hatch
described below.

### `delete(&mut ctx)`

```rust
let n = Post::objects()
    .filter(|f| f.published().eq(false))
    .delete(&mut ctx)
    .await?;
// DELETE FROM posts WHERE published = $1
```

`.delete(&mut ctx)` is a terminal directly on `QuerySet` (no intermediate
pending struct — there's no payload to carry across a split). An
unfiltered queryset deletes every row in the table; "wipe this table"
DDL-style reaches for `TRUNCATE` via `ctx.raw_execute`.

### Mutation guard

Bulk update and delete reject queryset state that is only meaningful for
reads. These restrictions are validated **before** any SQL is issued and
**before** the `none()` / empty-assignment short-circuits, so decorated
inert paths are rejected rather than silently succeeding.

| Rejected modifier | Validation message contains |
|---|---|
| `limit(n)` | `"limit"` |
| `offset(n)` | `"offset"` |
| `distinct()` / `distinct_on(...)` | `"distinct"` |
| Row locks (`.select_for_update()`, etc.) | `"row locks"` |
| Explicit `.order_by(...)` | `"order_by"` |
| `.prefetch(...)` registrations | `"prefetch"` |
| `.select_related(...)` registrations | `"select_related"` |

Examples:

```rust
// Rejected: limit is incompatible with bulk mutation.
Post::objects()
    .limit(1)
    .update(|f| f.published().set(false))
    .execute(&mut ctx)
    .await;
// Err(DjogiError::Validation("update() does not support queryset read-tail modifiers (limit); ..."))

// Rejected: inert paths still validate — none() does not bypass the guard.
Post::objects()
    .none()
    .limit(1)
    .delete(&mut ctx)
    .await;
// Err(DjogiError::Validation("delete() does not support queryset read-tail modifiers (limit); ..."))

// Ok — pure none(), no read-tail state.
Post::objects()
    .none()
    .delete(&mut ctx)
    .await
// Ok(0) — short-circuits cleanly; no SQL issued.
```

Model-default ordering seeded by `QuerySet::new()` is not treated as an
explicit `.order_by(...)` — only a user call to `.order_by(...)` trips the
guard.

---

## PG18 OLD/NEW RETURNING

PostgreSQL 18 added `OLD`/`NEW` aliases in `RETURNING` clauses, exposing
both the pre- and post-DML row in a single round-trip. Djogi exposes this
through four additive APIs.

### `Model::update_returning_pair(self, ctx)`

Returns a `ReturningPair<T>` with both the before and after row images for
a single-row UPDATE:

```rust
// update_returning_pair consumes self — the caller's instance is stale
// after the update, and ownership transfer enforces this at the type level.
let mut post: Post = Post::get(&mut ctx, id).await?;
post.title = "New Title".into();
post.view_count += 1;

let pair = post.update_returning_pair(&mut ctx).await?;
// pair.old — state before the UPDATE.
// pair.new — state after the UPDATE; continue working with this.
assert!(pair.new.updated_at >= pair.old.updated_at);
```

Use `save()` when you want in-place rehydration and do not need the old
row. Use `update_returning_pair` when you need both snapshots (e.g. for
audit logs, event sourcing, or change detection).

### `UpdateStmt::execute_returning_pairs(ctx)`

Bulk UPDATE with per-row before/after pairs:

```rust
let pairs: Vec<ReturningPair<Post>> = Post::objects()
    .filter(|f| f.published().eq(true))
    .update(|f| f.view_count().set(999i32))
    .execute_returning_pairs(&mut ctx)
    .await?;

for pair in &pairs {
    println!("id={} old={} new={}", pair.new.id, pair.old.view_count, pair.new.view_count);
}
```

> **Warning — unbounded materialization.** `execute_returning_pairs` loads
> one `ReturningPair<T>` per affected row. On large tables this can exhaust
> available memory. Apply `.filter(...)` to narrow the queryset, or chunk
> updates at the application level.

Short-circuits: `none()` querysets and empty assignment lists return
`Ok(Vec::new())` without issuing SQL.

`execute_returning_pairs` applies the same mutation guard as `execute` —
`limit`, `offset`, `distinct`, row locks, `prefetch`, `select_related`, and
explicit `order_by` are rejected with `DjogiError::Validation` before any SQL or
short-circuit evaluation.

### `Model::delete_returning(self, ctx)`

Consuming single-row DELETE that returns the pre-delete DB snapshot:

```rust
let deleted: Post = post.delete_returning(&mut ctx).await?;
// deleted contains the row's state as it was in the DB at deletion time,
// including any BEFORE DELETE trigger effects.
emit_tombstone_event(&deleted).await;
```

### `QuerySet::delete_returning(ctx)`

Bulk DELETE returning one snapshot per deleted row:

```rust
let deleted_rows: Vec<Post> = Post::objects()
    .filter(|f| f.published().eq(false))
    .delete_returning(&mut ctx)
    .await?;
```

> **Warning — unbounded materialization.** Applies the same as
> `execute_returning_pairs` — narrow with `.filter(...)` first.

Short-circuits: `none()` querysets return `Ok(Vec::new())` without SQL.

`delete_returning` applies the same mutation guard as `delete` — `limit`,
`offset`, `distinct`, row locks, `prefetch`, `select_related`, and explicit
`order_by` are rejected with `DjogiError::Validation` before any SQL or
short-circuit evaluation.

### Notes

- **Requires PostgreSQL 18 or later.** Djogi's floor (PostgreSQL 19) always
  provides it; no polyfill exists.
- **INSERT** — `create()` already returns the DB post-image; the `OLD` side
  is normally NULL for a simple INSERT. No pair type is needed or provided.
- **MERGE** — MERGE result hydration is not supported.
- **Protected fields.** Both sides of `ReturningPair<T>` are full model
  values, so they hold the plaintext of fields encrypted at rest. `Debug`
  output prints those fields as `<redacted>` (see
  [Encrypted at Rest](./encrypted-at-rest.md#formatting-and-serialization-redact-encrypted-fields));
  the values themselves are application data — persist or export them
  deliberately.
- **Outbox.** The `Save` outbox payload for `update_returning_pair` is the
  DB post-image (`pair.new`) — the same single-payload schema as `save()`.
  No diff-shaped outbox envelope is emitted.

---

## Set operations

`QuerySet<T>` exposes four SQL set operators — `union`, `union_all`,
`intersect`, and `except` — each of which combines two same-model
querysets into a `SetOpQuerySet<T>`. Both arms must carry the same `T:
Model`; the result rows decode through `T`'s existing `FromPgRow` impl.

```rust
use djogi::prelude::*;

// Each set operation consumes both arms, so construct fresh querysets for
// each call rather than trying to reuse a moved binding.

// UNION — de-duplicated union of both result sets.
let rows: Vec<Dog> = Dog::objects().filter(|f| f.status().eq(Status::Adopted))
    .union(Dog::objects().filter(|f| f.status().eq(Status::Fostered)))
    .fetch_all(&mut ctx).await?;

// UNION ALL — duplicate-preserving union.
let rows: Vec<Dog> = Dog::objects().filter(|f| f.status().eq(Status::Adopted))
    .union_all(Dog::objects().filter(|f| f.status().eq(Status::Fostered)))
    .fetch_all(&mut ctx).await?;

// INTERSECT — rows present in both arms (de-duplicated).
let rows: Vec<Dog> = Dog::objects().filter(|f| f.status().eq(Status::Adopted))
    .intersect(Dog::objects().filter(|f| f.status().eq(Status::Fostered)))
    .fetch_all(&mut ctx).await?;

// EXCEPT — rows in the left arm not in the right arm (de-duplicated).
let rows: Vec<Dog> = Dog::objects().filter(|f| f.status().eq(Status::Adopted))
    .except(Dog::objects().filter(|f| f.status().eq(Status::Fostered)))
    .fetch_all(&mut ctx).await?;
```

### Outer modifiers

`SetOpQuerySet<T>` exposes `order_by`, `limit`, and `offset` that apply to
the **combined** result — after the set operator:

```rust
let rows: Vec<Dog> = Dog::objects()
    .filter(|f| f.status().eq(Status::Adopted))
    .union(Dog::objects().filter(|f| f.status().eq(Status::Fostered)))
    .order_by(|f| f.name().asc())
    .limit(20)
    .offset(0)
    .fetch_all(&mut ctx)
    .await?;
```

Per-arm `.order_by(...)` / `.limit(...)` are legal and apply inside each
arm's parenthesised SQL. Outer ordering applies to the merged row set.

### Available terminals

| Method | Returns |
|---|---|
| `.fetch_all(&mut ctx)` | `Result<Vec<T>, DjogiError>` |
| `.first(&mut ctx)` | `Result<Option<T>, DjogiError>` |
| `.count(&mut ctx)` | `Result<i64, DjogiError>` |

### Invalid-arm validation

`DjogiError::SetOpArmInvalid` is returned at SQL-build time (before any
database round-trip) when an arm carries state incompatible with a set-op
shape:

- `.prefetch(...)` registrations
- `.select_related(...)` registrations
- `.select_for_update(...)` / `.nowait()` / `.skip_locked()` /
  `.select_for_share(...)` / `.for_share_nowait()` /
  `.for_share_skip_locked()` row locks
These leak structural shape (extra projections, locks) into a context where
the arm is emitted as a plain `SELECT t.* FROM t`. Silently dropping them
would be a correctness bug.

`DjogiError::SetOpOuterOrderingInvalid` fires when the outer `order_by`
carries an expression-form term Postgres rejects on set-operation `ORDER
BY` — for example, `order_by_distance(...)` (which lowers to
`ST_Distance(...)`). Postgres's grammar restricts set-operation outer `ORDER
BY` to column names or position numbers. Per-arm spatial ordering is still
legal; combined-result spatial ordering is not supported.

### Nested composition

`union` / `union_all` / `intersect` / `except` are also available on
`SetOpQuerySet<T>`, so operations chain naturally:

```rust
a.union(b).intersect(c)
// emits: ((LEFT) UNION (RIGHT)) INTERSECT (c_select)
```

---

## INSERT SELECT — bulk copy

`QuerySet::insert_into::<T, _, _>(...)` executes a typed
`INSERT INTO target (cols…) SELECT exprs… FROM source [WHERE …]` —
copying rows from one model's queryset into another model's table without
a round-trip through Rust.

```rust
use djogi::prelude::*;

let cutoff = /* some DateTime */;

// Archive completed orders.
let rows_copied: u64 = CompletedOrder::objects()
    .filter(|f| f.completed_at().lt(cutoff))
    .insert_into::<OrderArchive, _, _>(|target, source| vec![
        target.order_id().copy_from(source.id().as_insert_source()),
        target.title().copy_from(source.title().as_insert_source()),
        target.completed_at().copy_from(source.completed_at().as_insert_source()),
    ])
    .execute(&mut ctx)
    .await?;
```

The type parameters: `T` = target model (must be named at the call site —
nothing else in the expression carries it); the two `_` wildcards are the
closure type and return-shape type, inferred by rustc.

### Column mapping — `as_insert_source` and `copy_from`

`FieldRef::as_insert_source()` wraps a source-side field as an
`InsertSelectSource<S, V>`. It accepts only calls from the source field
bag (second closure argument).

`FieldRef::copy_from(source)` pairs a target-side field with a source
operand. Swapping sides is a compile error:

```rust
// OK — target field ← source field.
target.title().copy_from(source.title().as_insert_source())

// Compile error — source/target mismatch caught by the type system.
source.title().copy_from(target.title().as_insert_source())
```

Literal values are also valid source operands via `InsertSelectSource::literal`,
provided the value implements `Into<Expr<V>>` for the target column's type `V`.
For a `String` column this is straightforward:

```rust
target.note().copy_from(InsertSelectSource::literal("archived".to_string()))
```

For custom types such as enums, you must implement `Into<Expr<YourType>>` before
`literal` accepts the value — see the rustdoc for `InsertSelectSource::literal`
for the required bridge.

### Framework columns

The target's framework columns (`id`, `created_at`, `updated_at`) are
populated by their column-level `DEFAULT` clauses — they are never
included in the emitted INSERT column list unless explicitly mapped in the
closure. This matches `Model::create`'s contract.

### Rejected source states

`DjogiError::Validation` is returned at execution time — **before any SQL
is issued** — when the source queryset carries state incompatible with
INSERT SELECT, or when the column mapping itself is structurally invalid.
Validation runs even when the source queryset is `.none()`-derived so that
a programming error does not hide behind a silent `Ok(0)`.

**Column-mapping validations:**

- **Empty mapping** — the closure returned zero column pairs. Postgres
  rejects `INSERT INTO t () SELECT ...` as a syntax error; Djogi surfaces
  the diagnostic with the target table name before the SQL leaves the
  framework.
- **Duplicate target column** — the same target column appears more than
  once in the mapping (Postgres SQLSTATE `42701`). Pre-validated so the
  error message names the offending column rather than the raw SQLSTATE.

**Source-queryset state rejections:**

- `.prefetch(...)` registrations — prefetch is a post-fetch row-stitching
  step; INSERT SELECT returns no rows.
- `.select_related(...)` registrations — the join expands the SELECT list;
  the column mapping closure references single-model columns and cannot
  silently drop the join.
- `.select_for_update(...)` / `.nowait()` / `.skip_locked()` /
  `.select_for_share(...)` / `.for_share_nowait()` /
  `.for_share_skip_locked()` row locks —
  `SELECT ... FOR UPDATE` (or `... FOR SHARE`) inside INSERT SELECT is
  valid Postgres semantics (locking source rows for the archival
  duration), but row locks are not supported inside INSERT SELECT. Drop the lock call before `.insert_into(...)`.
- `.distinct()` / `.distinct_on(...)` — deduplication inside INSERT SELECT
  is also valid Postgres, but `DISTINCT ON` requires the deduplication
  columns to appear first in `ORDER BY` and in the SELECT projection —
  neither of which the closure-built mapping guarantees. All non-default
  distinct modes are rejected.

A column encrypted at rest cannot be inserted, copied, compared or
assigned by the statement at all — see
[SQL transfers never carry an encrypted column](encrypted-at-rest.md#sql-transfers-never-carry-an-encrypted-column).

### Return value and RETURNING

**`.execute(&mut ctx)`** returns the affected row count (`u64`).

**`.execute_returning(&mut ctx)`** runs the same INSERT...SELECT but appends
`RETURNING *`, decodes each returned row via the target model's [`FromPgRow`]
impl, and returns `Vec<T>`:

```rust
let inserted: Vec<OrderArchive> = CompletedOrder::objects()
    .filter(|f| f.completed_at().lt(cutoff))
    .insert_into::<OrderArchive, _, _>(|target, source| vec![
        target.order_id().copy_from(source.id().as_insert_source()),
        target.title().copy_from(source.title().as_insert_source()),
    ])
    .execute_returning(&mut ctx)
    .await?;
```

`execute_returning` does **not** fire `before_save` / `after_save` hooks —
INSERT...SELECT is a bulk operation and per-row hooks would be prohibitively
expensive. Adopters who need per-row side effects should use the returned
`Vec<T>` to drive a subsequent hook loop or re-query the target table. A
target model that publishes outbox events (`#[model(events)]`) is refused
with `DjogiError::EventWriteUnsupported` by both terminals, before any SQL:
the inserted rows are computed in SQL and never decoded, so no event could
be built for them. Copy into such a model with `bulk_create` instead.

**Warning — unbounded materialisation.** `execute_returning` loads one `T` per
inserted row into memory. For large copy operations, prefer `.execute(...)` for
the count and then query the target table with a filter on the known ID range or
a `created_at` window.

### ON CONFLICT bulk upsert

`insert_into(...)` also composes with `ON CONFLICT` for bulk upsert flows:

- `.on_conflict_do_nothing(target)` skips conflicting rows.
- `.on_conflict_do_update(target, |t| ...)` emits `DO UPDATE SET ...`.
- `.on_conflict_do_update_where(target, |t| ..., |t| ...)` adds a conflict-time
  `WHERE` guard.

A statement has one `ON CONFLICT` clause. Calling a second `on_conflict_*`
method makes the terminals return `DjogiError::Validation`.

Use `ConflictTarget::columns(...)`, `ConflictTarget::columns_of(...)`, or
`ConflictTarget::constraint(...)` to choose the arbiter. Inside `DO UPDATE`,
`field.excluded()` references `EXCLUDED.field`, while plain target-side field
references resolve against the target table row being updated.

See [Bulk upsert: INSERT...SELECT ON CONFLICT](./insert-select-on-conflict.md)
for examples, edge cases, and `RETURNING` behavior under `DO NOTHING` vs
`DO UPDATE`.

---

## Recursive / tree queries

For self-referential data — file-system trees, org charts, message
threads, biological pedigrees — Djogi exposes a typed recursive query
surface that emits a Postgres `WITH RECURSIVE ... SELECT * FROM ...`
CTE under the hood. No raw SQL, no `JUSTIFICATION` bypass.

The typed surface has two layers:

### Tree-edge sugar — `Model::tree_descendants` / `Model::tree_ancestors`

When the model declares `#[model(tree_edge = "parent_id")]` (or any
self-FK column name), `Model::tree_descendants(root_id)` and
`Model::tree_ancestors(node_id)` resolve that edge automatically:

```rust
use djogi::prelude::*;

#[model(table = "categories", tree_edge = "parent_id")]
#[derive(Debug, Clone)]
pub struct Category {
    pub name: String,
    pub archived: bool,
    pub parent_id: Option<ForeignKey<Category>>,
}

// Every descendant of `root_id`, in DB-order.
let subtree: Vec<Category> = Category::tree_descendants(root_id)?
    .fetch_all(&mut ctx)
    .await?;

// Every ancestor of `node_id`, ending at the root.
let chain: Vec<Category> = Category::tree_ancestors(node_id)?
    .fetch_all(&mut ctx)
    .await?;
```

Both sugar methods return `Result<RecursiveQuerySet<T>, DjogiError>`.
`Err(DjogiError::Validation)` is returned when the model has no
`#[model(tree_edge = "...")]` declaration — the error message names
the model and points at the explicit-path API below.

### Explicit-path API — `QuerySet::tree_descendants` / `tree_ancestors`

For multi-edge graphs (e.g., a pedigree where both `mother_id` and
`father_id` matter) reach for the lower-level
`QuerySet::tree_descendants` / `tree_ancestors` with an explicit typed
`RelationPath`:

```rust
// `ElephantRelated::mother()` is the generated `RelationPath` for the
// `mother_id` self-FK column (`_id` suffix is stripped by the macro).
let mothers_descendants: RecursiveQuerySet<Elephant> = Elephant::objects()
    .tree_descendants(ElephantRelated::mother(), root_id);
```

The walk sees only the rows of the queryset it starts from, for the root and
for every step:

```rust
// Archived categories are not returned, and nothing below one is reached.
let live = Category::objects()
    .filter(|f| f.archived().eq(false))
    .tree_descendants(CategoryRelated::parent(), root_id)
    .fetch_all(&mut ctx)
    .await?;
```

- A proxy model's `default_filter` and the soft-delete filter count as such
  filters, also through `Model::tree_descendants`, `Model::tree_ancestors`
  and `Model::full_ancestors`. Start from `objects_including_deleted()` to
  walk through deleted rows.
- `.filter(...)` called after the tree method narrows every step but never
  removes the root.
- An ordering on the queryset orders the result.
- `limit`, `offset`, `distinct`, `distinct_on`, row locks, `prefetch`,
  `select_related` and `cache` cannot apply to a walk. The terminal returns
  `DjogiError::Validation` naming them, before any SQL.

`RecursiveQuerySet` has three optional modifiers beyond the base
`filter` / `order_by`:

- **`.with_max_depth(n: u32)`** — adds `AND parent.depth < $n` in the
  recursive term. When omitted, the walk runs to natural exhaustion or
  until the always-on `CYCLE` clause fires. Calling it again replaces the depth.
- **`CYCLE id SET is_cycle USING cycle_path`** — emitted unconditionally
  on every recursive query. Postgres marks cyclic paths and stops
  re-visiting them, so a corrupt self-FK graph never hangs. The
  de-cycling column is framework-internal (`__djogi_`-prefixed) and is
  stripped before rows are decoded.
- **`.search_breadth_first_by(field)`** / **`.search_depth_first_by(field)`**
  — emit Postgres' `SEARCH BREADTH FIRST BY <col>` / `SEARCH DEPTH FIRST
  BY <col>` annotation and prepend the framework-generated
  `ORDER BY __djogi_search_seq` on the outer SELECT so callers see
  traversal order without writing the sort term manually. These are
  mutually exclusive (last call wins).

All three stack with `.filter(...)` and `.order_by(...)`, which append
tiebreakers after the search-sequence column when both are present.

### Materialised closure — `Model::materialize_closure`

For repeat-read traversals (kinship lookups, permission inheritance,
tree-coloring jobs) the recursive CTE is run once into a denormalised
closure table:

```rust
use djogi::prelude::*;

#[model(table = "category_ancestries", no_default)]
#[derive(Debug, Clone)]
pub struct CategoryAncestry {
    pub category_id: ForeignKey<Category>,
    pub ancestor_id: ForeignKey<Category>,
    pub depth: i32,
    // COUNT(*) — always BIGINT on Postgres; must be i64.
    pub path_count: i64,
}

impl djogi::query::ClosureModel for CategoryAncestry {
    type Source = Category;

    fn source_column() -> &'static str { "category_id" }
    fn ancestor_column() -> &'static str { "ancestor_id" }
    fn depth_column() -> &'static str { "depth" }
    fn path_count_column() -> &'static str { "path_count" }
}

// Walks the recursive CTE once and writes one row per
// (descendant, ancestor, depth, path_count) tuple. `UNION ALL`
// preserves multi-path multiplicity for kinship-style summations.
let summary = Category::materialize_closure::<CategoryAncestry>(
    &mut ctx,
    Default::default(),
).await?;
```

The walk sees the rows a tree query would. A proxy model's `default_filter` and
the soft-delete filter apply to sources and ancestors alike: a hidden row is not
written, and neither is anything reached only through it. To choose other rows,
call `materialize_closure` on a queryset:

```rust
// Walk through soft-deleted rows too (a soft-deletable model).
Category::objects_including_deleted()
    .materialize_closure::<CategoryAncestry>(&mut ctx, Default::default())
    .await?;

// Leave archived categories, and what hangs only from them, out.
Category::objects()
    .filter(|f| f.archived().eq(false))
    .materialize_closure::<CategoryAncestry>(&mut ctx, Default::default())
    .await?;
```

Neither call removes rows already in the closure table. After soft-deleting or
hiding rows, clear the table and materialize it again. The modifiers a tree
query refuses are refused here too.

Adopters that hit the closure table from a queryset use the pair-tuple
substrate below to JOIN both sides of a candidate pair to the
materialised closure in one round-trip.

---

## Pair-tuple closure self-joins

Some queries are inherently pair-shaped: "for every (left, right) pair
in this table, compute something that depends on a JOIN of both rows
against a third table." Wright F kinship over a materialised pedigree
closure is the canonical example. Djogi exposes a typed pair-tuple
substrate so adopters write these queries without raw SQL.

The typed surface is rooted at
`QuerySet::self_pairs()`:

```rust
use djogi::prelude::*;
use djogi::query::PairClosureKinshipSum;

// Every (female, male) candidate pair with its Wright F coefficient
// in a single round-trip.
let kinship_pairs: Vec<((Elephant, Elephant), f64)> = Elephant::objects()
    .self_pairs()                                          // (L, R = L)
    .filter_left(|f| f.id().in_(female_ids))               // narrow left
    .filter_right(|m| m.id().in_(male_ids))                // narrow right
    .left_join_closure_pair::<ElephantAncestry>()          // la / ra
    .annotate(|_l, _r| PairClosureKinshipSum::<ElephantAncestry>::new())
    .fetch_all(&mut ctx)
    .await?;
```

What the substrate emits:

```sql
SELECT l.<cols> AS l_<cols>, r.<cols> AS r_<cols>,
       COALESCE(SUM(la.path_count * ra.path_count
                    * POWER(0.5, la.depth + ra.depth + 1)), 0)
       ::float8 AS __djogi_agg_0
FROM   elephants AS l
CROSS JOIN elephants AS r
LEFT JOIN elephant_ancestries AS la ON la.elephant_id = l.id
LEFT JOIN elephant_ancestries AS ra ON ra.elephant_id = r.id
                                   AND ra.ancestor_id = la.ancestor_id
WHERE  l.id <> r.id
  AND  l.id = ANY($1) AND r.id = ANY($2)
GROUP BY l.id, r.id;
```

Surface notes:

- **`.filter_left(...)` / `.filter_right(...)`** accept the same closure
  shape as `QuerySet::filter` — typed `FieldRef<L, V>` / `FieldRef<R, V>`
  handles, fluent `and_with` / `or_with` combinators.
- **`.left_join_closure_pair::<C>()`** requires `C` to be a closure-table
  model (typically the output of `Model::materialize_closure::<C>`). The
  per-pair `GROUP BY l.id, r.id` is auto-emitted because the closure-pair
  annotations report `requires_closure_pair_join()` at validation time.
  A pair query joins one closure table: a second call makes the terminal
  return `DjogiError::Validation`.
- **`PairClosureKinshipSum<C>`** is the typed annotation slot for the
  Wright F sum. Other pair-shaped aggregates live in `djogi::query` next
  to it; adopters can add their own by implementing the
  `PairClosureAnnotation` trait. The aggregate output lands under the
  framework-reserved `__djogi_agg_0` alias and decodes to the
  `(_, _, T)` slot of the `Vec<((L, R), T)>` terminal.
- **`distinct`, `limit`, `offset` and row locks** set on a side's queryset
  pick that side's rows before the pairs are formed. A `.limit(...)` after
  `.self_pairs()` limits the pairs. `self_pairs()` copies the queryset to
  both sides and each side runs its own copy, so give a limited queryset an
  `order_by` that decides every tie.
- **`.include_equal_pk()`** opts in to the `l.id = r.id` self-pair —
  useful for diagonal kinship lookups; the default `WHERE l.id <> r.id`
  drops them.

Composite scores that mix pair-aggregate output with Rust-side state
(score from kinship × Rust-side overlap × Rust-side age product) land
their final ranking in Rust. The typed pair-tuple window surface accepts
both column references (via `partition_by_pair` / `order_by_pair_asc` /
`order_by_pair_desc`) and expressions (via `partition_by_pair_expr` /
`order_by_pair_expr_asc` / `order_by_pair_expr_desc`), so computations
like `l.score * 10` can drive window partitioning and ordering.

**V1 restriction:** expressions passed to `*_pair_expr` methods must
reference fields from the declared side only. Cross-pair arithmetic (e.g.,
`l.score / r.score`) requires `ExprNode::PairField`, which is not
implemented in v0.1.0. The restriction is architectural — no compile-time
guard is possible — and violating it produces a Postgres
`42P01 missing FROM-clause` error at execute time. `#[computed]` fields
and `RawSql` expressions are also unsupported on the expression path;
window functions can only reference plain model fields and arithmetic
combinations thereof.

### Pair-side spatial overlap — `PairAreaOverlapRatio<L, R>`

For the spatial pair-shape — "what fraction of `L.territory` overlaps
`R.territory`?" — the pair-tuple substrate composes with the typed
spatial annotation
[`PairAreaOverlapRatio<L, R>`](https://docs.rs/djogi/latest/djogi/query/struct.PairAreaOverlapRatio.html):

```rust
use djogi::prelude::*;
use djogi::query::PairAreaOverlapRatio;

// Per-pair territory overlap ratio across every herd-pair.
let overlaps: Vec<((Herd, Herd), f64)> = Herd::objects()
    .self_pairs()
    .include_equal_pk()  // same-herd pairs report 1.0
    .annotate(|l, r| PairAreaOverlapRatio::new(l.territory(), r.territory()))
    .fetch_all(&mut ctx)
    .await?;
```

The annotation emits
`COALESCE(ST_Area(ST_Intersection(l.col::geometry, r.col::geometry)::geography), 0)::float8
 / NULLIF(ST_Area(l.col::geography), 0)::float8` per pair. The ratio is
left-normalised and asymmetric — see the
[spatial guide's pair-side section](./spatial.md#pair-side-territory-overlap)
for the full SQL shape, NULL/disjoint/degenerate semantics, and the
column-type rules.

---

## Cache-bound terminals — `.cache(&pool)`

Repeat-read query patterns (request handlers re-reading the same row
across endpoints, periodic scoring jobs re-evaluating the same
candidate set) amortise the DB round-trip by binding a queryset to a
`Punnu<T>` L1 identity-map pool. Djogi's typed surface for this
exposes the `.cache(&pool)` modifier. Its error is a tuple that does not
convert with `?`, so handle it explicitly:

```rust
use djogi::prelude::*;

// `#[model(...)]` auto-emits `impl Cacheable for Post` on every
// default-deriving model, and the boot hook registers a per-context
// `Punnu<Post>` at `DjogiContext::from_pool` time — so adopters get
// the pool handle through `ctx.punnu::<Post>()` without manual glue.
let pool = ctx
    .punnu::<Post>()
    .expect("Punnu<Post> registered by the boot hook on default-derive")
    .clone();

let recent: Vec<Post> = Post::objects()
    .filter(|f| f.published().eq(true))
    .order_by(|f| f.created_at().desc())
    .limit(20)
    .cache(&pool)
    .unwrap_or_else(|(_, error)| panic!("{error}")) // ← portable-gated binding
    .fetch_all(&mut ctx)
    .await?;

// Subsequent lookups against the same pool hit L1, no DB round-trip:
let arc: Option<std::sync::Arc<Post>> = pool.get(&recent[0].id);
```

Surface contract:

- `.cache(&pool)` returns
  `Result<CachedPortableQuerySet<'_, T>, (QuerySet<T>, PortablePredicateError)>`.
  The error variant returns ownership of the original queryset so the
  caller can fall back to a non-cached path on the same call site.
- Cache binding is **portable-gated**: every filter must reduce to
  `sassi::BasicPredicate<T>`. Ordinary closure filters using typed
  `FieldRef<T, V>` lookups (`eq`, `lte`, `in_`, …) are portable today.
  Filters that smuggle raw `Condition` payloads, JSONB-path lookups
  beyond the typed surface, or expression-backed comparisons are
  intentionally non-portable.
- Cache binding only applies to row-returning terminals (`fetch_all`,
  `fetch_one`, `first`); `count` runs unchanged because `COUNT(*)`
  returns no rows for the identity map to absorb.
- Row mirroring happens at row-decode time in the existing terminal
  pipeline — there is no separate post-fetch insertion loop, and no
  "insert one row that succeeded but lost the second" failure mode
  visible to the caller.
- `Punnu::insert` is invalidated automatically when `Model::create`,
  `Model::save`, or `Model::delete` runs through djogi's hook
  machinery. Adopters do not maintain a manual
  write-through.
- Only models that implement `djogi::cache::CacheEligible` can be cached:
  `.cache(...)`, `ctx.punnu::<T>()`, `ctx.use_punnu(...)` and
  `refresh_into(...)` all require it. Djogi supplies it, from the
  classification `#[model]` generates, for every model with a primary key
  **except** one that stores a field encrypted at rest, whose cached rows
  would hold the decrypted value — see
  [Encrypted at Rest](./encrypted-at-rest.md#djogi-does-not-cache-models-with-encrypted-fields).

For adopters who need to inspect whether a queryset is
cache-eligible ahead of binding, `QuerySet::try_portable()` returns
the same `Result<PortableQuerySet<T>, ...>` as `.cache(...)` but
without consuming the pool handle.

`QuerySet::refresh_into(...)` keeps a Punnu up to date with every row the
filter accepts. A queryset that also sets `limit`, `offset`, `distinct`, a row
lock, `prefetch` or `select_related` is handed back with
`PortablePredicateError::UnsupportedRefreshModifiers` before the subscription
starts.

### Rows in a cache backend

A `Punnu` with a backend, and a snapshot, store a copy of each row outside the
in-process cache. The model must implement `Serialize` and `Deserialize`. Every
column is stored, one after another, so serde attributes such as `rename` and
`skip_serializing_if` shape the model's JSON and leave the stored row alone.

Most columns need nothing more. Two kinds need an attribute on the field:

| Column | Attribute | What it does |
|---|---|---|
| `Jsonb<T>`, `serde_json::Value`, or a column type of your own | `#[field(cache_json)]` | Stores the column as JSON text. Reading the row parses that text, so it is slower for this model only |
| A column that is hidden or may be masked: serde's `skip`, `skip_serializing` or `serialize_with`, or `protected(redaction = "...")` | `#[field(cache_hidden)]` | Stores the column as it is, in plain form |

```rust
use djogi::cache::CacheSchema;
use djogi::jsonb::Jsonb;
use djogi::prelude::*;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, CacheSchema)]
pub struct Specs {
    pub cylinders: i32,
}

#[model(table = "vehicles", serialize)]
#[derive(Clone, serde::Deserialize)]
pub struct Vehicle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    pub price: rust_decimal::Decimal,
    #[field(cache_json)]
    pub specs: Jsonb<Specs>,
    #[serde(skip)]
    #[field(cache_hidden)]
    pub internal_note: String,
}
```

Without the attribute, giving the model to a backend or a snapshot does not
compile, and the error names the column. The in-process cache needs no
attribute.

Think before adding `cache_hidden`: the value then sits in Redis or in a file in
plain form. To hide a column from an API and keep it out of the backend, cache a
different model.

The model's `Serialize` must be derived, by `#[model(serialize)]` or by a
`#[derive(Serialize)]` below `#[model]`. A derive named by path counts when the
path starts with `serde`, `serde_derive` or `djogi`. A bare `Serialize` that imports
another crate's derive of that name cannot be told apart from serde's, so do not
use one on a cached model. A hand-written impl is refused, because
Djogi cannot see which columns it hides. It also cannot see into functions: a
`with = "module"` attribute or a `skip_serializing_if` function that hides a value
does not keep the column out of the backend.

With `cache_json`, a column comes back as its JSON does. `Jsonb<T>` and
`serde_json::Value` return what PostgreSQL would, and a JSON `null` stays distinct
from SQL `NULL`. A type of your own must return the value it was given.
Documents with more than 127 nested arrays and objects cannot be read back.

A row that cannot be stored at all, such as one with a `MirJzSON` document of more
than 128 nested levels, stays in the in-process cache only. The backend drops the
row it replaces, so other processes miss instead of reading the old one. With
Redis the writing process drops its copy of a row that cannot be stored, and if
the backend cannot be reached for the removal, other processes can still read the
old row. With `BackendFailureMode::Error` the insert fails and nothing changes.

#### When a row's form changes

Djogi stores a schema with every cached row and rejects a row whose schema is not
the model's current one. A rejected row counts as a miss and is replaced on the next
write. With `BackendFailureMode::Error` the read returns an error instead, so
clear the backend or change the namespace when you deploy.

The schema covers the table, the columns with their types, the table a foreign key
points to, the variants of a `DjogiEnum`, and the documents of `cache_json` columns
at every depth. That is why the structs and enums in those documents need
`#[derive(CacheSchema)]`. Without it, storing the model does not compile, and the
error names the type.

A field in such a document needs `#[cache_schema(version = "1")]` when its type
belongs to another crate, when it has `serde(with)`, or when its type contains
itself with other type arguments, such as a `Tree<u8>` inside `Tree<A>`. When two
types contain each other, one of the two fields needs a version. Without it the
compiler reports "overflow evaluating the requirement `...: CacheSchema`". A type that
names itself by a path or an alias, such as `Option<Box<self::Node>>` inside `Node`,
fails the same way: write the plain name or `Self`, or add a version. A version
that would be ignored is an error, for example on a type or on a model's column.

A version on a field is also needed when its type names the struct or enum it
belongs to as an argument of a type with a trait bound, such as `parent: Id<Node>` in
`Node` with `struct Id<T: Entity>`, or in a projection such as `<Node as Entity>::K`.
The derive puts a stand-in where the type names itself, and the stand-in implements
none of your traits. This applies to types that are never stored too. The compiler
reports it as "the trait bound `djogi::cache::column::Itself<...>: Entity` is not
satisfied".

To store a `Jsonb<T>` whose `T` belongs to another crate, or to use such a type in
many fields, wrap it once:

```rust
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, CacheSchema)]
#[serde(transparent)]
pub struct Area(#[cache_schema(version = "1")] other_crate::Area);
```

When the wrapper holds types of your own, write its schema by hand and name them, so
that their changes are seen:

```rust
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct AllSpecs(other_crate::List<Specs>);

impl CacheSchema for AllSpecs {
    // Change the number when `other_crate` writes a list differently.
    const SCHEMA: u64 =
        djogi::cache::schema("other_crate::List 1", &[<Specs as CacheSchema>::SCHEMA]);
}
```

Djogi cannot see these changes:

- other code in a function that a serde attribute names: `with`,
  `default = "function"`, `skip_serializing_if`, or the conversions behind `into`,
  `from` and `try_from`;
- a type behind a version that writes other JSON. This includes a type of your own
  inside a type of another crate, such as `Specs` in `other_crate::List<Specs>`;
- a hand-written serde impl, or a dependency that writes its type differently after an
  update;
- a type replaced by another one with the same name and the same fields, in another
  module for example;
- the same value with another meaning, such as cents instead of euros. A wrapper type
  with another name is seen: `Euros(i64)` to `Cents(i64)`;
- a table of the same name in another database. Give each database its own
  `PunnuConfig::namespace` when they share a backend.

Change the version, or clear the backend or change the namespace, with such a change.
The schema is a 64-bit hash. It finds mistakes and is no protection against someone who
writes to your backend.

A model with a `PasswordHash` column cannot be stored in a backend.

---

## Raw escape hatch

When `QuerySet` can't express the query — recursive CTEs,
set-returning functions, bespoke joins beyond what `select_related`
covers — drop to `ctx.raw_query` / `ctx.raw_scalar` / `ctx.raw_execute`
on `DjogiContext` only as a justified raw-SQL bypass: the enclosing item
must carry `#[djogi::deliberately_bypass_convention_with_raw_sql]` and an
adjacent `// JUSTIFICATION ...` comment. See [Models §Rule 3][models-raw]
for the raw-query surface.

The raw path sits next to the typed one: when a query needs SQL that the typed
surface cannot express cleanly, the call site can use a narrow raw tail without
migrating the surrounding code away from `QuerySet`.

---

## MERGE INTO

`MERGE` is a powerful single statement that synchronizes
a source relation (any `QuerySet<S>`) into a target table. It can perform
`INSERT`, `UPDATE`, or `DELETE` actions based on whether rows match a join
condition.

Common use cases include:
- **Bulk Upsert**: Insert new rows and update existing ones from an external feed.
- **Update if Changed**: Only update target rows when the source value actually differs (using `.is_distinct_from_source()`).
- **Soft Deletion**: Flag target rows as "inactive" if they are no longer present in the source relation.

### Basic Syntax

```rust
use djogi::cache::Cacheable; // provides `Model::fields()`
use djogi::prelude::*;
use djogi::query::MergeWhenCondition;

source_qs.merge_into::<Target, _, _>(|target, source| {
    target.external_id().merge_on_eq(source.external_id())
})
.when_matched_and_update(Some(
    Target::fields().payload().is_distinct_from_source(Source::fields().payload())
), vec![
    Target::fields().payload().merge_copy_from(Source::fields().payload()),
])
// A branch without a condition needs the type of the absent one.
.when_not_matched_then_insert(None::<MergeWhenCondition<Source, Target>>, vec![
    Target::fields().external_id().merge_insert_from(Source::fields().external_id()),
    Target::fields().payload().merge_insert_from(Source::fields().payload()),
])
.execute(&mut ctx).await?;
```

A column encrypted at rest cannot be matched, copied or written by `MERGE`
— see
[SQL transfers never carry an encrypted column](encrypted-at-rest.md#sql-transfers-never-carry-an-encrypted-column).

### Convenience: `when_matched_update_changed`

Building a manual "update if changed" condition for multiple columns is tedious.
Djogi provides a convenience helper that automatically builds an
`IS DISTINCT FROM` chain for you:

```rust
.when_matched_update_changed(vec![
    Target::fields().field_a().merge_copy_from(Source::fields().field_a()),
    Target::fields().field_b().merge_copy_from(Source::fields().field_b()),
])
// Emits: WHEN MATCHED AND (
//   tgt.field_a IS DISTINCT FROM __djogi_src.field_a OR
//   tgt.field_b IS DISTINCT FROM __djogi_src.field_b
// )
```

### Validations & Safety

To prevent accidental broad data loss or corruption, Djogi enforces several
safety invariants on the `MERGE` surface:

1. **Structural `.none()` Rejection**: If you attempt to run a `MERGE` with
   source.none() and a `WHEN NOT MATCHED BY SOURCE` branch is present, Djogi
   will return an error. This prevents accidentally deleting your entire target
   table because the source happened to be empty.
2. **Target-only predicates for BY SOURCE**: Branches that act on missing source
   rows cannot reference source fields in their conditions. Use target-side
   builders such as `Target::fields().active().merge_target_eq_value(true)` to
   scope soft-delete or sync actions.
3. **Source-only predicates for inserts**: `WHEN NOT MATCHED [BY TARGET]`
   conditions cannot reference target fields. Use source-side builders such as
   `Source::fields().payload().merge_source_eq_value("new")` when only some
   missing source rows should be inserted.
4. **Auto-stamping**: All `UPDATE` actions in a `MERGE` automatically append
   `updated_at = now()` to the set list, maintaining Djogi's audit integrity.
5. **Source State**: The source queryset must not carry state that is incompatible
   with a `USING` subquery (e.g., prefetch, cache, or locks).
