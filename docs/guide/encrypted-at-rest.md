# Encrypted at Rest

> [Back to index](./index.md) · [Back to README](../../README.md)

Djogi has a built-in **encrypted-at-rest field codec** — `aes256_gcm_v1` —
that transparently encrypts a model's `String` field on write and decrypts it on
read. The ciphertext is stored in a Postgres `BYTEA` column; your application
code sees and sets the plaintext `String` as if the column were ordinary text.

The codec lives behind the `aes-codec` Cargo feature (off by default):

```toml
[dependencies]
djogi = { version = "0.1.0-alpha.27", features = ["aes-codec"] }
```

What it provides:

- **AEAD encryption** — AES-256-GCM gives confidentiality *and* integrity
  (tamper detection) in a single pass. Each value is bound to its column's
  storage identity — the owning model and the column — via AES-GCM
  additional-authenticated-data (AAD), so ciphertext moved to a different
  column or model fails authentication rather than decrypting with the wrong
  context. Values are not bound to their row; see the
  [threat model](#at-rest-threat-model).
- **A 32-entry key ring** read from `DJOGI_FIELD_CODEC_KEY_0` …
  `DJOGI_FIELD_CODEC_KEY_31`, with in-band key rotation.
- **Per-column subkeys** derived with HKDF-SHA256 from the same storage
  identity, so compromise of one column's derived key does not expose other
  columns under the same ring entry.
- **Startup validation** — if a model in your binary uses the codec but no valid
  key is configured, `DjogiPool` construction fails with a clear error naming the
  missing variable, before any query runs.

Explicitly **not** in scope (see [Non-goals](#non-goals)): searchable /
deterministic encryption, `Vec<u8>` → `Vec<u8>` encryption, and KMS integration.

## Declaring an encrypted field

Annotate any `String` (or `Option<String>`) field with
`#[field(protected(codec = "aes256_gcm_v1"))]`. Note that `codec` is always
declared inside the `protected(...)` list alongside other governance metadata
like `sensitivity` and `rationale` (see the
[Protected Fields Guide](./protected-fields.md)).

```rust
use djogi::prelude::*;

#[model(table = "accounts")]
#[derive(Clone)] // `#[model]` implements a redacting `Debug` — see below
pub struct Account {
    pub email: String,

    #[field(protected(
        sensitivity = "secret",
        rationale = "API token — encrypted at rest",
        codec = "aes256_gcm_v1"
    ))]
    pub api_token: String,

    #[field(protected(
        sensitivity = "secret",
        rationale = "recovery code — nullable, encrypted at rest",
        codec = "aes256_gcm_v1"
    ))]
    pub recovery_code: Option<String>,
}
```

The generated migration creates `api_token` and `recovery_code` as **`BYTEA`**
columns (not `VARCHAR`/`TEXT`) — the codec's stored shape is `Vec<u8>`, so the
column type override is automatic. CRUD then round-trips transparently:

```rust
let saved = Account::create(&mut ctx, Account {
    email: "user@example.test".into(),
    api_token: "tok_live_abc123".into(),
    recovery_code: Some("R-7788".into()),
    ..Default::default()
}).await?;

// Read back — the plaintext is decrypted for you.
let loaded = Account::get(&mut ctx, saved.id).await?;
assert_eq!(loaded.api_token, "tok_live_abc123");
```

A `None` value on a nullable encrypted field stores SQL `NULL` (encryption is
skipped) and decodes back to `None`.

### The model write paths encrypt

The codec runs wherever a model write binds the field's value:
`Model::create`, `create_with_id`, `create_or_find`, `save` (and
`update_returning_pair`), `bulk_create`, `bulk_upsert`, and their
`_insecurely` variants. The queryset helpers `get_or_create` and
`update_or_create` write through `create` / `save` and inherit it. Every
one binds the same identity — the storage owner's type name and the
column — that the read path supplies, so a value written by any of them
decrypts on read. `Tracked<String>`, `Option<Tracked<String>>` and
`Tracked<Option<String>>` fields encrypt the same way, and `save`
re-encrypts a dirty field under a fresh nonce.

These are the only paths that write an encrypted value. The other ways
of changing rows never carry one: queryset `update` setters on an
encrypted field are compile errors and any forged assignment is refused
(see [Querying an encrypted field](#querying-an-encrypted-field)), and
`INSERT ... SELECT`, `MERGE` and closure-table materialization refuse
encrypted columns (see
[SQL transfers](#sql-transfers-never-carry-an-encrypted-column)). Raw SQL
(`raw_execute` and the other escape hatches) never runs the codec: it
stores whatever bytes it writes as they are, so a plaintext value written
that way fails authentication on read.

### Querying an encrypted field

The stored value is randomized ciphertext, so a query cannot compare, order,
group, aggregate, copy, or assign it — the database never sees the plaintext.
Every generated handle for an encrypted field is restricted accordingly:

- `{Model}Fields` and `{Model}SqlFields` return
  [`EncryptedField`](https://docs.rs/djogi/latest/djogi/query/struct.EncryptedField.html),
  which offers only `is_null()` / `is_not_null()`, and only when the field is
  nullable. `eq`, `set`, `set_field`, `as_expr`, `asc`, aggregates, grouping
  and `DISTINCT ON` are compile errors.
- `{Model}OuterRef` returns `EncryptedOuterRef`, which has no operations: the
  column cannot be a correlated subquery operand.
- `{Model}Filter` has a setter taking `NullLookup`, and the generated
  `{field}_is_null()` / `{field}_is_not_null()` checks every nullable field
  gets, for a nullable encrypted field — all of them null tests — and no
  setter for a non-nullable one.

```rust
let with_token = Account::objects()
    .filter(|f| f.recovery_code().is_not_null())
    .fetch_all(&mut ctx)
    .await?;
