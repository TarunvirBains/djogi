> [Back to README](../../README.md) | [All Specs](./index.md)

# Raw SQL Escape Hatches

Raw SQL in djogi is treated culturally the way `unsafe` is in Rust: not
banned, but always conscious. The typed surface is the default path. Every
reach for raw SQL walks through the verbose attribute and the justification.
Friction is the design.

This spec is the contract for the raw SQL bypass harness. Implementation
commits that change raw SQL, pool access, direct driver access, pin tests, or
the bypass validator must update this file before changing code.

## 1. Forbidden ordinary-test APIs

Ordinary integration tests under `tests/integration/` and
`djogi-cli/tests/integration/` must not call these APIs directly:

- `raw_query`
- `raw_rows`
- `raw_fetch_one`
- `raw_scalar`
- `raw_execute`
- `raw_ddl`
- `raw_stream`
- `raw_stream_with_fetch_size`
- `raw_pool`
- `raw_conn`
- `raw_with_client`
- `pool()`
- `conn()`
- `with_client`
- `batch_execute`
- `__query_all_for_macros`
- `__query_one_for_macros`
- `__query_opt_for_macros`
- `__execute_for_macros`
- direct `tokio_postgres::*` access

This repository's tests also may not manually reference `djogi::__bypass` or
`::djogi::__bypass`. Tests use the bypass attribute so the use site remains
auditable.

## 2. RawAccessExt

The raw methods move from ordinary `DjogiContext` inherent methods onto a
sealed extension trait:

```rust
pub trait RawAccessExt: sealed::Sealed {
    async fn raw_query<T>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<T>, DjogiError>
    where
        T: FromPgRow;

    async fn raw_rows(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<tokio_postgres::Row>, DjogiError>;

    async fn raw_fetch_one<T>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, DjogiError>
    where
        T: FromPgRow;

    async fn raw_scalar<T>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, DjogiError>
    where
        T: FromSqlOwned;

    async fn raw_execute(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, DjogiError>;

    async fn raw_ddl(&mut self, sql: &str) -> Result<(), DjogiError>;

    async fn raw_stream<'ctx>(
        &'ctx mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<RawCursorStream<'ctx>, DjogiError>;

    async fn raw_stream_with_fetch_size<'ctx>(
        &'ctx mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        fetch_size: u32,
    ) -> Result<RawCursorStream<'ctx>, DjogiError>;
}
```

Pool-level escape hatches are also extension-trait gated through
`RawPoolAccessExt`, covering `raw_pool`, `raw_conn`, and `raw_with_client`
access needed by pin tests and rare framework-level helpers.

The traits are sealed so downstream crates cannot implement the raw surface
for their own types. The module is public but hidden from rustdoc as
`djogi::__bypass`, giving sibling crates and deliberate adopters a conscious
opt-out path while keeping ordinary docs focused on the typed surface.

## 3. Bypass attribute

Tests and adopter-side helpers unlock raw SQL by decorating the enclosing item:

```rust
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#234): citext column needs case-insensitive equality;
// QuerySet does not expose LOWER(col) equality yet.
async fn my_test(mut ctx: DjogiContext) {
    let rows = ctx.raw_query::<MyRow>("SELECT ...", &[]).await?;
}
```

The macro injects the hidden bypass traits into the decorated item. Adopter
code must not import `djogi::__bypass` directly; use the bypass attribute plus
an adjacent `// JUSTIFICATION ...` comment instead.

When stacked with `#[djogi::djogi_test]`, the bypass attribute is the outer
attribute so the raw imports land in the test body before `djogi_test` rewrites
that body:

```rust
#[djogi::deliberately_bypass_convention_with_raw_sql]
#[djogi::djogi_test(sync_models = [Vehicle])]
// JUSTIFICATION (PIN): exercises raw_query itself.
async fn raw_query_pin(mut ctx: DjogiContext) {
    // ...
}
```

The attribute may decorate functions, inline modules, or impl blocks. It must
not decorate a file-loaded module such as `mod raw_helpers;`; put the attribute
inside that module instead.

## 4. JUSTIFICATION comments

Every bypass attribute under `tests/` must have a syntactically attached
ordinary line comment:

```rust
// JUSTIFICATION (djogi#234): explain the typed-surface gap.
```

