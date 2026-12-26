//! `DjogiPool` — the framework's Postgres connection pool.
//! # What
//! `DjogiPool` wraps a `deadpool_postgres::Pool` and is the single way Djogi
//! checks out a Postgres connection. The type is `Clone` (the inner pool is
//! `Arc`-backed) and `Send + Sync`, so a `DjogiPool` can be shared across
//! tasks without external wrapping.
//! # Settings
//! Every pool needs a wait timeout and a connection headroom. Neither has a
//! default, because only the operator knows the right values:
//! - The **wait timeout** bounds every stage of a checkout: waiting for a slot,
//!   opening a connection and running the `post_connect` hook. It also bounds
//!   how long building the pool waits for a server that is not available. It
//!   does not bound queries; use `statement_timeout` for those.
//! - The **connection headroom** is the number of connections left free for
//!   everything that is not a pool of this process. See [`crate::pg::limits`]
//!   for how it limits the size of a pool.
//!
//! [`PoolSettings`] reads these and the optional settings from the environment
//! and `Djogi.toml`.
//! # What the builder adds
//! 1. **Size.** [`DEFAULT_MAX_SIZE`] is fine for development; production sizes
//!    the pool against expected concurrent database-touching tasks.
//! 2. **A per-physical-connection setup hook.** `SET heer.node_id`,
//!    `SET application_name`, `SET statement_timeout` belong on every
//!    fresh connection; running them on every checkout would conflict
//!    with [`DjogiContext::set_tenant`](crate::context::DjogiContext::set_tenant)'s
//!    transaction-local `set_config('app.tenant_id', $1, true)`.
//! 3. **A raw-client escape hatch.** `COPY`, server-side cursors,
//!    `CREATE EXTENSION`, and third-party crates that take a
//!    `&tokio_postgres::Client` cannot route through `DjogiContext`.
//!    The raw-driver bypass is dirty-by-default: a closure that
//!    returns `Err`, panics, or is cancelled detaches the connection
//!    from the pool so a poisoned session (open transaction,
//!    uncommitted `SET ROLE`, advisory lock) cannot leak to the next
//!    checkout. Adopter code reaches the bypass through the sealed
//!    [`RawPoolAccessExt::raw_with_client`](crate::__bypass::RawPoolAccessExt)
//!    trait; the inherent `DjogiPool::with_client` method is
//!    `pub(crate)` and used only by internal substrate. See the
//!    [raw SQL escape hatches spec](crate::__bypass) for the broader
//!    contract.
//! # Where the `post_connect` hook fits in deadpool's lifecycle
//! The hook is wired through deadpool's `PoolBuilder::post_create`, which
//! fires only after `Manager::create` materialises a new physical
//! connection — i.e. on initial pool fill, after a recycle failure that
//! discards a stale connection, or whenever pool growth opens a fresh
//! slot. It does **not** fire on the checkout path that reuses an existing
//! physical connection. Per-checkout reset is a separate concern that a
//! future release may expose; the v0.1.0 API is deliberately limited to
//! create-time setup so it composes cleanly with transaction-local GUCs
//! (notably `DjogiContext::set_tenant`, which uses
//! `set_config('app.tenant_id', $1, true)` and expects a clean session at
//! the start of every transaction).

use crate::pg::connection::PgConnection;
use crate::pg::limits::{
    ConnectionLimits, LimitRegistry, OnOversize, PoolRequest, PoolShare, until_available,
};
use crate::{DbError, DjogiError};
use deadpool_postgres::{Config, ManagerConfig, PoolConfig, RecyclingMethod, Runtime};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio_postgres::NoTls;

/// Per-process monotonic counter for [`DjogiPool::pool_id`].
/// Allocated lazily by [`next_pool_id`]; starts at 1 so a freshly-zeroed
/// `pool_id` is recognisably "uninitialised" if it ever surfaces in a
/// debug print.
static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate the next per-process pool id.
pub(crate) fn next_pool_id() -> u64 {
    NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed)
}

/// The size of a pool when neither the builder nor the configuration states
/// one.
pub const DEFAULT_MAX_SIZE: usize = 5;

/// Environment variable for the pool size. Overrides
/// `[database].max_connections`. When neither is set, the size is
/// [`DEFAULT_MAX_SIZE`]; a value that is not a positive integer is an error.
pub const ENV_DATABASE_MAX_CONNECTIONS: &str = "DJOGI_DATABASE_MAX_CONNECTIONS";

/// Environment variable for the longest wait for a connection, in milliseconds.
/// Overrides `[database].wait_timeout_ms`.
pub const ENV_DATABASE_WAIT_TIMEOUT_MS: &str = "DJOGI_DATABASE_WAIT_TIMEOUT_MS";
/// Environment variable for the number of connections to leave free for other
/// users of the database. Overrides `[database].connection_headroom`.
pub const ENV_DATABASE_CONNECTION_HEADROOM: &str = "DJOGI_DATABASE_CONNECTION_HEADROOM";
/// Environment variable for [`OnOversize`]: `error`, `warn` or `clamp`. Overrides
/// `[database].on_oversize`.
pub const ENV_DATABASE_ON_OVERSIZE: &str = "DJOGI_DATABASE_ON_OVERSIZE";

/// The smallest connection headroom a pool accepts.
pub const MIN_CONNECTION_HEADROOM: u32 = 2;

/// The largest value PostgreSQL accepts for `max_connections`. deadpool
/// allocates for `max_size` up front and panics on an absurd one.
const MAX_POOL_SIZE: usize = 262_143;

/// Marks a `post_connect` hook that ran out of time. deadpool carries only text
/// from a hook; the hook's own errors start with `post_connect:`.
const POST_CONNECT_TIMED_OUT: &str = "post_connect timed out";

/// Boxed future returned by closures handed to the raw-driver bypass
/// both `RawPoolAccessExt::raw_with_client` (the adopter-facing path)
/// and the internal `DjogiPool::with_client` (`pub(crate)`) it dispatches
/// to.
/// Exposed at module scope so adopters can spell the lifetime explicitly
/// when factoring a closure body into a named function:
/// ```ignore
/// use djogi::__bypass::RawPoolAccessExt as _;
///
/// fn install_extension<'a>(
///     client: &'a mut tokio_postgres::Client,
/// ) -> ClientFuture<'a, ()> {
///     Box::pin(async move {
///         client
///             .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis")
///             .await
///             .map_err(djogi::DjogiError::from)
///     })
/// }
///
/// pool.raw_with_client(install_extension).await?;
/// ```
/// Adopters that already use inline `Box::pin(async move { ... })` blocks
/// rarely need to spell this alias themselves — the existential `Future`
/// produced by an `async` block satisfies the bound directly. The alias
/// exists for the cases where adopters factor the closure body out into a
/// named function (helpful for long migrations or when the same setup is
/// reused across multiple pools).
pub type ClientFuture<'a, R> = Pin<Box<dyn Future<Output = Result<R, DjogiError>> + Send + 'a>>;