let without = Account::objects()
    .filter_struct(AccountFilter::new().recovery_code(NullLookup::IsNull))
    .count(&mut ctx)
    .await?;
```

Read the value through a model read, and change it with `save` or the other
model write paths, which encrypt. Plain columns of the same model keep their
full query surface, including queryset `update`.

Query values built outside these handles are checked when the query runs: an
erased `FilterClause`, a condition or expression built from another model's
field with the same column name, a hidden handle constructor, or a column
named by string in a grouping set, join key, or `DISTINCT ON` list. Every query
terminal — including set operations and both sides of a lateral join —
validates its operation — filter, ordering, `DISTINCT ON` keys,
assignments, grouping, aggregates, windows, join keys, subqueries, and the
columns it copies, exports, or compares in a deduplicating set operation —
before it builds SQL, sets the tenant, or returns early for empty input or a
`none()` queryset. Every SQL builder runs the same operand check before it
renders the statement's operands, a subquery's predicate and projected column
included, whichever path reached it — a terminal, a statement that splices its
SQL in, or a SQL inspection helper of the `testing` feature — so none of them
gets SQL with an operand this check refuses. That covers operand validation
only: a terminal's structural and eligibility checks, such as refusing an
explicit ordering on a bulk update or delete, are separate and stay in the
terminal. A `qualify` condition whose alias names a column of the
rows it filters — compared as PostgreSQL reads both names, truncated to 63
bytes — is refused (`DjogiError::Validation`) by the terminal, before
any early return for an empty input, and again by the builder before it
renders any of the statement. A portable
filter — a cache boundary or a delta refresh — and a delta refresh's
watermark are classified the same way, and a recursive CTE's `CYCLE` clause
refuses an encrypted tracking column when it is attached. A refusal is
`DjogiError::ProtectedOperand`, which names the model, table, column and use,
never a value; nothing reaches the database.

A plain `distinct()` is the exception: it is not covered by operand
validation. `SELECT DISTINCT` compares every column the query projects,
encrypted ones included (`distinct().count()`, and an aggregate, a group, a
pair query, `in_bulk` or a subquery over a `distinct()` queryset, compare
every column of the table). Every compared row carries its model's primary key, so the comparison
never merges two rows.

Column references resolve the way PostgreSQL resolves the SQL they are
rendered into. Each query level — the statement's own, and one per subquery
— exposes the relations its `FROM` clause names, under the names it gives
them: an alias hides the table it aliases, so a table that happens to be
named like an alias the statement uses (`l`, `r`, `t`, `cte`,
`rel_<column>`) never stands in for it, and a CTE name shadows a table of the
same name in the subqueries it reaches. A qualified name resolves in the
nearest level that has a relation of that name; a bare name in the nearest
level where a relation exposes it, so a subquery's own columns shadow the
enclosing query's, and a bare outer reference, `OuterRef::as_expr()`, reaches
a column only another relation of the statement exposes — the outer relation
of a lateral join, the other side of a pair join, a child joined by
`select_related`, the region `group_by_region` joins, a CTE, a `VALUES` list
— and is refused only if that column is encrypted. A relation derived from a
query (a lateral join's outer relation, a CTE, a `MERGE` source) exposes only
the columns it projects. Unquoted names fold case, so `TOKEN` names `token`.
A bare name in a statement's own `ORDER BY` (or `DISTINCT ON`) reaches the
values its select list computes first, as in PostgreSQL — an annotation's
alias, a visage's derived projection, a grouped statement's `geohash` or
`rk0` key or aggregate slot — so it orders by that value even when an
encrypted input column has the same name; a qualified name, a filter,
`HAVING`, a grouping set and the ordering inside a window resolve among the
input columns only. A derived projection's SQL is your own, which this
validation does not read, as with raw SQL; the compile-time check on
[SQL written in attributes](#sql-written-in-attributes) covers its simplest
form.
A reference that cannot be classified is refused rather than trusted:

- a string that is not a column name as PostgreSQL reads one — an
  expression (`"lower(token)"`), a cast, a comment, a `U&"..."` name with a
  `UESCAPE` clause or an escape PostgreSQL refuses, a zero byte in any part,
  a name longer than PostgreSQL keeps — is SQL text PostgreSQL could still
  resolve to `token`,
  so it fails with `ProtectedOperandError::InvalidReference`, which does not
  repeat the text. A column name may be double-quoted, Unicode-escaped and
  qualified by its relation, schema and catalog, as in SQL
  (`"\"api_token\""`, `"U&\"api_t\\006Fken\""`, `"accounts.api_token"`,
  `" accounts . api_token "` and `"public.accounts.api_token"` all name
  `api_token`; whitespace may surround the name and each dot): an unquoted
  part may hold any character PostgreSQL allows unquoted — non-ASCII
  letters and dollar signs included — and folds its ASCII letters to
  lowercase; a quoted part compares exactly, a `U&` part
  once its `\XXXX`, `\+XXXXXX` and `\\` escapes are decoded as PostgreSQL
  decodes them with its default escape character, surrogate pairs
  included. A schema-qualified
  relation must be a table the statement reads under its own name — never an
  alias, even one that spells the table's name, and never a CTE — or the
  qualifier is unresolved. The schema and
  catalog parts themselves are verified by PostgreSQL, not here: the builder
  does not know which schema or database a table is in, so
  `"missing_schema.accounts.email"` is classified as the plain `email` and
  PostgreSQL then refuses the statement.
  The hidden ordering constructor accepts only an unquoted identifier, and
  refuses any other text when it is built, as the hidden field-handle
  constructors do;
- a name no relation in scope exposes, bare or qualified, fails with
  `ProtectedOperandError::UnknownColumn` (the tsvector column
  `#[model(fts = ...)]` generates counts as one of the table's columns);