The issue number is djogi's tracker, not the adopter application's tracker.
Reaching for raw SQL signals a gap in djogi's typed surface, and that gap
belongs to djogi to fix. If the raw SQL is needed only for an adopter's private
schema, file the narrowest upstream issue that explains the missing framework
capability, or use `JUSTIFICATION (PIN)` only for pin tests that exercise the
raw API itself.

Pin tests use this form:

```rust
// JUSTIFICATION (PIN): exercises raw_execute itself.
```

Attachment is syntactic, not proximity-based. Doc comments and other outer
attributes may sit in the attribute stack, but only ordinary `// JUSTIFICATION`
comments satisfy the harness.

## 5. Pin tests

Pin tests live under `tests/pin/` and are selected as explicit test targets.
They prove the raw APIs themselves still work while keeping ordinary integration
tests on the typed surface. The intended structure is one pin test per raw API:

- `raw_query_pin`
- `raw_rows_pin`
- `raw_fetch_one_pin`
- `raw_scalar_pin`
- `raw_execute_pin`
- `raw_ddl_pin`
- `raw_stream_pin`
- `raw_stream_with_fetch_size_pin`
- a pool-access pin covering `raw_pool` and `raw_conn`

Each pin test uses the bypass attribute and a `JUSTIFICATION (PIN)` comment.

Compile-fail examples live under `tests/compile_fail/raw_sql/`. They prove that
ordinary tests cannot reach raw methods, pool access, or direct driver access
without the sanctioned unlock.

## 6. Xtask validators

The harness has no runtime grep gate. Enforcement is split across the type
system, clippy, and xtask validators.

Local checks:

```bash
cargo xtask check-justifications
cargo xtask check-test-surface
```

`check-justifications` validates bypass attributes under test roots. It rejects
missing `JUSTIFICATION` comments, detached comments, malformed issue forms, and
conditional bypass attributes hidden behind `cfg_attr`.

`check-test-surface` scans ordinary workspace integration-test roots for raw
methods, pool escapes, direct driver calls, and source-level `djogi::__bypass`
references. It does not scan internal framework source or examples.

Raw SQL that is itself the behavior under test lives in explicit internal
framework targets under `tests/internal/` and `djogi-cli/tests/internal/`.
Each raw wrapper module carries the bypass attribute plus a `JUSTIFICATION
(djogi#133)` comment. Ordinary integration roots stay on typed/public Djogi
APIs and remain inside `check-test-surface`'s zero-raw ratchet.

## 7. Workspace raw callers

Internal framework callers do not use the bypass attribute. They import the
hidden extension traits explicitly and keep the raw dependency visible at the
top of the module:

```rust
use crate::__bypass::RawAccessExt as DjogiRawAccessExt;
use crate::__bypass::RawPoolAccessExt as DjogiRawPoolAccessExt;
```

Sibling workspace crates and examples should follow the same public bypass
contract as adopters: decorate the enclosing item with
`#[djogi::deliberately_bypass_convention_with_raw_sql]` and explain the gap in
an adjacent `// JUSTIFICATION ...` comment. Direct hidden-trait imports are
reserved for framework-internal modules.

## 8. Migration philosophy

Raw SQL is not banned. It is deliberately loud. Djogi will not provide a fluent
`ctx.raw().execute(...)` shortcut or a `RawSqlBuilder`. Ordinary tests exercise
`Model::create`, `Model::save`, `Model::delete`, `Model::objects()`,
`djogi::transaction::atomic`, and `#[djogi::djogi_test(sync_models = [...])]`.

Every escape hatch must make reviewers ask why the typed surface is not enough.
That question is the point of the harness.

## 9. Connection lifecycle — dirty-by-default

The pool-backed raw methods on `RawAccessExt` (`raw_query`, `raw_rows`,
`raw_fetch_one`, `raw_scalar`, `raw_execute`, `raw_ddl`) acquire a pooled
connection through the framework's execution helpers. Each pool checkout is
wrapped in a dirty-by-default guard that mirrors `DjogiPool::with_client`:

- **Clean exit (`Ok`).** The connection returns to the pool the normal way;
  the next checkout reuses it.
- **Dirty exit (`Err`, panic, future cancellation).** The connection is
  detached via `deadpool_postgres::Object::take` and dropped immediately.
  The pool will create a fresh physical connection on the next demand.