/// Public alias for a `post_connect` closure's returned future.
/// Mirrors [`ClientFuture`] but pins the result type to `()`, since
/// `post_connect` runs setup-only SQL and has no return value beyond
/// "succeeded" or "failed".
pub type PostConnectFuture<'a> = ClientFuture<'a, ()>;

/// Boxed `post_connect` closure stored on the builder. Invoked from
/// deadpool's `post_create` hook — runs once per physical connection
/// creation, never on the per-checkout path.
type PostConnectFn =
    Arc<dyn for<'a> Fn(&'a mut tokio_postgres::Client) -> PostConnectFuture<'a> + Send + Sync>;

/// The framework's Postgres connection pool.
/// Wraps `deadpool_postgres::Pool` with a Djogi-specific constructor.
/// `Clone` is free — the underlying pool is `Arc`-backed, so a clone bumps
/// a refcount rather than copying the pool state.
#[derive(Clone)]
pub struct DjogiPool {
    /// The underlying deadpool-postgres pool. `pub(crate)` so internal
    /// substrate (`context`, `transaction`, `live_migrate`, `outbox`) can
    /// reach the inner pool without making the whole inner type part of
    /// the public API surface. Adopter code goes through the public
    /// methods on `DjogiPool` and through `DjogiContext`, never through
    /// `inner`.
    pub(crate) inner: deadpool_postgres::Pool,
    /// The Postgres connection URL the pool was built with. Retained so
    /// internal substrate that needs a dedicated connection outside the
    /// pool — notably the NOTIFY listener, which can't subscribe to
    /// `tokio_postgres::AsyncMessage` on a pooled connection — can issue
    /// a fresh `tokio_postgres::connect` against the same URL.
    #[allow(dead_code)] // only read under `feature = "notify"`
    pub(crate) url: String,
    /// Per-process unique identity, copied verbatim on `Clone`, so cloned
    /// handles share an id (and any per-pool keyed state — listener
    /// registry, future statement caches) while freshly-built pools get
    /// fresh ids. `&pool.inner as *const _` is NOT a stable identity
    /// `deadpool_postgres::Pool` is Arc-shaped, so cloning a `DjogiPool`
    /// produces a new outer struct address while the inner allocation is
    /// shared. The notify registry needs share-on-clone semantics, hence
    /// the explicit id.
    #[allow(dead_code)] // only read under `feature = "notify"`
    pub(crate) pool_id: u64,
    /// This pool's part of the connection budget of its database.
    pub(crate) share: Arc<PoolShare>,
}

impl std::fmt::Debug for DjogiPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DjogiPool")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

/// Snapshot of a [`DjogiPool`]'s counters.
/// Returned by [`DjogiPool::status`]. Wraps the deadpool-postgres status so
/// adopters depend on Djogi's surface, not the underlying pool crate.
#[derive(Debug, Clone, Copy)]
pub struct DjogiPoolStatus {
    /// Configured upper bound on physical connections.
    pub max_size: usize,
    /// Physical connections opened so far (idle + in-use).
    pub size: usize,
    /// Idle connections ready for immediate checkout.
    pub available: usize,
    /// Tasks currently waiting for a checkout slot.
    pub waiting: usize,
}

impl DjogiPoolStatus {
    /// Build a snapshot from the underlying deadpool status. Crate-private
    /// so the conversion does not surface deadpool's type on Djogi's
    /// public API; adopters reach a snapshot only via [`DjogiPool::status`].
    pub(crate) fn from_deadpool(s: deadpool_postgres::Status) -> Self {
        Self {
            max_size: s.max_size,
            size: s.size,
            available: s.available,
            waiting: s.waiting,
        }
    }
}

impl DjogiPool {
    /// Build a `DjogiPool` for a Postgres connection URL.
    ///
    /// The size is `DJOGI_DATABASE_MAX_CONNECTIONS`, or [`DEFAULT_MAX_SIZE`]
    /// when that is not set, and `DJOGI_DATABASE_ON_OVERSIZE` decides what
    /// happens when it does not fit ([`OnOversize::Error`] when not set). The
    /// wait timeout and the headroom come only from the arguments. `Djogi.toml`
    /// is not read: use [`Self::from_database_config`] for that, and
    /// [`Self::builder`] to set everything in code.
    ///
    /// ```no_run
    /// # async fn example(database_url: &str) -> Result<(), djogi::DjogiError> {
    /// use std::time::Duration;
    ///
    /// // Wait at most 5 seconds, and leave 5 connections to others.
    /// let pool = djogi::DjogiPool::connect(database_url, Duration::from_secs(5), 5).await?;
    /// let mut ctx = djogi::DjogiContext::from_pool(pool);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`DjogiError::Validation`] when a variable is not usable, otherwise as
    /// for [`DjogiPoolBuilder::build`].
    pub async fn connect(
        url: &str,
        wait_timeout: Duration,
        connection_headroom: u32,
    ) -> Result<Self, DjogiError> {
        let mut builder = Self::builder(url, wait_timeout, connection_headroom);
        if let Some(n) = max_connections_from_env()? {
            builder = builder.max_size(n);
        }
        if let Some(policy) = on_oversize_from_env()? {
            builder = builder.on_oversize(policy);
        }
        builder.build().await
    }

    /// Start configuring a `DjogiPool` against the given Postgres URL.
    /// The URL format is the standard Postgres connection string, e.g.
    /// `postgres://user:pass@localhost:5432/dbname`.
    /// Reads no environment variable and no file.
    ///
    /// `wait_timeout` must be above zero. `connection_headroom` must be at least
    /// [`MIN_CONNECTION_HEADROOM`]; the pools of one process for one database
    /// must use the same value. See the [module documentation](self#settings).
    /// ```ignore
    /// let pool = DjogiPool::builder("postgres://localhost/app", Duration::from_secs(5), 5)
    ///     .max_size(20)
    ///     .build()
    ///     .await?;
    /// ```
    pub fn builder(
        url: impl Into<String>,
        wait_timeout: Duration,
        connection_headroom: u32,
    ) -> DjogiPoolBuilder {
        DjogiPoolBuilder::new(url.into(), wait_timeout, connection_headroom)
    }