- a qualifier naming no relation visible there — or, schema-qualified, no
  table the statement reads under its own name — fails with
  `ProtectedOperandError::UnresolvedColumn`;
- a bare name two relations of the same query level expose — which
  PostgreSQL rejects as ambiguous, whatever an outer level declares — fails
  with `ProtectedOperandError::AmbiguousColumn`.

A name that holds a dollar sign and digits, such as the schema in
`tenant$1.accounts.email`, stays as written when its statement is combined
into a larger one: Djogi renumbers only the placeholders of the values it
binds.

The last three refusals keep an encrypted column out of an operation, and
a name reaches a column only through a relation the statement makes visible
where it renders. So they apply only to a statement that can see an
encrypted column: when no relation at any query level — a table under any
alias, a joined child, a derived relation, a CTE declaration, a `VALUES`
list, a lateral join's outer relation, the queried model's own table — is
drawn from a table that holds one (a proxy's table counts with its storage
owner's columns), and none is a relation whose columns cannot be classified,
the name renders unchanged and PostgreSQL resolves or refuses it. A query on
plain models can therefore order by an output column's alias, or misspell a
column and get PostgreSQL's own error (`42703`). The system columns
PostgreSQL gives every physical table — `tableoid`, `ctid`, `xmin`, `xmax`,
`cmin`, `cmax` — are plain columns of it on every statement, so even a table
holding an encrypted column groups by `tableoid`; a derived relation such as
a CTE exposes none of them. `InvalidReference` is the exception that applies to
every statement: text that is not a column name can hold a subquery or a
function call that reads a table the statement never names.

These checks run before any early return too, so a `none()` queryset is
refused the same way.

### SQL transfers never carry an encrypted column

Statements that move values inside the database run no field codec, so an
encrypted column cannot take part in them:

- **`INSERT ... SELECT`** (`QuerySet::insert_into`) refuses an encrypted
  column as an insert target (plain values and literals would bypass the
  codec), inside a copied source projection (the copy would expose
  ciphertext as ordinary bytes, or carry it to a column that authenticates
  under another identity — even the same column of the same model is
  refused), in the source filter or ordering, as an `ON CONFLICT` arbiter
  column, in a conflict predicate, as a `DO UPDATE SET` target or value, and
  through `EXCLUDED`. A null test on a nullable encrypted column remains
  allowed. A named arbiter (`ConflictTarget::constraint`) on a table with
  encrypted columns must be a unique or exclusion constraint the model
  declares; name the primary key or a field-level `unique` arbiter through
  `ConflictTarget::columns` instead.
- **`MERGE`** (`QuerySet::merge_into`) refuses an encrypted column as an
  `ON` key, in any branch condition (null tests excepted), as an update or
  insert target, as a value copied from the source, and inside an action
  expression. Every branch is checked, including one no source row would
  reach.
- **Closure tables** (`Model::materialize_closure`, and closure-pair joins)
  write and join on the closure model's four key columns in SQL; a key
  column that is encrypted — on the closure model, or on a registered model
  of the table an overridden `ClosureModel::table` names — is refused.

- **Set operations** (`QuerySet::union`, `intersect`, `except`) compare whole
  rows to deduplicate them, so they are refused for a model that projects an
  encrypted column. `union_all` compares nothing and decodes every row under
  the model's own identity; use it, and deduplicate on a plain key if
  needed.
- **Cross-model set operations** (`union_as`, `union_all_as`,
  `intersect_as`, `except_as`) decode every arm's rows as the target row
  type, so an arm — a model queryset or a visage queryset — that projects an
  encrypted column is refused: its ciphertext would reach another type's
  decoder.
- **Whole-row exports** (`as_mvt`, `as_geobuf`) encode every projected
  column into the payload, so they are refused for a model that projects an
  encrypted column. Export a proxy that maps only the plain columns.

The terminals refuse before any SQL, tenant statement or `none()`
short-circuit. To copy rows of an encrypted model, read them and write them
through the model (`create` / `bulk_create`), which encrypts each value under
its target's identity.

### Visages present encrypted fields explicitly

A visage that exposes an encrypted field must name a presentation codec for
every scope it exposes the field in — a masking codec such as `MaskString`,
or `Identity` to reveal the plaintext deliberately. Exposing it without one
is a compile error, because the visage would otherwise copy the decrypted
value into a public, serializable field.

```rust
#[field(
    expose(public, admin),
    protected(
        sensitivity = "secret",
        rationale = "API token",
        codec = "aes256_gcm_v1",
        per_scope = {
            public = { presentation_codec = djogi::presentation::builtins::MaskString };
            admin = { presentation_codec = djogi::presentation::builtins::Identity }
        }
    )
)]
pub api_token: String,
```

A visage queryset (`AccountAdmin::filter(...)`) reads the stored ciphertext,
decodes it under the model's storage identity and presents it once, so the
result equals the in-memory `AccountAdmin::from(&account)`. The visage's
`{Visage}Fields` accessor for the field returns the restricted
`EncryptedField` handle whatever the codec — even a queryable one such as
`Identity` — and visage terminals refuse forged value operands like any
other query. The visage's `Debug` output prints the field as `<redacted>`;
serialization emits the presented value.

A visage cannot embed a full model that stores an encrypted column
(`expose(scope -> Account)`): the embed would clone the decrypted model into
the visage. Embed one of its visages (`expose(scope -> AccountPublic)`), which
presents each encrypted field explicitly; the full embed is a compile error
on the relation field.

### Formatting and serialization redact encrypted fields

A model value holds every encrypted field decrypted, so the automatic derives
would copy the plaintext into log lines, panic messages and JSON. For a model
with an encrypted field, `#[model]` therefore:

- **implements `Debug` itself**, printing each encrypted field as `<redacted>`
  and every other field through its own `Debug`. Remove `Debug` from the
  model's `#[derive(...)]` — deriving it is a compile error, in any spelling
  and also behind `cfg_attr`. Framework containers that format a model
  (`ReturningPair`, `JoinedRow`, `PrefetchedRow`, resolved relation wrappers)
  delegate to this impl, so `{:?}` / `{:#?}` of a returning pair or a
  `delete_returning` snapshot redacts too.
- **owns its serialization.** Declare `#[model(serialize)]` and `#[model]`
  derives serde's `Serialize` for the model itself — through Djogi's own
  serde path — with `#[serde(skip_serializing)]` on every encrypted field,
  so the derived impl, and any value that serializes the model nested inside
  it, never carries the plaintext. Serde container attributes such as
  `rename_all`, skips on ordinary fields, and a `Deserialize` derive keep
  working; a container `into`, `remote` or `crate` attribute is a compile
  error next to the flag, since it would bypass or redirect the skips.
- **refuses every other `Serialize` impl.** Without `serialize`, the model
  may not implement `Serialize` at all: a constant evaluated at compile time
  fails the build when it does, however the impl arose — `#[derive(Serialize)]`
  in any spelling, a derive renamed by an import, a derive placed before
  `#[model]`, or a hand-written impl. A macro cannot tell which derive a
  path names, so the check reads the type's impls rather than the derive
  list (a visible `Serialize` derive is also rejected directly, with a
  pointer to the flag). With `serialize`, any other impl conflicts with the
  derived one.

```rust
#[model(table = "accounts", serialize)]
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub email: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "API token — encrypted at rest",
        codec = "aes256_gcm_v1"
    ))]
    pub api_token: String, // never serialized
}
```

A hand-written `Serialize` impl that you vouch for — one that writes only
plain fields, say — needs `#[model(serialize_insecurely)]`, which lifts the
exclusion and checks nothing; the suffix keeps every such model searchable.
It is a compile error on a model without encrypted fields, and together with
`serialize`. To hand the plaintext to a client deliberately, serialize an
explicit DTO or a visage whose presentation codec reveals it (`Identity`).

### Djogi does not cache models with encrypted fields

A cached row is a decoded model, so it would hold the plaintext of every
encrypted field — and a Sassi `Punnu` can write its entries to an L2 backend,
export them and restore them. Djogi therefore does not register or cache a
generated model that maps an encrypted column:

- `#[model]` classifies its storage as ineligible for the cache and emits no
  `Cacheable` or `DeltaSyncCacheable` impl for it, so it does not implement
  [`CacheEligible`](https://docs.rs/djogi/latest/djogi/cache/trait.CacheEligible.html),
  and no `Punnu` is registered for it when a context is built.
- Every cache entry point requires `CacheEligible`, so `ctx.punnu::<Account>()`,
  `ctx.use_punnu(...)`, `Account::objects().cache(&punnu)` and
  `refresh_into(...)` are compile errors for it. An independent `Cacheable`
  impl on the same generated type does not change that classification:
  Djogi supplies `CacheEligible` itself, through a blanket impl over the
  classification `#[model]` generates, and the marker's supertrait cannot
  be named outside Djogi, so `impl CacheEligible for Account {}` does not
  compile.
  The classification is macro support; hand-implementing Djogi's
  macro-support traits for a type `#[model]` did not generate is outside the
  supported surface.
- `save` and `delete` enqueue no cache invalidation for it.
- `#[model(watermark_field = "...")]`, which only configures cache refresh,
  is a compile error on it.

Such a model's queries, CRUD and field handles are unchanged. Because it
does not implement `Cacheable`, `Account::fields()` is an inherent constructor
returning the same `AccountFields` handles. A proxy that maps only plain
columns of the table decodes no encrypted value and stays cacheable; a
proxy that maps an encrypted column is excluded like its parent.

The cache gate covers the caches Djogi manages. It does not govern caches
application code manages itself — a `Punnu` you build and fill directly,
say — so keep decoded rows of such a model out of those too.

### Proxies share their parent's storage identity

A proxy (`#[model(proxy_for = Parent)]`) reads and writes its parent's table,
so it encodes and decodes an encrypted column under its parent's identity —
for a chain of proxies, the root parent's. A row written through the proxy
reads back through the parent and vice versa.

A proxy must declare each column it maps exactly as its parent stores it. The
proxy fails to compile when it:

- maps an encrypted column without the same `codec` (for example as plain
  `Vec<u8>`, which could read the ciphertext and write arbitrary bytes), or
  adds a codec to a column the parent stores in plaintext;
- declares an encrypted column with different nullability;
- declares a column its parent does not have, or a different `table`.

To inspect stored ciphertext in tests, use the read-only
`djogi::testing::stored_ciphertext_for_test::<Model>(ctx, &id, "column")`
(available with the `testing` feature) rather than a second model.

When the pool is built and when migrations project the registered models,
Djogi also rejects two distinct models that register the same Rust type name
(the type name is the owner half of the identity), and two models that both
map one table without one being a proxy of the other: a table has exactly
one storage owner, so a second, independent model over an encrypted table
could otherwise read and write the ciphertext as plain bytes. Apps do not
change this. Generated SQL names tables unqualified, an app owns a migration
directory rather than a schema, and nothing routes a model's queries to its
app's database target — a context reaches every model's table on the
database its pool connects to — so two models in different apps, or in apps
with different database targets, still address one table. A model that maps
an events model's `<table>_outbox` table is rejected the same way.

### Roles an encrypted column cannot play

Each encryption draws a fresh nonce, so two writes of the same plaintext never
store equal bytes, and Postgres only ever sees ciphertext. Anything that needs
the database to compare, order, search, constrain, or compute the stored value
cannot work on an encrypted column, so Djogi rejects it at compile time with an
error on the offending attribute:

- **Field attributes:** `unique`, `index` (any method), `check`, `domain`,
  `max_length`, `default`, `generated`, `version`, and `sequence_within`.
  `domain` and `max_length` would otherwise be silently ignored, because the
  codec fixes the column type to `BYTEA`; `default` and `generated` values
  would be written by Postgres without the codec. The one accepted default is
  `default = "NULL"` on a nullable field — SQL `NULL` is how the codec stores
  `None`.
- **Relation fields:** a `ForeignKey<T>` / `OneToOneField<T>` cannot be
  encrypted — the foreign-key constraint and every join compare the stored key.
- **Other attributes naming the field:** another field's `sequence_within`
  parent, `idempotency_key` (`create_or_find`'s `ON CONFLICT` and key lookup
  would never match, so every call would insert a new row), `tenant_key` (the
  row-level security policy would match no row), `watermark_field`, an
  `fts(source = ...)` column, a key column of `indexes(...)`, an
  `exclusion(...)` element whose operand is the column, a proxy
  `default_order` key, and a value comparison in a proxy `default_filter`.
  `is_null` / `is_not_null` stay allowed in `default_filter`: a `None` value
  is stored as SQL `NULL`. A covering `include` column of an index is also
  allowed: it is stored in the index but never compared.

Names resolve the way Postgres resolves the SQL they are emitted into: an
unquoted reference matches case-insensitively (`TOKEN` names the column
`token`), and a double-quoted exclusion operand (`"token"`) matches its exact
spelling.

At runtime, an encrypted column in the `conflict_cols` of `bulk_upsert` /
`bulk_upsert_insecurely` (or `bulk_upsert_by_descriptor`) returns
`DjogiError::ProtectedOperand` before any SQL runs — even for an empty `rows`
input — and the
outbox payload `#[model(events)]` generates never includes encrypted
fields; see the
[outbox guide](./outbox.md#the-generated-payload-omits-encrypted-at-rest-fields).

#### SQL written in attributes

No codec runs on what the SQL in an attribute reads. An expression that only
names an encrypted column would therefore return its ciphertext — in a visage's
`#[derived]` entry, in a public, serializable type — so it is a compile error in
each attribute that takes an SQL expression: `#[derived(sql = ...)]`,
`#[computed(sql = ...)]`, `#[field(generated = ...)]`,
`#[field(type_change_using = ...)]`, an index `expr`, and an `exclusion`
element. The check reads the columns of the table's storage owner, so a proxy
cannot name a column it does not declare either.

"Only names" covers these forms: `token` in any case, `"token"` exactly, a
table, schema or catalog qualifier, comments, parentheses, casts
(`token::text`, `CAST(token AS text)`, `token::text[]`), a built-in type name
written as a function or a member (`text(token)`, `(token).text`), `COLLATE`, a
`COALESCE`, `GREATEST` or `LEAST` of that one argument, a `SELECT` without a
`FROM` (`(SELECT token)`, `(SELECT ALL token AS t)`), and the row that holds
the column (`(vaults).token`, `token(vaults)`, or `vaults` as a whole). An
identifier with Unicode escapes (`U&"..."`) is not decoded; on a table that
stores an encrypted column it is refused anywhere in such an expression. The
check catches direct reads and is not a security boundary.

Everything beyond that is **not checked**, and keeping the stored value out of
it is your responsibility, as with any raw SQL:

- an expression that computes something: `octet_length(token)` and
  `token IS NOT NULL` compile, as they should, but so do `encode(token, 'hex')`,
  `token || ''`, `to_json(vaults)`, `coalesce(token, <fallback>)` and
  `(SELECT token FROM vaults LIMIT 1)`, which return the ciphertext;
- the `rust` expression of a `#[derived]` entry, which sees the decrypted
  model: `model.token.clone()` puts the plaintext into the visage without a
  presentation codec, whatever the `sql` beside it says;
- `where` predicates of indexes and exclusion constraints, and `check`
  expressions of other fields.

To show an encrypted field in a visage, expose the field itself with a
presentation codec for the scope (see
[Visages present encrypted fields explicitly](#visages-present-encrypted-fields-explicitly)).

A proxy's `default_filter` is SQL text too, lowered when the proxy expands and
not read by operand validation: it names only the proxy's own columns,
checked at expansion, but where a CTE takes the name of the proxy's table,
those names resolve to the CTE's columns (#599).
Queryset filters cannot compare an encrypted column with a plaintext value
either (see [Querying an encrypted field](#querying-an-encrypted-field) and
[Non-goals](#non-goals)).

## Upgrading from an earlier release

Releases that predate the protections described above could copy an
encrypted field's decrypted value out of the database: into outbox
payloads (a model's payload was its serialized row), into a Sassi cache
and whatever that cache wrote to an L2 backend or export (encrypted models
were cacheable), and into logs through the derived `Debug` of a model, a
query value or a driver parameter. The protections stop new copies, but
cannot reach copies already made:

- **Outbox rows.** Rows such a release wrote (`payload_version` `0`) are
  quarantined, never published, until you remediate them — follow the
  outbox guide's
  [upgrade procedure](./outbox.md#upgrading-an-existing-outbox), which
  also covers `failed_reason`, backups and downstream subscribers.
- **Caches.** Clear every L2 backend, export and restore file that may hold
  rows of a model with an encrypted field; Djogi no longer caches such
  models, so nothing it manages refills them.
- **Logs and error reports** recorded with the earlier release may contain
  decrypted values; treat them as you would the database.
- **Migration snapshots** written before encrypted-column identities were
  recorded need a one-time adoption step; see
  [Renaming a model or an encrypted column](#renaming-a-model-or-an-encrypted-column).

Rotate any credential an exposed copy could have carried.

## Key management

### Environment variables (the key ring)

Keys are supplied as environment variables, never in `Djogi.toml`:

```
DJOGI_FIELD_CODEC_KEY_0  = "<64 lowercase hex characters>"   # required (base key)
DJOGI_FIELD_CODEC_KEY_1  = "<64 lowercase hex characters>"   # optional (index 1)
...
DJOGI_FIELD_CODEC_KEY_31 = "<64 lowercase hex characters>"   # optional (max ring size)
```

Ring rules:

- **`DJOGI_FIELD_CODEC_KEY_0` is always required.**
- **No gaps.** If the highest index present is `N`, every index `0..=N` must be
  set. This guarantees every ciphertext in the database can be decrypted — no
  blob can reference a ring slot that is missing.
- **The active index is the highest index present.** New encryptions use the
  active key; decryption uses whatever index each ciphertext recorded in its
  `key_index` byte.

Each entry is exactly **64 lowercase hexadecimal characters** (32 bytes /
256 bits) — the same format as `DJOGI_PRESENTATION_HMAC_KEY`. Uppercase `A`–`F`
is rejected at startup, so the accepted format is unambiguous. The
`DJOGI_FIELD_CODEC_KEY_*` family is independent of `DJOGI_PRESENTATION_HMAC_KEY`
(different keys, different purposes — field encryption vs. presentation-codec
signing).

### Generating a key

```bash
openssl rand -hex 32
```

`openssl rand -hex` emits lowercase, so this is transparent to the lowercase-only
validation.

### Startup validation

When `aes-codec` is enabled and any model in the binary references the codec,
`DjogiPool` construction validates the ring before opening connections. On
failure it returns `DjogiError::FieldCodecStartup`, aggregating every codec key
problem so you can fix them all at once. Each error names the exact variable —
for example a gap at index 1 names `DJOGI_FIELD_CODEC_KEY_1`, and a malformed
entry names the specific index. A variable that is set to a value that is not
valid Unicode counts as malformed, never as absent. A binary with no encrypted fields starts without
any key, because validation is driven by which models are actually linked in.

After a successful startup the validated ring is cached for the process lifetime
and is immutable — later changes to the environment variables are ignored. This
is deliberate: it closes a side channel (a caller cannot tell "key absent" from
"decryption failed" at query time) and avoids races during a rolling deploy.

The same validation applies to test pools. A test binary that links a model
using the codec needs `DJOGI_FIELD_CODEC_KEY_0` in its environment before it
starts: the `#[djogi::djogi_test]` harness builds its pool before the test body
runs, so a test cannot install the key itself.

## Key rotation

Rotation is **in-band, append-only**:

1. Add a new key at the next free index (`DJOGI_FIELD_CODEC_KEY_{N+1}`). It
   becomes the active key.
2. New writes encrypt under index `N+1`. Existing rows remain decryptable under
   whichever index their `key_index` byte recorded.
3. Optionally re-encrypt old rows forward to the active index.

**Superseded entries must stay in place** until every row that referenced them
has been re-encrypted — the no-gap rule means you cannot simply delete the low
indices and keep a high one. Shrinking the ring is a manual, carefully-sequenced
renumbering step; the framework does not require it (a held-but-unused key costs
nothing).

### Rolling-deploy ordering

The active index is computed per process from the ring present at startup, and
that snapshot is immutable for the process. So during a fleet rollout:

- **Deploy the new key to every process and restart all of them *before* any
  new-key write is committed.** An instance still running the shorter ring
  rejects a blob whose `key_index` is the newer active index with
  `UnknownKeyIndex` — it physically cannot decrypt rows written under a key it
  has never seen.
- Treat the window between "first instance restarted with the new key" and "last
  instance restarted" as unsafe for any new-key write. Old rows stay readable
  throughout under their recorded index; re-encrypting them forward can proceed
  after the whole fleet is uniform.

### Migrating an existing plaintext column to encrypted

Adding a codec to a column that already holds plaintext is an **offline**
operation. The differ classifies a plaintext→encrypted transition as
`OfflineOnly` and refuses to auto-generate an online migration — a naive
in-place `::BYTEA` cast would write the raw UTF-8 bytes into the column
unencrypted. Re-encode every row out of band (read, encrypt under the active
key, write back) during a maintenance window, or stage the change with a parallel
encrypted column. **Online codec rotation (an automatic in-place re-encode
backfill) is not yet implemented (issue #371).**

### Renaming a model or an encrypted column

Stored values are authenticated under the owning model's Rust type name and
the column name, and the migration snapshot records that pair for every
encrypted column. `djogi migrations compose` therefore refuses — before
writing any migration — to:

- rename an encrypted column (`#[field(renamed_from = "...")]`), or
- rename the struct that owns a table with encrypted columns (the table name
  is not part of the identity, so `#[model(renamed_from = "...")]` on its own
  is allowed).

Either change leaves every existing value undecryptable unless each one is
decrypted under the old identity and re-encrypted under the new one, which
needs a hand-written migration run during a maintenance window.

A snapshot written by an earlier release records the codec of an encrypted
column but not its identity, so it cannot show whether the owning model was
renamed since — and a rename made before the next compose would otherwise
go unnoticed, leaving every stored value undecryptable. Compose therefore
refuses such a column until its identity is established explicitly:

1. Confirm the identity the refusal names: with the build you are about to
   compose from, read an existing row of each listed model (`Model::get`);
   a row that decodes proves its values were written under that model's
   name. A `FieldCodecDecode` error means the model was renamed since —
   restore its old name first.
2. Run `djogi migrations compose --adopt-codec-identities`. It prints every
   identity it adopts and writes it into the bucket's `schema_snapshot.json`
   (review the diff), then composes as usual; later composes check
   renames against the recorded identity.

Adopt before you move. Adoption matches each snapshot column to the
current model within the same app bucket, so a model moved to another app
in the same change leaves its old columns unadopted, and compose keeps
refusing the move. Adopt and apply while the model is still in its app,
then make the move in a later compose; the moved table is then checked
against the recorded identities like any other.

## Ciphertext layout

Each stored value is:

```
+---------+-----------+--------+------------------+
| version | key_index | nonce  | ciphertext + tag |
| 1 B     | 1 B       | 12 B   | variable length  |
+---------+-----------+--------+------------------+
```

- **version** (`0x01` for `aes256_gcm_v1`): future layouts increment this byte;
  an unrecognized value is rejected.
- **key_index** (`0`–`31`): the ring slot this value was encrypted under.
- **nonce** (96 bits): drawn fresh from the OS CSPRNG for every encryption,
  stored in-band so decode needs no separate column.
- **ciphertext + tag**: AES-GCM output (the 128-bit authentication tag is
  appended).

**Storage overhead is `plaintext.len() + 30` bytes** (1 + 1 + 12 + 16). The
minimum valid ciphertext is 30 bytes (empty plaintext).

## Nonce security

Each `encode` draws a fresh 12-byte nonce directly from the OS CSPRNG via
`getrandom`. **Nonce reuse under GCM is catastrophic** — it can leak the
authentication key, not merely the plaintext — so the codec generates a new nonce
per encryption and does **not** offer a deterministic mode. If you need
deterministic encryption for indexed equality lookups, that is a different codec
design with its own trade-offs and is tracked separately, not part of this codec.

### Write-volume rotation bound

Per NIST SP 800-38D §8.3, the number of random-nonce encryptions under a single
key should stay below roughly 2³² (~4.3 billion) to keep the probability of a
nonce collision negligible. The count grows with **writes**, not rows — every
`save()` re-encrypts with a fresh nonce. For high-write workloads, rotate the key
(append a new ring entry) before approaching that bound; a conservative policy
rotates at ~10% of it. The codec does not enforce a hard counter — treat this as
an operational constraint to monitor.

## At-rest threat model

The codec provides confidentiality at rest: ciphertext in `BYTEA` columns cannot
be read without the key ring. Two properties define the boundary:

1. **AAD binding.** Each value's AAD is `owner\x00column`, where `owner` is
   the Rust type name of the model that owns the table's storage (the model
   itself, or a proxy's root parent). Ciphertext relocated to a different
   column or to another model's column fails authentication rather than
   silently decrypting with the wrong context. The AAD does not include the
   row: a value copied from one row to another row of the same column
   authenticates, so anyone able to write the column's raw bytes can swap
   values between rows.
2. **HKDF-derived column keys.** Every `(owner, column)` pair gets a distinct
   subkey derived from the active ring entry, so compromise of one column's
   derived key does not expose other columns. Compromise of a *ring entry* exposes
   all subkeys derived from it; rotate by appending a new ring entry. Per-tenant
   key scoping (a separate ring entry per tenant) is out of scope.

Error messages from the codec carry only structural information (lengths, ring
indices, the codec ID) — never plaintext, key material, nonce, or ciphertext
bytes.

## Errors

Codec failures surface through `DjogiError`:

- `FieldCodecStartup` — startup validation failed (missing / malformed key).
  Terminal; the operator must fix the environment variable.
- `FieldCodecEncode` — encryption failed on a write. Terminal; values are
  encoded while the write's statement is built, so that statement is never
  sent (an events model's write scope rolls back with it).
- `FieldCodecDecode` — decryption failed on a read (wrong key, tampered data,
  schema drift). Terminal.

All three are terminal (not retryable) — none resolves on a retry. The
underlying `CodecError` (carried as a rendered string) distinguishes the specific
cause: `RingEmpty`, `MissingKey` (gap / malformed), `UnknownVersion`,
`UnknownKeyIndex`, `CiphertextTooShort`, an AEAD authentication failure, an RNG
failure, or a UTF-8 decode failure.

Two more variants refuse an operation before it reaches the database:

- `ProtectedOperand` — a query or statement used an encrypted column as a
  value operand, a transfer source or target, a set-operation or export
  column, or named an arbiter or column whose classification cannot be
  established. It names the model, table, column (or constraint) and use,
  never a value. Fix the query; nothing was sent.
- `StorageIdentity` — the registered models disagree about who owns a
  table's storage (a duplicate type name, two independent models over one
  table — in any apps — a model mapping an events model's `<table>_outbox`
  table, or a proxy that does not match its owner). Raised when a pool is
  built and when migrations project the registry.

## Non-goals

- **Searchable / deterministic encryption** — nonce-based GCM is non-deterministic
  by design; a blind-index / deterministic variant is a separate codec.
- **`Vec<u8>` → `Vec<u8>` encryption** — v1 targets `String` fields (PII,
  credentials, tokens). A byte-to-byte variant can be added later if requested.
- **KMS integration, passphrase derivation, hardware security modules** — keys
  are raw material the operator supplies; key-governance integrations are an
  application-layer concern.
