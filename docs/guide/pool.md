> [Back to README](../../README.md) | [All Guides](./index.md)

# Connection Pool — DjogiPool

`DjogiPool` is the framework's Postgres connection pool. It wraps
`deadpool_postgres::Pool` with:

- a required wait timeout, so that no checkout waits without a limit;
- a required connection headroom, and a check of the pool's size against the
  connection limits of the database;
- a `post_connect` hook for per-physical-connection setup;
- a config-driven entry point that reads the environment and `Djogi.toml`.

For the rare cases where a closure needs a raw `&mut
tokio_postgres::Client` — `COPY FROM STDIN` / `COPY TO STDOUT`,
one-time DDL like `CREATE EXTENSION` at cold-start, or bridging
into third-party crates that take `&tokio_postgres::Client`
directly — the pool exposes an explicit raw-driver bypass through
the sealed [`RawPoolAccessExt::raw_with_client`](#raw-client-escape-hatch--raw_with_client)
trait. This is the same opt-in bypass pattern Djogi uses for
`raw_query` / `raw_execute` on `DjogiContext`; see the
[raw SQL escape hatches spec](../spec/raw-sql-escape-hatches.md)
for the broader contract.

This guide covers the `DjogiPool` public surface — the builder API,
the `post_connect` hook for per-physical-connection setup, and the
`raw_with_client` raw-driver bypass. For the broader context —
`DjogiContext`, transactions, raw queries — see the
[Transactions guide](./transactions.md) and the
[Getting Started guide](./getting-started.md).

> **Status — public pool surface.** `DjogiPool::connect`, `DjogiPool::builder`,
> `DjogiPool::from_database_config`, `PoolSettings`, `DjogiPool::status`,
> `DjogiPool::connection_limits`, `DjogiPool::limit_warning`,
> `djogi::pg::limits::connection_report` and the explicit
> `RawPoolAccessExt::raw_with_client` bypass are the supported public surface.
> COPY, server-side cursors, cold-start DDL, and third-party direct-driver
> integrations intentionally stay behind the raw bypass; no separate typed
> COPY/streaming wrapper is part of this surface.

---

## What you get

```rust
use djogi::pg::pool::DjogiPool;
use std::time::Duration;

// Wait at most 5 seconds, and leave 5 connections to others.
let pool = DjogiPool::builder("postgres://localhost/myapp", Duration::from_secs(5), 5)
    .max_size(20)
    .post_connect(|client| Box::pin(async move {
        client.batch_execute("SET statement_timeout = '5s'").await?;
        Ok(())
    }))
    .build()
    .await?;
```

Two values are arguments because they have no default:

- the **wait timeout**, the longest a task waits for a connection;
- the **connection headroom**, the number of connections, at least 2, that the
  pool leaves free for everything that is not a pool of this process.

Everything else has a default:

- `max_size = 5` (`djogi::pg::pool::DEFAULT_MAX_SIZE`)
- `on_oversize = OnOversize::Error`: a pool that does not fit the database's
  connection limits is refused
- no `post_connect` hook

`DjogiPool::connect(url, wait_timeout, connection_headroom)` is the short form.
It takes the size from `DJOGI_DATABASE_MAX_CONNECTIONS` and the policy from
`DJOGI_DATABASE_ON_OVERSIZE`. It does not read `Djogi.toml`; use
`DjogiPool::from_database_config` for that. `DjogiPool::builder` reads neither
the environment nor a file.

Building a pool connects to the server once to read its connection limits, so a
wrong address or a refused login is reported there (with `on_oversize = "warn"`
it is only logged). It does not check the server's version. Call `check_postgres_version` once at startup to refuse a
server older than PostgreSQL 19 before the application serves requests:

```rust
djogi::pg::preflight::check_postgres_version(&pool).await?;
```

It returns `DjogiError::UnsupportedPostgresVersion` for a server that is too
old. The pool never runs the check itself, so it adds no query to a checkout.

---

## Sizing — `max_size`

`max_size` is the hard cap on physical connections to Postgres.

### How to pick a number

Match the pool to your service's concurrent database-touching tasks,
NOT to your CPU count. A web server handling 200 concurrent requests
that each issue 2-3 sequential queries needs roughly 30-50
connections, not 8. The math:

```
max_size ≈ p99 concurrent requests × queries-per-request × p99 query time
```

The database limits how many connections all clients together may have. Djogi
checks the pools of a process against that limit; see
[Connection limits](#connection-limits).

### Zero is rejected

`max_size(0)` returns `DjogiError::Validation` from `.build()`: a pool of no
connections would make every checkout time out. The error fires at construction
time rather than at the first query. `require_min_size(0)` counts as 1, so
clamping never builds such a pool either.

---

## Bounding the wait

The wait timeout is required. Zero is rejected, and so is a duration too large
to be added to the current time: there is no way to wait forever.

It bounds each stage of a checkout separately, so a checkout that goes through
several stages can take their sum. A stage that runs out returns
`DjogiError::PoolTimeout`, whose `phase` says which one:

- `"wait"`: the pool is at `max_size` and no connection came free. Raise
  `max_size` or stop holding connections across awaits unrelated to the
  database.
- `"create"`: opening a connection did not finish. A network or server problem,
  not pool sizing.
- `"post_connect"`: the `post_connect` hook did not finish.
- `"limits"`: building the pool could not read the database's connection limits
  in time.

The error also carries `waited`, the timeout that ran out, and `last_failure`,
why the last attempt to reach the server failed, when there was an answer. Its
message reads, for example:

```text
pool timeout (wait) after 5s: every connection was in use
```

Pick a value in the range of 1 to 10 seconds: long enough to absorb a burst,
short enough that an overloaded service sheds its queue. It also decides how
long a start waits for a database that is not there.

`PoolTimeout` is **transient** (`is_transient()` is `true`), so the retry
helpers retry it; `retry_on_conflict_with_backoff` waits between attempts.

The wait timeout does not limit queries. Use PostgreSQL's `statement_timeout`
for that, for example in the `post_connect` hook.

---

## Waiting for the server

While building a pool, Djogi repeats the read of the connection limits for as
long as the server is not available, at most for the wait timeout. The same
rule holds for the connections that are not pooled: those of `djogi db reset`,
the test harness and the notification listener.

It tries again when the server refuses because a connection limit is reached
(SQLSTATE `53300`), because it is starting, shutting down or has crashed
(`57P01`, `57P02`, `57P03`), when a connection is lost or cannot be established
(`08001`, `08006`), and on network errors, a failed name lookup among them. It
pauses 250 ms between attempts. Pools of one role that wait for the same database share the
attempts, and each keeps to its own wait.

Every other error is returned at once: a wrong password, a missing database, a
TLS refusal, or a server that does not speak PostgreSQL. With
`on_oversize = "warn"` no failure to read the limits fails the build, these
included: it is logged, and the first checkout reports the problem.

When the wait is over, the error is a `PoolTimeout` with the phase `"limits"`
(or `"create"` for a connection outside a pool) that names the last failure:

```text
pool timeout (limits) after 5s: last failure: <what the server or the network said>
```

A single attempt that hangs, for example on an address that drops packets, uses
up the rest of the wait. `connect_timeout` in the connection URL limits only
opening the network connection, for each address separately. It does not limit a
whole attempt: a server that accepts the connection and then does not answer is
bounded by the wait timeout alone. An orchestrator that restarts a service which does not become ready in
time needs a startup limit longer than the wait timeout.

A checkout from an existing pool makes one attempt. `PoolTimeout` and `53300`
are transient, so the retry helpers repeat them. A lost connection, or one the
network refuses, is a `DjogiError::Db` that is not transient: the caller has to
handle it.

---

## Connection limits

PostgreSQL limits connections for the server (`max_connections` less its
reserved slots), for a database and for a login role (`CONNECTION LIMIT`).
Building a pool reads these limits and checks the pool's `max_size` against the
live pools of this process for the same database:

```text
all pools together     <= min(max_connections - reserved slots, database limit) - headroom
pools of the same role <= role limit - headroom
```

`on_oversize` decides what happens when a pool does not fit:

- `OnOversize::Error` (default) refuses, and the message says what is left and
  what to change.
- `OnOversize::Warn` builds the pool as requested and logs a warning. Nothing is
  enforced, and limits that cannot be read are only logged too: with an
  unreachable server the pool is built unchecked once the wait is over. Use it
  behind a connection pooler such as PgBouncer, where the limits read are the
  server's and not the pooler's, or for an application that must start while the
  database is down.
- `OnOversize::Clamp` builds the pool with the connections that are left and
  logs the size. It refuses when fewer than `require_min_size` are left
  (default 1). The size depends on the order in which pools are built and does
  not grow later, so build long-lived pools first.

Set it with `[database].on_oversize`, `DJOGI_DATABASE_ON_OVERSIZE`
(`error`, `warn` or `clamp`) or `DjogiPoolBuilder::on_oversize`.

What building a pool logged as a warning is also returned by
`pool.limit_warning()`, for programs that collect no `tracing` events. The
`djogi` commands, the outbox relay and the test harness print it to stderr.

**The headroom** must cover everything Djogi cannot see: other instances of the
application, pools for other databases on the same server, `psql`, backups, one
connection for each pool that uses `djogi::notify::subscribe` (the listener is
not part of the pool), and one for a moment when limits are read. The pools that
enforce the budget (`error` and `clamp`) must use the same headroom for one
database while they are alive.

**When the limits are read.** The first pool of a role reads them; later pools
of that role take them from memory while any pool for the database is alive. A
limit that an administrator changes is therefore noticed only once the last
pool is dropped. `djogi::pg::limits::connection_report(&pool)` always asks the
server, and also returns the number of sessions open now.
`pool.connection_limits()` returns what was read when the pool was built.

**Which pools count together.** Pools whose connection URLs name the same
servers and database. The user and the password do not matter for the server's
and the database's limits, which all roles share; a role's limit counts only the
pools of that role. `localhost` and `127.0.0.1` are two different servers here.
A role with higher limits, such as a superuser, must still leave the connections
that the live pools of other roles were checked against.

A pool gives its share back when its last clone is dropped. Building a
replacement before dropping the old pool needs room for both: drop first, or
leave room. Finish open transactions before replacing a pool: a context from
`begin()` holds a connection but no pool, so the old pool's share is given back
while that connection is still open, and the budget can briefly be exceeded.

### A worked example

PostgreSQL allows 100 connections and reserves 3, so an ordinary role can use
97. **One application process**, plus `psql` and backups:
`connection_headroom = 5` is a good production value. The pool may then have up
to 92 connections.

**Several processes** cannot see each other. Each one's headroom must cover
everything that is not itself. Three web instances with `max_connections = 20`
and one outbox relay with 2:

| Process | Others it must leave room for | `connection_headroom` | Budget |
|---|---|---|---|
| each web instance | 2 × 20 (other instances) + 2 (relay) + 5 (operators) | 47 | 97 − 47 = 50, holds 20 |
| relay | 3 × 20 + 5 | 65 | 97 − 65 = 32, holds 2 |

A rolling deployment that starts a fourth instance before stopping one needs 20
more in each headroom: 67 and 85, with budgets of 30 and 12. Both still hold
their pools. A `CONNECTION LIMIT` on each service's role is an alternative that
PostgreSQL enforces itself; Djogi reads it.

Add one connection for each pool that uses `djogi::notify::subscribe`: its
listener is not part of the pool. If each web instance subscribes, the three
listeners use 3 more, so the headrooms become 50 (its own listener, and two
others) and 68.

---

## Per-connection setup — `post_connect`

`.post_connect(closure)` runs once per physical connection. It does
NOT fire on the per-checkout path — exactly the right semantic for
one-time `SET` statements:

```rust
.post_connect(|client| Box::pin(async move {
    client.batch_execute("SET application_name = 'web'").await?;
    client.batch_execute("SET heer.node_id = '1'").await?;
    client.batch_execute("SET heer.ranj_node_id = '1'").await?;
    client.batch_execute("SET statement_timeout = '5s'").await?;
    Ok(())
}))
```

### Why fire-on-create-only

If the hook fired on every checkout, it would conflict with
`DjogiContext::set_tenant`'s transaction-local
`set_config('app.tenant_id', $1, true)`. The transaction-local pattern
expects a clean session at the start of every transaction. Per-
checkout reset is intentionally NOT exposed in v0.1.0.

### When the hook errors

A closure that returns `Err` aborts the originating `pool.get()` (or
`raw_with_client` checkout). Deadpool discards the connection and the
caller sees `DjogiError::Db` whose message starts with
`post_connect:`. Hook errors are typically a missing GUC or a
permissions issue — fail loudly at startup rather than silently.

### The closure signature

```rust
F: for<'a> Fn(
        &'a mut tokio_postgres::Client,
    ) -> Pin<Box<dyn Future<Output = Result<(), DjogiError>> + Send + 'a>>
    + Send + Sync + 'static
```

Inline `Box::pin(async move { ... })` blocks satisfy the bound
directly. The closure is stored behind an `Arc`, so a single hook is
shared across all physical connections without per-create
allocation.

---

## Raw-client escape hatch — `raw_with_client`

`pool.raw_with_client(closure)` borrows a `&mut tokio_postgres::Client`
for the closure's lifetime. It is the **explicit raw-driver bypass**
on the pool: the inherent `DjogiPool::with_client` method is
`pub(crate)` (internal substrate uses it directly), and adopter code
reaches the same behaviour through the sealed
[`RawPoolAccessExt::raw_with_client`](../spec/raw-sql-escape-hatches.md)
trait. Do not import `djogi::__bypass` directly; decorate the enclosing item
with `#[djogi::deliberately_bypass_convention_with_raw_sql]` and an adjacent
`// JUSTIFICATION ...` comment so the bypass macro injects the hidden trait.

Use `raw_with_client` for operations that genuinely cannot route
through `DjogiContext`:

- `COPY FROM STDIN` / `COPY TO STDOUT` and other binary-protocol
  features.
- Server-side cursors driven via the driver API.
- `CREATE EXTENSION` and other one-time DDL at cold-start /
  bootstrap.
- Bridging into third-party crates that take a
  `&tokio_postgres::Client` directly (e.g. installing HeeRanjID's
  schema, third-party migration helpers).

```rust
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#234): one-time extension bootstrap requires direct driver DDL.
async fn install_postgis(pool: &DjogiPool) -> djogi::Result<()> {
    pool.raw_with_client(|client| Box::pin(async move {
        client
            .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis")
            .await?;
        Ok(())
    })).await?;
    Ok(())
}
```

COPY uses the same public bypass. Keep the full protocol exchange inside
the closure so the pool guard can return the connection on success or
detach it on error/cancellation:

```rust
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#66): COPY IN needs tokio-postgres' binary protocol.
async fn copy_payloads(pool: &DjogiPool) -> djogi::Result<()> {
    pool.raw_with_client(|client| Box::pin(async move {
        let sink = client
            .copy_in("COPY payloads (id, body) FROM STDIN BINARY")
            .await?;
        let writer = tokio_postgres::binary_copy::BinaryCopyInWriter::new(
            sink,
            &[
                tokio_postgres::types::Type::INT4,
                tokio_postgres::types::Type::BYTEA,
            ],
        );
        tokio::pin!(writer);
        let body: &[u8] = b"example payload";
        writer.as_mut().write(&[&1_i32, &body]).await?;
        writer.as_mut().finish().await?;
        Ok(())
    })).await
}
```

The `djogi::__bypass` path is intentionally `#[doc(hidden)]` and
sealed — it is public so workspace examples and adopter crates can
opt in consciously, but it is hidden from rustdoc so the typed
surface stays the obvious default. See the
[raw SQL escape hatches spec](../spec/raw-sql-escape-hatches.md)
for the full bypass contract (sealed traits, the
`#[deliberately_bypass_convention_with_raw_sql]` attribute used in
tests, and the `JUSTIFICATION` comment convention).

### NOT for raw `SELECT` queries

Adopter code that needs a raw query should use the
`RawAccessExt::raw_query` / `RawAccessExt::raw_execute` bypass on
`DjogiContext`, which keeps the call inside the framework's pool /
transaction substrate, surfaces decode helpers, and composes with
`atomic()` scopes (so the raw query participates in the same
transaction as the surrounding model operations). The boundary is
tight by design — `raw_with_client` is for the cases where the
framework's path *cannot* express what you need (binary protocol,
cold-start DDL, third-party `&tokio_postgres::Client` bridges), not
for routine SELECTs.

### Lifecycle — clean exit returns, dirty exit detaches

This is the safety guarantee: `raw_with_client` is dirty-by-default.
The behaviour on the way out depends on how the closure exits:

- **Clean exit (`Ok`).** The `Object` drops normally and deadpool
  returns the connection to the pool. The next checkout reuses the
  same physical connection.
- **Dirty exit (`Err`, panic, future cancellation).** The `Object` is
  detached via `deadpool::managed::Object::take`, which removes it
  from the pool's tracker; the underlying `ClientWrapper` is dropped
  immediately, closing the `tokio_postgres::Client` and the socket.
  The pool creates a fresh physical connection on the next demand.

The dirty-exit detach is important because Djogi's pool runs
`RecyclingMethod::Fast`, which only checks `is_closed()` on return —
it does NOT run `ROLLBACK`, `RESET ALL`, or `DISCARD ALL`. Without
the detach, a closure that started a transaction or ran `SET ROLE`
would hand its session state to the next request. The trade-off is
one extra physical connection per dirty exit, paid for the safety
guarantee.

### Session-affecting commands on the clean-exit path

Even on the clean-exit path, session-level state set inside the
closure (`SET ROLE`, `SET search_path`, advisory locks, prepared
statements outside the cache) leaves the connection in a non-default
state when it returns to the pool. Prefer transaction-local settings
(`SET LOCAL ...`, `set_config(name, value, true)`,
`BEGIN; ... COMMIT;`) or reset what you set before the closure
resolves.

### The closure signature

```rust
F: for<'a> FnOnce(&'a mut tokio_postgres::Client) -> ClientFuture<'a, R> + Send
```

`ClientFuture<'a, R>` is the public alias for
`Pin<Box<dyn Future<Output = Result<R, DjogiError>> + Send + 'a>>`.
Adopters who factor closure bodies out into named helpers can spell
the lifetime explicitly:

```rust
fn install_extensions<'a>(
    client: &'a mut tokio_postgres::Client,
) -> djogi::pg::pool::ClientFuture<'a, ()> {
    Box::pin(async move {
        client
            .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis")
            .await
            .map_err(djogi::DjogiError::from)
    })
}

// The call, like every `raw_with_client` call, needs the bypass attribute.
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#234): one-time extension bootstrap requires direct driver DDL.
async fn bootstrap(pool: &djogi::pg::pool::DjogiPool) -> djogi::Result<()> {
    pool.raw_with_client(install_extensions).await
}
```

---

## Config-driven entry point — `from_database_config`

`DjogiPool::from_database_config(&cfg.database)` builds a pool from the
`[database]` section and the environment. Each setting comes from its variable
or, when that is unset, from the file:

| `[database]` key | Environment variable | When neither is set |
|---|---|---|
| `wait_timeout_ms` | `DJOGI_DATABASE_WAIT_TIMEOUT_MS` | required |
| `connection_headroom` | `DJOGI_DATABASE_CONNECTION_HEADROOM` | required |
| `max_connections` | `DJOGI_DATABASE_MAX_CONNECTIONS` | 5 |
| `on_oversize` | `DJOGI_DATABASE_ON_OVERSIZE` | `"error"` |

A value that is set and unusable (zero, unparseable, a headroom below 2, or an
empty variable) is an error. It never falls through to the other source. A
missing required value is an error that names the lines to add.

```rust
// `load` returns `figment::Error`, which does not convert into `DjogiError`,
// so `?` needs a function that returns e.g. `Box<dyn std::error::Error>`.
let cfg = djogi::DjogiConfig::load()?;
let pool = djogi::DjogiPool::from_database_config(&cfg.database).await?;
```

### Combining the configuration with a `post_connect` hook

`from_database_config` does NOT register a `post_connect` hook —
hooks are application-specific. Read the same settings with `PoolSettings` and
continue with its builder:

```rust
use djogi::pg::pool::PoolSettings;

let cfg = djogi::DjogiConfig::load()?; // `figment::Error`, as above
let pool = PoolSettings::from_env_or_config(&cfg.database)?
    .builder(&cfg.database.url)
    .post_connect(|client| Box::pin(async move {
        client.batch_execute("SET application_name = 'web'").await?;
        Ok(())
    }))
    .build()
    .await?;
```

A program without a `Djogi.toml` uses `PoolSettings::from_env()`.

That kind of `post_connect` block is where a single-node application sets its
HeeRanjID node. The pool does NOT read `HEER_NODE_ID` automatically — node
identity is caller-owned through explicit `post_connect` wiring. For multi-node
deployments, register each node in HeeRanjID first, then set both HeeRanjID
session GUCs from the deployment-selected value in your `post_connect` hook.
Migration-runner CLI commands have a separate identity resolver (`--node-id` /
`HEER_NODE_ID` at the CLI boundary only); runtime application pools remain
caller-owned.

See https://github.com/TarunvirBains/heeranjid-sql/blob/main/README.md and
https://github.com/TarunvirBains/HeeRanjID/issues/49.

---

## Diagnostics — `pool.status()`

`pool.status()` returns `DjogiPoolStatus`, a Djogi-owned snapshot of
`max_size`, current `size` (physical connections opened),
`available` (idle connections ready for checkout), and `waiting` (tasks waiting
for a checkout slot).

```rust
let s = pool.status();
tracing::info!(
    max_size = s.max_size,
    size = s.size,
    available = s.available,
    "pool snapshot"
);
```

Useful for `/metrics` endpoints, for diagnosing slow checkouts
(`available == 0` and `size == max_size` means you're saturated),
and for integration tests that need to assert pool-state invariants.

`DjogiPoolStatus` is `Copy`, so the call is a cheap snapshot read — it does
not lock the pool or block on in-flight checkouts.

---

## Context Ownership & Pool-Based Sharing

When writing services or web handlers (e.g. using Axum), developers often attempt to store `DjogiContext` inside shared application state or clone it across task boundaries. This fails because **`DjogiContext` does not implement `Clone`**. 

### Why DjogiContext is not Clone

`DjogiContext` is a stateful handle that tracks:
* Active transaction scopes (`atomic()` blocks) and savepoints.
* The currently applied tenant ID and `SET LOCAL app.tenant_id` state.
* Authentication context.
* Statement/pool state at the database driver boundary.

Cloning a context would lead to race conditions and inconsistent connection state (such as multiple concurrent tasks attempting to mutate transaction properties or GUCs on the same connection).

### The Pool-Sharing Pattern

The correct architecture is to store and clone the **`DjogiPool`**, which implements `Clone` and is safe to share across threads/tasks. You then derive a fresh, short-lived `DjogiContext` on demand for each operation.

```rust
use djogi::prelude::*;

#[derive(Clone)]
pub struct UserService {
    pool: DjogiPool,
}

impl UserService {
    pub fn new(pool: DjogiPool) -> Self {
        Self { pool }
    }

    pub async fn fetch_user(&self, id: HeerIdRecencyBiased) -> Result<User, DjogiError> {
        // Create a fresh context from the cloned pool handle
        let mut ctx = DjogiContext::from_pool(self.pool.clone());
        
        User::objects()
            .filter(|f| f.id().eq(id))
            .fetch_one(&mut ctx)
            .await
    }
}
```

### Anti-Patterns to Avoid

> [!WARNING]
> Do not attempt to bypass `DjogiContext` non-clonability with interior mutability wraps:
> * **Wrapping in `RefCell<DjogiContext>`:** This breaks `Send` bounds, preventing the service from being used inside async tasks or route handlers (like Axum or Actix).
> * **Wrapping in `Arc<Mutex<DjogiContext>>`:** This serializes all database queries across your application, causing severe performance bottlenecks, query queue contention, and potential deadlocks when nested under transactions.

---

## Reference

- `djogi::pg::pool::DjogiPool` — the pool type
- `djogi::pg::pool::DjogiPoolBuilder` — the builder
- `djogi::pg::preflight::check_postgres_version` — the startup version check
- `djogi::pg::pool::ClientFuture<'a, R>` — boxed future alias for
  `raw_with_client` closures
- `djogi::pg::pool::PoolSettings` — the settings from the environment and
  `Djogi.toml`, for adopters who need them and a hook
- `djogi::pg::pool::ENV_DATABASE_MAX_CONNECTIONS`,
  `ENV_DATABASE_WAIT_TIMEOUT_MS`, `ENV_DATABASE_CONNECTION_HEADROOM`,
  `ENV_DATABASE_ON_OVERSIZE` — the names of the variables
- `djogi::pg::pool::MIN_CONNECTION_HEADROOM` — `2`
- `djogi::pg::limits` — `OnOversize`, `ConnectionLimits`, `ConnectionReport`,
  `connection_report`
- `djogi::pg::pool::DEFAULT_MAX_SIZE` — `5`
- `djogi::__bypass::RawPoolAccessExt` — sealed bypass trait that
  exposes `raw_with_client` (and `raw_pool` / `raw_conn`) on
  `DjogiPool` and `DjogiContext`. The trait module is `#[doc(hidden)]`;
  see [raw SQL escape hatches](../spec/raw-sql-escape-hatches.md).
- `djogi::DjogiError::PoolTimeout { phase, waited, last_failure, .. }` — a
  wait that ran out; see [Bounding the wait](#bounding-the-wait)

---

## Performance reference

djogi has smoke benchmarks in the `pool_bench` test target.
Run

```bash
cargo test --test pool_bench -p djogi --all-features --release \
    -- --test-threads=1 --nocapture
```

to see throughput on your hardware. The benchmarks are not perf
guarantees — they verify the pool delivers concurrency, the
`post_connect` hook doesn't catastrophically tax connection setup, and
`raw_with_client` overhead is bounded relative to a held-client baseline.