    /// Build a `DjogiPool` from the `[database]` section of a loaded
    /// configuration.
    ///
    /// Each setting is taken from its environment variable or, when that is
    /// unset, from the file:
    ///
    /// | `[database]` | Variable | When neither is set |
    /// |---|---|---|
    /// | `wait_timeout_ms` | `DJOGI_DATABASE_WAIT_TIMEOUT_MS` | error |
    /// | `connection_headroom` | `DJOGI_DATABASE_CONNECTION_HEADROOM` | error |
    /// | `max_connections` | `DJOGI_DATABASE_MAX_CONNECTIONS` | [`DEFAULT_MAX_SIZE`] |
    /// | `on_oversize` | `DJOGI_DATABASE_ON_OVERSIZE` | `"error"` |
    ///
    /// The URL is `cfg.url`, which
    /// [`DjogiConfig::load`](crate::config::DjogiConfig::load) takes from
    /// `DATABASE_URL` when that is set.
    ///
    /// To add a `post_connect` hook, use [`PoolSettings`] instead.
    /// # Example
    /// ```ignore
    /// let cfg = djogi::DjogiConfig::load()?;
    /// let pool = djogi::DjogiPool::from_database_config(&cfg.database).await?;
    /// ```
    /// # Errors
    /// [`DjogiError::Validation`] when a setting is missing or not usable,
    /// otherwise as for [`DjogiPoolBuilder::build`].
    pub async fn from_database_config(
        cfg: &crate::config::DatabaseConfig,
    ) -> Result<Self, DjogiError> {
        PoolSettings::from_env_or_config(cfg)?
            .builder(&cfg.url)
            .build()
            .await
    }

    /// Return a snapshot of the pool's counters.
    /// The returned [`DjogiPoolStatus`] carries `max_size` (configured
    /// upper bound), `size` (physical connections opened), and
    /// `available` (idle connections ready for checkout). The call is a
    /// cheap snapshot read — it does not lock the pool or block on
    /// in-flight checkouts.
    /// ```ignore
    /// let status = pool.status();
    /// tracing::info!(
    ///     max_size = status.max_size,
    ///     size = status.size,
    ///     available = status.available,
    ///     waiting = status.waiting,
    ///     "pool snapshot",
    /// );
    /// ```
    pub fn status(&self) -> DjogiPoolStatus {
        DjogiPoolStatus::from_deadpool(self.inner.status())
    }

    /// The connection limits of this pool's database, as read when the first
    /// live pool for it was built. `None` when they could not be read, which
    /// only [`OnOversize::Warn`] allows. Does not ask the server; see
    /// [`connection_report`](crate::pg::limits::connection_report) for that.
    pub fn connection_limits(&self) -> Option<ConnectionLimits> {
        self.share.limits()
    }

    /// What building this pool logged as a warning: the size does not fit the
    /// connection budget and was kept ([`OnOversize::Warn`]) or reduced
    /// ([`OnOversize::Clamp`]), or the limits could not be read. For programs
    /// that do not collect `tracing` events.
    pub fn limit_warning(&self) -> Option<&str> {
        self.share.warning()
    }

    fn checkout_error(&self, error: deadpool_postgres::PoolError) -> DjogiError {
        let waited = self.inner.timeouts().wait.unwrap_or_default();
        map_pool_err(error, waited)
    }

    /// Acquire a `PgConnection` from the pool.
    /// The returned `PgConnection` holds the connection for the caller's
    /// lifetime and returns it to the pool on drop. If the pool has no idle
    /// connections and is at max capacity, this waits until one is available,
    /// at most for the pool's wait timeout.
    #[allow(clippy::disallowed_methods)]
    pub(crate) async fn get(&self) -> Result<PgConnection, DjogiError> {
        let obj = self.inner.get().await.map_err(|e| self.checkout_error(e))?;
        Ok(PgConnection::new(obj))
    }

    /// Borrow a raw `tokio_postgres::Client` for the duration of a
    /// closure.
    /// # When to reach for this
    /// `with_client` is the explicit escape hatch for operations that
    /// **cannot** route through [`DjogiContext`](crate::context::DjogiContext):
    /// - `COPY FROM STDIN` / `COPY TO STDOUT` and other binary-protocol
    ///   features that need direct driver access.
    /// - Server-side cursors that streaming consumers drive via the
    ///   driver API rather than through `QuerySet::stream`.
    /// - `CREATE EXTENSION` and other DDL that runs once at cold-start
    ///   migration time, before any model context exists.
    /// - Bridging into third-party crates that take a
    ///   `&tokio_postgres::Client` directly (rare since
    ///   collapsed the HeeRanjID + extension install path through
    ///   `djogi::migrate::bootstrap::run_phase_zero`, which itself
    ///   takes a generic client).
    /// # When NOT to reach for this
    /// **`with_client` is NOT for raw `SELECT` queries.** Adopter code
    /// that needs a raw query should use
    /// [`DjogiContext::raw_query`](crate::context::DjogiContext::raw_query) /
    /// [`DjogiContext::raw_execute`](crate::context::DjogiContext::raw_execute),
    /// which keep the call inside the framework's pool / transaction
    /// substrate, surface decode helpers, and compose with
    /// [`atomic`](crate::transaction::atomic) scopes (so the raw query
    /// participates in the same transaction as the surrounding model
    /// operations).
    /// # Connection lifecycle — clean exit returns, dirty exit detaches
    /// The connection is checked out before the closure runs. The
    /// outcome path determines what happens to it on the way out:
    /// - **Clean exit (`Ok`).** The `Object` drops normally and
    ///   deadpool returns the connection to the pool. The next
    ///   checkout reuses the same physical connection.
    /// - **Dirty exit (`Err`, panic, future cancellation).** The
    ///   `Object` is detached via `deadpool::managed::Object::take`,
    ///   which removes it from the pool's tracker; the underlying
    ///   `ClientWrapper` is dropped immediately, closing the
    ///   `tokio_postgres::Client` and the underlying socket. The
    ///   pool will create a fresh physical connection on the next
    ///   demand. This is the safe-by-default semantic — the closure
    ///   cannot leak a poisoned session (open transaction,
    ///   uncommitted `SET ROLE`, advisory lock, half-finished `COPY`
    ///   protocol stream) into the next checkout.
    ///   The dirty-exit detach is important because Djogi's pool runs
    ///   `deadpool_postgres::RecyclingMethod::Fast`, which only checks
    ///   `is_closed()` on return — it does NOT run `ROLLBACK`,
    ///   `RESET ALL`, or `DISCARD ALL`. Without the dirty-exit detach
    ///   here, an `Err`/panic during a `BEGIN` block or a `SET ROLE`
    ///   would silently hand the next request a backend with the wrong
    ///   role/transaction state. The trade-off is one extra physical
    ///   connection per dirty exit, which is the right cost to pay for
    ///   the safety guarantee.
    /// # Session-affecting commands
    /// Even on the **clean-exit path**, session-level state set inside
    /// the closure (`SET ROLE`, `SET search_path`, advisory locks,
    /// prepared statements outside the statement cache) leaves the
    /// connection in a non-default state when it returns to the pool.
    /// Prefer transaction-local settings (`SET LOCAL ...`,
    /// `set_config(name, value, true)`, `BEGIN; ... COMMIT;`) or
    /// reset what you set before the closure resolves. The recycler
    /// does NOT issue `DISCARD ALL` on return — that is a deliberate
    /// trade-off (recycler latency cost vs cleanliness) inherited
    /// from `deadpool_postgres`'s default `RecyclingMethod::Fast`.
    /// # Example
    /// ```ignore
    /// pool.with_client(|client| {
    ///     Box::pin(async move {
    ///         client
    ///             .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis")
    ///             .await
    ///             .map_err(djogi::DjogiError::from)
    ///     })
    /// }).await?;
    /// ```
    #[allow(clippy::disallowed_methods)]
    pub(crate) async fn with_client<F, R>(&self, f: F) -> Result<R, DjogiError>
    where
        F: for<'a> FnOnce(&'a mut tokio_postgres::Client) -> ClientFuture<'a, R>,
    {
        // The guard holds the deadpool `Object` and starts in the
        // "dirty" state. Only after the closure returns `Ok` do we
        // clear the dirty flag and let the guard's `Drop` return
        // the connection to the pool normally. Any other exit path
        // (closure returns `Err`, closure panics during the await,
        // the future is dropped before completing) triggers the
        // detach branch in `Drop` and the connection is discarded.
        let obj = self.inner.get().await.map_err(|e| self.checkout_error(e))?;
        let mut guard = WithClientGuard {
            obj: Some(obj),
            committed: false,
        };

        let result = {
            let obj_ref = guard
                .obj
                .as_mut()
                .expect("guard.obj is Some until commit/drop");
            let client: &mut tokio_postgres::Client = obj_ref;
            f(client).await
        };

        if result.is_ok() {
            guard.committed = true;
        }
        drop(guard);

        result
    }
}

