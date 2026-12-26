# Computed Properties

> **Phase**: 8 Cluster 8β — Proxy + Computed Properties
> **Status**: v0.1.0 (SQL-projectable half + Rust-trait registration)
> **Spec anchor**: `docs/spec/implementation-plan.md` §637–650

A **computed property** is a virtual model field whose value is derived from
other columns at query time, not stored as its own column. Computed
properties come in two flavours:

- **SQL-projectable** — defined via `#[computed(sql = "...")]` on a struct
  field. Used in `.filter_expr()` through the `{Model}Computed` ZST in
  v0.1.0. The expression evaluates server-side; no storage column is
  allocated. (`.annotate()` and `.order_by()` support for bare `Expr<T>`
  is deferred — see the limitations note below.)
- **Rust-trait** — defined by implementing a Rust trait via
  `#[djogi::trait_impl] impl Trait for Model { ... }`. Used for
  cross-cutting predicates that depend on Rust logic rather than SQL
  expressions.

This guide covers both, with a section at the end on how to choose between
them.

## SQL-projectable computed fields

### Declaring

Annotate a virtual field with `#[computed(sql = "...")]`:

```rust
use djogi::prelude::*;

#[model(table = "vehicles")]
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub base_price: f64,
    pub tax_rate: f64,

    #[computed(sql = "base_price * (1.0 + tax_rate)")]
    pub total_price: f64,
}
```

The macro:

1. Removes the computed field from the struct entirely — no `total_price`
   column on the Rust struct, no slot in `Vehicle::COLUMN_LIST`, no entry
   in the migration differ's column set, no INSERT/UPDATE binding. The
   field name lives on only inside the macro inputs and the SQL-side ZST
   accessor described below.
2. Emits a `{Model}Computed` ZST with a typed accessor returning
   `Expr<f64>`: adopters call `Vehicle::computed().total_price()` to thread
   the computed expression through the typed query API.
3. Records the field in `ModelDescriptor.computed_fields` for `djogi docs`
   to render alongside regular columns.

### Using in queries

The `{Model}Computed` ZST returns `Expr<V>` values that compose with the
existing `Expr<T>` API.

The supported v0.1.0 terminal is `QuerySet::filter_expr` — it accepts a
closure returning `Expr<bool>`, and the comparison methods on `Expr<T>`
(`.gte` / `.lt` / `.eq` / etc.) produce that boolean expression by pairing
the computed accessor with a literal:

```rust
// Filter by a computed expression:
Vehicle::objects()
    .filter_expr(|_| Vehicle::computed().total_price().gte(Expr::literal(100.0_f64)))
    .fetch_all(&mut ctx).await?;
```

The emitted SQL splices the user-authored fragment in outer parens at every
emission site for operator-precedence stability. The closing paren starts a new
line, so a fragment may end in a `--` comment:

```sql
SELECT * FROM vehicles WHERE (base_price * (1.0 + tax_rate)
) >= $1
```

**Ordering and annotation by a computed expression are deferred to a
later task.** `QuerySet::order_by` accepts a closure returning
`OrderExpr` (built from `FieldRef::asc` / `FieldRef::desc`), and
`QuerySet::annotate` accepts a closure returning an `AggregateExpr`
tuple. Neither surface accepts a bare `Expr<T>` today — there is no
`From<Expr<T>>` impl for `OrderExpr`, and `AnnotationSlot` is sealed on
`AggregateExpr<V>` and the window-function families. Adopters who need
to sort or project by a computed expression in v0.1.0 use a justified
raw-SQL bypass (`DjogiContext::raw_query` under
`#[djogi::deliberately_bypass_convention_with_raw_sql]` plus an adjacent
`// JUSTIFICATION ...` comment) with the SQL fragment inlined.

A future cluster (T6's `Q<T>` algebra refactor in 8γ, or the
follow-up surface task tracked alongside the `{Model}Computed` ZST)
will widen `OrderExpr` and `AnnotationSlot` to admit arbitrary
`Expr<T>` so the two terminals close the loop without an escape hatch.

### Dollar signs in the expression

A computed expression has no parameters of its own, so a parameter token such
as `$1` is a compile error. To use a value, combine it where the field is used,
with `Expr::literal(...)`. Everywhere else a dollar sign is ordinary text and
reaches PostgreSQL exactly as written, including when the query is part of a
CTE, a lateral join or a set operation:

```rust
#[computed(sql = "code || '$1'")] // text
pub label: String,

#[computed(sql = "(SELECT s.rank FROM tenant$1.settings s)")] // schema name
pub tenant_rank: i64,
```

