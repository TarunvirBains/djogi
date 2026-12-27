> [Back to Guides](./index.md) · [Back to README](../../README.md)

# Visages (Transport-Safe Views)

Djogi generates audience-specific Rust types from every `#[model]` so
backend route handlers stop leaking raw persistence structs into API
payloads, shared contracts, and frontend code. Visages are first-class
**query entities** with compile-time scope enforcement and SELECT narrowing.
Field exposure is **opt-in**: fields without a `#[field(expose(...))]` annotation do not
appear in any transport visage.

## The four generated types

For every `#[model]` struct `Foo`, the macro emits:

| Type         | Audience                              |
|--------------|---------------------------------------|
| `FooPublic`  | Unauthenticated API consumers         |
| `FooSelfView`| The owning user                       |
| `FooAdmin`   | Admin users / back-office tools       |
| `FooExport`  | CSV / data-export pipelines           |

Each carries framework columns (`id`, `created_at`, `updated_at`) by
default and derives `Debug`, `Clone`, `Serialize`, `Deserialize`
unconditionally.

The `Foo` struct itself IS the internal form. No `FooInternal` is
generated — `expose(internal)` is accepted as a documentation-only
sentinel with the same semantics as the absent case.

## Minimum boilerplate

```rust
use djogi::prelude::*;

#[model(table = "users")]
#[derive(Debug, Clone)]
pub struct User {
    #[field(expose(public, self_view, admin, export))]
    pub display_name: String,

    #[field(expose(self_view, admin, export))]
    pub email: String,

    // No annotation = `internal`. Never appears in any transport
    // visage. Safe default — data leaks require an explicit opt-in.
    pub password_hash: String,
}
```

Generates:

```rust
pub struct UserPublic {
    pub id: HeerIdRecencyBiased,
    pub created_at: DateTime,
    pub updated_at: DateTime,
    pub display_name: String,
}

pub struct UserSelfView {
    pub id: HeerIdRecencyBiased,
    pub created_at: DateTime,
    pub updated_at: DateTime,
    pub display_name: String,
    pub email: String,
}

// UserAdmin and UserExport: same shape as UserSelfView.
```

`password_hash` appears in none of the four visages — omitting the
annotation is the safe default.

## Converting a model to a visage

Scalar-only visages (no relation-form entries) get an infallible
`impl From<&Model>`:

```rust
let user: User = /* ... load from DB ... */;
let public: UserPublic = UserPublic::from(&user);
axum::Json(public) // send to a public API consumer
```

A visage that nests a related visage (`expose(scope -> Peer)` on a relation
field) is built from a row that carries the related rows. Load every relation
the visage nests, then convert the fetched row:

```rust
let rows = Vehicle::objects()
    .select_related(VehicleRelated::owner())
    .fetch_all_joined(&mut ctx)
    .await?;
let vehicles: Vec<VehiclePublic> = rows
    .iter()
    .map(VehiclePublic::try_from)
    .collect::<Result<_, _>>()?;
```

`.prefetch(...)` with `fetch_all_prefetched` works the same way. The
conversion is a fallible `TryFrom` with `Error = VisageError`:

| The relation | Required | Optional |
|---|---|---|
| is NULL | cannot happen | `None` |
| was loaded | the nested visage | the nested visage |
| was loaded, but the row is soft-deleted, filtered out, hidden by a row security policy, or gone | `VisageError::RelatedRowMissing` | `None` |
| was not loaded | `VisageError::UnresolvedRelation` | `VisageError::UnresolvedRelation` |

The conversion uses the related rows as they were fetched. After you change a
foreign key, fetch the row again before you convert it.

