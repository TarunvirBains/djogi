> [Back to README](../../README.md) | [All Guides](./index.md)

# Relations

A relation is a typed link between two models. Djogi keeps every relation
explicit at the call site — there is no lazy loading, no stringly-typed path
syntax, and no implicit many-to-many junction table. If a relation touches
the database, the `.fetch(...)` / `.prefetch(...)` / `.select_related(...)`
verb makes that visible at the call site.

For generated CRUD, model attributes,
and field types, see the [models guide](./models.md); for the `QuerySet`
builder consumed below, see the [queries guide](./queries.md).
`GenericForeignKey`, typed `IN` on FK primary-key sets and multi-hop prefetch
are not available.

---

## Relation Types at a Glance

| Declaration | Purpose | Accessor shape |
|---|---|---|
| `pub owner_id: ForeignKey<Owner>` | Many-to-one | `.fetch(&mut ctx)` / prefetch via `{Model}Related` |
| `pub user_id: OneToOneField<User>` | One-to-one (unique on the FK column) | same surface as `ForeignKey<T>` |
| `reverse_one_to_many!(Parent, name -> Child by fk)` | Reverse of a `ForeignKey` | per-relation trait method `parent.name(&mut ctx) -> Vec<Child>` |
| `reverse_one_to_one!(Parent, name -> Child by fk)` | Reverse of a `OneToOneField` | per-relation trait method `parent.name(&mut ctx) -> Option<Child>` |
| `many_to_many!(Source, Target, through = …, …)` | M2M via an explicit junction model | trait impl + `source.relation(&mut ctx) -> Vec<Target>` |

The reverse and many-to-many macros also record each relation in an internal
registry that migration tooling reads.

### Upgrading an existing one-to-one relation

Check older schema snapshots for a one-to-one column with `unique: false`.
Composing the updated model adds a unique constraint. Before applying it,
group the non-null foreign keys by owner and check for counts above one.
Resolve conflicts using your application's ownership rules. A constraint
violation leaves the conflicting rows in place. Avoid editing an applied
migration or assuming that the newest row should win.

Use `Option<OneToOneField<T>>` when a relation may be absent. PostgreSQL
permits multiple nulls and only one occurrence of each non-null key. Use
`ForeignKey<T>` for a relation that allows multiple rows per owner.

---

## Foreign Keys

Declare a foreign key with `ForeignKey<T>`:

```rust
use djogi::prelude::*;
use djogi::relation::ForeignKey;

#[model(table = "owners")]
#[derive(Debug, Clone)]
pub struct Owner {
    pub name: String,
}

#[model(table = "vehicles", no_default)]
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub make: String,
    #[field(on_delete = "cascade")]
    pub owner_id: ForeignKey<Owner>,
}
```

`ForeignKey<T>` stores the target model's primary key **only** — not an
eagerly-loaded row. `postgres-types::ToSql` / `FromSql` route it
through `T::Pk`, so the on-disk column matches the target's PK column
type (`BIGINT` for HeerId, `UUID` for RanjId, `INTEGER` for serial).

Use `Option<ForeignKey<T>>` for nullable FK columns — the migration
system emits the `NULL` constraint from the `Option<_>` wrapper, not
from `on_delete`.

### Fetching a single related row

```rust
let owner: Owner = vehicle.owner_id.fetch(&mut ctx).await?;
// SELECT * FROM owners WHERE id = $1 LIMIT 1
```

`fetch(&mut ctx)` runs one `SELECT` against the target table. It errors
with `DjogiError::NotFound` if the FK points at a row that no longer
exists (stale reference). The `ctx` argument is a `&mut DjogiContext`
— construct one via `DjogiContext::from_pool(pool)` for pool-backed use,
or receive it from an enclosing transaction scope.