// ---------------------------------------------------------------------------
// `with_client` lifecycle guard
// ---------------------------------------------------------------------------

/// RAII guard around a checked-out deadpool `Object` for the duration of
/// a [`DjogiPool::with_client`] call.
/// The guard is **dirty-by-default**: only an explicit `committed = true`
/// flip (set after the closure returns `Ok`) lets the connection return
/// to the pool. Any other exit path — closure `Err`, panic during the
/// `await`, future cancellation that drops the `with_client` frame
/// before completion — leaves `committed = false` and the `Drop` impl
/// detaches the `Object` from the pool, dropping the underlying client
/// and forcing a fresh physical connection on the next demand.
/// This is the only way to make `with_client` safe given Djogi's
/// `RecyclingMethod::Fast` recycler, which only checks `is_closed()` and
/// does NOT issue `ROLLBACK` / `RESET ALL` / `DISCARD ALL`. Without the
/// dirty-exit detach a closure that starts a transaction or runs `SET
/// ROLE` / `SET search_path` / an advisory lock and then errors or
/// panics would leak its session state to the next checkout — a real
/// auth/tenant/session-state hazard.
struct WithClientGuard {
    /// The checked-out object. Always `Some` until the guard is
    /// dropped — the `Option` exists only so `Drop` can move out of it
    /// and either let it drop normally (clean) or hand it to
    /// `Object::take` (detach).
    obj: Option<deadpool_postgres::Object>,
    /// Set to `true` only after the closure returns `Ok`. Defaults to
    /// `false` so every non-clean exit path detaches.
    committed: bool,
}