### Rust-side evaluation path

The macro does **not** emit a Rust-side getter for computed fields. The
canonical surface is the SQL-projectable ZST: `Vehicle::computed()
.total_price()` returns `Expr<f64>` and composes with the typed query
API. For server-side evaluation that is the entire story — adopters
who only need to filter by a computed expression pay no Rust-side cost.
Sort and annotate remain raw-SQL fallback territory until `Expr<T>`
widens `OrderExpr` and `AnnotationSlot` (see the limitation note
above).

If you need to evaluate the expression in Rust (e.g. inside a hook or a
visage `try_from`), write a plain inherent method on your struct with
any name that suits the call site:

```rust
impl Vehicle {
    pub fn total_price(&self) -> f64 {
        self.base_price * (1.0 + self.tax_rate)
    }
}
```

The hand-written method does not collide with anything macro-emitted —
no auto-derived stub exists to override.

**Why no auto-derived getter?** Per the project's design lens
(`feedback_decision_priorities.md`, plan §7 #8 resolved 2026-05-03):
production stability wins over auto-derivation for the narrow CASE/WHEN
/ function-call tail. A home-grown SQL→Rust arithmetic translator
would ship bug-for-bug copies of Postgres semantics — rounding
divergence between Rust `f64` and Postgres `numeric`, NULL-coalescing
edge cases, integer overflow rules. The earlier shape emitted an
`unimplemented!()` stub on the assumption that Rust's inherent-impl
resolution would prefer a hand-written override; that premise is
incorrect — Rust does not allow two inherent methods with the same name
on the same type (E0201). Removing the stub honors the lens resolution
without the duplicate-method footgun.

### Encrypted columns

The expression runs without a field codec, so what it reads of a column
[encrypted at rest](./encrypted-at-rest.md#sql-written-in-attributes) is
ciphertext. An expression that only names such a column — `token`, `TOKEN`,
`"token"`, `vaults.token`, `(token)::text` — is a compile error, also on a
proxy that does not declare the column. Expressions that compute from the
column, such as `octet_length(token)`, are not checked: `encode(token, 'hex')`
compiles and returns the ciphertext as text, so keep encrypted columns out of
them unless the result reveals nothing you mean to protect. For a `NULL` test,
use the field's own `is_null()` / `is_not_null()`.

### Constraint: stored variant is out of scope for v0.1.0

`#[computed(sql = "...", stored)]` (a stored generated column whose value is
materialised in storage) is **rejected** at parse time. The migration differ
has not yet accumulated long-running stability evidence post-publish, so
generating column DDL from a `stored` computed is out of scope for v0.1.0.

Adopters who need stored computed columns in v0.1.0 can:

- Ship a non-stored computed for now; revisit in a future release.
- Hand-roll a regular column + a `BEFORE INSERT/UPDATE` trigger via raw SQL
  in a migration. The framework does not auto-generate the trigger.

## Rust-trait registration

For cross-cutting predicates that depend on Rust logic — full-text search
adapters, custom serialisation drivers, type-erased dispatch — declare a
trait and register implementing models via `#[djogi::trait_impl]`:

```rust
use djogi::prelude::*;

trait Searchable {
    fn searchable_columns(&self) -> &'static [&'static str];
}

#[model(table = "vehicles")]
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub title: String,
    pub description: String,
}

#[djogi::trait_impl]
impl Searchable for Vehicle {
    fn searchable_columns(&self) -> &'static [&'static str] {
        &["title", "description"]
    }
}
```

The macro emits the impl block verbatim plus an
`inventory::submit!(TraitRegistration { ... })` block. Cross-cutting
consumers walk the registry via `djogi::trait_registry::iter_for_trait::<dyn
Searchable>()` to enumerate every model that implements the trait, without
hard-coding model names in the consumer's path.

### Constraints

- Trait impls only — inherent `impl Type { ... }` rejected.
- Concrete impls only — `impl<T> Trait for Vec<T>` rejected (generic impls
  are deferred to a future phase).
- The self-type must be a named type (`Vehicle`, `crate::module::Vehicle`),
  not a tuple, reference, or function-pointer type.

### Sassi integration

If you have `sassi` enabled and your models are Punnu-pooled, prefer
`#[sassi::trait_impl]` and `Sassi::all_impl::<dyn T>()` for the full
sassi-integrated cross-type query path. Sassi's registry is keyed off
`Punnu<T>` boundaries and constructs `Vec<Arc<dyn T>>` across every
Punnu-registered model.

`#[djogi::trait_impl]` is the sibling surface for adopters who need
descriptor-level enumeration outside the Punnu boundary.

## When to choose SQL-projectable vs Rust-trait

| Question | Answer |
|----------|--------|
| Does the predicate depend only on existing model columns? | SQL-projectable |
| Does the predicate need Rust-side runtime state (request context, environment, etc.)? | Rust-trait |
| Does the predicate need to filter at the database in v0.1.0? | SQL-projectable (`.filter_expr`) |
| Does the predicate need to sort or annotate at the database? | SQL-projectable in a future release; use justified raw-SQL bypass in v0.1.0 |
| Does the predicate need cross-type dispatch over `Vec<Arc<dyn T>>`? | Rust-trait |
| Is the expression a single arithmetic / comparison operation? | SQL-projectable |
| Is the expression a sequence of complex transformations? | Rust-trait |

The two are not mutually exclusive — a model can have both
`#[computed(sql)]` fields AND `#[djogi::trait_impl]` registrations.

## Computed fields are not a visage-exposure surface

`#[computed(sql = "...")]` is a **model-side** surface. It declares a
virtual column expression for query composition; it does not project
values onto generated visage structs (`FooPublic`, `FooSelfView`,
`FooAdmin`, `FooExport`).

### Rejected forms from the early Path A draft

The `expose` key is **not accepted** inside `#[computed(...)]` in any
form:

```rust
// COMPILE ERROR — assignment form
#[computed(sql = "base_price * 2", expose = "public")]
pub double_price: f64,

// COMPILE ERROR — list form
#[computed(sql = "base_price * 2", expose(public, admin))]
pub double_price: f64,
```

Both forms produce a span-precise compile error:

```
`expose = ...` is not accepted inside `#[computed(...)]` — visage
exposure is declared as a struct-level `#[derived(name, ty, scopes,
sql, rust)]` attribute instead. See docs/spec/visage-derived-fields.md
```

The `expose` key appeared in an early internal draft that conflated
model-side virtual columns with visage-side projection entries. That
draft was never adopted publicly; the key was removed before v0.1.0.

### Migration to `#[derived(...)]`

If you have an early-draft annotation like:

```rust
#[computed(sql = "CASE WHEN direction = 'inbound' THEN inbound_site ELSE outbound_site END", expose = "public")]
pub facility_site: Site,
```

The correct rewrite is a struct-level `#[derived(...)]` attribute on
the same model:

```rust
#[derive(Model, Debug, Clone)]
#[model(table = "consignments")]
#[derived(
    name = facility_site,
    ty = Site,
    scopes = [public],
    sql = "CASE WHEN direction = 'inbound' THEN inbound_site ELSE outbound_site END",
    rust = "match model.direction { Direction::Inbound => model.inbound_site.clone(), _ => model.outbound_site.clone() }",
)]
pub struct Consignment {
    pub inbound_site: Site,
    pub outbound_site: Site,
    pub direction: Direction,
}
```

`#[derived(...)]` owns `sql`, `rust`, and `scopes` independently of
any model-side `#[computed(...)]` field. If you also need the SQL
expression for query composition via `Vehicle::computed().total_price()`,
declare the `#[computed(sql = "...")]` field separately:

```rust
#[derived(
    name = total_price,
    ty = f64,
    scopes = [public],
    sql = "base_price * (1.0 + tax_rate)",
    rust = "model.base_price * (1.0 + model.tax_rate)",
)]
#[derive(Model, Debug, Clone)]
#[model(table = "vehicles")]
pub struct Vehicle {
    pub base_price: f64,
    pub tax_rate: f64,

    // Model-side: used in .filter_expr() via
    // Vehicle::computed().total_price() returning Expr<f64>.
    #[computed(sql = "base_price * (1.0 + tax_rate)")]
    pub total_price: f64,
}
```

The two attributes are complementary: `#[computed(...)]` feeds the
query-composition API; `#[derived(...)]` feeds the visage projection.
See [Derived Projections](derived-projections.md) for the full
`#[derived(...)]` surface.

## Related documents

- [Models](models.md) — base `#[model(...)]` attribute reference.
- [Expressions](expressions.md) — typed `Expr<T>` API.
- [Derived Projections](derived-projections.md) — `#[derived(...)]` for visage-side computed fields.
- [Visages](visages.md) — generated transport types and `#[field(expose(...))]`.
- [Proxy Models](proxy.md) — the sibling chapter from the same cluster.
