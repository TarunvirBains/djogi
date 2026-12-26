> [Back to Guides](./index.md) · [Back to README](../../README.md)

# Expressions

Phase 4's expression IR: typed `Expr<T>`, arithmetic, field-vs-field,
CASE/WHEN, correlated subqueries, aggregates, and annotations. One IR
feeds filters, SET assignments, and aggregate terminals — no parallel
SQL assembler.

## `Expr<T>`

`Expr<T>` wraps an internal `ExprNode` with a phantom type `T`. The
`T` generic is the column's Rust type — `i64`, `String`, `Decimal`,
etc. Operators on `Expr<T>` compose while preserving `T`:

- `Expr<T> + Expr<T>` (and `-`, `*`, `/`) for `T: Numeric`
- `expr.eq(other)` / `.gt` / `.lt` / etc. → `Expr<bool>`
- `Case::when(cond, then_val).otherwise(else_val)` — typestate
  builder that terminates at `.otherwise()` into `Expr<T>`

Field handles lift into expressions via `.as_expr()`:

```rust
use djogi::prelude::*;

// Filter: balance > minimum_balance (field-vs-field)
Account::objects().filter(|f| f.balance().as_expr().gt(f.minimum_balance().as_expr()))
```

Literals lift via `Expr::from(value)`.

## Expression-backed UPDATE

`FieldRef::set_expr(expr)` accepts an `Expr<T>` payload, letting assignments
reference other columns:

```rust
// SET view_count = view_count + 1
Post::objects()
    .filter(|f| f.id().eq(post_id))
    .update(|f| f.view_count().set_expr(f.view_count().as_expr() + Expr::from(1i64)))
    .execute(ctx).await?;
```

## Aggregates + annotations

Five aggregate operations — `count`, `sum`, `avg`, `min`, `max` — each
returns an `AggregateExpr<Out>`. `.filter(cond)` adds a
`FILTER(WHERE ...)` tail.

Terminal:

```rust
let total: i64 = Order::objects()
    .aggregate(|f| f.amount().sum())
    .fetch_one(ctx).await?;
```

Annotations attach aggregate columns to each row via `QuerySet::annotate`
and return a typed tuple. The aggregate is a window over the whole filtered
result (`OVER ()`), not a per-parent count of related rows:

```rust
// Vec<(Order, _)> — each order + the total over all matching orders
let rows = Order::objects()
    .annotate(|f| f.amount().sum())
    .fetch_all(ctx).await?;

// Arity 2+: nested tuples
let rows = Order::objects()
    .annotate(|f| (f.amount().min(), f.amount().max()))
    .fetch_all(ctx).await?;
```

`IntoAggregateTuple` is sealed; implementations exist for arity 1
through 4.

## Subqueries + EXISTS + OuterRef

`Subquery<T, V>` wraps a scalar-returning queryset. Typed
`OuterRef<M, V>` references the outer query's columns in a correlated
subquery.

```rust
// Posts with an author_id: ForeignKey<Author> whose author has ≥ 10 followers.
let subquery = Author::objects()
    .filter_expr(|f| {
        f.id()
            .as_expr()
            .eq(PostOuterRef::author_id().as_qualified_pk_expr())
    })
    .filter(|f| f.follower_count().gte(10i64));

Post::objects()
    .filter_expr(|_| Exists::new(subquery).as_expr())
    .fetch_all(ctx).await?;
```

Use `.as_qualified_pk_expr()` on an outer `ForeignKey<Author>` to compare
its stored key to an inner author ID. For a scalar `author_id` that already
has the same type as `Author::Pk`, use `.as_qualified_expr()`. Both qualify
the reference with the outer table name so an identically named inner
column cannot silently change the comparison. These forms require distinct
tables with the outer table visible under its original name.

A subquery reads exactly the rows its queryset returns, so `order_by` with
`limit(1)` picks one value:

```rust
// Orders that match the largest amount.
Order::objects()
    .filter_expr(|f| {
        let top = Order::objects().order_by(|o| o.amount().desc()).limit(1);
        f.amount().as_expr().eq(Subquery::new(top, f.amount()).as_expr())
    })
    .fetch_all(&mut ctx).await?;
```

`distinct`, `offset` and row locks apply in the same way, in `Subquery` and
in `Exists`.

Visage querysets reuse the same substrate. `IN` and `NOT IN` project one
explicit exposed column. `in_visage` / `not_in_visage` are available on scalar
columns only, not on `ForeignKey<T>` or `OneToOneField<T>` columns, so in the
next two samples `Post::author_id` is a plain `HeerIdRecencyBiased` field. For a
relation column, use a correlated `Exists` subquery as above.

```rust
use djogi::prelude::*;

let gold_authors = AuthorPublic::filter(|a| a.tier().eq("gold".to_string()))
    .selecting(AuthorPublic::id())?;

Post::objects()
    .filter(|f| f.author_id().in_visage(gold_authors))
    .fetch_all(&mut ctx).await?;
```

`EXISTS` over a visage queryset uses `VisageExists` and keeps the same
outer-ref pattern:

```rust
use djogi::prelude::*;

let has_published = VisageExists::new(PostPublic::filter(|p| {
    Q::Expression(p.published().as_expr().eq(Expr::literal(true)))
        & Q::Expression(
            p.author_id()
                .as_expr()
                .eq(AuthorOuterRef::id().as_qualified_expr()),
        )
}))?;

Author::objects()
    .filter(|_| has_published)
    .fetch_all(&mut ctx).await?;
```

`selecting(...)` and `VisageExists::new(...)` are both fallible: they reject
`order_by` / `limit` / `offset` carried on a `VisageQuerySet`, because those
modifiers do not survive subquery lowering and Djogi refuses to drop them
silently.

## CASE / WHEN

```rust
// SET status = CASE WHEN balance < 0 THEN 'overdrawn' ELSE 'ok' END
Account::objects()
    .update(|f| f.status().set_expr(
        Case::when(f.balance().as_expr().lt(Expr::from(0i64)), Expr::from("overdrawn".to_string()))
            .otherwise(Expr::from("ok".to_string()))
    ))
    .execute(ctx).await?;
```

The `CaseBuilder<V>` typestate rejects `.otherwise()` before any
`.when()` (compile error on `CaseBuilder<Empty>`) and rejects `.when()`
calls whose `then` type differs from earlier arms.