This is required because djogi runs its pools with
`deadpool_postgres::RecyclingMethod::Fast`, which only checks `is_closed()`
on return — it does NOT issue `ROLLBACK`, `RESET ALL`, or `DISCARD ALL`.
Without the dirty-exit detach, a bypassed `raw_execute` that runs
`SET ROLE`, `SET search_path`, advisory lock acquisition, manual
`BEGIN`/`COMMIT`, `LISTEN`/`UNLISTEN`, or any other session-state mutation
and then errors or panics would leak that state to the next checkout — a
real auth/tenant/session-state hazard for multi-tenant deployments.

The trade-off is one extra physical connection per dirty exit. This is the
right cost to pay for the guarantee.

### Post-query decode dirty-exit

`raw_query`, `raw_fetch_one`, and `raw_scalar` perform framework-side
decoding after the underlying SQL returns. A pathological mix — server-side
mutation in the SQL plus a column type the caller's `T` cannot decode — can
produce an SQL `Ok` paired with a decode `Err`. Example:

```rust,ignore
let _: i32 = ctx
    .raw_scalar("SELECT set_config('application_name', 'poisoned', false)", &[])
    .await?;
```

The SQL succeeds and mutates the session GUC; `set_config` returns text, so
`try_get_scalar::<i32>` then fails. The decode is routed through the same
pool guard via `query_all_with` / `query_opt_with`, so the `Err` arms the
guard for detach and the poisoned connection is closed before the next
checkout sees it. Adopters do not need to reason about this case
explicitly — it is covered by the dirty-by-default lifecycle.

### Adopter contract

The dirty-by-default guard fires on `Err` / panic / cancellation paths
only. On the **clean-exit path**, session state mutated by an `Ok` raw
call still leaves the connection non-default when it returns to the
pool.

When the context is already transaction-backed, Djogi now refuses the most
dangerous session-scoped statement heads before SQL reaches Postgres. The
preflight applies to `raw_query`, `raw_rows`, `raw_fetch_one`,
`raw_scalar`, `raw_execute`, and `raw_ddl`, and returns
`DjogiError::SessionStatementDisallowedInTransaction { statement }` for:

- plain `SET`
- `RESET`
- `DISCARD`
- `LISTEN`
- `UNLISTEN`
- `PREPARE`
- `DEALLOCATE`

`SET LOCAL ...`, `SET CONSTRAINTS ...`, and `SET TRANSACTION ...` remain
allowed. For `raw_ddl`, the preflight scans real top-level statements while
respecting comments, quoted strings, dollar-quoted bodies, and
`BEGIN ATOMIC ... END` compound-statement boundaries; empty or trivia-only
batches pass through.

Transaction-control statements are also refused with
`DjogiError::RawTransactionControlDisallowedInTransaction { statement }`:

- `BEGIN` / `START TRANSACTION` (but **not** `BEGIN ATOMIC` — see below)
- `COMMIT` / `COMMIT WORK` / `COMMIT TRANSACTION`
- `ROLLBACK` (plain, `WORK`, `TRANSACTION`, and `TO savepoint`)
- `END` / `ABORT` / `END WORK` / `END TRANSACTION`
- `SAVEPOINT`
- `RELEASE SAVEPOINT` / bare `RELEASE`

`BEGIN ATOMIC ... END` is **not** refused. It is the SQL-standard
compound-statement delimiter used in `LANGUAGE SQL` function bodies, not a
transaction-control statement, so it carries none of the bookkeeping hazards
described below. The scanner tracks `BEGIN ATOMIC ... END` depth — including
`CASE ... END` nesting inside the block — so internal semicolons are not split
and the closing `END` is not misclassified as transaction control. Postgres
rejects a bare top-level `BEGIN ATOMIC` outside a function body, so a malformed
unterminated block cannot smuggle a trailing `COMMIT` past this guard (the
`raw_ddl` pin test asserts that rejection empirically). Bare `BEGIN` — and
`BEGIN WORK` / `BEGIN TRANSACTION` — remain refused.

These are refused because they bypass framework bookkeeping: on_commit
callback drain, rollback cleanup, and savepoint depth synchronization.
Attempting to nest, end, or checkpoint a transaction from inside raw SQL
would leave Djogi's internal state inconsistent with the actual connection
state, potentially causing silent data loss or phantom errors on the next
checkout. The `raw_stream` / `raw_stream_with_fetch_size` entrypoints
already require an active transaction and do not run this classifier —
their cursor-based protocol is inherently transaction-bound.

