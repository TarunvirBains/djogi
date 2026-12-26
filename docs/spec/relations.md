> [Back to README](../../README.md) | [All Specs](./index.md)

## 8. Relations

### 8.1 ForeignKey
```rust
#[model(table = "vehicles")]
pub struct Vehicle {
    pub make: String,
    #[field(on_delete = "cascade")]
    pub owner_id: ForeignKey<Owner>,
    pub fuel_type_id: ForeignKey<FuelType>,   // defaults to RESTRICT
}
```
Eager loading — explicit, no lazy loading:
```rust
// Single fetch — one query, explicit
let owner = car.owner_id.fetch(&mut ctx).await?;

// Prefetch on QuerySet — one IN (...) query per relation, not N+1
let cars = Vehicle::objects()
    .prefetch(VehicleRelated::owner())
    .prefetch(VehicleRelated::fuel_type())
    .fetch_all_prefetched(&mut ctx).await?;

let owner = cars[0].get(VehicleRelated::owner());   // Option<&Owner>, no query
```
No lazy loading. No surprise queries. The developer always knows when the DB is hit.

Transport nesting: when a relation is surfaced through an [audience visage](./visages.md), it must point to a named visage of the related model (e.g. `#[field(expose(public = "UserSummary"))]` on `owner_id`), not at the raw persistence struct. Visage nesting and relation prefetch are independent — prefetch decides when the relation is loaded; the visage decides what shape it takes at a transport boundary. A visage that nests a related visage converts from the fetched row that carries the relation (`PrefetchedRow` or `JoinedRow`).

Foreign-key boundary:

- `ForeignKey<T>` is only valid when both models belong to the same database target
- cross-database foreign keys are explicitly rejected
- if two models live in different database targets, store the referenced ID as a scalar field and handle consistency in application logic

Djogi does not pretend to provide database-enforced referential integrity across separate databases. See [Apps & Database Domains](./apps-and-database-domains.md).

### 8.2 Many-to-Many — Explicit Through Models

Implicit M2M fields are not provided. All M2M relationships require an explicit through model — this avoids the forced migration that implicit M2M fields eventually require when you need to store data on the relationship.
```rust
#[model(table = "people")]
pub struct Person {
    pub name: String,
}

#[model(table = "groups")]
pub struct Group {
    pub name: String,
}

#[model(table = "person_groups", through, no_default)]
pub struct PersonGroup {
    pub person_id: ForeignKey<Person>,
    pub group_id: ForeignKey<Group>,
    pub joined_at: DateTime,
    pub role: String,
}
```
Declaring the relationship — both directions are explicit:
```rust
djogi::many_to_many!(
    Person, Group,
    through = PersonGroup,
    this_fk = person_id,
    that_fk = group_id,
    relation = "groups"    // generates person.groups()
);

djogi::many_to_many!(
    Group, Person,
    through = PersonGroup,
    this_fk = group_id,
    that_fk = person_id,
    relation = "members"   // generates group.members()
);
```
Explicit naming via `relation` is intentional — auto-pluralization is error-prone and the developer's domain language is more expressive (`members` vs `persons`).
Each invocation emits the named accessor and an `impl ManyToMany` with
`add_related` and `remove_related`:
```rust
let groups = person.groups(&mut ctx).await?;
person.add_related(&mut ctx, &group, membership).await?;   // membership: PersonGroup
person.remove_related(&mut ctx, &group).await?;

let members = group.members(&mut ctx).await?;

// Through model is a full Model — directly queryable
let admins = PersonGroup::objects()
    .filter(|f| f.role().eq("admin".to_string()))
    .fetch_all(&mut ctx).await?;
```

---