A related model with a tenant key can be hidden by its row security policy. A
read outside `atomic()` carries no tenant, so where the policy applies to the
connecting role, an optional relation to such a model is `None`, or the query
fails. See [Tenancy](./tenancy.md#interaction-with-force-row-level-security).

Converting the model itself (`VehiclePublic::try_from(&row.row)`) returns
`UnresolvedRelation` as soon as a nested relation is set, because a model holds
only the key.

Djogi loads one level of relations, so nest one level. For more, build the
inner visage from its own query.

## Scalar form vs relation form

**Scalar form** — bare scope name. The field appears under its
column name in each listed scope:

```rust
#[field(expose(public, admin))]
pub display_name: String,
```

**Relation form (`->` traversals).** A
relation field declares its peer projection per scope using `->`
followed by either a peer visage type or the model struct itself:

```rust
// Narrow peer visage on `admin`; absent from every other visage.
#[field(expose(admin -> OwnerAdmin))]
pub owner: ForeignKey<Owner>,

// Full-struct embedding — emit the full model where you need it.
// `Owner` must then derive `serde::Serialize` and `serde::Deserialize`.
#[field(expose(self_view -> Owner))]
pub owner: ForeignKey<Owner>,
```

Two exposure levels per FK: narrow peer visage
(`-> Visage`) or full-struct (`-> ModelStruct`). There is no ID-only form:
a bare scope name on a relation field is a compile error. Nested
`expose(...)` declarations on the embedded struct (`expose(public
-> Owner { expose() })`) are **rejected by the parser** — the brace-suffix grammar is not supported. The peer name must be a type
already in scope — typically another visage generated by Djogi on
the target model, or a hand-written DTO.

**`Option<ForeignKey<T>>` participates in the same grammar.** Optional
relations project as `Option<PeerVisage>` and participate in
traversal.

**Mixing is compile-rejected** on the same scope:

```rust
#[field(expose(public, public -> OwnerPublic))]
// ERROR — scope `public` declared twice
```

## Renaming a visage

The four generated names (`FooPublic`, `FooSelfView`, `FooAdmin`,
`FooExport`) and any `visage_scopes(...)` custom-scope names are the
default. To give a visage a different type name, use `visage_names(...)`:

```rust
use djogi::prelude::*;

#[model(table = "users", visage_names(public = UserSummary))]
#[derive(Debug, Clone)]
pub struct User {
    #[field(expose(public, admin))]
    pub display_name: String,
}
```

Now the public visage is `UserSummary`:

```rust
let user: User = /* ... */;
let summary: UserSummary = UserSummary::from(&user);
axum::Json(summary)
```

The default name `UserPublic` is still available as an alias to the same
type — so anything already written against `UserPublic` keeps working:

```rust
let same: UserPublic = UserSummary::from(&user); // UserPublic == UserSummary
```

**Renaming never breaks relation embeddings.** A model that embeds a
renamed visage by its default name does not need editing:

```rust
#[model(table = "vehicles", no_default)]
pub struct Vehicle {
    // Written against `UserPublic`; unaffected when `User` renames its
    // public visage, because `UserPublic` aliases the new name.
    #[field(expose(public -> UserPublic))]
    pub owner: ForeignKey<User>,
}
```

You can rename built-in scopes and custom `visage_scopes(...)` scopes
alike:

```rust
#[model(
    table = "users",
    visage_scopes(support = Support),
    visage_names(support = SupportTicketView)  // renames the custom scope
)]
pub struct User { /* ... */ }
```

Each scope's visage must have a unique type name, and a custom name may not
collide with another scope's default name or with the model's own type
name — see the compile-error table below.

## Default exposure is `internal`

A field without `#[field(expose(...))]` does NOT appear in any
transport visage. This is intentional: adding a field to a model
should never silently leak it into a public API on the next `git
pull`. Exposing is always explicit.

Sentinels for clarity:

```rust
#[field(expose(none))]       // explicit "not exposed anywhere"
#[field(expose(internal))]   // same as `none`, documents intent
```

Both are equivalent to omitting the annotation. They exist only so
code reviewers can see at a glance that the author considered and
declined to expose the field.

## Framework columns are always exposed

`id`, `created_at`, `updated_at` appear in every generated visage
with no annotation required. Transport contracts nearly always need
these, and requiring an explicit opt-in would be hostile to the
common case. If you need to hide framework columns from a specific
scope, file an issue — a later phase will add `#[model(expose_framework
= "...")]` when the need is concrete.

## VisageError

Relation-nesting `TryFrom` paths return this error (other variants cover
derived fields and fallible presentation codecs, whose errors keep only a
value-free `PresentationFailure`):

```rust
#[non_exhaustive]
pub enum VisageError {
    UnresolvedRelation {
        model: &'static str,
        field: &'static str,
        scope: &'static str,
    },
    RelatedRowMissing {
        model: &'static str,
        field: &'static str,
        scope: &'static str,
    },
    // ...
}
```

`UnresolvedRelation` fires when a set relation was not loaded.
`RelatedRowMissing` fires when a required relation was loaded and no visible
row was found. The `#[non_exhaustive]` attribute means you must write
`_ => ...` when matching: later releases may add variants.

## Shared-contract crate pattern

Visages carry no `djogi` runtime bound — they are pure data +
serde. A common workspace layout for sharing contracts between
backend and a Rust frontend:

```
myapp/
├── myapp_models/      ← defines #[model] structs. Depends on djogi.
├── myapp_backend/     ← HTTP + DB. Depends on myapp_models + djogi.
└── myapp_frontend/    ← e.g. Leptos/Dioxus. Depends on myapp_models ONLY.
```

The frontend crate imports `FooPublic` / `FooSelfView` without
pulling in `djogi` or `tokio` — the visages are just structs the
macro emitted in `myapp_models`.

## Visage query surface

Every visage type carries its own queryset entry point and emits
SELECTs that project only the visage's exposed columns:

```rust
use djogi::prelude::*;

let public_users: Vec<UserPublic> = UserPublic::filter(|u| u.display_name().eq("Ada".to_string()))
    .fetch_all(&mut ctx)
    .await?;

// Emitted SQL (only the exposed columns are SELECTed):
//   SELECT id, created_at, updated_at, display_name
//     FROM users
//    WHERE display_name = $1
```

The `filter` closure may return any Djogi predicate type implementing
`IntoQ<SourceModel>`: ordinary field conditions, mixed predicate wrappers,
or codec-gated `Q<_>` values.

Non-exposed columns (e.g. `email`, `password_hash` in the `User`
example above) never appear in the emitted SQL. This is the headline
performance win — visages stop being only an output shape and start
paying off at the query side.

### Embedding a visage queryset as a subquery

`VisageQuerySet` can also be lowered into `IN` / `NOT IN` / `EXISTS`
predicates without widening back to the source model's full column set.
The key constraint is explicit single-column projection: `IN` and the
quantified `ANY` / `ALL` forms must name one exposed physical column.

```rust
use djogi::prelude::*;

let gold_authors = AuthorPublic::filter(|a| a.tier().eq("gold".to_string()))
    .selecting(AuthorPublic::id())?;

let posts: Vec<Post> = Post::objects()
    .filter(|f| f.author_id().in_visage(gold_authors))
    .fetch_all(&mut ctx)
    .await?;
```

`selecting(...)` is fallible on purpose. If the visage queryset carries
`.order_by(...)`, `.limit(...)`, or `.offset(...)`, Djogi rejects the
conversion with `DjogiError::InvalidSubqueryModifier` instead of silently
dropping those clauses.

`EXISTS` does not need a projected column:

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

let authors: Vec<Author> = Author::objects()
    .filter(|_| has_published)
    .fetch_all(&mut ctx)
    .await?;
```

The subquery still preserves the visage boundary:

- Only columns with generated `VisageColumn` accessors can be projected.
- Non-exposed columns have no accessor at all.
- Derived fields, presentation-codec fields, and at-rest codec fields are
  intentionally excluded from the accessor surface.
- The lowered subquery keeps the visage's own `WHERE` predicate and narrows
  the SELECT list to exactly the chosen column.

Current scope: only single-column subqueries are supported. Multi-column
row-value `IN` (`(a, b) IN (SELECT x, y ...)`) is intentionally deferred to a
follow-up because it needs a tuple-typed selector surface rather than the
single-column `selecting(...)` API.

**Compile-time field-boundary enforcement.** The closure receiver
is a `{Visage}Fields` type that surfaces only the visage's exposed
fields. Referencing a non-exposed field is a compile error, not a
runtime omission:

```rust
UserPublic::filter(|u| u.email().eq(...))     // ERROR — `email` not exposed on UserPublic
UserPublic::filter(|u| u.display_name().eq(...))  // OK
```

**Filtering across a relation is not available.** A `->` entry adds a peer
accessor to the generated `{Visage}Fields` type (`o.address().city()`; an
optional relation offers `map_filter` / `map_predicate`), and predicates built
from it type-check. No query can run them: a visage that embeds a relation has
no `filter` entry point, and Djogi emits no join for the columns those accessors
name. Query the related model or its visage instead.

**Reverse-FK and M2M boundaries hold at the SQL level too.** From
a peer visage, the reverse accessor returns a SELECT-narrowed
`VisageQuerySet<ChildVisage>`. Chain `.filter(...)` /
`.order_by(...)` / `.limit(n)` / `.count(ctx)` / `.exists(ctx)`
and the queryset pushes everything down to Postgres. The accessor exists on a
visage when the relation is declared with an `expose(...)` clause, for example
`djogi::reverse_one_to_many!(Address, public_registered_owners -> RegisteredOwner
by address, expose(public -> PublicRegisteredOwner))`. The peer visage must not
embed a relation itself. Only the entry point (`{Visage}::filter`) takes a
closure; `.filter(...)` on an existing visage queryset takes a predicate, built
from `{Visage}Fields::default()`:

```rust
let address_public: AddressPublic = /* ... */;
let owners: Vec<PublicRegisteredOwner> = address_public
    .public_registered_owners()
    .filter(PublicRegisteredOwnerFields::default().display_name().eq("Ada".to_string()))
    .limit(50)
    .fetch_all(&mut ctx)
    .await?;
```

The emitted SQL projects only `PublicRegisteredOwner`'s exposed
columns, applies the FK predicate (`address_id = $1`) at the SQL
level, and anchors the additional filter / limit at the queryset
layer.

M2M stitching uses the same shape, lowering to an `EXISTS (...)`
correlated subquery against the through table:

```rust
let person_public: PersonPublic = /* ... */;
let groups_qs = person_public.groups();   // VisageQuerySet<GroupPublic>
// Emits roughly:
//   SELECT id, created_at, updated_at, name FROM groups
//   WHERE EXISTS (
//     SELECT 1 FROM person_groups
//     WHERE person_groups.person_id = $1
//       AND person_groups.group_id  = groups.id
//   )
let groups: Vec<GroupPublic> = groups_qs.fetch_all(&mut ctx).await?;
```

The outer table reference inside `EXISTS` is qualified
(`groups.id`, not bare `id`) because the through table also has an
`id` column — the qualified `OuterRef` form sidesteps Postgres's
`42702 column reference is ambiguous` error.

Through-model fields can opt into their own visage with
`#[field(expose(...))]`; through-model visages participate in the
same boundary enforcement.

**Visage querysets are read-only.** `save` / `delete` /
`update_or_create` on a visage emit a compile error pointing at the
source model. Mutate through the model, project to the visage at
the boundary.

## Derived projection fields

Visages can also carry fields computed from model state with
`#[derived(...)]`. Derived fields are declared on the model, scoped to
one or more generated visages, and backed by paired SQL and Rust
expressions so queryset fetches and in-memory conversions can produce
the same value.

See [Derived Projections](./derived-projections.md) for the adopter
surface, parity rule, nullable-value handling, fallibility detection,
and current Tier 1 limits.

### Typed JSON Fields

> Beyond "include the whole field or exclude it", a third option exists: project a *narrower* `Jsonb<T>` shape for a specific audience via a `#[derived(...)]` entry. See [Per-audience JSONB schema](./jsonb.md#per-audience-jsonb-schema).

## Protected fields and redaction

Visages control which fields leave the model and how they are presented.
A visage applies the `per_scope` codec declared in `#[field(protected(...))]`.

- **Redacted fields** (`redaction = "mask"`, `"drop"` or `"hash_id"`) must name a presentation codec for every scope that exposes them, as fields encrypted at rest do. Without one the model does not compile. The visage's `Debug` output prints the field as `<redacted>`. A `#[derived]` entry whose `sql` only names a redacted column does not compile either; an expression built from the column still does ([Derived Projections](./derived-projections.md#redacted-fields)).
- **Presentation Codecs:** Use `per_scope` within `protected(...)` to apply different transforms (e.g., hash in `Public`, plaintext in `Admin`).
- **Fields encrypted at rest** (`protected(codec = "...")`) must name a presentation codec for every scope that exposes them — a masking codec, or `Identity` to reveal the plaintext deliberately; exposing one without a codec is a compile error. A queried visage reads the stored ciphertext, decodes it under the model's storage identity and presents it once, so it matches the in-memory `TryFrom<&Model>` conversion. The field's `{Visage}Fields` accessor returns the restricted `EncryptedField` handle (null tests only) whatever the codec, and the visage's `Debug` output prints the field as `<redacted>`.

See the [Protected Fields Guide](./protected-fields.md) for the full grammar of redaction and presentation codecs.

## Common compile errors

These compile-fail cases are pinned by djogi-macros's compile-fail
fixture corpus (run by lihaaf in CI; lihaaf is the sole compile-fixture
gate):

| Annotation                                                | Error                                                                 |
|-----------------------------------------------------------|-----------------------------------------------------------------------|
| `#[field(expose())]`                                      | `\`expose(...)\` requires at least one scope`                         |
| `#[field(expose(notascope))]`                             | `unknown scope \`notascope\`; expected one of: public, self_view, ...`|
| `#[field(expose(public, public -> X))]`                   | `scope \`public\` already declared`                                   |
| `#[field(expose(none, public))]`                          | `\`none\` / \`internal\` cannot be combined with other scopes`        |
| `#[field(expose(public -> X))]` on a `String`             | `the \`expose(public -> ...)\` form is only valid on relation fields` |
| Nested-brace traversal (`expose(public -> P { ... })`) outside the documented full-struct shape | actionable error with span-precise location |
| `visage_names(public = X, admin = X)`                     | `two visages on \`Model\` would be named \`X\` ...`                   |
| `visage_names(public = ModelAdmin)`                       | `\`ModelAdmin\` is the canonical name of scope \`admin\` ...`         |
| `visage_names(public = ModelAdmin, admin = ModelPublic)`   | `\`ModelAdmin\` is the canonical name of scope \`admin\` ...`         |
| `visage_names(public = Model)`                            | `\`Model\` collides with the model type \`Model\` ...`               |
| `visage_names(public = ModelFilter)`                      | `\`ModelFilter\` collides with the \`ModelFilter\` type the derive emits ...` |
| `visage_names(public = ModelAdminFields)`                 | `\`ModelAdminFields\` is the name of a sibling type ... emitted for scope \`admin\` ...` |
| `visage_names(public = model)` (lowercase)                | `custom name \`model\` must start with an uppercase ASCII letter`     |
| `visage_names(notascope = X)`                             | `names scope \`notascope\`, which is not a scope on this model`       |
| `visage_names(internal = X)` / `visage_names(none = X)`   | `cannot name the \`internal\` sentinel — ... generate no visage struct`|

All errors carry span-precise locations. Fix the annotation and the
error goes away.

## Out of scope

The following remain non-goals for the visage layer:

- **Nested `expose(scope -> Peer { ... })` brace traversal** — the
  parser rejects this grammar with an actionable compile error.
- **Field renaming inside `expose(...)`** — rename at the serde level
  if you need a different JSON shape.
- **JSONB subfield aggregate visages** — container element narrowing (Vec, IndexMap) is not supported (deferred to later aggregate features).
- **Admin UI / export UI** consuming visage metadata.