Adopters who run session-state-affecting raw SQL on the clean path must wrap
the call in `djogi::transaction::atomic(...)` **and** either:

- use a TRANSACTION-LOCAL form so a `COMMIT` or `ROLLBACK` clears the
  state automatically — `SET LOCAL key = value` instead of `SET key =
  value`, `set_config(name, value, true)` instead of
  `set_config(name, value, false)`, `pg_advisory_xact_lock(...)` instead
  of `pg_advisory_lock(...)`, etc.; or
- explicitly reset / unlock / `UNLISTEN` / `DEALLOCATE` the
  session-level mutation on **every non-cancel exit** of the closure —
  before returning `Ok`, in every error branch, and in any panic
  recovery. `atomic()` will NOT do this cleanup for you on `Err` /
  panic; the next paragraph explains why.

`atomic()` is a transaction guard, not a session-state reset guard. Its
`ROLLBACK` path on `Err` / panic only unwinds TRANSACTION-SCOPED state
(row writes, sequence allocations, `SET LOCAL`,
`set_config(_, _, true)`, `pg_advisory_xact_lock`). SESSION-scoped
state survives both clean `COMMIT` and `ROLLBACK`: session advisory
locks explicitly ignore transaction rollback per Postgres semantics,
plain `SET` / `SET ROLE` / `SET search_path` are reset by `ROLLBACK`
only when the same transaction issued them, and `LISTEN` / prepared
statements bypass transactional rollback entirely.

Two worked examples:

- A `SET search_path = 'audit'` inside an `atomic()` closure that
  returns `Ok` commits but the new `search_path` survives `COMMIT` and
  rides the connection back to the pool.
- A `pg_advisory_lock(424242)` acquired inside an `atomic()` closure
  that subsequently returns `Err` is NOT released by `ROLLBACK`; the
  next pool checkout can still see the lock held and would have to call
  `pg_advisory_unlock(424242)` (which `atomic()` will not do for you).

Adopters must choose transaction-local forms or run explicit reset on
every non-cancel exit for the contract to hold.

#### `atomic()` cancellation and nested poison

Top-level `atomic()` cancellation no longer recycles an open transaction.
If the `atomic()` future is dropped mid-execution (for example by
`tokio::time::timeout`), Djogi's dirty-drop guard detaches the physical
connection instead of returning a still-open transaction to the pool.

Nested cancellation remains fail-closed rather than auto-healed. If a nested
`atomic()` future is dropped before savepoint cleanup can run, the outer
transaction is marked poisoned. Framework-owned helpers then reject further
work with `DjogiError::TransactionPoisoned`, and `commit` rolls the outer
transaction back instead of committing it. In that state `raw_conn()` also
returns `None`, so raw callers cannot keep tunneling through a poisoned
transaction handle.

Cursors, `COPY` streams, and other multi-round-trip protocol operations
should go through `RawPoolAccessExt::raw_with_client`. Its `WithClientGuard`
bounds the protocol exchange to a single checkout and applies the same
dirty-detach on dirty exit.

## 10. Pool public surface and COPY/streaming boundary

The public pool surface for v0.1 is:

- `DjogiPool::builder(url, wait_timeout, connection_headroom)` for `max_size`,
  `on_oversize` and per-physical-connection `post_connect` setup.
- `DjogiPool::status()` for a Djogi-owned snapshot of pool counters.
- `RawPoolAccessExt::raw_with_client` for the rare driver-level operations
  that cannot be represented by `DjogiContext`.

`raw_with_client` is the canonical public route for `COPY FROM STDIN`,
`COPY TO STDOUT`, server-side cursor protocol work, cold-start
`CREATE EXTENSION`, and third-party helpers that require a
`&tokio_postgres::Client`. These use cases stay behind the explicit raw
bypass attribute and `JUSTIFICATION` comment. A typed `Model::copy_from` or
`QuerySet::stream` wrapper would be new typed API surface and requires a
separate design amendment; it is not implied by the pool builder surface.

Tracking issue: [djogi#162](https://github.com/TarunvirBains/djogi/issues/162).