impl Drop for WithClientGuard {
    fn drop(&mut self) {
        if let Some(obj) = self.obj.take() {
            if self.committed {
                // Clean exit — drop the Object normally so deadpool
                // returns the connection to the pool. (The destructor
                // is `Object::drop`, which calls `pool.return_object`.)
                drop(obj);
            } else {
                // Dirty exit — detach from the pool. `Object::take`
                // consumes the Object and returns the underlying
                // ClientWrapper detached from the pool's tracker;
                // dropping it here closes the underlying
                // `tokio_postgres::Client` and the socket. The pool
                // will create a fresh physical connection on next
                // demand.
                let _client_wrapper = deadpool_postgres::Object::take(obj);
                // `_client_wrapper` drops at end of scope, closing
                // the connection.
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

/// Builder for [`DjogiPool`].
/// Construct via [`DjogiPool::builder`] or [`PoolSettings::builder`];
/// `.build().await` finalises into a usable pool.
pub struct DjogiPoolBuilder {
    url: String,
    max_size: usize,
    min_size: usize,
    wait_timeout: Duration,
    connection_headroom: u32,
    on_oversize: OnOversize,
    post_connect: Option<PostConnectFn>,
}

impl DjogiPoolBuilder {
    /// Internal constructor — adopter code reaches this through
    /// [`DjogiPool::builder`].
    fn new(url: String, wait_timeout: Duration, connection_headroom: u32) -> Self {
        Self {
            url,
            max_size: DEFAULT_MAX_SIZE,
            min_size: 1,
            wait_timeout,
            connection_headroom,
            on_oversize: OnOversize::default(),
            post_connect: None,
        }
    }

    /// Set the maximum number of connections the pool will hold.
    /// `max_size` is the hard cap on physical connections. Once the pool
    /// has handed out `max_size` connections, additional `get` requests
    /// queue until a checkout is returned or the wait timeout fires.
    /// Default: [`DEFAULT_MAX_SIZE`].
    /// `value` must be `>= 1`. Passing `0` would build a pool whose
    /// internal semaphore has zero permits, so every `pool.get()` would
    /// time out. The check runs
    /// in [`Self::build`] so the failure surfaces at construction time
    /// with a clear error rather than as a timeout at the first
    /// query.
    /// Sizing guidance: pick `max_size` to match your service's expected
    /// concurrent database-touching tasks, NOT your CPU count. A web
    /// server handling 200 concurrent requests that each issue 2-3
    /// sequential queries needs roughly 30-50 connections, not 8.
    /// ```ignore
    /// let pool = djogi::pg::pool::DjogiPool::builder(&database_url, wait_timeout, 5)
    ///     .max_size(20)
    ///     .build()
    ///     .await?;
    /// ```
    pub fn max_size(mut self, value: usize) -> Self {
        self.max_size = value;
        self
    }

    /// Refuse to build a pool of fewer than `value` connections.
    ///
    /// Use it for work that asks for a connection while it holds another: with
    /// too small a pool that work waits for itself. Default: 1, which is also
    /// the lowest: 0 counts as 1, so that [`OnOversize::Clamp`] never builds a
    /// pool without connections.
    pub fn require_min_size(mut self, value: usize) -> Self {
        self.min_size = value.max(1);
        self
    }

    /// Choose what [`Self::build`] does when the pool does not fit the
    /// connection budget. Default: [`OnOversize::Error`].
    pub fn on_oversize(mut self, value: OnOversize) -> Self {
        self.on_oversize = value;
        self
    }

    /// Register a closure that runs on every freshly-created physical
    /// connection.
    /// The closure receives `&mut tokio_postgres::Client` and may issue
    /// any setup SQL it needs:
    /// ```ignore
    /// use std::pin::Pin;
    ///
    /// let pool = DjogiPool::builder("postgres://localhost/app", wait_timeout, 5)
    ///     .post_connect(|client| Box::pin(async move {
    ///         client.batch_execute("SET statement_timeout = '5s'").await?;
    ///         client.batch_execute("SET application_name = 'web'").await?;
    ///         Ok(())
    ///     }))
    ///     .build()
    ///     .await?;
    /// ```
    /// # Lifecycle (per-physical-connection, not per-checkout)
    /// The hook fires **once per physical connection**, immediately after
    /// `Manager::create` returns a freshly-opened socket. It does NOT
    /// fire on the per-checkout path that reuses an existing physical
    /// connection. This is the correct semantic for one-time setup like
    /// `SET heer.node_id` (HeeRanjID's id-generation salt) or
    /// `SET application_name`.
    /// Lowering: the closure is wrapped into a deadpool
    /// `Hook::async_fn(...)` and attached to the pool builder via
    /// `PoolBuilder::post_create`. The deadpool docs are explicit that
    /// `post_create` runs after `Manager::create` (the physical-connection
    /// path) and is distinct from `pre_recycle` / `post_recycle`, which
    /// fire on the checkout-path validation/reuse cycle. Per-checkout
    /// reset is intentionally NOT exposed in v0.1.0 — running session-
    /// level `SET`s on every checkout would conflict with the
    /// transaction-local `set_config('app.tenant_id', $1, true)` that
    /// [`DjogiContext::set_tenant`](crate::context::DjogiContext::set_tenant)
    /// already issues at the start of every tenant-scoped transaction.
    /// # Errors
    /// If the closure returns `Err`, the underlying `Manager::create` is
    /// considered failed: deadpool discards the connection and the
    /// originating `pool.get()` (or terminal query) returns the error
    /// wrapped in [`DjogiError`]. The hook can return `Err` to abort
    /// startup when a required GUC fails to apply. The implementation
    /// prefixes hook failures with `post_connect:` so caller logs can
    /// distinguish setup failures from ordinary checkout failures. A hook
    /// that does not finish within the wait timeout is given up and reported as
    /// [`DjogiError::PoolTimeout`] with the phase `"post_connect"`.
    /// # Sharing the closure
    /// The boxed closure is kept behind an `Arc`, so a single hook is
    /// shared across all physical connections without per-create
    /// allocation. The hook bound is `Send + Sync + 'static` because
    /// deadpool's `Hook::async_fn` requires it.
    pub fn post_connect<F>(mut self, hook: F) -> Self
    where
        F: for<'a> Fn(&'a mut tokio_postgres::Client) -> PostConnectFuture<'a>
            + Send
            + Sync
            + 'static,
    {
        self.post_connect = Some(Arc::new(hook));
        self
    }

    /// Finalise the builder into a usable [`DjogiPool`].
    /// This constructs the deadpool pool eagerly — the `tokio` runtime
    /// must be available when `build` is awaited. The pool's own connections
    /// are opened on demand.
    ///
    /// Unless another live pool has read them, `build` first reads the
    /// database's connection limits over a short connection of its own and
    /// checks the pool's size against them; see [`crate::pg::limits`]. While the
    /// server is not available it tries again, for at most the wait timeout.
    ///
    /// `build` does not check the server's version. Call
    /// [`check_postgres_version`](crate::pg::preflight::check_postgres_version)
    /// once at startup to refuse one that is too old with a clear error.
    /// ```ignore
    /// let pool = djogi::pg::pool::DjogiPool::builder(&database_url, wait_timeout, 5)
    ///     .max_size(10)
    ///     .post_connect(|client| Box::pin(async move {
    ///         client.batch_execute("SET application_name = 'djogi-app'").await?;
    ///         Ok(())
    ///     }))
    ///     .build()
    ///     .await?;
    /// ```
    /// # Errors
    /// Returns [`DjogiError::Validation`] if a setting is not usable or the
    /// pool does not fit the connection budget. Returns
    /// [`DjogiError::PoolTimeout`] with the phase `"limits"` if the server was
    /// not available before the wait timeout was over. Returns
    /// [`DjogiError::Db`] at once if it refused for another reason, such as a
    /// wrong password, or if the URL is not valid. With `OnOversize::Warn` a
    /// failure to read the limits is logged and the pool is built without the
    /// check. Returns [`DjogiError::StorageIdentity`] when the registered
    /// models disagree about storage identity (see
    /// [`crate::storage_identity::validate_storage_registry`]), and the
    /// presentation / field codec startup errors when a codec key is
    /// missing or malformed.
    pub async fn build(self) -> Result<DjogiPool, DjogiError> {
        // Validate all registered presentation-codec startup requirements
        // (GH #227). Keyed built-ins (e.g. HmacSha256HexString) confirm their
        // env-var key is present and correctly formatted. Collect-all: all errors
        // are surfaced in a single startup message rather than one at a time.
        crate::presentation::validate_startup_inventory()
            .map_err(DjogiError::PresentationStartup)?;

        // Every registered model must have an unambiguous storage identity
        // before any CRUD path can encode or decode an encrypted column
        // under it: unique type names, and proxies that agree with their
        // storage owner's table and at-rest columns.
        crate::storage_identity::validate_storage_registry(::inventory::iter::<
            crate::descriptor::ModelDescriptor,
        >())?;

        #[cfg(feature = "aes-codec")]
        crate::field_codec::validate_codec_startup_inventory()
            .map_err(DjogiError::field_codec_startup)?;

        if self.max_size == 0 {
            return Err(DjogiError::Validation(
                "DjogiPoolBuilder::max_size must be >= 1; \
                 every checkout from a pool of no connections would time out"
                    .to_owned(),
            ));
        }
        if self.max_size > MAX_POOL_SIZE {
            return Err(DjogiError::Validation(format!(
                "pool max_size {} is larger than {MAX_POOL_SIZE}, the most connections PostgreSQL \
                 can be configured for",
                self.max_size
            )));
        }
        if self.max_size < self.min_size {
            return Err(DjogiError::Validation(format!(
                "pool max_size {} is too small: this pool needs at least {}. Raise max_size \
                 (DJOGI_DATABASE_MAX_CONNECTIONS, [database].max_connections or \
                 DjogiPoolBuilder::max_size)",
                self.max_size, self.min_size
            )));
        }
        if !is_usable_wait_timeout(self.wait_timeout) {
            return Err(DjogiError::Validation(format!(
                "pool wait timeout {:?} is not usable: pass a duration above zero that can be \
                 added to the current time",
                self.wait_timeout
            )));
        }

        if self.connection_headroom < MIN_CONNECTION_HEADROOM {
            return Err(DjogiError::Validation(format!(
                "connection headroom {} is too small: keep at least {MIN_CONNECTION_HEADROOM} \
                 connections free for other users of the database",
                self.connection_headroom
            )));
        }

        let wait_timeout = self.wait_timeout;
        let url = self.url;
        let mut cfg = Config::new();
        cfg.url = Some(url.clone());
        cfg.manager = Some(ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        });

        // `cfg.builder()` returns the deadpool `PoolBuilder`. We finish it
        // off ourselves so we can attach `wait_timeout` — the high-level
        // `cfg.create_pool` does not expose it.
        let pg_config = cfg.get_pg_config().map_err(|e| {
            DjogiError::Db(DbError::other(format!(
                "DjogiPool builder: invalid config — {e}"
            )))
        })?;
        let share = LimitRegistry::global()
            .admit(
                &pg_config,
                PoolRequest {
                    max_size: self.max_size,
                    min_size: self.min_size,
                    headroom: self.connection_headroom,
                    on_oversize: self.on_oversize,
                    wait_timeout,
                },
            )
            .await?;
        let manager = deadpool_postgres::Manager::from_connect(
            pg_config,
            StructuralNoticeConnect,
            cfg.get_manager_config(),
        );
        let mut pool_builder = deadpool_postgres::Pool::builder(manager)
            .config(PoolConfig::new(share.size()))
            .runtime(Runtime::Tokio1)
            .wait_timeout(Some(wait_timeout))
            .create_timeout(Some(wait_timeout));

        if let Some(hook) = self.post_connect {
            // Wrap the user closure into deadpool's `Hook::async_fn` shape.
            // `Manager::Type` for `deadpool_postgres::Manager` is
            // `ClientWrapper`, which derefs to `tokio_postgres::Client`
            // so `&mut wrapper` coerces to `&mut Client` via deref-mut.
            // `Hook::async_fn` requires `Sync + Send + 'static`, hence the
            // `Arc` clone-into-the-future pattern: the outer `move`
            // closure (called by deadpool per create) clones the Arc into
            // the boxed future, then `await`s the user closure on a
            // distinct &mut borrow of the same `wrapper`.
            pool_builder = pool_builder.post_create(deadpool_postgres::Hook::async_fn(
                move |wrapper, _metrics| {
                    let hook = hook.clone();
                    Box::pin(async move {
                        let client: &mut tokio_postgres::Client = &mut *wrapper;
                        match tokio::time::timeout(wait_timeout, hook(client)).await {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(e)) => Err(deadpool_postgres::HookError::message(format!(
                                "post_connect: {e}"
                            ))),
                            Err(_) => Err(deadpool_postgres::HookError::message(
                                POST_CONNECT_TIMED_OUT,
                            )),
                        }
                    })
                },
            ));
        }

        let pool = pool_builder.build().map_err(|e| {
            DjogiError::Db(DbError::other(format!(
                "DjogiPool::build: pool creation failed: {e}"
            )))
        })?;

        Ok(DjogiPool {
            inner: pool,
            url,
            pool_id: next_pool_id(),
            share: Arc::new(share),
        })
    }
}

/// Opens pool connections and drives each one's message stream, recording
/// a server notice or a connection failure as a structural `tracing` event:
/// its severity and SQLSTATE, never its message text.
///
/// The driver's own connection future logs every notice's message at
/// `info` level and the pool's default connector logs connection errors in
/// full. A notice or error message can quote a value the server saw — a
/// trigger's `RAISE NOTICE`, a rejected input — so neither reaches a log
/// verbatim. Asynchronous notifications are not delivered on pool
/// connections, exactly as with the default connector.
pub(crate) struct StructuralNoticeConnect;

impl deadpool_postgres::Connect for StructuralNoticeConnect {
    fn connect(
        &self,
        pg_config: &tokio_postgres::Config,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        (tokio_postgres::Client, tokio::task::JoinHandle<()>),
                        tokio_postgres::Error,
                    >,
                > + Send
                + '_,
        >,
    > {
        let pg_config = pg_config.clone();
        Box::pin(async move {
            let (client, mut connection) = pg_config.connect(NoTls).await?;
            let task = tokio::spawn(async move {
                loop {
                    match std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                        Some(Ok(tokio_postgres::AsyncMessage::Notice(notice))) => {
                            tracing::info!(
                                target: "djogi::pg",
                                severity = notice.severity(),
                                sqlstate = notice.code().code(),
                                "server notice",
                            );
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            tracing::warn!(
                                target: "djogi::pg",
                                sqlstate = error.code().map(|code| code.code()),
                                closed = error.is_closed(),
                                "connection failed",
                            );
                            break;
                        }
                        None => break,
                    }
                }
            });
            Ok((client, task))
        })
    }
}

impl std::fmt::Debug for DjogiPoolBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DjogiPoolBuilder")
            .field("max_size", &self.max_size)
            .field("wait_timeout", &self.wait_timeout)
            .field("post_connect", &self.post_connect.is_some())
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `value` of `name`, without surrounding whitespace. A variable that is set but
/// empty, or not Unicode, is an error: it is most likely a mistake in a script,
/// and ignoring it would silently select another value.
fn env_setting(name: &str) -> Result<Option<String>, DjogiError> {
    match std::env::var(name) {
        Ok(value) if value.trim().is_empty() => Err(DjogiError::Validation(format!(
            "{name} is set but empty; give it a value or unset it"
        ))),
        Ok(value) => Ok(Some(value.trim().to_owned())),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(DjogiError::Validation(format!(
            "{name} is not valid Unicode"
        ))),
    }
}

fn max_connections_from_env() -> Result<Option<usize>, DjogiError> {
    env_setting(ENV_DATABASE_MAX_CONNECTIONS)?
        .map(|value| {
            value.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                DjogiError::Validation(format!(
                    "{ENV_DATABASE_MAX_CONNECTIONS} must be a whole number of connections above \
                     zero"
                ))
            })
        })
        .transpose()
}

