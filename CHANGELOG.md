# Changelog

All notable changes to Djogi are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0-alpha.27] - 2026-12-26

### Fixed

- **`migrations apply` stops when it cannot read the ledger.** It took every
  failed read for a database without a ledger, went on, and could stop later with a
  misleading refusal and exit code `2`. It now reports the failed read and exits
  with code `1`; only a missing ledger table counts as a new database.
- **`migrations status` and `migrations rollback` work on a database to which no
  migration was applied.** They failed with exit code `1`. `status` prints
  `No migrations recorded.` and `rollback` has nothing to roll back; both exit
  with `0`.
  ([#719](https://github.com/TarunvirBains/djogi/issues/719))
- **`attune --squash` refuses a range that contains a primary key change.**
  The squashed migration kept only a comment in place of the change, so a
  database built from it silently kept the old key. The refusal comes before
  anything is written, also without `--apply`; squash from a later version.
  A squash without `--apply` now also refuses a `--from` version that is
  missing or exists in more than one app, as it does with `--apply`.
  A range with a `.plan.json` that cannot be read is refused as well.
  `AttuneRefusal` has two new variants, `SquashPrimaryKeyChange` and
  `SquashUnreadableReplayPlan`, which an exhaustive `match` on the enum has to
  handle.
  ([#657](https://github.com/TarunvirBains/djogi/issues/657))
- The CLI install instructions now name a version with `--version`. Without it,
  Cargo finds no version to install while only prereleases are published.

## [0.1.0-alpha.26] - 2026-12-26

### Upgrading from 0.1.0-alpha.25 or earlier

**Alpha.25 and every earlier release did not compile with sassi 0.1.0-beta.7** when
a model was stored in a cache backend or a snapshot: "the trait bound
`...: sassi::wire::WireForm` is not satisfied". sassi 0.1.0-beta.7 has been yanked,
so a new build of one of them no longer takes it. A `Cargo.lock` that already has
beta.7 keeps it. Update Djogi, or go back to beta.6 in this order:

```bash
cargo update -p sassi --precise 0.1.0-beta.6
cargo update -p sassi-macros --precise 0.1.0-beta.6
cargo update -p sassi-codegen --precise 0.1.0-beta.6
```

If you use `sassi-cache-redis`, run the command for it first.

Alpha.25 and every earlier release also accept sassi 0.1.0-beta.8, with the same
error and the same remedy. From this version on, Djogi requires one exact version of
sassi.

### Fixed

- A model that leaves out empty fields with `skip_serializing_if` no longer comes
  back from a cache backend or snapshot with other values (#696).
- Models with `Decimal`, `Range` and `Interval` columns can be read from a cache
  backend, and so can models with `Jsonb` and `serde_json::Value` columns that
  carry `#[field(cache_json)]` (#697).

### Changed

- **Breaking: `Model::materialize_closure` stops at soft-deleted rows and at
  rows outside a proxy's `default_filter`**, as tree queries do. Such a row is
  neither a source nor an ancestor, and nothing reached only through it is
  written, so the closure table and the sums read from it change. Call
  `materialize_closure` on `objects_including_deleted()` to include
  soft-deleted rows. Rows written by earlier versions are not removed: clear the
  closure table and materialize it again (#706).
- **Breaking: a `#[derived]` entry whose `sql` only names a column with a
  redaction policy no longer compiles** (`E_DJG_VDF_018`, as for encrypted
  columns). Expose the field with a presentation codec instead. The check covers
  direct reads of the column, casts included (`::text[]`, `date(born_on)`,
  `(ssn).int8`, `(SELECT ALL email AS e)`), for encrypted columns as well. It is
  not a security boundary: an expression built from the column, such as
  `upper(email)`, still compiles and can return the value (#707).
- **Breaking:** a model does not compile with a cache backend or snapshot while a
  `Jsonb`, `serde_json::Value` or application-defined column lacks
  `#[field(cache_json)]`, or a column with `serde(skip)`, `skip_serializing`,
  `serialize_with` or a redaction policy lacks `#[field(cache_hidden)]`. Its `Serialize` impl must be
  derived. The in-process cache is unaffected.
- **Breaking:** cached rows carry a fingerprint of the model's table and columns,
  the tables its foreign keys point to and its `cache_json` documents. Rows an
  earlier version left in a backend, file or snapshot are rejected, never
  misread. Clear the backend or change the namespace if you use
  `BackendFailureMode::Error`.

### Removed

- **Breaking: `ForeignKey::resolved`, `OneToOneField::resolved`,
  `ForeignKeyResolved` and `OneToOneFieldResolved` are removed.** The first two
  always returned `None`, and nothing produced the other two. Load related rows
  with `.prefetch(...)` or `.select_related(...)` and read them with `get` on the
  returned rows, or call `fetch`.
- **Breaking: `DjogiError::RelationUnloaded` and `DjogiError::relation_unloaded`
  are removed.** Nothing in Djogi raised the error (#708).

### Added

- `QuerySet::materialize_closure` materializes the closure over the rows of a
  queryset. Like a tree query, it refuses `limit`, `offset`, `distinct`, row
  locks, `prefetch`, `select_related` and `cache`.
- `#[field(cache_json)]` stores a column as JSON text in cache backends and
  snapshots, and `#[field(cache_hidden)]` stores a column that serde or a redaction
  policy hides.
- `djogi::cache::CacheSchema`, with a derive: the structs and enums of a
  `#[field(cache_json)]` document need it, so that a change in one rejects cached
  rows. `#[cache_schema(version = "...")]` on a field states a version by hand, and
  `djogi::cache::schema` helps with a hand-written impl.
- `djogi::cache::CacheColumn`, implemented for the column types that need no
  attribute.
- `Interval`, `Range`, `RangeBound`, `MacAddr`, `CidrAddr`, `TsVector` and
  `MirJzSON` implement `Serialize` and `Deserialize`.

## [0.1.0-alpha.25] - 2026-12-26

### Upgrading from 0.1.0-alpha.24

**Every installation needs two new settings.** Without them nothing connects to
PostgreSQL.

Add to `Djogi.toml`:

```toml
[database]
wait_timeout_ms = 5000    # longest wait for a connection; above 0
connection_headroom = 5   # connections to leave free for others; at least 2
```

or set in the environment, which wins over the file. The outbox relay reads
only the environment:

```bash
export DJOGI_DATABASE_WAIT_TIMEOUT_MS=5000
export DJOGI_DATABASE_CONNECTION_HEADROOM=5
```

In code, pass both. `DjogiPool::from_database_config` keeps its signature and
reads the settings above:

```rust
// before
DjogiPool::connect(&url).await?;
DjogiPool::builder(&url).timeout(Duration::from_secs(5)).build().await?;
// after
DjogiPool::connect(&url, Duration::from_secs(5), 5).await?;
DjogiPool::builder(&url, Duration::from_secs(5), 5).build().await?;
```

The other breaking changes, each described below:

- **Pools.** A pool that does not fit the database's connection limits is
  refused, building a pool connects to the server, an unusable
  `max_connections` is an error, the outbox relay and `live daemon` need at
  least 2 connections, and several pool, audit and test-harness APIs changed.
- **Visages.** A redacted field needs a presentation codec in every scope that
  exposes it, a proxy must repeat the redaction policy of each column it maps,
  and a nesting visage converts from fetched rows.
- **Queries.** Tree queries, region grouping, aggregates, groups, pairs,
  `in_bulk` and subqueries now honour the queryset they are given. A second
  `having`, aggregate `filter` or `qualify` adds a condition, a second
  `on_conflict_*` or `left_join_closure_pair` is refused, and `refresh_into`
  refuses modifiers it cannot apply.
- **Behaviour to check.** An attached auth context's tenant replaces one set by
  hand, `none()` returns no rows everywhere, relations to a proxy model apply
  its `default_filter`, `many_to_many!` accessors no longer return soft-deleted
  targets, and `djogi db seed` runs in the database your
  configured URL names instead of one called `main`.

### Changed

- **Breaking: Djogi does not run until you set a wait timeout and a connection
  headroom.** Neither has a default. Everything that connects to PostgreSQL
  stops with an error until both are set: applications, the `djogi` and
  `cargo djogi` commands that use a database, the outbox relay, `live daemon`,
  and tests that use `#[djogi_test]`. Commands that never connect are not
  affected (#685).

  The lines to add, and the new `connect` and `builder` calls, are under
  "Upgrading from 0.1.0-alpha.24" above.

  **The headroom** is the number of connections Djogi leaves to everything it
  cannot see: other instances, `psql`, backups. The minimum is 2. We recommend 5
  in production for a single instance; with several, add the pools of the
  others, as the pool guide shows.
- **Breaking: a pool that is too large now fails when it is built, normally at
  startup.** The pools of a process for one database may together hold at most
  the smaller of the server's `max_connections` less its reserved slots and the
  database's `CONNECTION LIMIT`, less the headroom. The pools of one role may
  hold at most its `CONNECTION LIMIT`, less the headroom. To build the pool
  anyway, set `on_oversize` under `[database]`, `DJOGI_DATABASE_ON_OVERSIZE` or
  `DjogiPoolBuilder::on_oversize`:
  - `"error"` (default) refuses.
  - `"warn"` logs and builds the pool as requested. Use it behind a connection
    pooler, or if the application must start while the database is down.
  - `"clamp"` builds the pool with the connections that are left and logs the
    size.
- **Breaking: building a pool connects to the server once** to read these
  limits. If the server is unreachable, is starting or has no free slot, the
  build tries again until the wait timeout is over and then fails with the last
  reason. Errors that waiting cannot fix, such as a wrong password or a missing
  database, are returned at once. With `on_oversize = "warn"` none of these
  fail the build: they are logged and the pool is built without the check.
- **Breaking: `max_connections` must be usable when it is set.** Zero in
  `Djogi.toml`, and an empty, zero or unparseable `DJOGI_DATABASE_MAX_CONNECTIONS`
  are errors. Before, they silently selected the next source or a pool of 5. The
  size is still 5 when neither is set.
- **The `djogi` commands and the test harness use the configured size and
  `on_oversize`** instead of a pool of 5. Their other direct connections wait
  for the server in the same way.
- **Breaking API changes:**
  - `DjogiPoolBuilder::timeout` is removed; the wait timeout is an argument of
    `builder`.
  - `pg::pool::resolve_max_connections` is removed. Use
    `PoolSettings::from_env_or_config(&config.database)?.builder(url)`.
  - `DjogiError::PoolTimeout` has the fields `waited` and `last_failure`; match
    it with `..`.
  - `DatabaseConfig` has the fields `wait_timeout_ms`, `connection_headroom` and
    `on_oversize`.
  - `migrate::build_audit_pool` takes a `PoolSettings` and returns a `DjogiPool`,
    which `RunnerCtx::audit_pool` and `ResetRequest::audit_pool` now hold, so
    that the audit pool counts. `ResetRequest` has the field `pool_settings`.
  - `testing::list_orphaned_test_databases` and
    `testing::cleanup_orphaned_test_databases` take a wait timeout.
- The wait timeout also limits opening a connection, a `post_connect` hook, the
  notification listener's connection and the connections of `db reset` and the
  test harness. Before, a server that accepted a connection and did not answer
  could block them forever. `PoolTimeout` has the new phases `"limits"` and
  `"post_connect"`.
- **Breaking:** the outbox relay and `live daemon` refuse a pool of fewer than 2
  connections. They use two at a time and would wait for themselves.
- The connection headroom must also cover the notification listener, which keeps
  one connection open outside the pool. This was not documented.
- **Breaking: a tree query sees only the rows of the queryset it starts
  from.** `tree_descendants` and `tree_ancestors` on a queryset discarded its
  filters and ordering. The filters now apply to the root and to every step,
  so a filtered-out row is not returned and nothing beyond it is reached. This
  includes a proxy model's `default_filter` and the soft-delete filter, also
  through `Model::tree_descendants`, `Model::tree_ancestors` and
  `Model::full_ancestors`; start from `objects_including_deleted()` to walk
  through deleted rows. `limit`, `offset`, `distinct`, `distinct_on`, row
  locks, `prefetch`, `select_related` and `cache`, which were dropped, are now
  refused with `DjogiError::Validation` (#635).
- **Breaking: `group_by_region` and `count_by_region` join only the rows of
  the region queryset.** Its filters, `limit`, `offset`, `distinct`, row lock
  and `none()` were ignored, and every region took part in the join. Rows that
  only a left-out region covers now land in the `None` bucket (#635).
- **Breaking: `distinct`, `limit`, `offset` and row locks now pick the rows
  that aggregates, groups, pairs, `in_bulk` and subqueries read.** They were
  ignored, so `.limit(2).aggregate(...)` folded the whole table and
  `Subquery::new(qs.order_by(...).limit(1), ...)` failed when more than one
  row matched. The statement now reads a derived table that applies them; a
  queryset without them renders the same SQL as before. `count()` and
  `exists()` still ignore `limit` and `offset`, and now say so. Because the
  modifiers now apply, statements that ran while they were ignored can fail in
  PostgreSQL: `aggregate` over an ordering that does not start with the
  `distinct_on` keys, including a proxy's `default_order`; a row lock with
  `distinct` under `aggregate`, `group_by` or in a subquery; plain `distinct()`
  with `order_by_distance` under `aggregate` or `group_by`; and, after `limit`,
  a grouped `order_by` or `having` that names a column outside the group key,
  also with `group_by(id)` (#603).
- **Breaking: a second `having(...)` on a grouped query and a second
  `filter(...)` on an aggregate expression add a condition**, joined by
  `AND`. The last call silently replaced the earlier ones, so
  `count.filter(paid).filter(large)` counted large orders that were not paid
  (#678).
- **Breaking: a second `qualify(...)` adds a condition.** It replaced the
  first one, so rows the first condition excluded came back. This applies to
  annotated querysets, annotated pairs, `as_mvt` and `as_geobuf` (#629).
- **Breaking: a second `on_conflict_*` call on one statement and a second
  `left_join_closure_pair` call are refused** with `DjogiError::Validation`.
  The last call silently replaced the earlier one (#629).
- **Breaking: `refresh_into` refuses a queryset with `limit`, `offset`,
  `distinct`, a row lock, `prefetch` or `select_related`**, which it dropped:
  a refresh subscription follows every row the filter accepts. It returns the
  queryset with the new `PortablePredicateError::UnsupportedRefreshModifiers`.
  `PortableQuerySet::refresh_into` returns the same `Result` as
  `QuerySet::refresh_into` (#635).
- When a `before_*` hook fails, the caller always gets the hook's own error. A
  hook on a tenant-keyed model that aborted the transaction was reported as
  `25P02`, the error of putting the previous tenant back.
- **Breaking: with an auth context attached, its tenant replaces one set by
  hand.** After `ctx.set_tenant(...)`, the next query or generated method
  applies the auth context's tenant, or clears the setting when the auth
  context has none. This now holds for models without a `tenant_key` too; to
  work under a tenant set by hand, attach no auth context (#634).
- **Breaking: a field with a redaction policy needs a presentation codec in
  every scope that exposes it.** A model that exposes a field declared with
  `redaction = "mask"`, `"drop"` or `"hash_id"` no longer compiles without one,
  and neither does a visage that embeds a whole model containing such a field.
  Either remove the scope from `expose(...)` or add a codec:

  ```rust
  per_scope = { public = { presentation_codec = MaskString } }
  ```

  `Identity` keeps the value as it was. The same applies to a relation field
  with a policy that is embedded in a visage: remove it from `expose(...)` or
  move the policy to the peer's fields. A proxy must repeat the redaction
  policy of each column it maps (#679).
- **Breaking: a visage that nests a related visage now converts from fetched
  rows.** Convert the `PrefetchedRow` or `JoinedRow` that
  `fetch_all_prefetched` or `fetch_all_joined` returns, after loading every
  relation the visage nests. Every conversion of a set relation used to fail
  with `UnresolvedRelation`. Remove a hand-written `From` or `TryFrom` from
  either row type for such a visage; it now conflicts with the generated one
  (#680).

### Added

- `djogi::pg::limits::connection_report` and `DjogiPool::connection_limits` show
  the limits, and the sessions open now. `DjogiPool::limit_warning` returns the
  warning that building the pool logged.
- `DjogiConfig` and `PoolSettings` are exported from the crate root.
- `DjogiPoolBuilder::require_min_size` refuses a pool that is smaller than the
  caller needs.
- `VisageError::RelatedRowMissing`: a required related row was requested but is
  hidden or does not exist (#680).
- `djogi::testing::pool_settings` returns the pool settings the test harness uses
  (#685).

### Fixed

- `djogi db seed` runs the seeds in `seeds/main/` in the database your
  configured URL names. It used to connect to a database called `main`.
  `--database crud_log` and `--database event_log` now use `crud_log_url` and
  `event_log_url` when they are set, as migrations do. If you relied on a
  database actually called `main`, name it in the URL. The URL must name a
  database, and one that names a second server or database is refused before
  any connection. The ledger records a seed by its file name alone: move files
  from another seeds directory into `seeds/main/` unchanged, and keep file
  names unique per physical database (#681).
- `DjogiPool::connect` uses `DJOGI_DATABASE_MAX_CONNECTIONS`, which it silently
  ignored (#685).
- `live daemon` resumes backfills. Its query for waiting plans failed at every
  poll with a parameter type error that was only logged.
- A connection refused because a limit is reached (SQLSTATE 53300) keeps its
  code and counts as transient, so the retry helpers retry it.
- `distinct()` and `distinct_on(...)` apply to annotated querysets, `as_mvt`
  and `as_geobuf`. The duplicate rows were returned (#603).

### Security

- **Scalar aggregates and visage queries now apply the tenant of the attached
  auth context.** `.aggregate(...).fetch_one(...)` and the five visage
  terminals (`fetch_all`, `fetch_one`, `first`, `count`, `exists`) ran without
  setting `app.tenant_id`. As the first statement of a transaction they saw no
  tenant; after the auth context changed inside a transaction they still read
  the previous tenant's rows (#634).
- **Queries and generated methods of a model without a `tenant_key` now apply
  the tenant as well.** `get`, `save`, `delete`, `refresh_from_db`,
  `ForeignKey::fetch` and the other generated methods ran under the previous
  tenant after the auth context changed inside a transaction, so a policy on
  such a table let them read, change and delete the previous tenant's rows. A
  query on such a model could read a tenant-keyed table through a subquery,
  `select_related`, `prefetch`, a lateral join, a region join or a CTE the
  same way. With an auth context attached, a transaction sends one more
  statement the first time and whenever the tenant changes. Without an auth
  context nothing changes (#634).
- **`none()` has no rows in every statement.** `none().stream(...)` returned
  the whole table, and `none()` was ignored by scalar aggregates, `group_by`,
  the queryset inside `Exists` and `Subquery`, tree queries and
  `group_by_region`. Code that uses `none()` to deny access should be checked
  for these uses (#603, #635).
- **With an auth context attached, a model hook can no longer leave another
  tenant applied.** A `before_*` hook that changed the auth context, ran a query
  and restored it left `app.tenant_id` at the other tenant, and the method's own
  statement ran under it. The tenant setup now runs again after every hook
  (#634).
- **Relations that point at a proxy model apply its `default_filter`.**
  `prefetch` and `select_related` returned rows the filter leaves out; they now
  return `None` for them. `get`, `refresh_from_db` and `ForeignKey::fetch` still
  read by primary key alone.
- **Breaking: the `many_to_many!` accessors skip targets that the model's
  default filters leave out, or that a row policy hides.** This applies to every
  target model, not only proxies. They used to return soft-deleted rows and rows
  outside a proxy's `default_filter`, and failed with `NotFound` for a target
  hidden by a row policy.
- Visages returned the stored value of fields declared with a redaction policy
  but no presentation codec. If you exposed such a field in an earlier release,
  treat the value as disclosed to whoever could read that visage (#679).
- A visage's `Debug` output prints fields with a redaction policy as
  `<redacted>` (#679).

## [0.1.0-alpha.24] - 2026-12-25

### Known issues

These are open in this release. Check your code against them before relying on it.

- `protected(redaction = "mask" | "drop" | "hash_id")` is not applied. A visage
  that exposes such a field without a presentation codec returns the plaintext
  value (#679).
- A second `filter` on an aggregate, a second `having`, and a second `qualify`
  discard the first condition without an error (#678, #629).
- Scalar aggregates and visage reads skip the tenant setup that other reads
  perform, and so does a query on a model without a tenant key that reads a
  tenant-keyed table through a join or subquery (#634).
- `none()` is ignored by some terminals, which then read the whole table (#603,
  #635).
- A visage that nests a relation cannot be built from a fetched model (#680).
- `djogi db seed` without `--database` replaces the database in the configured
  URL with `main` (#681).
- `DjogiPool::connect` ignores `DJOGI_DATABASE_MAX_CONNECTIONS` and
  `[database].max_connections` and keeps the built-in pool size, including in
  `djogi-outbox-relay` (#685).

### Changed

- Documentation and help text now match the code: live migration is not
  available, no build-time model drift warning or CRUD audit logging exists,
  and aggregate legality checks cover only three combinations. No migration
  applies a row-level security policy for `tenant_key` (#610), and the
  `_insecurely` methods do not bypass one. The redundant `homepage` manifest
  field is removed.

### Fixed

- `line_agg()` on `LineString` fields now emits the PostGIS `ST_Collect`
  aggregate (`ST_Collect(<col>::geometry)::geography`), as `polygon_agg()`
  already did. It emitted `ST_LineAgg`, which PostGIS does not provide, so
  every query that used `line_agg()` failed at run time with an
  undefined-function error. Over a group of LineStrings `ST_Collect` returns
  a `MultiLineString` with one member per row, also for a group of one row,
  so the result type is unchanged. The documentation of `line_agg()` and
  `polygon_agg()` no longer refers to `ST_LineAgg` or `ST_PolygonAgg`,
  neither of which is a PostGIS function, and now lists the modifier
  combinations PostgreSQL rejects. This replaces the alpha.23 note that
  `line_agg()` works only on a database that provides `ST_LineAgg` (#578).

## [0.1.0-alpha.23] - 2026-12-25

Not published to crates.io on its own. These changes are part of 0.1.0-alpha.24.

### Changed

- **Breaking — PostgreSQL 19 is now required. PostgreSQL 18 and earlier are
  unsupported.** Commands that ask the server for its version refuse a server
  older than 19. `migrations status`, `apply`, `attune`, `verify`, `rollback`,
  `repair` and `baseline`, `db reset` and `db seed` exit with code 2. The
  top-level `verify` and `analyze` and the database-backed `live` subcommands
  (`show`, `run`, `resume`, `finalize`, `abandon`, `daemon`) report the refusal
  as an ordinary error and exit with code 1; the help text of `verify` and
  `analyze` no longer promises exit code 2, and the help text of
  `migrations apply` (and its `migrate apply` alias), `rollback` and `repair`
  now states the requirement. Commands that never ask the server for its version
  (`migrations compose`, `schema`, `docs`, `live plan`, `db cleanup-test-dbs`)
  are unaffected, and the `db cleanup-test-dbs` help no longer lists a version
  check among its gate refusals. CI and `docker-compose.yml` use
  `postgis/postgis:19-3.7`; PostGIS moves from 3.6 to 3.7, and the image is
  published for amd64 only. The Compose service keeps its cluster in the
  `djogi_pgdata` volume, which holds a PostgreSQL 18 cluster after the previous
  image, and the PostgreSQL 19 image does not start on a volume that holds a
  cluster of an older major version: use a new named volume for a fresh cluster,
  or migrate the old data with a supported major-upgrade procedure
  (`docker compose down -v` deletes the Compose volumes and everything in them,
  so use it only to reset a throwaway database) (#522).
- **Upgrading an existing PostgreSQL 18 database: check `btree_gist` indexes on
  `inet` and `cidr` columns.** On 18 these indexes can hide rows from a query:
  with IPv6 addresses, `<` and `<>` through such an index returned no rows where
  a sequential scan returned them, and an exclusion constraint using `<>`
  accepted conflicting rows. `pg_upgrade` refuses a cluster that has them. A
  Djogi schema holds such indexes when the database has `btree_gist` installed
  (Djogi installs it for an `exclusion(...)` constraint that uses a comparison
  operator) and an `inet` or `cidr` column is in such a constraint or has
  `#[field(index = "gist")]`. Build them again on 18 with the built-in `inet_ops`
  operator class, which also makes `pg_upgrade` accept the cluster, or dump and
  restore. The getting-started guide has a query that lists them, the statements
  that repair them, and the steps after `pg_upgrade` (#522).
- The getting-started and pool guides, the pool documentation and the
  `elephant-tracker` example now call
  `djogi::pg::preflight::check_postgres_version` once at startup. Building a pool
  opens no connection and does not check the server version, so an application
  that skips the call is not refused by a server older than 19 (#522).
- The compile error for `#[field(stored = ...)]` no longer attributes the
  `STORED`-only rule to PostgreSQL. PostgreSQL 18 added `VIRTUAL` generated
  columns; Djogi emits only `STORED` ones.
- The API documentation, guides and specifications state the PostgreSQL 19
  floor. The documentation of `line_agg()` now says that stock PostGIS declares
  no `ST_LineAgg` aggregate, so the method works only on a database that
  provides one (#522).

### Fixed

- `djogi::migrate::find_non_transactional_statement_shape` recognises more
  statements that PostgreSQL refuses inside a transaction block: `VACUUM`,
  `REPACK` of the whole database or with `ANALYZE` or `CONCURRENTLY`, `CLUSTER`
  of the whole database, `REINDEX` of a schema, database or system or with
  `CONCURRENTLY`, `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`, creating
  or dropping a database or tablespace, `ALTER DATABASE ... SET TABLESPACE`,
  `CREATE SUBSCRIPTION` unless `connect` or `create_slot` is off,
  `COMMIT PREPARED`, `ROLLBACK PREPARED`, `ALTER SYSTEM` and `DISCARD ALL`.
  Rollback and reset now refuse hand-written SQL holding one of them before they
  open a transaction. A partitioned table named by `REPACK`, `CLUSTER` or
  `REINDEX`, and `DROP SUBSCRIPTION` or `ALTER SUBSCRIPTION`, are also refused by
  the server in some cases, which the statement text cannot show (#522).
- `djogi::migrate::apply_plan` uses the same statement scan for transactional
  segments. It knew only the concurrent index forms, so another statement that
  needs its own transaction, such as `VACUUM`, was refused by the server in the
  middle of the apply. Apply now returns
  `RunnerError::SegmentSqlExecutionModeConflict` before it runs anything. `DO`
  blocks are still left to the server (#522).
- `djogi::migrate::apply_plan` and `djogi db reset` now find every statement
  that controls a transaction before they run anything. The list lacked `END`,
  `ABORT`, `PREPARE TRANSACTION` and `RELEASE` without the word `SAVEPOINT`, and
  only the first statement of an operation was read. Such a statement was
  refused only when the apply reached it, after earlier segments had been
  committed. A prepared statement named `transaction`, and the
  `BEGIN ATOMIC ... END` body of a function or procedure, are not refused by
  this check (#522).
- `djogi::testing::sync_models`, and with it
  `#[djogi_test(sync_models = [...])]`, installs the extensions that the indexes
  and exclusion constraints of the models depend on. A model whose
  `exclusion(...)` constraint compares with `=` failed to create its table
  unless the test also listed `extensions = ["btree_gist"]` (#522).

## [0.1.0-alpha.22] - 2026-12-25

Not published to crates.io on its own. These changes are part of 0.1.0-alpha.24.

### Added

- `djogi::testing::insert_outbox_row_for_test::<M>` / `OutboxSeedForTest`
  (with `testing`) seed a row in any state and payload version into the
  outbox of `M`, an events model that owns its table, and
  `OutboxRowForTest` exposes `payload_version` and `failed_reason`.

- `outbox::emit_events_batch` writes one outbox row per row for any
  `OutboxAction` in batched `INSERT`s, and with the `notify` feature sends
  all of their notifications in one statement. Every bulk write of an
  events model now publishes through it instead of one round trip per row;
  `emit_save_events_batch` remains as its `Save` shorthand.

- **Encrypted-column operand validation.** Every query terminal — model
  reads, counts, streams, updates and deletes, aggregates, annotations,
  grouped queries, CTEs, recursive walks, pair joins and `VALUES` joins —
  now validates its operation (filter, ordering, `DISTINCT ON` keys,
  assignments, grouping, aggregates, windows, join keys, subqueries) against
  columns encrypted at rest before building SQL, setting the tenant, or
  returning early for empty input or a `none()` queryset, and typed
  predicates are checked before
  rendering against the clauses and relations they can reference: every
  SQL builder repeats the check for the filters, expression clauses
  (`HAVING`, aggregate `FILTER`, `MERGE` conditions, `ON CONFLICT`
  predicates), assignments and copied columns (`INSERT ... SELECT`
  projections, `MERGE` values) it renders, a subquery's predicate and
  projected column included, and the terminals also refuse an encrypted
  column a deduplicating set operation would compare or a row export would
  encode. A plain `distinct()` is not covered by operand validation: it
  compares every projected column, encrypted ones included; every compared
  row carries its model's primary key, so it never merges two rows. A
  portable filter (a cache boundary or delta refresh) and a delta
  refresh's watermark are classified too, a
  deduplicating set operation used as a CTE body is refused over an
  encrypted projection as at its own terminal, a `qualify` condition whose
  alias names a column of the rows it filters — compared as PostgreSQL
  reads both names, truncated to 63 bytes — is refused by the terminal —
  before its empty-input return, so on a `none()` queryset too — and again
  by the builder before it renders any of the statement, a recursive
  walk classifies its `SEARCH ... FIRST BY` key as an ordering key, and
  `CteQuerySet::cycle` refuses an encrypted tracking column
  (`OperandUse::CycleKey`). An encrypted column
  used as anything but the operand of `IS NULL` / `IS NOT NULL` — through an
  erased `FilterClause`, a condition, expression, ordering or assignment
  built from another model's fields, a hidden handle constructor, a
  grouping-set or join-key string, a subquery, or a correlated outer
  reference — fails with the new
  `DjogiError::ProtectedOperand(ProtectedOperandError)`, which names the
  model, table, column and use and never a value. References resolve in the
  namespace of the SQL the statement renders, as PostgreSQL resolves them:
  names compare ASCII case-insensitively because generated SQL is unquoted,
  so `TOKEN` reaches the column `token`; a relation is visible only under
  the name the statement gives it, so a table named like another relation's
  alias (`l`, `r`, `t`, `cte`, `rel_<column>`) never stands in for it, and a
  CTE name shadows a table of the same name in the subqueries it reaches; a
  qualified reference resolves in the nearest query level with a relation
  of that name, a bare one in the nearest level whose relations expose it,
  and a relation derived from a query (a lateral join's outer relation, a
  CTE, a `MERGE` source, a recursive walk's rows) exposes only the columns
  it projects. A bare outer reference (`OuterRef::as_expr()`) can so reach a
  column only another relation of the statement exposes — the outer
  relation of a lateral join, the other side of a pair join, a child joined
  by `select_related`, the region `group_by_region` joins, a CTE or a
  `VALUES` list — where such a statement keeps running unless that column
  is encrypted. On a statement that can see an encrypted column, every
  reference that cannot be classified fails closed: a qualifier naming no
  relation visible there (`UnresolvedColumn`), a name no visible relation
  exposes (`UnknownColumn`; the tsvector column `#[model(fts = ...)]`
  generates is listed among its table's columns), and a bare name two
  relations of one query level expose, which PostgreSQL rejects as
  ambiguous (`AmbiguousColumn`). A statement that can see none — no
  relation at any query level drawn from a table that holds an encrypted
  column, a proxy's table counting with its owner's columns, and none whose
  columns cannot be classified — leaves such a name to PostgreSQL, as
  before: an output column's alias in `ORDER BY`, or a misspelling that
  PostgreSQL then refuses. PostgreSQL's system columns (`tableoid`,
  `ctid`, `xmin`, `xmax`, `cmin`, `cmax`) are plain columns of every
  physical table on every statement, though not of a derived relation such
  as a CTE. A bare name in a statement's own `ORDER BY` or `DISTINCT ON`
  reaches the values its select list computes before any input column, as
  in PostgreSQL — an annotation's alias, a visage's derived projection, a
  grouped statement's `geohash` or `rk0` key or aggregate slot — even where
  an encrypted input column shares the name; a qualified name, a filter,
  `HAVING`, a grouping set and a window's ordering see only the input
  columns. Any string
  that is not a column name as PostgreSQL reads one is refused on every
  statement (`InvalidReference`) — a cast or commented spelling, an
  expression, or a name PostgreSQL would truncate — since it can hold a
  subquery or function call reading a table the statement never names. A
  column name is up to four parts joined by `.`, with whitespace allowed
  around each part — a name padded with spaces, `sales . region` — each
  part an unquoted identifier as PostgreSQL reads one (an ASCII letter, an
  underscore or a non-ASCII character, followed by those, ASCII digits or
  dollar signs — `tenant$1.sales.region` and `café.sales.region` are
  column names), which folds its ASCII letters to lowercase, or a
  double-quoted one, which compares exactly: `"region"`, or
  `U&"reg\0069on"` with its `\XXXX`, `\+XXXXXX` and `\\` escapes decoded
  as PostgreSQL decodes them with the default escape character, surrogate
  pairs included. The relation, schema and catalog may qualify it
  (`sales.region`, `public.sales.region`). Grouping-set columns keep these
  spellings; a `UESCAPE` clause, an escape PostgreSQL refuses, a zero byte
  in any part, a comment and any other unquoted spelling are refused as
  `InvalidReference`. A
  schema-qualified relation must be a table the statement reads under its
  own name, never an alias even when it spells the table's name; the
  schema and catalog parts are verified by PostgreSQL, which the builder
  leaves them to because it does not know which schema or database a table
  is in. The hidden `OrderExpr::__from_macro_column` constructor accepts
  only an unquoted identifier and panics on any other text, a padded or
  quoted spelling included, like the hidden field-handle constructors. A
  proxy's `default_filter` is SQL text lowered at expansion, which operand
  validation does not read: it names only the proxy's own columns, but where
  a CTE takes the name of the proxy's table, those names resolve to the
  CTE's columns (#599).

### Changed

- **The SQL inspection helpers require `testing` and check what they
  render.** The hidden `__sql_for_test` / `__count_sql_for_test` methods of
  `QuerySet`, `VisageQuerySet`, `SetOpQuerySet`, `CrossModelSetOpQuerySet`,
  `CteQuerySet` and the lateral querysets now exist only with the `testing`
  feature, like the other test-only hooks; `#[doc(hidden)]` alone left
  them callable from production code (#514). They and the
  `render_*_sql_for_testing` helpers run the encrypted-column operand check
  of the statement's terminals before rendering, so a statement that
  sorts, keys or compares rows by a column encrypted at rest yields that
  refusal rather than its SQL, in each helper's own error type:
  `DjogiError::ProtectedOperand` from the `__sql_for_test` /
  `__count_sql_for_test` hooks and from the CTE, set-operation and
  cross-model set-operation `render_*_sql_for_testing` helpers, and
  `PortablePredicateError::ProtectedOperand` from
  `render_select_sql_for_testing` on `QuerySet` and
  `CachedPortableQuerySet`, whose error type is `PortablePredicateError`.
  `VisageQuerySet::__sql_for_test` now returns a `Result` like the other
  hooks.

- **Snapshots without recorded encrypted-column identities must adopt
  them explicitly.** A migration snapshot written before encrypted-column
  identities were recorded holds the codec but not the identity, and the
  differ silently recorded the current projection's identity at the next
  compose — so a model renamed before that compose went undetected and
  left every stored value undecryptable. Compose now refuses such a column
  (an unsupported change naming the identity the current models would
  bind it to) until the operator confirms it and reruns with the new
  `djogi migrations compose --adopt-codec-identities`, which prints each
  adopted identity and writes it into the bucket's snapshot. The new
  `migrate::adopt_codec_identities` implements the step. Adoption matches a
  snapshot column to the current model within the same app bucket, so adopt
  — and apply — before moving the model to another app: compose refuses a
  move whose source columns hold no identity, and adoption cannot resolve
  one made in the same change (#514).

- **Two public types gained a field.** `migrate::schema::ColumnSchema` has
  the new `codec_identity: Option<CodecIdentitySchema>` field, and the CLI's
  `MigrationsCommand::Compose` variant the new `adopt_codec_identities: bool`
  field. Code that builds either with a struct literal must set the field
  (`codec_identity: None` describes a plaintext column, or an encrypted one
  whose identity is not yet recorded; `adopt_codec_identities: false` keeps
  the previous behaviour), and a pattern that destructures
  `MigrationsCommand::Compose` without `..` must name it (#514).

- **Outbox rows record a payload version, and the worker publishes only
  current-version payloads.** Outbox tables gain
  `payload_version SMALLINT NOT NULL DEFAULT 0` and a `quarantined` state.
  Every framework writer stamps `djogi::outbox::PAYLOAD_VERSION` (`1`); a
  row with a lower version — every row written before this release, or by
  an older writer — has a payload of unknown provenance, since earlier
  releases serialized a model's whole decoded row, encrypted fields
  included; such a row is *unverified*. `worker::claim_pending` claims only
  rows stamped with at
  least the current version and, in the same statement, moves unverified
  `pending` rows to `quarantined`; `recover_stale` quarantines an
  unverified expired lease instead of re-queuing it, so
  `djogi-outbox-relay` never publishes an unverified row. `OutboxRow` gains
  `payload_version`, is `#[non_exhaustive]` (only `claim_pending` builds
  one, so the rows the relay hands a `Publisher` have a version of at least
  `PAYLOAD_VERSION`, though code holding a row can change its public
  fields; the version is the payload format a row is stamped with, which
  `release_quarantined_insecurely` re-stamps on the reviewed rows it
  releases, not a verification of the payload's content) and its `Debug`
  omits the payload. New `worker::quarantine_unverified::<M>`,
  `worker::quarantined_rows::<M>`, `worker::purge_unverified::<M>` and
  `worker::release_quarantined_insecurely::<M>` serve remediation; each
  names the outbox by `M`, the events model that owns its table, and
  refuses a proxy or a model without events with `DjogiError::Validation`
  before any SQL. A release also runs only when no column of the table is
  encrypted at rest; it re-queues the quarantined rows only once every one of their
  payloads is a JSON object keyed by columns the owner publishes today, and
  otherwise refuses with no row changed (#514).

  **Upgrading an existing outbox** (full procedure in the outbox guide,
  "Upgrading an existing outbox"): pause every events-model writer and
  every relay; compose and apply the additive migration that adds
  `payload_version` (existing rows read `0`) and the `quarantined` state;
  from an application binary that links the models — not from the
  standalone relay — run `worker::quarantine_unverified::<M>` for every
  events model; for a model
  with a field encrypted at rest, rebuild the events that can be rebuilt
  from their source rows (`emit_event` inside `atomic()`) and dispose of
  every old row — `published` and `failed` included — with
  `purge_unverified::<M>`; for a model without encrypted fields, review the
  quarantined rows and release them with `release_quarantined_insecurely`
  on the table's storage owner, or purge them; inspect `failed_reason`, exported caches, backups, logs
  and downstream subscriber storage that old payloads reached, and rotate
  any credential they could have carried; resume with the new writers and
  relay only — an earlier relay publishes without the version gate.

- **Notification diagnostics are value-free.** The `notify` listener
  logged a malformed payload verbatim, every server notice and connection
  error in full, and `NotifyError` kept the raw payload (`PayloadDecode {
  raw, source }`), the id and its parser's message (`InvalidId { id,
  reason }`) and the driver's error text (`ListenerStartFailed`). Any
  session that can reach a channel can send arbitrary text on it, and a
  server message can quote what it saw. The listener now logs a malformed
  payload by channel and size, notices and connection errors by severity /
  SQLSTATE; `PayloadDecode` carries a static `reason`, `InvalidId` the
  `pk_type` it failed to parse as, and `ListenerStartFailed` the failing
  step and SQLSTATE. `subscribe` and `TypedReceiver::recv` no longer require
  `<M::Pk as FromStr>::Err: Display` (#514).

- **Publish failures are value-free.** `PublishError::Transient` and
  `Permanent` carry a `reason: &'static str` instead of a `message: String`,
  `Provider`'s `Display` and `Debug` name only the class (its provider error
  stays its `source`), and `worker::mark_failed` takes the `&PublishError`
  — deciding the retry itself via the new `PublishError::is_retryable` —
  instead of a message and a `retryable` flag, recording only
  `PublishError::failure_reason` in `failed_reason`. A provider's text,
  which can quote the payload it was handed, no longer reaches the outbox
  table or the relay's output (#514).

- **Djogi does not cache models encrypted at rest.** A cached row is a
  decoded model, so a model with a `#[field(protected(codec = "..."))]`
  field put that field's plaintext into its `Punnu`, from where an L2
  backend, export or restore could write it outside the process. Djogi no
  longer registers or caches generated models that map encrypted columns:
  `#[model]` emits `Cacheable`, `DeltaSyncCacheable`, `DjogiDeltaSyncMeta`
  and the boot-time `Punnu` registration only for models that map no
  encrypted column (a proxy mapping only plain columns stays cacheable),
  and Djogi supplies the new `djogi::cache::CacheEligible` marker, through
  a blanket impl, for every `Cacheable` model whose generated
  `StorageModel::CacheClassification` is eligible. `DjogiContext::punnu` /
  `use_punnu`, `QuerySet::cache`, `PortableQuerySet::cache` and both
  `refresh_into` methods require `CacheEligible` instead of `Cacheable`, so
  an independent `Cacheable` impl on the same generated type does not
  change that classification, and because the marker's supertrait is named
  by no path outside Djogi, `impl CacheEligible` on a generated model does
  not compile. The classification is macro support: hand-implementing it
  for a type `#[model]` did not generate is outside the supported surface,
  and the cache gate does not govern caches application code manages
  itself. Such a model emits no cache invalidation on `save` / `delete`,
  gets an inherent `fields()` constructor in place of `Cacheable::fields()`,
  and rejects `#[model(watermark_field = "...")]` (#515).

- **Outbox payloads come from `EventPayload`.** `#[model(events)]` now
  implements the new `djogi::outbox::EventPayload` trait for a storage
  owner with a primary key (a keyless `pk = None` model has no `Model`
  impl and builds no payload), and
  `outbox::emit_event` / `emit_save_events_batch` take `T: EventPayload`
  instead of `T: Model + Serialize`, so single-row and batched events build
  each payload the same way. The payload of a model without encrypted
  fields is unchanged. Generated events owners use the generated
  projection, which omits encrypted columns; generated proxies and models
  without `events` do not qualify — a hand-written impl for one of them
  does not compile, and one for an events owner conflicts with the
  generated impl — and both emitters refuse a proxy or a model without
  events, as the descriptor of the type they are given describes it,
  before building a payload. Hand-implementing Djogi's macro-support traits
  for a type `#[model]` did not generate is outside the supported surface,
  as is using raw SQL to bypass these checks.

- **Models encrypted at rest format and serialize without plaintext.** A
  model value holds its encrypted fields decrypted, and the derived `Debug`
  printed them into logs, panic messages and the `Debug` of returning pairs,
  `delete_returning` snapshots and loaded relation rows. For a model with a
  `#[field(protected(codec = "..."))]` field, `#[model]` now implements
  `Debug` itself, printing encrypted fields as `<redacted>`, and
  `#[derive(Debug)]` on such a model is a compile error (also behind
  `cfg_attr`). Serialization is framework-owned: the new
  `#[model(serialize)]` flag derives `Serialize` through Djogi's serde path
  with `#[serde(skip_serializing)]` on every encrypted field (container
  `into`, `remote` and `crate` attributes are rejected beside it), and
  without the flag such a model may not implement `Serialize` at all — a
  compile-time check refuses the impl whatever produced it: a
  `#[derive(Serialize)]` in any spelling (a visible one is also rejected
  directly), a derive renamed by an import or placed before `#[model]`, or a
  hand-written impl. `#[model(serialize_insecurely)]` admits a hand-written
  impl the adopter vouches for. Neither the model nor a value nesting it
  serializes the plaintext. A model with encrypted fields that derived
  `Serialize` with its encrypted fields skipped moves to
  `#[model(serialize)]`. Models without encrypted fields are unaffected
  (`serialize` derives `Serialize` for them too).

- **Encrypted-at-rest fields get restricted query handles.** For a
  `#[field(protected(codec = "..."))]` field, the generated `{Model}Fields` and
  `{Model}SqlFields` accessors return `EncryptedField<M, V>` and
  `{Model}OuterRef` returns `EncryptedOuterRef<M, V>` instead of the ordinary
  handles. The stored value is randomized ciphertext, so comparisons, setters,
  copies, expressions, ordering, grouping, `DISTINCT ON`, aggregates and
  correlated operands are compile errors; a nullable encrypted field keeps
  `is_null()` / `is_not_null()`, which now lower to SQL instead of failing
  portable lowering. `{Model}Filter` exposes a `NullLookup` setter and the
  generated `{field}_is_null()` / `{field}_is_not_null()` checks for a
  nullable encrypted field, and no setter for a non-nullable one. Value
  operations whose names collide with `Iterator` methods (`eq`, `count`, ...)
  report the encryption restriction instead of "is not an iterator".

- **Failure events record kinds, not payloads.** A failed rollback, an
  `on_commit` callback error and a cache insert or invalidation failure are
  traced with the error's variant (and SQLSTATE) or type name only; a
  panicking `on_commit` callback is recorded without its panic message.
  The `_insecurely` audit notices and retry diagnostics are unchanged.

- **Errors describe failures structurally.** A server error's `DbError`
  now formats as its severity, SQLSTATE and the SQLSTATE class's name
  (`ERROR 23505 (integrity constraint violation)`), and its `Debug` shows
  the same fields: never the server's message, `DETAIL`, `HINT` or context,
  and never the constraint, table or column names it reports — a PL/pgSQL
  `RAISE` can set each of them to any text under any SQLSTATE. A driver
  error formats the driver's description of the operation and a fixed
  description of the cause (a type mismatch, an unexpected NULL, an I/O
  failure's kind, a value that could not be converted), never text an
  encoder or decoder supplied, type names included. The driver error is no
  longer exposed as an error source. `message()` and the new accessors
  `severity()`, `constraint()`, `table()`, `column()` and `detail()` read
  that text deliberately. `DjogiError::Serde` now carries a `JsonError`
  (category and position) instead of `serde_json::Error`, whose message
  can quote the value being serialized. Decode failures name the column
  and the failure class (a type mismatch, an unexpected NULL, a value that
  could not be converted) — never the stored value, a type name or a
  custom decoder's message. The AES codec's `CodecError::Utf8Error`
  (which owned the decrypted bytes) is replaced by
  `CodecError::InvalidUtf8 { valid_up_to }`.

- **Driver diagnostics carry no values.** Every parameterized statement
  passes its parameters to `tokio-postgres` through a wrapper whose `Debug`
  is `<redacted>` (encoding still runs the parameter's own checked
  encoder), so the driver's debug-level parameter log — written before a
  bind's type check, even for a parameter that then fails — shows no value.
  Pool connections now record a server notice or connection failure as a
  `djogi::pg` tracing event with its severity and SQLSTATE only, instead of
  the driver logging the message text. A `time::Duration` expression
  literal is bound as an interval parameter (`$n::interval`) rather than
  written into the SQL text.

- **Query `Debug` output carries no values.** `FilterValue`, `Lookup`, the
  expression IR (literals, full-text and trigram search text, interval
  lengths, spatial geometry, aggregate separators), `Q::Ilike` / `Q::Regex`
  patterns, raw SQL fragments, spatial ordering reference points and
  `qualify` thresholds now format structurally — variant names, columns and
  shape, with values shown as `..` and lists by length. Every query,
  update, aggregate and annotation wrapper that formats them is therefore
  safe to log under both `{:?}` and `{:#?}`.

- **Bulk writes validate before any early return.** Every generated bulk
  upsert (`bulk_upsert`, `bulk_upsert_insecurely`, and
  `bulk_upsert_by_descriptor`) runs one shared conflict-target preflight —
  non-empty, declared columns only (spelled as the storage record spells
  them), none encrypted — before its empty-`rows` return and before tenant
  or row-security statements. An encrypted conflict column now fails with
  `DjogiError::ProtectedOperand` instead of `DjogiError::Validation`, and an
  empty or unknown conflict target fails even for empty `rows`.
  `bulk_update` and `bulk_update_insecurely` build and validate their
  statement — encrypted operands, an explicit `updated_at` assignment and
  repeated targets — before the empty-`ids` return and before lifting row
  security.

- **`INSERT ... SELECT` refuses encrypted columns.** Both
  `InsertSelectStmt` terminals refuse, with `DjogiError::ProtectedOperand`
  and before any SQL, tenant statement or `none()` short-circuit, a column
  encrypted at rest used as an insert target, in a copied source projection,
  in the source filter or ordering, as an `ON CONFLICT` arbiter column or
  predicate operand, as a `DO UPDATE SET` target or value, or through
  `EXCLUDED` (null tests excepted). A named arbiter on a table with encrypted
  columns must be a unique or exclusion constraint the target model
  declares (`ProtectedOperandError::UnresolvedConstraint` otherwise).
  `OperandUse` gains `InsertTarget` and `CopySource`.

- **`MERGE` refuses encrypted columns.** `MergeStmt::execute` refuses, with
  `DjogiError::ProtectedOperand` and before any SQL, tenant statement or
  `none()` short-circuit, a column encrypted at rest used as an `ON` key, in
  a branch condition (null tests excepted), as an update or insert target,
  as a copied source value, or inside an action expression — in every
  branch, including ones no source row reaches.

- **Set operations and lateral joins validate encrypted columns.** The
  `SetOpQuerySet` terminals check every arm and the outer ordering, and
  refuse `UNION`, `INTERSECT` and `EXCEPT` (at any nesting level) over a
  model that projects a column encrypted at rest — they compare whole rows,
  and ciphertext cannot be compared; `UNION ALL` stays available. The
  lateral-join terminals check the outer queryset and the lateral subquery,
  where a bare name resolves to the inner model before the outer relation.
  Both run before any SQL, tenant statement or empty-input return.
  `OperandUse` gains `SetOperation`.

- **Cross-model set operations refuse encrypted arms.** An arm of
  `union_as` / `union_all_as` / `intersect_as` / `except_as` that projects a
  column encrypted at rest, or uses one in its filter or ordering, is refused
  with `DjogiError::ProtectedOperand` before any SQL: the combined rows
  decode as the target type, so equal arity could carry ciphertext into
  another type's decoder.

- **`select_related` resolves children of any key type.** The joined-row
  decoder probed a child's key as `Option<i64>`, so a child keyed by
  `RanjId` (UUID), `Serial` or a custom key failed the probe and silently
  decoded as absent in release builds. It now probes `Option<Child::Pk>`:
  SQL `NULL` is a join miss, and a probe that cannot decode is a decode
  error rather than a missing child.

- **Visages present encrypted fields explicitly.** Exposing a field
  encrypted at rest in a visage scope without a per-scope presentation codec
  is now a compile error (use a masking codec, or `Identity` to reveal the
  plaintext deliberately); previously the visage cloned the decrypted value
  into a public, serializable field. Visage querysets now decode such a
  field's stored ciphertext under the model's storage identity before
  presenting it — they failed to decode it before — so a queried visage
  equals the in-memory conversion. The field's `{Visage}Fields` accessor
  returns the restricted `EncryptedField` handle regardless of codec, visage
  terminals validate their filter and ordering against encrypted columns,
  and a visage with an encrypted field prints it as `<redacted>` in `Debug`.
  Embedding a full model that stores an encrypted column
  (`expose(scope -> Model)`) is a compile error on the relation field; embed
  one of its visages instead.

- **Presentation codec errors carry no codec content.**
  `VisageError::PresentationCodec` now holds a value-free
  `failure: PresentationFailure` instead of the boxed codec error: a built-in
  keyed codec's configuration error is kept (`BuiltIn`), and any other
  codec's error is reduced to its type name (`Codec { error_type }`), since a
  codec's error can quote the protected value it was presenting. Both the
  in-memory `TryFrom<&Model>` conversion and visage row decoding map errors
  this way, through a library function that keeps a codec with an
  uninhabited error type free of unreachable-code warnings.

- **Whole-row exports refuse encrypted columns.** `as_mvt` / `as_geobuf`
  terminals validate the queryset and annotation operands and refuse a model
  that projects a column encrypted at rest — the export would export its
  ciphertext — with `DjogiError::ProtectedOperand` before the `none()`
  short-circuit. `OperandUse` gains `RowExport`.

- **Closure tables validate their key columns.** `materialize_closure` and
  closure-pair joins refuse a closure key column encrypted at rest — on the
  closure model or on a registered model of the table an overridden
  `ClosureModel::table` names — with `DjogiError::ProtectedOperand`.
  `materialize_closure` now validates its closure model before the
  empty-`roots` return, so a misconfigured model fails for every input.

- **Filter clauses validate their column.** `FilterClause::from_lookup` (and
  the hidden parts path the generated filter builders use) panics when the
  column is not a plain SQL identifier, matching the generated field
  handles, instead of emitting the string into SQL text unchecked.

- **Update assignments carry their model.** `UpdateAssignment` is now
  `UpdateAssignment<M>` and `IntoAssignments` is `IntoAssignments<M>`;
  `QuerySet::update`, `bulk_update` and `bulk_update_insecurely` accept only
  assignments built from the updated model's own fields. An assignment built
  from another model's field with a matching column name and value type —
  for example a plain `Vec<u8>` column writing raw bytes into an encrypted
  `BYTEA` column — no longer compiles. Code naming the type spells the model:
  `Vec::<UpdateAssignment<Post>>::new()`.

### Fixed

- **A transaction whose failed statement was handled no longer reports a
  commit.** PostgreSQL aborts a transaction at its first failed statement
  and turns the `COMMIT` that ends it into a rollback without an error, so
  `atomic()`, `atomic_with()` and `DjogiContext::commit` returned success —
  and ran their on-commit callbacks — after a closure handled a database
  error and returned `Ok`. The commit now checks the transaction first: an
  aborted one is rolled back, its callbacks are discarded, and the commit
  returns the server's `25P02` error. Run a statement that may fail inside
  a nested `atomic()`. `DjogiContext::commit` also closes its connection
  instead of returning it to the pool when the commit fails with the
  session's state unknown or is cancelled. A context built with
  `DjogiContext::from_connection` needs an open transaction: on a
  connection with none, `commit` returns `Ok` without having committed
  anything.

- **Generated code names standard items by full path.** Model descriptors
  emitted bare `None` / `Some`, `#[derive(DjogiEnum)]` bare `Ok` / `Err`,
  `#[djogi_test]` a bare `Err`, `#[djogi::main]` a relative `std::` path,
  and generated filters, joined-row checks, app checks and JSONB schema
  docs the `matches!`, `assert!`, `concat!` and `stringify!` macros by
  their bare names. A module that declared or imported an item of the same
  name — for example by glob-importing an enum with a `None` variant —
  failed to compile `#[model]`. All of them are now fully qualified. An
  enum or primary-key type still needs the standard `Box` in scope, since
  its `ToSql` impl comes from the driver's `to_sql_checked!` macro (#514).

- **`select_related` joins the child's own table.** The `LEFT JOIN` named
  the table string carried by the relation path while the joined child's
  columns were classified from the child model's storage, so a path whose
  string disagreed with its target type was validated against one relation
  and rendered against another. The join now names the child model's
  table. A joined terminal also refuses — with `DjogiError::Validation`,
  before any SQL — a child alias (`rel_<source column>`) longer than the 63
  bytes PostgreSQL keeps of an identifier, or one spelled like the parent's
  table, which PostgreSQL could not tell apart.

- **Writes of `#[model(events)]` models commit with their events.** A write
  ran the mutation, the outbox insert, the notification and its hooks'
  statements as separate commits on a pool-backed context, and inside a
  transaction a caller that caught a failure after the mutation — a payload
  that failed to build, an outbox insert the database rejected, a hook
  error — could still commit the mutation without its event. Every write
  method of an events model (`create`, `save`, `delete`,
  `update_returning_pair`, `delete_returning`, `create_or_find`,
  `bulk_create`, `bulk_upsert` and their `_insecurely` variants) now runs
  in
  a framework-owned transaction on a pool-backed context, or a savepoint
  inside a transaction, so the write and its events commit together or not
  at all; inside a transaction a failed write rolls back to its own
  savepoint and the caller's other writes stay committable. `save`
  rehydrates the caller's value only after the whole write succeeded, so a
  failed save keeps its changes and dirty flags for a retry, and on-commit
  callbacks registered by an events model's hooks run when the write's own
  transaction commits instead of being dropped on a pool-backed context. A
  hook that handles a failed statement fails the write with `25P02`; inside
  an enclosing transaction the write's savepoint cannot be released, so
  that transaction fails as well (#514).

- **Set-based writes of events models publish or refuse.** A count-only
  queryset `update(...).execute(ctx)` (and the generated `bulk_update`),
  a queryset `delete` and `delete_returning` changed rows of an events
  model without publishing any event. For an events model the update now
  returns every changed row and publishes one `Save` event per returned
  image, and both deletes publish one `Delete` event per deleted row's
  snapshot, each in the event write scope; the count terminals still
  return the row count. `INSERT ... SELECT`, `MERGE` and
  `materialize_closure`, which return no row an event could be built from,
  refuse a target that publishes events with the new
  `DjogiError::EventWriteUnsupported` before any SQL or empty-source
  short-circuit (#514).

- **Event policy is the table's storage owner's.** A proxy shares its
  owner's table and outbox but decided events by its own attributes: a
  proxy without `events` wrote an events owner's rows without publishing,
  a proxy with its own `events` built payloads the owner's exclusions did
  not shape, and set-based statements into a proxy target slipped past the
  owner's refusal. A proxy can no longer declare `#[model(events)]` or
  `#[field(outbox = "...")]` (compile errors), and when its storage owner
  publishes events every write through it — `create`, `create_with_id`,
  `create_or_find`, `save`, `delete`, `update_returning_pair`,
  `delete_returning`, the bulk methods and every `_insecurely` variant,
  queryset `update`, `execute_returning_pairs`, `delete` and
  `delete_returning` — fails with the new `DjogiError::ProxyEventWrite`
  before any SQL, hook, tenant statement or empty-input return, while
  `INSERT ... SELECT`, `MERGE` and `materialize_closure` into it fail with
  `DjogiError::EventWriteUnsupported` naming the owner. Reads through the
  proxy are unaffected, and a proxy's cache refresh now reads the delete
  tombstones its owner publishes into the table's outbox; write through
  the owner (#514).

- **The `_insecurely` bulk writes publish events.** `bulk_create_insecurely`
  and `bulk_upsert_insecurely` on an events model wrote no outbox rows at
  all. They now publish exactly what `bulk_create` and `bulk_upsert` do —
  one `Create` / `Save` event per returned row — in the same event scope
  (#514).

- **`create_with_id` returns the stored row on conflict and publishes its
  event.** A resubmission that hit `ON CONFLICT (id) DO NOTHING` returned
  the caller's own value with the id filled in, so the returned fields —
  for an encrypted field, the second caller's plaintext — were never what
  the database held; and an events model published no event even for the
  insert. The conflict now returns the stored row, read the way `get`
  reads it (`DjogiError::NotFound` when the context cannot read it), and
  an events model publishes one `Create` event for the insert and none for
  a conflict (#514).

- **Delete events carry the deleted row.** `delete` on an events model
  published the caller's copy — possibly stale, or for a row that no longer
  existed — and ignored the affected-row count; `delete_returning`
  published the caller's copy after `before_delete` mutations, which never
  reached the database. Both now publish the row their `DELETE … RETURNING`
  removed, and a `delete` that matches no row publishes nothing (#514).

- Transactional outbox payloads no longer copy encrypted-at-rest fields.
  The payload of an `#[model(events)]` model was the serialized decoded
  row, so every `save`, `delete`, `*_returning`, and bulk write of a model
  with a `#[field(protected(codec = "..."))]` field wrote that field's
  plaintext into `<table>_outbox` even though the primary table stored
  ciphertext. Such a model's payload is now projected column by column:
  each column that is neither encrypted nor `outbox = "ignore"` is
  serialized on its own under its canonical column name, encrypted columns
  are never read, and the model's own `Serialize` impl is never called — so
  serde renames, flattening, or a hand-written impl that aliases, nests,
  keys, fails with or panics on the decrypted value cannot reach the
  payload, and the model need not implement `Serialize`. Models without
  encrypted fields keep their serialized-row payload (#514).

- `Model::create`, `create_with_id`, and `create_or_find` now encrypt
  `#[field(protected(codec = "..."))]` fields. They bound the plaintext, so
  inserting a model with an encrypted field failed with
  `WrongType { postgres: Bytea, rust: String }` — and `get_or_create`,
  `update_or_create`, and `create_insecurely` inherited the failure — while
  `save` and the bulk methods already encrypted. Every write and read path now
  resolves the codec and its `(model, column)` authenticated-data pair through
  one shared binding. Encrypted columns are also rejected where randomized
  ciphertext can never match: as a `#[model(idempotency_key = "...")]`
  (compile error) and as a `bulk_upsert` / `bulk_upsert_insecurely` conflict
  column (`DjogiError::Validation`) (#514).

- `#[model]` now rejects, at compile time, every role that needs Postgres to
  compare, order, search, constrain, or compute the stored value of a
  `#[field(protected(codec = "..."))]` field, because that value is freshly
  randomized ciphertext. These combinations previously compiled and silently
  malfunctioned — for example a `unique` constraint that never rejected a
  duplicate, a `tenant_key` row-level security policy that matched no row, or
  a `domain` / `max_length` that was silently dropped. Rejected: the field
  attributes `unique`, `index`, `check`, `domain`, `max_length`, `default`,
  `generated`, `version`, and `sequence_within`; relation (`ForeignKey` /
  `OneToOneField`) fields; and the model attributes `tenant_key`,
  `watermark_field`, `fts` sources, `indexes(...)` key columns,
  `exclusion(...)` elements, and proxy `default_order` keys and
  `default_filter` value comparisons (`is_null` / `is_not_null` stay
  allowed). Each error points at the offending attribute and explains why
  (#514).

- Encrypted-at-rest columns now authenticate under their table's storage
  owner, so a proxy and its parent read each other's ciphertext. The codec's
  identity was the declaring struct's name, so a proxy
  (`#[model(proxy_for = Parent)]`) and its parent addressed the same bytes
  under different identities and could not decrypt each other's writes.
  Every `#[model]` now emits its storage owner (itself, or a proxy chain's
  root), table, and per-column at-rest classification as compile-time
  constants, and a proxy fails to compile when its table differs from its
  parent's or a column it declares is missing on the parent, has a different
  at-rest codec (for example an encrypted column mapped as plain `Vec<u8>`,
  which could read ciphertext and write arbitrary bytes), or — when
  encrypted — different nullability. Ordinary models keep their existing
  identity, so stored ciphertext is unaffected (#514).

- `Model::descriptor()` returns the model's own descriptor instead of the
  first registered descriptor with the same type name, and two distinct
  models registering the same Rust type name are rejected even when they
  share a table: when a `DjogiPool` is built (new
  `DjogiError::StorageIdentity`) and when migrations project the registered
  models. Proxy parents, chains, tables, and at-rest columns are validated at
  the same points, and so is table ownership: two non-proxy models that map
  one table are refused (`StorageIdentityError::SharedTable`) whatever their
  apps and those apps' database targets — generated SQL names tables
  unqualified and a context reaches every model's table on the database its
  pool connects to, so apps never partitioned the physical table — and so is
  a model that maps an events model's `<table>_outbox` table
  (`StorageIdentityError::OutboxTableCollision`). A project that declared
  one table name in two apps must rename one table or make one model a
  proxy. A proxy's parent is recorded as the model its `proxy_for` type
  resolves to, so an import alias, a type alias or an aliased proxy names
  the same parent; `proxy_for = Self`, or the proxy's own type name, is
  refused at the attribute (#514).

- Migration snapshots now record each encrypted column's storage identity
  (`ColumnSchema::codec_identity`: owning model and column), and the differ
  refuses — as an unsupported change, before any migration is written — to
  rename an encrypted column or to change the identity of one, which is what
  renaming the owning struct does even when no SQL changes. Either would leave
  every stored value undecryptable — including for a model moved between
  apps in the same change: a moved table is now diffed column by column
  against its prior bucket's copy, `renamed_from` resolved, exactly as a
  table that kept its bucket, so a move combined with a rename of an
  encrypted column or of its owning model is refused, and the moved
  table's other column changes reach the migration instead of being
  skipped while the snapshot recorded them. A primary key change of the
  moved model reaches it too, and is refused beside the move like any other
  change composed with a primary key change (#588). A table rename alone is
  still allowed.
  Live-migration classification sees the same refusal (`OfflineOnly`).
  A snapshot written by an earlier release holds no identity and must adopt
  it explicitly before the next compose (see "Snapshots without recorded
  encrypted-column identities must adopt them explicitly"); the field is
  omitted from plaintext columns, so their serialized form is unchanged
  (#514).

- A model moved to another app and back was diffed against the entry the
  first move left behind in the old app's snapshot: compose added an applied
  column again, lost a column's drop, and could miss that the stored values
  of an encrypted column use another identity. Compose now refuses when both
  snapshots list the table, describe it differently and the entry of the app
  it joins does not record the move, and names the outdated file and the
  entries to replace or delete. It also refuses while the entry of the app
  the model left records another identity for an encrypted column (#514,
  #652).

- A `DJOGI_FIELD_CODEC_KEY_*` variable that is set but is not valid Unicode is
  now reported as a malformed key at startup. It was treated as absent, so a
  broken highest key left new values encrypted under the next lower one
  (#514).

- Test support: `djogi::testing::stored_ciphertext_for_test` reads the stored
  bytes of an encrypted column without decoding them, so tests can
  authenticate ciphertext under the expected identity without declaring a
  writable plain-bytes model over the table (#514).

- The compile-time checks on encrypted-at-rest fields now resolve names the
  way Postgres resolves the SQL they are emitted into. An unquoted reference
  matches case-insensitively, so a differently cased spelling (`TOKEN`) can no
  longer slip an encrypted column past them into a `tenant_key`, `fts` source,
  index key, exclusion operand, or proxy `default_order` / `default_filter`;
  a double-quoted exclusion operand (`"token"`) matches its exact spelling. A
  field naming an encrypted column as its `sequence_within` parent is
  rejected. Index-key and exclusion diagnostics now point at the offending
  column or element. `default = "NULL"` on a nullable encrypted field and an
  encrypted covering `include` column of an index are accepted, since
  neither compares stored values (#514).

- **Security: attribute SQL that only names an encrypted column is a compile
  error.** A `#[derived]` entry with `sql = "token"` put the ciphertext of an
  encrypted column into a serializable visage, and its `rust` expression the
  plaintext, without the presentation codec `expose(...)` requires; a
  `#[computed]` field with the same SQL compared the ciphertext in a query.
  Both are refused, as are a `generated` column, a `type_change_using`
  expression, an index `expr` and an exclusion element that only name such a
  column. The check reads the columns of the table's storage owner, so a
  proxy cannot name a column it does not declare either. It matches names as
  PostgreSQL does and looks through qualifiers, comments, parentheses, casts
  and whole-row references. Any other expression (`encode(token, 'hex')`,
  `coalesce(token, <fallback>)`), a `where` predicate and the `rust` expression
  are not classified and stay the author's responsibility; see "SQL written in
  attributes" in the encrypted-at-rest guide (#514).

- The check that a `#[derived]` entry does not pass a whole `Jsonb` column
  through (`E_DJG_VDF_017`) now matches an unquoted name ignoring case, as
  PostgreSQL does: `sql = "METADATA"` read the column `metadata` and slipped
  past it.

- Proxy `default_filter` and `default_order` references must name a column
  the proxy declares, spelled exactly as declared. Both are lowered to SQL at
  expansion without being compiled, so a typo or an undeclared column
  previously reached the database unchecked. In `default_order` a
  raw-identifier field (`r#type`) names the unprefixed column;
  `default_filter` refuses raw-identifier fields, as before, because its
  SQL text is not read by operand validation.

- `#[field(sequence_within = "...")]` now requires its parent to be another
  field of the model whose type is a non-nullable `ForeignKey<T>`, reported at
  the attribute instead of as a type error in generated code.

- A model whose descriptor cannot be built (an invalid `tree_edge`, index
  declaration, or `default_filter`) now reports only that diagnostic instead
  of a cascade of secondary errors from the items that depend on it.

- Code generated by `#[model]` and `#[derive(DjogiEnum)]` now names the `Sync`
  and `Send` marker traits by full path, so a module that declares its own
  `Sync` trait (or `Vec` type) no longer breaks the generated parameter
  slices and error types.

- A byte or array field declared through the standard vector's full path
  (`std::vec::Vec<u8>`, `::std::vec::Vec<String>`, `alloc::vec::Vec<i64>`,
  with or without a leading `::` on the element path) now maps to the same
  column type as `Vec<T>`. A module that shadows `Vec` previously could not
  declare such fields: the type fell through to the `DjogiSqlType` bound and
  failed to compile.

- Fields declared with a Rust raw identifier (`r#type`, `r#ref`, …) now use
  the unprefixed SQL column (`type`, `ref`) on every generated path — except
  a proxy's `default_filter`, which refuses them. The
  `INSERT` column lists of `create`, `create_with_id`, `create_or_find`,
  `bulk_create`, and `bulk_upsert`, the `bulk_upsert` `EXCLUDED` update list
  and conflict-column allow-list, proxy `default_order` keys, and the
  `idempotency_key` / `sequence_within` lookups spelled the column with the
  `r#` prefix, producing invalid SQL or failing to compile. Every column name,
  bind, and decode is now derived from one validated storage record per field
  (#518).

- `Tracked<Option<T>>` fields whose value is a narrow integer (`i8`, `u8`,
  `u16`, `u32`, `u64`) or an encrypted-at-rest `String` now compile and
  round-trip. Their decoders rebuilt `Option<Tracked<T>>` and their bind paths
  unwrapped the wrong layer. Each field's `Option` / `Tracked` order is
  classified once — `T`, `Option<T>`, `Tracked<T>`, `Option<Tracked<T>>`, or
  `Tracked<Option<T>>` — and every bind, decode, dirty check, and
  `mark_clean` follows it. Any other nesting (`Option<Option<T>>`,
  `Tracked<Tracked<T>>`, …) is now a compile error on the field's type.

- `#[model]` now rejects, at compile time, field and table names that the
  generated SQL could not reference unquoted. Migrations create columns and
  tables with quoted names while queries name them unquoted, so a field named
  after a keyword reserved except as a function or type name (`left`,
  `right`, `join`, `is`, `like`, `natural`, …) compiled but produced invalid
  `INSERT` / `SELECT` text (and `current_schema` read the session schema
  instead of the column), and a name containing an uppercase letter created
  one identifier and queried another. These now fail with a diagnostic on the
  field identifier or table literal (#525).

## [0.1.0-alpha.21] - 2026-12-25

### Breaking

- `#[computed(sql = "...")]` refuses a parameter token such as `$1` at compile
  time. It previously read whichever value the surrounding query bound first.
  To use a value, combine it where the field is used, with `Expr::literal(...)`.
  To write the text `$1`, quote it: `'$1'` (#605).

### Fixed

- Combining queries no longer changes text that looks like a bind placeholder.
  In CTEs, lateral joins, set operations and `as_mvt` / `as_geobuf`, a proxy
  default filter on the text `$10.00` could filter on `$11.00`, and computed
  SQL naming a schema such as `tenant$1` could read `tenant$2`. Numbers above
  4294967295 caused a panic (#605).
- `#[derived(sql = "...")]` accepts names that contain a dollar sign, such as
  `tenant$1.settings`, and text such as `$1` inside an escape string or a nested
  comment. A parameter after an escape string is no longer missed (#605).
- The `#[derived]` checks for `;`, leading keywords, aggregates and windows no
  longer lose text after a name such as `a$b$`, or after a `--` comment ended by
  a carriage return. The `;` and aggregate checks also read escape strings.
- `#[computed]` and `#[derived]` SQL may end in a `--` comment. The comment
  used to swallow the closing parenthesis, so the query failed with a syntax
  error. The closing parenthesis now starts a new line, which shows in the SQL
  text of queries that use these expressions (#605).

## [0.1.0-alpha.20] - 2026-12-24

### Fixed

- `djogi migrations compose` refuses a migration that changes a model's
  primary key kind together with another change in the same app, and lists
  those changes (`ComposeError::UnsupportedDelta`, exit code `2`). Such a
  migration previously applied only the primary key change while recording
  every change as applied, so the database silently lacked the others, and a
  drop composed this way also skipped the `--allow-destructive` check.
  `plan_delta` refuses the same delta with `SqlEmitError::Unsupported`. Compose
  the primary key change and the other changes as separate migrations; the
  migrations guide explains the order to use and how to recover a migration
  composed this way by an earlier release (#574). A model that moves to another
  app and changes its primary key kind in the same compose is not detected yet
  (#588).

## [0.1.0-alpha.19] - 2026-12-23

### Changed

- `RepairError` has two new variants. `Verify(VerifyRunError)` reports a
  failed live-database projection during a snapshot rebuild (#414), and
  `ArtifactIo { path, source }` reports a migration file that could not be
  read (#415). Both were previously flattened into a `LedgerIo` message; the
  original error is now reachable through `Error::source()`. The CLI exits
  with code 1 for both. Code that matched `LedgerIo` for these two failures
  should match the new variants instead.

### Fixed

- `djogi::testing::connect_test_db_as_non_superuser` no longer fails when
  several tests call it at the same time.
- `CteQuerySet::cycle(...)` returns `DjogiError::Validation` when the term
  already has a `CYCLE` clause. The second call used to replace the first
  without an error, so the query tracked only the second call's columns. If
  your code calls it twice on one term, list every column in a single call
  (#453).

## [0.1.0-alpha.18] - 2026-12-22

### Added

- `#[model(...)]` generates `{field}_is_null()` and `{field}_is_not_null()`
  on `{Model}Filter` for every `Option<T>` field. They need no
  `IntoFilterValue` impl on `T`, so columns such as `Option<Jsonb<P>>` can be
  null-checked through the filter struct. A method whose name matches another
  field's setter is not generated; use
  `|f| f.field_name().explicit_pg_predicate().is_null()` for that column (#318).

- Added `migrate::select_migration_records` for read-only comparison of both checksums and lifecycle state in each app stream (#548).
- Added `migrate::fetch_seed_record` to check the status and checksum of a seed without running it or bootstrapping the ledger (#546).

- Nullable fields support `set_optional(Some(value))` and `set_optional(None)`
  in typed bulk updates. A clear operation leaves subsequent bind positions intact.

- `#[djogi_test(before_setup = path)]` accepts an optional synchronous check
  of the test database URL before connecting or allocating a database.

- **Automatic soft-delete default filter:** `objects()` on a
  `#[model(soft_deletable)]` model now excludes `deleted_at IS NOT NULL`
  rows by default — no manual `.not_deleted()` call required. The filter
  composes with proxy `default_filter` scoping, tenant RLS, visages,
  prefetch / `select_related` (a deleted child surfaces as `None` via a
  LEFT JOIN miss), and `in_bulk`. A new searchable
  `objects_including_deleted()` inherent method is the explicit bypass: it
  drops **only** the soft-delete leaf, preserving any proxy default filter
  and tenant RLS (distinct from the tenant `objects_insecurely()`), and
  emits a `tracing::warn!` audit signal on every call. `.not_deleted()`
  remains for explicit re-application on top of a bypass. The new
  `ModelDescriptor::soft_delete_column` field carries the soft-delete
  column name for the relation-composition paths and is invisible to the
  migration differ (behavioral metadata, not schema) (#330).

### Changed

- **CLI packaging:** the `cargo-djogi` crate is removed. `djogi-cli` now
  provides both the `djogi` and `cargo-djogi` executables, so `cargo install
  djogi-cli` provides both the canonical `djogi` command and the
  `cargo djogi` developer wrapper. There is no longer a separate
  `cargo-djogi` package (#417).
- **Upgrading from `cargo-djogi`:** if you have the old standalone `cargo-djogi`
  crate installed, run `cargo uninstall cargo-djogi` before installing `djogi-cli`,
  or use `cargo install --force djogi-cli` to allow the binary replacement (#417).
- **Name shortening:** constraint and index name shortening now embeds the full
  64-bit SipHash-1-3 digest as 16 hex chars (previously the low 32 bits as
  8 hex chars), and the truncation stem is uniformly 46 bytes. This also fixes
  a latent off-by-one where `index_name` and the macro mirror produced 64-byte
  names, one over the Postgres 63-byte limit. Generated names for over-long
  identifiers change; any existing `schema_snapshot.json` containing shortened
  names will report a one-time index/constraint rename on next
  `djogi migrations compose` (#493).
- The crate description, keywords, categories and crate-level documentation
  no longer advertise `axum` / `auth-axum` Cargo features (which have never
  existed), an admin UI, shell bindings, or an automatic audit trail, and no
  longer label Djogi a web framework. The `web-framework` keyword is replaced
  by `postgresql` and the `web-programming` category is dropped, so the
  published metadata describes a Postgres data engine. Djogi's core is
  web-framework-agnostic and has no per-framework features; first-party
  framework adapters, the shell, the admin console, and automatic CRUD history
  are planned (#553).
- Documentation corrections: the README attributes model generation to
  `#[model(...)]` rather than the no-op `#[derive(Model)]` stub, the adoption
  matrix lists the available `DjogiAuth` / `AuthContext` substrate instead of the
  nonexistent `EnvAuth` and `SessionStore`, and the specs and guides no longer
  describe `register_app!`, `App::routes()`, `DjogiAuth::from_request`, or
  `Polygon::with_rings`, none of which exist (`Polygon::with_holes` is the real
  constructor) (#553).
- `djogi shell` is hidden from `djogi --help` and now refuses with exit code 2
  and the message "djogi shell: not available in this release" instead of
  printing a notice and exiting 0. The README and the `djogi-cli` package
  description now identify the interactive shell as unavailable in this
  release (#551).

### Removed

- The Cargo features `outbox-redis`, `outbox-kafka` and `outbox-nats` are no
  longer part of the public feature set. They enabled placeholder publishers
  whose `publish` panicked (`unimplemented!`); the placeholders are now private
  and compiled only under internal, unsupported features, so downstream crates
  cannot call them. Dependents that list the old features now fail at
  dependency resolution; remove the feature. `NotifyPublisher` and the
  `Publisher` trait are unchanged; implement `Publisher` to deliver rows to
  other transports (#551).

### Fixed

- `PreflightReport::minor`, the `detected_minor` field of
  `DjogiError::UnsupportedPostgresVersion` and that error's message now report
  the real minor release. PostgreSQL 10 and later encode `server_version_num`
  as `major * 10000 + minor`, but the preflight discarded the two lowest
  digits, which hold the minor, so it was always reported as `.0`: the report
  for an 18.7 server said minor `0`, and a rejected 17.12 server was described
  as "PostgreSQL 17.0" (#523).
- Field-level indexes on geography columns, such as
  `#[field(index = "spgist")]`, now carry the PostGIS extension dependency and
  are built outside a transaction (`CREATE INDEX CONCURRENTLY`), exactly like
  the implicit spatial index. Previously the projection recorded them with no
  extension dependency and as in-transaction, so a migration creating one
  built the index inside the migration transaction, unlike the implicit
  spatial index. An index already recorded in the applied snapshot with the
  older metadata is the same physical index, so no migration is composed for
  it: the differ, `djogi migrations compose` and the build-time drift check
  treat it as unchanged, the snapshot file is not rewritten, and the next
  migration you apply records the current metadata. Until then — and again
  after a snapshot is rebuilt from the live catalog — removing such an index
  uses the transactional `DROP INDEX` that was recorded. Only the exact older
  metadata on a plain single-column index of a scalar geography column
  qualifies; any other difference still replaces the index. As with the
  implicit spatial index, the down statement of a migration that creates a
  concurrent index is `DROP INDEX CONCURRENTLY`, which `djogi migrations
  rollback` refuses to run; roll such a migration back through the library
  entry point `djogi::migrate::rollback_plan` (#494).
- `djogi migrations compose` now refuses a delta that drops and re-adds an
  index of the same name when the new index builds outside a transaction. The
  create is planned before the drop, so it would fail on the existing name,
  and the steps that ran before it may already have committed. Compose the
  change as two migrations (remove the index and apply, then add it back) or
  give the new index a different name. Replacements that build inside a
  transaction are unchanged, and the check runs before any file, including
  the bootstrap migration, is written. Ordering of same-name replacements in
  general is tracked in #567.
- `cargo djogi <subcommand>` no longer forwards the subcommand name that Cargo
  inserts when it runs `cargo-djogi`. The adopter-linked `djogi` binary
  previously received a leading `djogi` argument and refused every invocation
  as an unknown subcommand. Supported direct invocations of `cargo-djogi`
  remain unchanged (#551).

- Schema verification and migration preflight report D610 when a column is
  missing its inline UNIQUE constraint. PostgreSQL-generated alternate names
  still receive the existing advisory check (#539).

- Test, seed and maintenance database routing now validates the destination
  before connecting. Non-routing options are preserved and database command
  diagnostics omit connection strings. Use one PostgreSQL host for
  derived connections. Set `CRUD_LOG_URL` explicitly if the application
  uses a multi-host URL and requires an audit database.

- Migration verification now recognizes PostGIS type modifier spacing and matching single-column UNIQUE constraints. Independent indexes and spatial type changes still report drift.

- fix(#468): the geography index classifiers in the `#[model]` macro
  (`is_geography_field_type`, `is_geopoint_type`, `is_geography_type`) now strip
  transparent `Tracked<_>` wrappers (alongside the existing `Option<_>`
  stripping) via `unwrap_schema_type` before matching the geometry type name.
  Previously, dirty-tracked geometry columns typed `Tracked<GeoPoint>`,
  `Option<Tracked<GeoPoint>>`, or `Tracked<Option<GeoPoint>>` were classified as
  non-geography and received a default BTree index instead of the correct GiST
  index, silently breaking spatial operators on those columns. This mirrors the
  same `Tracked<_>`-strip fix applied to the JSONB classifiers in #312. A new
  compile-pass spatial fixture verifies `#[field(index)]` on a `Tracked<GeoPoint>`
  field expands cleanly, and a new spatial integration assertion verifies the
  emitted descriptor classifies such a field as a GiST index rather than BTree.

- fix(#468): the migration projection layer no longer emits a duplicate
  field-level synthetic index (`_idx`) alongside the implicit spatial index
  (`_gix`) for geography columns that carry `#[field(index)]`. Previously,
  geography fields with an explicit `index` annotation would produce two GiST
  indexes on the same column: the implicit `_gix` (with correct PostGIS
  extension metadata) and a synthetic `_idx` (without PostGIS metadata),
  causing `CREATE INDEX` to fail at migration time. The fix suppresses the
  field-level synthetic when the column is a geography type and a covering
  single-column GiST index already exists in the descriptor's index list.
  Covers all wrapper nestings (`GeoPoint`, `Option<GeoPoint>`,
  `Tracked<GeoPoint>`, `Option<Tracked<GeoPoint>>`, `Tracked<Option<GeoPoint>>`).
  SP-GiST annotations on geography columns (`#[field(index = "spgist")]`) are
  unaffected — the suppression only applies to implicit-GiST fields. The gap
  that explicit geography field-level indexes (SP-GiST and any other non-GiST
  annotation) inherited no PostGIS extension metadata is fixed under #494
  above.

- fix(#312): the E_DJG_VDF_017 guard that rejects `Jsonb<T>` storage columns
  in visage `#[derived]` fields now strips transparent `Tracked<_>` wrappers
  (alongside the existing `Option<_>` stripping) before testing for `Jsonb<T>`.
  Previously, fields typed as `Tracked<Jsonb<T>>`, `Option<Tracked<Jsonb<T>>>`,
  or `Tracked<Option<Jsonb<T>>>` were silently accepted as passthrough derivations,
  potentially leaking admin-audience subfields to narrower audiences. The
  `is_gin_compatible_type` GIN-index classifier and `is_jsonb_type` descriptor
  classifier receive the same fix. Three new compile-fail fixtures verify the
  guard fires for all three wrapper permutations; one compile-pass fixture
  verifies canonical narrowing still compiles.

### Security

- EWKB decoding for `LineString`, `Polygon`, `MultiPoint`, `MultiLineString`
  and `MultiPolygon` now validates every element count against the bytes that
  remain, and reserves storage fallibly, before decoding the elements. A buffer
  whose header declared up to about 4.29 billion points, rings or members could
  previously make a decoder request tens of gigabytes at once (panicking or
  aborting the process); such buffers are now rejected with
  `GeoError::MalformedEwkb`. Valid geometries decode exactly as before (#507).

## [0.1.0-alpha.17] - 2026-06-15

### Added

- feat(#442): typed CTE query builder — `QuerySet::with` and
  `QuerySet::with_recursive` compose `WITH` / `WITH RECURSIVE` preambles;
  `CteQuerySet<M>` exposes `from_cte`, `filter`, `order_by`, `limit`,
  `offset`, `cycle`, `exclude_cycle_rows`, and typed terminal methods
  (`fetch_all`, `first`, `count`, `exists`). `RecursiveArm<M>` builds
  self-referential recursive terms with a typed join edge.

### Fixed

- fix(#424): `djogi migrations verify` no longer emits contradictory D601/D602
  diagnostics for auto-generated `{parent}_outbox` tables of named-app models.
  Outbox tables are now scoped with their parent model's bucket during verify
  bucket projection. `migrate::naming::outbox_table_name` is the single source
  of truth for the `{parent}_outbox` naming convention across projection,
  verify, runtime outbox writes, and refresh polling.

## [0.1.0-alpha.15] - 2026-06-13

### Added

- feat(#355): wire `djogi migrations rollback` CLI dispatcher with
  `--to`, `--dry-run`, and `--allow-data-loss --reason`; the command
  executes committed down SQL, maps refusal/runtime exits to the shared
  migration CLI contract, and re-projects the bucket snapshot from the
  live database after committed rollback work.

### Changed

- migration: `rollback_plan` now refuses before execution when the
  applied ledger row and the current committed migration files drift on
  either checksum side.

### Fixed

- migration: `LossyRollbackPolicy::Allow { reason }` now preserves the
  operator-supplied reason even for file-derived rollback plans with no
  in-memory lossy markers, so the rolled-back ledger note keeps the
  audit trail promised by the public API.
- docs: remove stale deferral claims for the available migration CLI
  surface (`apply`, `verify`, `repair`, `baseline`, `rollback`, and
  `db reset`) across roadmap/spec/guide pages.
- breaking: `RollbackError::DownStatementFailed` now carries
  `live_db_committed`, and `RollbackError` exposes
  `live_db_committed()` so callers can rebuild derived state after
  post-commit rollback failures or attempted non-transactional down
  statements.
- breaking: `RollbackError` gains `ChecksumDrift { side, ledger,
  on_disk, .. }` plus the exported `RollbackChecksumSide` tag; callers
  with exhaustive matches must add the new arm. This guard assumes the
  harmonized committed-SQL checksum domain introduced in the #421 line.
- breaking: `RollbackError::Runner` changed from the tuple variant
  `Runner(RunnerError)` to the struct variant `Runner { source,
  live_db_committed }`; callers that constructed or matched it
  positionally must switch to the named-field form.

## [0.1.0-alpha.14] - 2026-06-13

### Added

- migrations: add default-on apply-time drift verification for real
  `djogi migrations apply`. Previously-applied buckets now refuse before any
  migration SQL runs when the recorded snapshot is missing or when
  error-severity drift is detected against the live catalog. `--fake` remains
  exempt and does not read the snapshot file.
- docs: add the drift-detection integration guide and wire the apply-time gate
  into the migration and configuration specs.

### Changed

- migrate API: re-export the new `DriftBaseline` enum and add
  `RunnerError::DriftDetected`, `RunnerError::DriftBaselineMissing`, and
  `RunnerError::DriftPreflightFailed` for the apply-time gate.

### Breaking

- `RunnerCtx` now requires `drift_baseline: DriftBaseline`. Real apply should
  pass the recorded snapshot state; callers that deliberately manage or skip
  verification must now say so explicitly with `DriftBaseline::Disabled`.

## [0.1.0-alpha.13] - 2026-06-13

### Added

- migration: add `canonical_fallback_replay_plan` for fallback replay plans.
- migration: no-sidecar replay fallback now uses canonical reconstruction of composed fragments so fallback-side checksums are computed from executable statements before runner verification.

### Changed

- migration: fallback replay and repair now compare against committed canonical checksum domains (`checksum_up` and `checksum_down`) derived from composed fragment SQL.

### Fixed

- migration: classify `RunnerError` outcomes for `djogi migrations apply` so
  operator-actionable refusals exit with code `2` (including out-of-order
  rejects under `Reject` policy), while retryable runtime failures remain at
  code `1`; `djogi migrations baseline` shares the same mapper.
- docs: update migration apply and fake-apply exit-code documentation in
  spec/guide guidance to match the unified mapping.
- operators: clarify the parity/reconciliation transition for fallback rows: composed legacy rows now normalize both checksum sides when repaired, and legacy hand-authored (`non-composed`) rows may stay parity-clean on `checksum_up` while exposing `checksum_down` reconciliation through `repair checksum-drift` before rollback gate #355 consumes it.

## [0.1.0-alpha.12] - 2026-06-11

### Added

- migration: `RepairError::Runner` wraps runner-level failures surfaced
  during repair — node-identity binding on the pinned resume session, the
  leaf-identity pre-check, and strict-replay plan materialization —
  preserving the full `Error::source()` chain (the underlying Postgres
  error is no longer flattened into a `LedgerIo` string). Downstream
  exhaustive matches on `RepairError` must add an arm; the CLI classifies
  it as exit 1 (retryable), unchanged from the previous behavior of every
  affected path.

### Fixed

- docs: `materialize_execution_plan` doc comment now correctly describes the
  helper as crate-internal.

## [0.1.0-alpha.11] - 2026-06-10

### Added

- migration: cross-app FK ordering within one database — same-version pending
  slices (one compose run) now apply in the dependency order recorded in each
  pending plan's `depends_on` list, derived at compose time from cross-app
  foreign-key targets. Ties break alphabetically by app label for determinism.
- migration: cross-app FK cycles are rejected at compose time with an error
  naming the participating apps; `djogi migrations compose` exits with code 2
  for this operator-actionable refusal.
- migration: `PendingLoadError::UnsupportedFormatVersion` now gives direction-
  aware recovery hints — stale pending files (found version lower than expected)
  prompt recompose; future files (found version higher than expected) prompt a
  djogi upgrade.

### Changed

- migration: pending JSON format version bumped from `"1"` to `"2"` — the new
  `depends_on` field is required; stale format-`"1"` files after upgrade are
  rejected with the version-mismatch error and must be recomposed.
- `ComposeError` is now `#[non_exhaustive]` — downstream exhaustive matches
  must add a `_` catch-all arm.

## [0.1.0-alpha.10] - 2026-06-08

### Changed

- Removed build-milestone scaffolding tokens from test function names, assertion
  string literals, fixture file names, and SQL migration comments across
  `djogi-cli/tests/`, `tests/integration/`, and `tests/internal/`.
- Reblessed `lihaaf` compile-fixture `.stderr` snapshots to align with the
  current stable Rust toolchain's diagnostic format.

## [0.1.0-alpha.9] - 2026-06-02

### Added

- feat(#381,#386): Phase Zero node identity hardening — production/cluster Phase 0 bootstrap installs HeeRanjID schema/functions without node seed or database-level GUC defaults; explicit `--single-node-dev` provisions node 1 after identity-free Phase 0 SQL succeeds. Migration CLI commands (`apply`, `baseline`, `reset`, `resume-partial`) support `--node-id <id>` and `--single-node-dev` flags. Shared Phase 0 artifact preflight allows only identity-free replay-current artifacts before replay or record paths (apply, rollback, fake apply, reset replay, repair resume, CLI cleanup); seed-capable runtime helper SQL and non-runtime top-level HeeRanjID seed-table mutations (`INSERT`/`UPDATE`/`DELETE`, CTE-led data mutations, `MERGE INTO`, `COPY ... FROM`) are refused for replay. Attune remains identity-free and refuses seed-capable, seed-DML non-runtime, ambiguous, or generated-stale Phase 0 files only for Record/Squash `--apply`. Runtime application pools remain caller-owned via `post_connect` and do NOT read `HEER_NODE_ID`.

### Changed

- migration: Phase 0 bootstrap SQL no longer contains literal `ALTER DATABASE` GUC defaults; production node identity is runner-owned through per-session binding on the pinned migration connection
- migration: selected-node reset (`--node-id` / `HEER_NODE_ID`) refuses before destructive operations because drop/create removes the old `heer_nodes` registration

## [0.1.0-alpha.8] - 2026-06-01

### Changed

- docs: rewrote the README to be adopter-facing and capability-oriented — it now describes what this release provides rather than the build chronology, and all repository links are absolute so they resolve from the crates.io rendering
- docs: `djogi-macros` and `djogi-cli` now publish distinct crates.io landing pages describing each crate's role, instead of sharing the workspace README
- docs: removed dev-process scaffolding (phase/cluster references, review-round and model-finding provenance) from the published crate surface — source comments, doc-comments rendered on docs.rs, diagnostic strings, and `Cargo.toml` comments now read in timeless, behavior-oriented terms; internal test and compile-fixture names were likewise made descriptive

## [0.1.0-alpha.7] - 2026-05-31

### Added

- feat(#370): adopter-linked CLI and `DescriptorProvider` boundary — adopters can drive `djogi` CLI subcommands against their own crate's models through a linked `DescriptorProvider`

## [0.1.0-alpha.6] - 2026-05-30

### Added

- feat(#369): first-class `Vec<u8>` / BYTEA model field support — `pub bytes: Vec<u8>` and `Option<Vec<u8>>` compile in `#[model]` structs; migration compose emits `BYTEA`

### Fixed

- doc: remove stale BYTEA example from `Custom` variant doc (now has its own first-class variant)
- test: add `bytea_field_sql_type_displays_as_upper_bytea` display pin test, matching the Inet/Cidr/Macaddr convention

## [0.1.0-alpha.5] - 2026-05-30

### Added

- feat(#354): wire `djogi migrations baseline` CLI dispatcher — projects live DB schema into a baseline ledger row + snapshot for existing-DB adoption

### Fixed

- fix(baseline): SnapshotPersistFailed maps to exit 2 (post-ledger-insert; retry hits VersionAlreadyApplied)
- fix(baseline): AdvisoryUnlockReturnedFalse maps to exit 2 (session-pinning correctness, matches repair family)
- doc(baseline): correct stale baseline description in docs/spec/migrations.md; update exit-code doc in main.rs and migrations.rs

## [0.1.0-alpha.4] - 2026-05-30

### Added

- feat(#353): wire `djogi migrations repair` CLI dispatcher — checksum-drift, partial-apply, resume-partial, snapshot-rebuild subcommands

### Fixed

- fix(repair): route all four repair commands to the correct per-database URL (--database flag was ignored for connection; always connected to main app DB)
- fix(repair): compute_checksum_from_disk now uses canonical fragment-level checksum domain (consistent with compose and reset; strips header and label comments before hashing)
- fix(repair): expose compute_committed_sql_checksum and compute_committed_down_sql_checksum as public API from djogi::migrate
- doc(repair): correct --app help text for checksum-drift (defaults to global bucket, not "first registered app")

## [0.1.0-alpha.3] - 2026-05-30

### Fixed

- fix(bypass): add is_identifier_byte; close $-boundary false-match in match_keyword_at (all 4 call sites: BEGIN open, END close, nested BEGIN, CASE)
- fix(bypass): extend skip_whitespace_and_match to skip -- and /* */ comments between BEGIN and ATOMIC
- test(pin): strengthen raw_ddl_begin_atomic_pin assertion; add to CI curated raw-SQL lane

## [0.1.0-alpha.2] - 2026-05-30

### Fixed

- fix(live_migrate): remove misplaced check_no_active_plan guard from run_plan; wire into compose_live_plans (CLASS A)
- fix(live_migrate): fix pool-vs-connection context confusion in daemon backfill resume; add failure persistence via record_failure (CLASS B)
- fix(live_migrate): thread allow_destructive/justify into executor; require --justify for finalize; add --allow-destructive/--justify to resume (CLASS C)
- fix(live_migrate): persist step progress via update_step_index; promote completed plans to Complete; add StepKind::as_db_str (CLASS D)

## [0.1.0-alpha.1] - 2026-05-30

### Added

- `djogi migrations verify` CLI subcommand — compares `schema_snapshot.json` against the live database catalog and reports diagnostics. Exits 0 on clean, 1 on drift or runtime error, 2 on unsupported Postgres version. Supports `--strict` to upgrade out-of-order migration warnings (D622) to errors. Read-only; does not acquire the workspace lock.
- `djogi::migrate::verify_bucket` — new library entry point for bucket-scoped verification. Uses inventory-driven app-label filtering so each `(database, app)` bucket is compared only against its own live tables, not the full `public` catalog.

### Fixed

- `djogi migrations verify` — per-database context routing: each bucket now connects to its own database target (`main`, `crud_log`, `event_log`, or user-defined) rather than always using the app database URL.
- `djogi migrations verify/status/attune` — exit code 2 (Postgres version below support floor) was incorrectly returned as exit code 1. Now correctly returns exit 2 for PG < 18, consistent with all other migration subcommands.
- `djogi migrations verify` — missing snapshot for a bucket with declared models now exits 1 with an actionable message; previously returned exit 0 (unverified state read as clean).
- `djogi migrations verify` — orphaned on-disk snapshots (apps removed from inventory) are now included in the verification pass and surface as D601 drift rather than being silently skipped.

### Added

- **Typed JSONB path cast dispatch** (closes djogi#161). Added
  `JsonbSqlCast` — a closed, non-exhaustive enum of every Postgres cast
  suffix `JsonbPathRef<M, V>` can apply — and the
  `IntoFilterValue::jsonb_sql_cast() -> Option<JsonbSqlCast>` trait
  method. Wrapper types now delegate JSONB path cast metadata to their
  inner SQL value type instead of silently falling back to text
  comparison: `primary_key!`-emitted custom PK newtypes delegate to the
  declared inner Rust type, and `ForeignKey<T>` / `OneToOneField<T>`
  delegate to `T::Pk`. A `MyAppId(i64)` field of `Jsonb<Spec>` now emits
  `(specs->>'rank')::int8 > $1` (numeric ordering) rather than the
  pre-fix `(specs->>'rank') > $1` (text ordering, where `'10' < '9'`).
  `u64` is added to the cast table as `::numeric`, matching its
  `FilterValue::Decimal` bind path. `#[jsonb(scalar)]` is added as the
  escape hatch on `#[derive(JsonbSchema)]` for adopter-defined scalar
  field types — the marker is bare-word; it accepts no SQL cast text
  (cast selection still flows through `FieldType: IntoFilterValue`).
- **Transaction retry backoff policy** (djogi#164). Added
  `TransactionRetryBackoff` and `retry_on_conflict_with_backoff` as the
  production sibling to immediate `retry_on_conflict`, with separate defaults
  for lock conflicts vs. `PoolTimeout`, capped exponential delay, configurable
  jitter, and `TransactionRetryBackoff::none()` for sleep-free tests.
- **Typed `INSERT INTO ... SELECT ...` bulk-copy surface** (closes
  djogi#106). `QuerySet<S>::insert_into::<T, _, _>(|target_fields,
  source_fields| vec![...])` returns an inert
  `InsertSelectStmt<S, T>`; `.execute(&mut ctx).await` runs the
  cross-table copy and returns the affected row count. Each column
  mapping (`target.col().copy_from(source.col().as_insert_source())`)
  pins the target column's value type AND the source operand's source
  model identity at compile time via the new
  `InsertSelectSource<S, V>` source-tagged operand and the
  `InsertSelectColumn<S, T>` doubly-tagged mapping. Constants use
  `InsertSelectSource::literal(v)` (polymorphic in `S`, inferred from
  the closure return type); arithmetic composition on
  `InsertSelectSource<S, V: Numeric>` (`+` / `-` / `*` / `/`) preserves
  the source tag. A type-erased mapping (target field as "source"
  operand, or source field as "target" column) is rejected by the
  closure-return inference, not by the runtime emitter — pinned by
  compile-fail fixtures under
  `djogi/tests/compile_fail/insert_select_*`. Target framework columns
  (`id`, `created_at`, `updated_at`) are populated by their DB
  defaults, matching `Model::create`'s contract. Tenant / RLS auto-set
  fires for both target and source. Unsupported source state
  (`prefetch`, `select_related`, `cache`, locks, distinct) is rejected
  at the terminal with `DjogiError::Validation`. Replaces the previous
  bypass-attribute-only path
  (`#[deliberately_bypass_convention_with_raw_sql]` +
  `ctx.raw_execute(...)`) for cross-table archival / migration shapes.
- **Per-scope presentation codecs** (closes djogi#227). Declare
  `#[field(protected(sensitivity = "...", rationale = "...",
  per_scope = { scope = { presentation_codec = C } ... }))]` to
  transform field values when projecting to visage scopes. Infallible
  codecs (`presentation_codec = C`) generate `From<&Model>`; fallible
  codecs (`try_presentation_codec = C`) generate `TryFrom<&Model>`.
  Built-in codecs — `Identity` (no-op), `MaskString` /
  `MaskOptionString` (mask to `[REDACTED]`), `HmacSha256HexString` /
  `HmacSha256HexOptionString` (HMAC-SHA256 hash) — cover common
  sensitive-data patterns. HMAC codecs require the `hmac-codec`
  feature flag and `DJOGI_PRESENTATION_HMAC_KEY` (64 lowercase hex characters) set
  before pool connect; `validate_startup_inventory()` is called
  automatically and surfaces any codec startup failures as
  `DjogiError::PresentationStartup`. Custom visage scopes beyond the four
  built-ins (`Public`, `SelfView`, `Admin`, `Export`) are declared
  via `#[model(visage_scopes(name = Suffix))]`. Test helper:
  `djogi::testing::install_presentation_hmac_key_for_testing(key)`.
  `DjogiPool` is now in `djogi::prelude`.

## [0.1.0-alpha.0] - 2026-05-29

Initial public alpha release. Djogi is a Model-first web framework for Rust: define
your data schema as Rust structs and the framework derives the surrounding data
machinery — ORM, migrations, audit trail, shell bindings, JSONB schema handling,
and (opt-in) an admin console. Djogi is Postgres-only by design and targets
Postgres 18 or later. The HTTP layer is intentionally out of scope; per-framework
integrations are provided behind sub-feature flags so adopters keep whichever Rust web
framework fits their app.

*Correction (#553): the introduction above overstated this release. Shell
bindings, the admin console, and automatic CRUD history were not included, no
per-framework Cargo features exist, and Djogi is a data engine rather than a
web framework. Framework adapters, the shell, the admin console, and automatic
CRUD history are planned.*

### Added

#### Model definition

- `#[model(...)]` attribute macro injects `id`, `created_at`, `updated_at` as
  real struct fields, implements the `Model` trait (`get` / `create` / `save` /
  `delete` / `refresh_from_db`), and emits a typed `ModelDescriptor` collected
  via `inventory` for cross-crate discovery.
- `#[model(table, pk, no_default, tenant_key, events, indexes, fts, app,
  moved_from_app, idempotency_key)]` attribute grammar for table-level options.
- `#[field(...)]` attribute grammar for column-level options including `unique`,
  `index`, `index_method`, `nulls_not_distinct`, `version`, `expose(...)`,
  `outbox`, `sequence_within`, `protect`, and per-field rationale advisories.
- Default primary key is `HeerIdRecencyBiased` — newest-first index scans
  without a secondary descending index. `HeerId`, `RanjId` (UUIDv8), the
  recency-biased variants, and `Serial` are also built-in. Custom primary keys
  (UUIDv4, ULID, Snowflake, bespoke types) plug in through the
  `djogi::primary_key!` declarative macro plus `#[model(pk = X)]`.
- `Tracked<T>` dirty-tracking wrapper emits `UPDATE … SET` clauses only for
  fields that actually changed.

#### Query layer

- Lazy `QuerySet<T>` with a typed `Condition` tree compiled to positional `$n`
  binds — nothing hits the database until a terminal method runs.
- Typed `FieldRef<M, V>` accessors with `eq` / `ne` / `gt` / `gte` / `lt` /
  `lte` / `in_list` / `contains` / `starts_with` / and the rest of the
  predicate family.
- Terminal reads — `fetch_all`, `fetch_one`, `first`, `count`, `exists`,
  `in_bulk`, plus pagination, ordering, `DISTINCT` / `DISTINCT ON`.
- Programmatic `{Model}Filter` builder and `filter_struct` for shell or
  dynamic-query use cases.
- Cursor-backed `QuerySet::stream` and `stream_with_fetch_size` terminals for
  large-result iteration without materializing every row.
- Typed set operations between same-model `QuerySet<T>`s —
  `QuerySet::union` / `union_all` / `intersect` / `except` produce a typed
  `SetOpQuerySet<T>` whose `fetch_all` / `first` / `count` terminals emit
  parenthesised `(LEFT) <OP> (RIGHT)` SQL with renumbered positional binds.
  Outer `ORDER BY` / `LIMIT` / `OFFSET` apply to the combined result;
  per-arm `ORDER BY` / `LIMIT` / `DISTINCT` ride inside each arm's parens
  per Postgres rules. Chained (`a.union(b).intersect(c)`) and nested
  composition work through the sealed `IntoSetOpArm<T>` trait; arms
  carrying `.prefetch(...)`, `.select_related(...)`, locks, or `.cache(...)`
  surface a typed `DjogiError::SetOpArmInvalid` at the terminal before
  any SQL is issued.
- Raw SQL escape hatches on `DjogiContext` — `raw_query`, `raw_fetch_one`,
  `raw_scalar`, `raw_execute`, and `raw_stream` — always available alongside
  the typed surface.

#### Expressions and aggregates

- Typed `Expr<T>` IR covering arithmetic, field-vs-field comparisons,
  `CASE WHEN`, `EXISTS`, and correlated subqueries via typed
  `OuterRef<M, V>`.
- Aggregates — `count`, `sum`, `avg`, `min`, `max` — with `FILTER (WHERE …)`
  tails, plus `array_agg`, `json_agg`, `string_agg`, `bool_and`, `bool_or`.
- `.annotate(...)` accepts both window aggregates (`OVER ()` on ungrouped
  querysets) and grouped aggregates (`GROUP BY` on grouped querysets).
- Three-stage grouped-aggregation type-state — `QuerySet<T>` →
  `GroupedQuerySet<T, K>` → `GroupedAnnotatedQuerySet<T, K, A>` — with
  `group_by` / `rollup` / `cube` / `group_by_sets` entry points and a
  `.having(|k, a| …)` predicate slot.

#### Relations

- `ForeignKey<T>` and `OneToOneField<T>` with `OnDelete` cascade policies
  (`Restrict` default; opt-in `Cascade` / `SetNull` / `SetDefault` /
  `Protect` / `DoNothing`).
- Explicit eager loading — `prefetch(relation)` (two-query, N+1-safe) and
  `select_related(relation)` (single-round-trip `LEFT JOIN`); typed
  `{Model}Related` selectors.
- Reverse-accessor macros — `reverse_one_to_many!` and `reverse_one_to_one!` —
  emit ergonomic inherent methods on the parent.
- Explicit-through `ManyToMany<Target>` with `add_related` / `remove_related` /
  `related` and the `many_to_many!` macro for stamping each direction.

#### Field types

- `Jsonb<T>` with typed schemas, unknown-field preservation across saves, flat
  `path::<V>("dot.path")` access, and a `#[derive(JsonbSchema)]` typed
  deep-path tree with method-style accessors.
- `Vec<V>` array fields with native Postgres operators — `contains`,
  `contained_by`, `overlap`, `len`.
- `#[derive(DjogiEnum)]` typed Postgres enum codec with `#[djogi_enum(name)]`
  Postgres-type binding.
- Full-text search via `#[model(fts)]` — typed `TsVector` / `TsQuery` columns
  with materialized GIN indexes.
- Spatial types behind the `spatial` feature — `GeoPoint`, `LineString`,
  `Polygon`, `MultiPoint`, `MultiLineString`, `MultiPolygon` — all SRID 4326
  geography with manual EWKB codecs and zero new runtime dependencies.
- Spatial query surface — `within_km`, `order_by_distance` (with deterministic
  PK tiebreak), `bounded_by` (GiST-indexable bbox prefilter), `distance_to`
  (first-class `Expr<f64>`), and shape predicates `contains` / `intersects` /
  `touches` / `within`.
- Three spatial grouping entry points — `group_by_region` /
  `count_by_region` (geography-native `ST_Covers` join),
  `cluster_by_proximity` (DBSCAN), and `bucket_by_cell` (geohash precision
  bucketing).

#### Transactions and write paths

- `DjogiContext` unified execution container — pool-backed or
  transaction-backed — threads through every CRUD and queryset method.
- `atomic(executor, |ctx| async { … })` panic-safe transaction scope with
  Postgres savepoints for nested calls and FIFO `on_commit` callback drain at
  the outermost commit.
- `save(&mut self)` rehydrates the row from `RETURNING *` so trigger-driven
  column writes and `updated_at` become visible without an extra fetch.
- `#[field(version)]` optimistic locking surfaces conflicts as
  `DjogiError::LockConflict`.
- Row locks — `select_for_update`, `nowait`, `skip_locked`.
- `DjogiError::is_transient()` classification plus
  `retry_on_conflict(ctx, attempts, closure)` for retry loops over transient
  failures.
- Bulk write paths — `bulk_create`, `bulk_update`, `bulk_upsert`,
  `get_or_create`, `update_or_create`, `create_or_find`,
  `bulk_upsert_by_descriptor`.
- Scoped per-parent sequence numbering via
  `#[field(sequence_within = "parent_fk")]`.
- Transactional outbox via `#[model(events)]` — every `create` / `save` /
  `delete` inside a `DjogiContext` scope appends to a paired outbox table;
  outbox worker primitives, exponential-backoff retry, a `Publisher` trait,
  and a `pg_notify`-backed reference publisher are provided behind feature flags.

#### Authentication and multi-tenancy

- Pluggable `DjogiAuth` trait — object-safe, not sealed, so `Arc<dyn DjogiAuth>`
  works at runtime and third-party providers stay first-class.
- Value-typed `AuthContext { user_id, tenant_id, scopes, ext }` with builder
  methods and scope helpers.
- `DjogiContext::with_auth` consuming builder plus `set_auth` mutating form for
  use inside `atomic()` closures; nested-atomic auth-state snapshot/restore
  guarantees rollback semantics.
- `PasswordHash` typed column with transparent codec and an Argon2id hasher
  behind the `auth-argon2` feature flag — constant-time `verify` returns
  `bool` so timing leaks stay shut.
- Multi-tenancy via `#[model(tenant_key = "...")]` — emits Postgres RLS
  policies and binds them to a per-context tenant id; every CRUD or queryset
  op auto-issues `set_config('app.tenant_id', …, true)` before execution.

#### Visages

- Per-`#[model]` projection types — `{Model}Public`, `{Model}SelfView`,
  `{Model}Admin`, `{Model}Export` — derived automatically with unconditional
  `serde::Serialize` / `Deserialize` and field-level opt-in via
  `#[field(expose(...))]`.
- `expose(...)` grammar covering scalar form, relation form
  (`expose(public = "PeerVisage")`), and `->` traversals (ID-only, narrow
  peer, full-struct with nested exposure).
- Uniform peer `TryFrom<&Source>` conversion via the stdlib `From` blanket
  plus an `Infallible → VisageError` bridge — one call site for both scalar
  and relation peers.
- First-class visage query surface — every visage gets its own `filter(...)`
  entry, `{Visage}Fields` accessor type, SELECT-narrowing emission (only the
  exposed columns hit the wire), and compile-time FK / reverse-FK / M2M
  boundary enforcement via the sealed `DjogiVisageOf<M>` trait.

#### Apps subsystem

- `djogi::apps! { #[app(database = "main")] pub struct Vehicles; }` macro
  registers application boundaries; `#[model(app = Vehicles)]` binds models to
  apps via type paths (not string labels).
- `AppRegistry::all()` runtime registry keyed on `(database, label)` identity
  with a synthetic global bucket for unbound models.
- Lifecycle markers — `#[app(renamed_from = "old")]` and `#[app(tombstone)]` —
  with compile-time guards against active models on tombstoned apps and a
  `#[model(moved_from_app = OldApp)]` migration helper.
- `AppRegistry::cross_app_edges()` and `cross_app_cycles()` walk the FK graph
  for cross-app referential integrity audits.

#### Migrations

- Descriptor-driven differ — every model's `ModelDescriptor` projects into a
  `MigrationShape`; the differ compares the projected shape against the
  committed schema snapshot and produces a typed `MigrationPlan`.
- Classification ladder — `NoOp`, `Additive`, `Reversible`, `Destructive`,
  `Lossy`, `Unsupported`, `PkTypeFlip` — with severity ordering and
  `LossyRollbackPolicy::Allow { reason }` opt-in for lossy rollbacks.
- Online-safety classification dimension — `OnlineSafe`,
  `FastLockDestructiveGuarded`, `ExpandContract`, `OfflineOnly` — layered on
  top of severity so live-row impact is visible at plan time.
- `IndexSpec` v3 contract covers unique constraints vs unique indexes,
  expression-target indexes, partial indexes, covering (`INCLUDE`) indexes,
  `NULLS NOT DISTINCT`, `CONCURRENTLY`, and required Postgres extensions —
  all surfaced through `#[field(unique, index, …)]` and
  `#[model(indexes(...))]`.
- EXCLUSION constraints (`#[model(exclusions(...))]`) and stored generated
  columns (`#[field(generated = "expr")]`) at the descriptor and snapshot
  layer.
- Live-migration substrate — backfill engine with chunk-loop SQL pattern,
  plan resume, daemon-mode runner, and protected-data audit hooks via
  `#[field(protect = "...")]`.
- Schema snapshots — `migrations/<database>/<app>/schema_snapshot.json`
  written atomically after every transactional segment commits.
- Build-time drift detection — `build.rs` reads `target/djogi_models.json`,
  diffs against the committed snapshot, and emits `cargo:warning=` lines
  classified into Outcome 1–4 (no migrations are written automatically).

#### CLI

- `cargo djogi migrations compose [--name] [--allow-destructive]
  [--force-overwrite]` — emits `V<14-digit-ts>__<slug>.sql` plus `.down.sql`
  per `(database, app)` bucket.
- `cargo djogi migrations status` — read-only ledger inspection.
- `cargo djogi migrations attune [<git-target>] [--apply] [--record-ledger]
  [--squash --from <ver>]` — three-mode reconciliation (DiffOnly / Record /
  Squash).
- `cargo djogi db reset --yes [--maintenance-database <name>]` — triple-gated
  on localhost, non-production, and explicit `--yes`. Logging databases
  survive.
- `cargo djogi db seed [--database <name>]` — idempotent via
  `djogi_seed_runs` ledger.
- `cargo djogi docs [--output <path>]` — byte-deterministic Markdown reference
  for every registered `#[model]`.

#### Substrate and tooling

- `tokio-postgres` + `deadpool-postgres` + `postgres-types` substrate —
  `DjogiPool` wraps the deadpool surface; `DjogiContext` dispatches over
  pool-backed and transaction-backed connections without leaking which is in
  use.
- `#[djogi::djogi_test]` integration-test harness — per-test ephemeral
  Postgres database, HeeRanjID schema install, default-node seed,
  `heer.node_id` setup, and optional `extensions = [...]` provisioning, all
  with zero per-test boilerplate.
- `#[djogi_test(sync_models = [Model1, Model2])]` materializes the listed
  models without ledger / advisory-lock / classification gating and routes
  through the same projection pipeline the production runner uses.
- Workspace-lock primitive — `WorkspaceGuard` typed witness — keeps two
  concurrent runners from racing on the same `migrations/` tree.

### Security

- Row-level security via `#[model(tenant_key = "...")]` — emits Postgres RLS
  policies, binds them to `set_config('app.tenant_id', …, true)` issued by
  every CRUD and queryset op, and tracks the applied tenant id per context so
  auth changes mid-transaction re-issue `SET LOCAL` correctly.
- Searchable opt-out — `_insecurely()` suffix methods on tenant-keyed models
  emit `tracing::warn!` with `#[track_caller]`-captured caller location and
  internally issue `SET LOCAL row_security = off`. Invocations are
  grep-able in production logs.
- Password hashing via `PasswordHash` typed column behind the `auth-argon2`
  feature — Argon2id with reasonable defaults; constant-time `verify`
  returns `bool` to prevent timing leaks; empty PHC sentinel always rejects.
- Audit trail via the transactional outbox (`#[model(events)]`) — every
  `create` / `save` / `delete` inside a `DjogiContext` scope appends a typed
  payload to the paired outbox table atomically with the data write, so
  audit rows can never desync from the underlying state.
- Field-level protected-data attributes — `#[field(protect = "...")]` and the
  `phf`-backed `field_codec` registry — wire sensitive columns into the
  live-migration substrate's protected-data audit path.

[Unreleased]: https://github.com/TarunvirBains/djogi/compare/v0.1.0-alpha.27...HEAD
[0.1.0-alpha.27]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.27
[0.1.0-alpha.26]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.26
[0.1.0-alpha.25]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.25
[0.1.0-alpha.24]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.24
[0.1.0-alpha.21]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.21
[0.1.0-alpha.18]: https://github.com/TarunvirBains/djogi/releases/tag/v0.1.0-alpha.18