A `ForeignKey<T>` holds only the key, so it never carries the related row. To
read a row an eager load already fetched, without issuing SQL, ask the fetched
row (see [Eager Loading](#eager-loading)):

```rust
let rows = Vehicle::objects()
    .prefetch(VehicleRelated::owner())
    .fetch_all_prefetched(&mut ctx)
    .await?;

match rows[0].get(VehicleRelated::owner()) {
    Some(owner) => println!("{}", owner.name),
    None => println!("no visible owner"),
}
```

### `on_delete` behaviour

Only valid on `ForeignKey<T>` / `OneToOneField<T>` fields. Recorded in
`FieldDescriptor::on_delete`; consumed by the migration DDL emitter.

| Value | SQL |
|---|---|
| `"restrict"` (default) | `ON DELETE RESTRICT` |
| `"cascade"` | `ON DELETE CASCADE` |
| `"set_null"` | `ON DELETE SET NULL` (requires `Option<ForeignKey<T>>`) |
| `"set_default"` | `ON DELETE SET DEFAULT` |
| `"protect"` | `ON DELETE RESTRICT` (aliases `restrict` at the SQL layer but carries distinct intent in the descriptor for the planned admin UI) |
| `"do_nothing"` | `ON DELETE NO ACTION` |

Cascade is **opt-in** on every FK — bulk deletes must be explicit per edge.

---

## Eager Loading

Field access on `ForeignKey<T>` never issues SQL. The explicit verbs:

| Verb | Query shape | When to use |
|---|---|---|
| `prefetch(relation)` | `SELECT * FROM parents WHERE ...; SELECT * FROM children WHERE parent_id IN ($1, ...)` | Avoids row explosion — preferred when parent rows are wide or when one parent has many children |
| `select_related(relation)` | `SELECT parents.*, children.* FROM parents LEFT JOIN children ON ...` | Single round-trip — preferred for singular FK / O2O where each parent has at most one related row |

Both consume a `{Model}Related` entry emitted by the `#[model]` macro.
For a `Vehicle` model with a `ForeignKey<Owner>` on `owner_id`, the macro
strips one trailing `_id` and emits `VehicleRelated::owner()` (so the
accessor name matches the target struct, not the column):

```rust
// Effective emission — do not write this by hand
pub struct VehicleRelated;

impl VehicleRelated {
    pub fn owner() -> djogi::relation::RelationPath<Vehicle, Owner> { /* ... */ }
}
```

`prefetch` — stitched rows come back via `fetch_all_prefetched`, not
`fetch_all`. The plain `.fetch_all(&mut ctx)` terminal ignores any
registered prefetch paths (call sites that don't use prefetch remain unaffected);
reach for the `_prefetched` terminal when you want the stitched output:

```rust
let rows: Vec<PrefetchedRow<Vehicle>> = Vehicle::objects()
    .prefetch(VehicleRelated::owner())
    .fetch_all_prefetched(&mut ctx)
    .await?;
// Query 1: SELECT * FROM vehicles
// Query 2: SELECT * FROM owners WHERE id IN ($1, $2, ...)
// Then row.get(VehicleRelated::owner()) returns Some(&owner) on each row.
```

`select_related` — stitched rows come back via `fetch_all_joined`, same
rationale:

```rust
let rows: Vec<JoinedRow<Vehicle>> = Vehicle::objects()
    .select_related(VehicleRelated::owner())
    .fetch_all_joined(&mut ctx)
    .await?;
// SELECT vehicles.*, owners.* FROM vehicles
// LEFT JOIN owners ON vehicles.owner_id = owners.id
```

Both apply the default filters of the related model: a soft-deleted row, or a
row outside a [proxy's](./proxy.md) `default_filter`, comes back as `None`. An
accessor from `many_to_many!` leaves such a row out. `.fetch(&mut ctx)` reads
by primary key and applies neither filter.

A visage that nests a related visage is built from these rows; see
[Visages](./visages.md#converting-a-model-to-a-visage).

**Single-hop** prefetch / select_related is supported. Chained multi-hop
(`.prefetch(VehicleRelated::owner().then(OwnerRelated::address()))`)
is not available.

`.prefetch(...)` and `.select_related(...)` registrations are rejected by all
bulk mutation terminals (`delete`, `update(...).execute(...)`, `delete_returning`,
`execute_returning_pairs`) with `DjogiError::Validation` — prefetch stitching
and join projection are read-only operations. Use filter / exclude conditions to
select the rows a mutation should affect.


---

## One-to-One

Use `OneToOneField<T>` when the schema guarantees at most one child per
parent (UNIQUE on the FK column):

```rust
use djogi::relation::OneToOneField;

#[model(table = "users")]
#[derive(Debug, Clone)]
pub struct User {
    pub email: String,
}

#[model(table = "profiles", no_default)]
#[derive(Debug, Clone)]
pub struct Profile {
    pub bio: String,
    pub user_id: OneToOneField<User>,
}
```

`OneToOneField<T>` is a thin newtype over `ForeignKey<T>`: same runtime
shape, same `.fetch(&mut ctx)` / prefetch surface. The
distinction exists so the macro can:

- emit a singular reverse accessor (see below — one `Option<Profile>`, not a `Vec<Profile>`)
- emit a `UNIQUE` constraint on the FK column in the migration DDL

---

## Reverse Accessors

Foreign keys are one-directional by default: `Vehicle` knows about
`Owner` via `owner_id`, but `Owner` has no method to reach its vehicles.
Two macros opt in to the reverse accessor:

### `reverse_one_to_many!` — many children per parent

```rust
djogi::reverse_one_to_many!(Owner, vehicles -> Vehicle by owner_id);
```

Effective emission:

```rust
// Effective emission — do not write this by hand
pub trait OwnerVehiclesReverseRelation {
    fn vehicles<'ctx>(
        &'ctx self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl std::future::Future<Output = Result<Vec<Vehicle>, DjogiError>>
    + Send
    + 'ctx;
}

impl OwnerVehiclesReverseRelation for Owner {
    fn vehicles<'ctx>(
        &'ctx self,
        ctx: &'ctx mut DjogiContext,
    ) -> impl std::future::Future<Output = Result<Vec<Vehicle>, DjogiError>>
    + Send
    + 'ctx {
        let pk = self.pk_value().clone();
        async move {
            Vehicle::objects()
                .filter(move |f| f.owner_id().eq(ForeignKey::new(pk)))
                .fetch_all(ctx)
                .await
        }
    }
}
```

Call site:

```rust
let vehicles: Vec<Vehicle> = owner.vehicles(&mut ctx).await?;
// SELECT * FROM vehicles WHERE owner_id = $1
```

### `reverse_one_to_one!` — at most one child per parent

```rust
djogi::reverse_one_to_one!(User, profile -> Profile by user_id);
```

Effective emission differs in the return type — `Option<T>`, not `Vec<T>` —
and the terminal is `.first(&mut ctx)` instead of `.fetch_all(&mut ctx)`:

```rust
let profile: Option<Profile> = user.profile(&mut ctx).await?;
// SELECT * FROM profiles WHERE user_id = $1 LIMIT 1
```

### Compile-time collision detection

Each reverse-relation macro emits a per-relation trait
`{Receiver}{Method-pascal}ReverseRelation` plus its impl on the
receiver type (the trait-based shape lifts the cross-crate coherence
coherence constraint). Two reverse macros that would
produce the same accessor name on the same source model emit the same
trait twice and trip rustc's `E0428` / `E0119` errors:

```rust
djogi::reverse_one_to_many!(Owner, vehicles -> Vehicle by owner_id);
djogi::reverse_one_to_many!(Owner, vehicles -> Truck   by owner_id);
// error[E0428]: the name `OwnerVehiclesReverseRelation` is defined multiple times
```

A compile-fail fixture pins this: `reverse_relation_duplicate_accessor.rs`.
The `via` column is also validated — an unknown or non-FK column fails
the `const_assert_user_supplied_ident` gate at codegen.

The same trait suffix `…ReverseRelation` is shared by `reverse_one_to_many!`
and `reverse_one_to_one!`, so a same-name FK reverse + O2O reverse pair
collides at the same trait redefinition. **Cross-suffix collisions
(reverse + M2M) compile cleanly** because each macro kind emits a
distinct trait suffix — see [Many-to-Many's accessor-name
collisions](#accessor-name-collisions) below for the validator that
closes that gap.

---

## Many-to-Many

Djogi does not generate hidden join tables. A many-to-many relation
always uses an **explicit through model** — one with its own descriptor,
its own table, and its own extra columns (role, joined_at, policy blob).
That makes junction rows first-class queryable via
`Through::objects()`.

### Declaring the models

```rust
use djogi::relation::{ForeignKey, ManyToMany};

#[model(table = "people")]
#[derive(Debug, Clone)]
pub struct Person {
    pub name: String,
}

#[model(table = "groups")]
#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
}

#[model(table = "person_groups", through, no_default)]
#[derive(Debug, Clone)]
pub struct PersonGroup {
    pub person_id: ForeignKey<Person>,
    pub group_id:  ForeignKey<Group>,
    pub role:      String,
}
```

The `through` flag on `#[model(..., through)]` is load-bearing, not
cosmetic. Through models must declare **at least two `ForeignKey<T>`
fields** or the macro rejects them at compile time
(fixture: `invalid_through_model.rs`). The flag also sets
`ModelDescriptor::is_through = true` so migration tooling (and the planned
admin console) can surface junction models distinctly from application tables.

### Stamping out both directions

```rust
djogi::many_to_many!(
    Person, Group,
    through = PersonGroup,
    this_fk = person_id,
    that_fk = group_id,
    relation = "groups"
);

djogi::many_to_many!(
    Group, Person,
    through = PersonGroup,
    this_fk = group_id,
    that_fk = person_id,
    relation = "members"
);
```

Each invocation emits one direction. The macro generates:

| Item | Shape |
|---|---|
| `impl ManyToMany<Target> for Source` | Supplies `Through`, `RELATION`, `this_fk()`, `that_fk()`, and typed bodies for `related` / `add_related` / `remove_related` |
| `pub trait {Source}{Relation-pascal}ManyToManyRelation` + `impl … for Source` | Stamps out the per-relation accessor as a trait method named after `relation`. `person.groups(&mut ctx)` delegates to `<Self as ManyToMany<Group>>::related(self, &mut ctx)`. Trait-based emission lifts the cross-crate coherence constraint — the same shape used by the reverse macros. |
| `inventory::submit!(ReverseRelationMarker::new_via_macro_support(...))` | Registers the relation for collision detection and admin enumeration |
| `const _: () = { … }` const-assert block | Validates `relation`, `this_fk`, `that_fk` against the user-supplied identifier grammar at codegen time, including the reserved `__djogi_*` prefix |

All three user-supplied identifiers (`relation`, `this_fk`, `that_fk`)
flow through `const_assert_user_supplied_ident`, so a keyword, reserved
`__djogi_*` name, or SQL-injection attempt (`"id; DROP TABLE users"`)
fails at compile time, not at query time. Fixtures:
`many_to_many_bad_that_fk_keyword.rs` and peers.

The per-relation trait is `pub`, so a downstream consumer who wants to call
`person.groups(&mut ctx)` from another module must bring the trait into scope
(e.g. `use crate::models::PersonGroupsManyToManyRelation;`) — same ergonomics
as the reverse-relation accessors.

### Call sites

```rust
// The `relation = "groups"` argument becomes the accessor method name:
let groups: Vec<Group> = person.groups(&mut ctx).await?;
// SELECT * FROM person_groups WHERE person_id = $1;
// SELECT * FROM groups WHERE id IN ($1, $2, ...);

// Attach:
let group = Group::get(&mut ctx, group_id).await?;
let junction = person.add_related(
    &mut ctx,
    &group,
    PersonGroup {
        id: <HeerIdRecencyBiased as PrimaryKey>::sentinel(),
        created_at: DateTime::now_utc(),
        updated_at: DateTime::now_utc(),
        person_id: ForeignKey::new(person.id), // overwritten by add_related
        group_id: ForeignKey::new(group.id),   // overwritten by add_related
        role: "admin".into(),
    },
).await?;
// INSERT INTO person_groups (person_id, group_id, role, ...)
// VALUES ($1, $2, $3, ...) RETURNING *;

// Detach:
let removed: u64 = person.remove_related(&mut ctx, &group).await?;
// DELETE FROM person_groups WHERE person_id = $1 AND group_id = $2;
```

`add_related` takes the whole `PersonGroup` by value (not just the extras)
so the caller always keeps control of the junction-specific columns.
The macro overwrites `person_id` / `group_id` with freshly-built
`ForeignKey` values, then persists the row — `role`, `joined_at`, and
any other non-FK columns survive untouched.

### Querying the junction directly

The through model stays queryable. Reach for `Through::objects()` when
you need to filter or join on junction-specific data:

```rust
let admins: Vec<PersonGroup> = PersonGroup::objects()
    .filter(|f| f.role().eq("admin".to_string()))
    .fetch_all(&mut ctx)
    .await?;
// SELECT * FROM person_groups WHERE role = $1
```

### Accessor-name collisions

`many_to_many!` emits a per-relation trait
`{Source}{Relation-pascal}ManyToManyRelation` plus its impl on the
source type. Two `many_to_many!` invocations on the same source that
produce the same `relation` name redefine the same trait and trip
rustc's `E0428` / `E0119` errors. The compile-fail fixture
`many_to_many_collision.rs` pins this surface.

The reverse macros emit `…ReverseRelation` instead of
`…ManyToManyRelation`, so a `many_to_many!` and a `reverse_one_to_many!`
(or `reverse_one_to_one!`) competing for the **same accessor name on
the same source** produce two different trait names and **both
compile**. The collision only manifests at downstream call sites that
have both traits in scope, raising "ambiguous method call" errors that
point at the call site rather than at the relation declarations.

To close that cross-kind gap, Djogi gates the global relation accessor
registry inside its production projection and per-test sync helpers:

- `djogi::migrate::project_from_inventory` — the entry point used by
  `djogi migrations compose` and the migration runner — validates the
  registry before producing any snapshot output. A collision surfaces
  as `ProjectionError::RelationAccessorCollisions(..)`.
- `djogi::testing::sync_models` (and the underlying `build_sync_plans`)
  — the helper invoked by `#[djogi::djogi_test(sync_models = [...])]`
  — runs the same gate before composing per-bucket DDL. A collision
  surfaces as `DjogiError::Db(..)` carrying the registry diagnostic.

Typical Djogi migration composition and synced integration-test setup
therefore catch the collision automatically; no extra wiring is required
on those paths. If you have a custom bootstrap that bypasses both helpers
(for example, an admin schema graph rendered straight from
`inventory::iter::<ModelDescriptor>` without ever running
`project_from_inventory`), call the zero-arg
`validate_global_relation_accessor_registry` once during startup or in a
dedicated CI gate test:

Both functions return `RelationRegistryError`, which does not convert into
`DjogiError`; call them from a function whose error type accepts it, such as
`Result<(), Box<dyn std::error::Error>>`.

```rust
djogi::relation::registry::validate_global_relation_accessor_registry()?;
```

The lower-level
`djogi::relation::registry::validate_relation_accessor_collisions`
remains available for tooling that needs to feed in a synthetic marker
iterator (for example, a registry-merge tool concatenating two
inventories before deciding whether the result is collision-free):

```rust
use djogi::relation::registry::{
    validate_relation_accessor_collisions, ReverseRelationMarker,
};

validate_relation_accessor_collisions(
    inventory::iter::<ReverseRelationMarker>(),
)?;
```

Either entry point walks the link-time-collected inventory of reverse
/ M2M markers, groups them by `(source, accessor_name)`, and returns
`RelationRegistryError::AccessorCollisions(..)` with one
`RelationAccessorCollision` per offending pair. The diagnostic includes
the conflicting kinds, targets, and via columns so adopters can fix
each relation declaration instead of triaging from a downstream ambiguity
error.

The validator tolerates **identical duplicate markers** (same kind /
target / via) so registry-merge consumers don't false-positive
on a harmless overlap; only disagreements on `kind`, `target`, or
`via` are flagged.

---

## Descriptor Integration

The reverse and many-to-many macros record each relation in an internal
registry, with a kind of `FK`, `O2O` or `M2M`. `ModelDescriptor` has no
`relations` field.

---

## See Also

- [Models](./models.md) — model attributes, field attributes, descriptor basics
- [Queries](./queries.md) — `QuerySet`, filters, `FieldRef` accessors
- [Relations spec](../spec/relations.md) — design rationale, invariants, rejected alternatives