fn wait_timeout_from_env() -> Result<Option<Duration>, DjogiError> {
    env_setting(ENV_DATABASE_WAIT_TIMEOUT_MS)?
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .and_then(wait_timeout_from_ms)
                .ok_or_else(|| {
                    DjogiError::Validation(format!(
                        "{ENV_DATABASE_WAIT_TIMEOUT_MS} must be a whole number of milliseconds \
                         above zero"
                    ))
                })
        })
        .transpose()
}

fn connection_headroom_from_env() -> Result<Option<u32>, DjogiError> {
    env_setting(ENV_DATABASE_CONNECTION_HEADROOM)?
        .map(|value| {
            value
                .parse::<u32>()
                .ok()
                .filter(|n| *n >= MIN_CONNECTION_HEADROOM)
                .ok_or_else(|| {
                    DjogiError::Validation(format!(
                        "{ENV_DATABASE_CONNECTION_HEADROOM} must be a whole number of \
                         connections, at least {MIN_CONNECTION_HEADROOM}"
                    ))
                })
        })
        .transpose()
}

fn on_oversize_from_env() -> Result<Option<OnOversize>, DjogiError> {
    env_setting(ENV_DATABASE_ON_OVERSIZE)?
        .map(|value| {
            value
                .parse::<OnOversize>()
                .map_err(|e| DjogiError::Validation(format!("{ENV_DATABASE_ON_OVERSIZE}: {e}")))
        })
        .transpose()
}

/// The pool settings of a program, as configured.
///
/// Use it where [`DjogiPool::from_database_config`] is not enough: to add a
/// `post_connect` hook, or to open a pool for another database with the same
/// settings.
///
/// ```no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use djogi::pg::pool::PoolSettings;
///
/// let config = djogi::DjogiConfig::load()?;
/// let pool = PoolSettings::from_env_or_config(&config.database)?
///     .builder(&config.database.url)
///     .post_connect(|client| Box::pin(async move {
///         client.batch_execute("SET application_name = 'web'").await?;
///         Ok(())
///     }))
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolSettings {
    /// The longest time a task waits for a connection. Has no default.
    pub wait_timeout: Duration,
    /// Connections to leave free for everything that is not one of this
    /// process's pools. Has no default.
    pub connection_headroom: u32,
    /// The most connections a pool opens. [`DEFAULT_MAX_SIZE`] when not
    /// configured.
    pub max_size: usize,
    /// What building a pool does when its size does not fit.
    /// [`OnOversize::Error`] when not configured.
    pub on_oversize: OnOversize,
}

impl PoolSettings {
    /// Read the settings from the environment only, for a program without a
    /// `Djogi.toml`.
    ///
    /// # Errors
    /// [`DjogiError::Validation`] when a value is missing or unusable. It names
    /// what to set.
    pub fn from_env() -> Result<Self, DjogiError> {
        Self::complete(
            wait_timeout_from_env()?,
            connection_headroom_from_env()?,
            max_connections_from_env()?,
            on_oversize_from_env()?,
            false,
        )
    }

    /// Read each setting from the environment or, when its variable is unset,
    /// from the `[database]` section of `Djogi.toml`.
    ///
    /// # Errors
    /// [`DjogiError::Validation`] when a value is missing or unusable. It names
    /// what to set.
    pub fn from_env_or_config(cfg: &crate::config::DatabaseConfig) -> Result<Self, DjogiError> {
        let unusable = |key: &str, value: u64, rule: &str| {
            DjogiError::Validation(format!(
                "{key} under [database] in Djogi.toml is {value}; it must be {rule}"
            ))
        };
        let wait_timeout = match (wait_timeout_from_env()?, cfg.wait_timeout_ms) {
            (None, Some(ms)) => Some(
                wait_timeout_from_ms(ms)
                    .ok_or_else(|| unusable("wait_timeout_ms", ms, "above zero"))?,
            ),
            (value, _) => value,
        };
        let connection_headroom = match (connection_headroom_from_env()?, cfg.connection_headroom) {
            (None, Some(n)) if n < MIN_CONNECTION_HEADROOM => {
                let rule = format!("at least {MIN_CONNECTION_HEADROOM}");
                return Err(unusable("connection_headroom", n.into(), &rule));
            }
            (value, configured) => value.or(configured),
        };
        let max_connections = match (max_connections_from_env()?, cfg.max_connections) {
            (None, Some(0)) => return Err(unusable("max_connections", 0, "above zero")),
            // `usize` is at least 32 bits on every platform Djogi targets.
            (value, configured) => value.or(configured.map(|n| n as usize)),
        };
        let on_oversize = on_oversize_from_env()?.or(cfg.on_oversize);
        Self::complete(
            wait_timeout,
            connection_headroom,
            max_connections,
            on_oversize,
            true,
        )
    }

    /// Start building a pool for `url` with these settings.
    pub fn builder(&self, url: impl Into<String>) -> DjogiPoolBuilder {
        DjogiPool::builder(url, self.wait_timeout, self.connection_headroom)
            .max_size(self.max_size)
            .on_oversize(self.on_oversize)
    }

    /// `None` stands for a value that is not set anywhere. The error message is one
    /// line, so that it also reads well in `Debug` output, which is how a
    /// `main` that returns an error and `expect` print it.
    fn complete(
        wait_timeout: Option<Duration>,
        connection_headroom: Option<u32>,
        max_connections: Option<usize>,
        on_oversize: Option<OnOversize>,
        reads_config: bool,
    ) -> Result<Self, DjogiError> {
        let (mut keys, mut variables, mut meanings) = (Vec::new(), Vec::new(), Vec::new());
        if wait_timeout.is_none() {
            keys.push("`wait_timeout_ms = 5000`");
            variables.push(format!("`{ENV_DATABASE_WAIT_TIMEOUT_MS}=5000`"));
            meanings.push("the wait timeout is the longest time a task waits for a connection");
        }
        if connection_headroom.is_none() {
            keys.push("`connection_headroom = 5`");
            variables.push(format!("`{ENV_DATABASE_CONNECTION_HEADROOM}=5`"));
            meanings.push(
                "the headroom is the number of connections, at least 2, to leave free for other \
                 users of the database",
            );
        }
        if let (Some(wait_timeout), Some(connection_headroom)) = (wait_timeout, connection_headroom)
        {
            return Ok(Self {
                wait_timeout,
                connection_headroom,
                max_size: max_connections.unwrap_or(DEFAULT_MAX_SIZE),
                on_oversize: on_oversize.unwrap_or_default(),
            });
        }
        let variables = variables.join(" and ");
        let how = if reads_config {
            format!(
                "add {} under `[database]` in Djogi.toml, or set {variables} in the environment",
                keys.join(" and ")
            )
        } else {
            format!("set {variables} in the environment")
        };
        Err(DjogiError::Validation(format!(
            "the connection pool is not configured: {how}. Choose values that suit your database: \
             {}",
            meanings.join("; ")
        )))
    }
}

fn wait_timeout_from_ms(ms: u64) -> Option<Duration> {
    Some(Duration::from_millis(ms)).filter(|value| is_usable_wait_timeout(*value))
}

/// Open one connection outside any pool. Like building a pool, this waits up
/// to `wait_timeout` for a server that is not available.
#[allow(clippy::disallowed_methods)]
pub(crate) async fn connect_unpooled(
    url: &str,
    wait_timeout: Duration,
) -> Result<
    (
        tokio_postgres::Client,
        tokio_postgres::Connection<tokio_postgres::Socket, tokio_postgres::tls::NoTlsStream>,
    ),
    DjogiError,
> {
    let last_failure = Mutex::new(None);
    let connect = until_available(&last_failure, || async {
        tokio_postgres::connect(url, NoTls)
            .await
            .map_err(DjogiError::from)
    });
    match tokio::time::timeout(wait_timeout, connect).await {
        Ok(connected) => connected,
        Err(_) => Err(DjogiError::PoolTimeout {
            phase: "create",
            waited: wait_timeout,
            last_failure: last_failure
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
        }),
    }
}

/// Zero would turn every wait into a failure, and a deadline that cannot be
/// represented would silently become no deadline.
fn is_usable_wait_timeout(value: Duration) -> bool {
    !value.is_zero() && std::time::Instant::now().checked_add(value).is_some()
}

/// Lower a `deadpool_postgres::PoolError` into a `DjogiError`, mapping
/// the timeout variants to [`DjogiError::PoolTimeout`] so callers can
/// match on them without inspecting the deadpool error type. `waited` is the
/// pool's wait timeout, which bounds each stage of a checkout.
fn map_pool_err(e: deadpool_postgres::PoolError, waited: Duration) -> DjogiError {
    use deadpool_postgres::{HookError, PoolError as P, TimeoutType};
    let timeout = |phase| DjogiError::PoolTimeout {
        phase,
        waited,
        last_failure: None,
    };
    match e {
        P::Timeout(TimeoutType::Wait) => timeout("wait"),
        P::Timeout(TimeoutType::Create) => timeout("create"),
        P::Timeout(TimeoutType::Recycle) => timeout("recycle"),
        P::PostCreateHook(HookError::Message(message)) if message == POST_CONNECT_TIMED_OUT => {
            timeout("post_connect")
        }
        P::Backend(error) => {
            let error = DjogiError::from(error);
            tracing::error!(error = %error.diagnostic(), "DjogiPool: opening a connection failed");
            error
        }
        other => {
            tracing::error!("DjogiPool: deadpool error: {other}");
            DjogiError::Db(DbError::other(format!("pool error: {other}")))
        }
    }
}

/// A pool for tests that need a context but no connection.
#[cfg(test)]
pub(crate) async fn unreachable_pool() -> DjogiPool {
    DjogiPool::builder(
        "postgres://nobody@127.0.0.1:1/unreachable",
        Duration::from_millis(1),
        MIN_CONNECTION_HEADROOM,
    )
    .max_size(1)
    .on_oversize(OnOversize::Warn)
    .build()
    .await
    .expect("warn builds the pool without the server")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn debug_output_shows_the_status() {
        let pool = unreachable_pool().await;
        let debug = format!("{pool:?}");
        assert!(debug.contains("max_size: 1"), "{debug}");
    }

    /// `map_pool_err` lowers each deadpool timeout variant into the
    /// matching `DjogiError::PoolTimeout { phase }`.
    #[test]
    fn map_pool_err_lowers_timeouts() {
        use deadpool_postgres::{PoolError, TimeoutType};

        for (kind, expected) in [
            (TimeoutType::Wait, "wait"),
            (TimeoutType::Create, "create"),
            (TimeoutType::Recycle, "recycle"),
        ] {
            match map_pool_err(PoolError::Timeout(kind), Duration::from_secs(3)) {
                DjogiError::PoolTimeout { phase, waited, .. } => {
                    assert_eq!((phase, waited), (expected, Duration::from_secs(3)));
                }
                other => panic!("expected PoolTimeout({expected}), got: {other:?}"),
            }
        }
    }

    /// PoolTimeout is classified as transient — generic retry helpers
    /// must treat it as a back-off-and-retry condition, not a permanent
    /// failure.
    #[test]
    fn pool_timeout_is_transient() {
        let err = DjogiError::wait_timed_out();
        assert!(err.is_transient(), "PoolTimeout must be transient");
        assert!(!err.is_terminal(), "PoolTimeout must NOT be terminal");
    }

    /// `with_client` accepts the documented closure shape. Live
    /// execution (closure body actually running against a checked-out
    /// connection) requires a reachable Postgres and lives in the
    /// integration tests (`pool_with_client_returns_connection_on_ok` /
    /// `pool_with_client_detaches_on_panic`).
    #[allow(dead_code)] // type-check only — body never runs
    fn with_client_accepts_documented_closure_shape() {
        fn _check(
            pool: &DjogiPool,
        ) -> impl std::future::Future<Output = Result<i32, DjogiError>> + '_ {
            pool.with_client(|client| {
                Box::pin(async move {
                    // Body never runs in this static type-check;
                    // suppress the unused-variable warning by binding
                    // and dropping. The compile-time assertion is that
                    // a `&mut tokio_postgres::Client` body returning
                    // `Result<i32, DjogiError>` satisfies the bound.
                    let _ = client;
                    Ok(42)
                })
            })
        }
    }
}
