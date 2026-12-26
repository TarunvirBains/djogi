//! How many connections a pool may open.
//!
//! PostgreSQL limits connections for the server, the database and the login
//! role. [`DjogiPoolBuilder::build`](crate::pg::pool::DjogiPoolBuilder::build)
//! reads those limits and compares them with the live pools of this process for
//! the same database:
//!
//! ```text
//! all pools together     <= min(max_connections - reserved slots, database limit) - headroom
//! pools of the same role <= role limit - headroom
//! ```
//!
//! The first pool of a role reads the limits over a short connection of its
//! own. Later pools of that role for the same servers and database take them
//! from memory. The record is dropped with the last pool for the database, so
//! the next one reads the limits again. A limit an administrator changes
//! meanwhile is therefore not noticed until then; [`connection_report`] always
//! asks the server.
//!
//! While the server cannot be reached, or refuses because it is starting, is
//! shutting down or has no free slot, the read is repeated every 250 ms until
//! the pool's wait timeout is over. Every other error is returned at once.
//!
//! Only the pools of this process are counted. The headroom passed to
//! [`DjogiPool::builder`] must cover everything else: other instances, pools
//! for other databases on the same server, `psql`, backups, and the connection
//! the notification listener keeps open outside the pool.

use crate::pg::pool::{DjogiPool, StructuralNoticeConnect};
use crate::{DbError, DjogiError};
use deadpool_postgres::Connect as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::OnceCell;

/// What building a pool does when its size does not fit the connection budget.
///
/// Written `"error"`, `"warn"` or `"clamp"` in `Djogi.toml` and in
/// `DJOGI_DATABASE_ON_OVERSIZE`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum OnOversize {
    /// Refuse to build the pool.
    #[default]
    Error,
    /// Build the pool at the requested size and log a warning. Limits that
    /// cannot be read are also only logged: with an unreachable server the pool
    /// is built unchecked once the wait timeout is over. Use it behind a
    /// connection pooler such as PgBouncer, where the limits read are the
    /// server's, not the pooler's.
    Warn,
    /// Build the pool with the room that is left and log the reduced size.
    /// Refuse when less than
    /// [`DjogiPoolBuilder::require_min_size`](crate::pg::pool::DjogiPoolBuilder::require_min_size)
    /// is left.
    Clamp,
}

impl std::str::FromStr for OnOversize {
    type Err = DjogiError;

    fn from_str(value: &str) -> Result<Self, DjogiError> {
        match value {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "clamp" => Ok(Self::Clamp),
            other => Err(DjogiError::Validation(format!(
                "on_oversize must be \"error\", \"warn\" or \"clamp\", not {other:?}"
            ))),
        }
    }
}

/// The configured connection limits that apply to one login role on one
/// database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionLimits {
    /// The server's `max_connections`.
    pub max_connections: u32,
    /// Slots of `max_connections` this role cannot use:
    /// `superuser_reserved_connections` and `reserved_connections`, unless the
    /// role is a superuser or a member of `pg_use_reserved_connections`.
    pub reserved: u32,
    /// The role's `CONNECTION LIMIT`; `None` when there is none or the role is
    /// a superuser.
    pub role: Option<u32>,
    /// The database's `CONNECTION LIMIT`; `None` when there is none or the
    /// role is a superuser.
    pub database: Option<u32>,
}

impl ConnectionLimits {
    /// The largest number of connections this role can have on this database.
    pub fn usable(&self) -> u32 {
        self.shared().min(self.role.unwrap_or(u32::MAX))
    }

    /// The part of the limits that sessions of every role count against.
    fn shared(&self) -> u32 {
        self.max_connections
            .saturating_sub(self.reserved)
            .min(self.database.unwrap_or(u32::MAX))
    }
}

impl std::fmt::Display for ConnectionLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (server max_connections {} less {} reserved",
            self.usable(),
            self.max_connections,
            self.reserved
        )?;
        if let Some(limit) = self.role {
            write!(f, ", role limit {limit}")?;
        }
        if let Some(limit) = self.database {
            write!(f, ", database limit {limit}")?;
        }
        f.write_str(")")
    }
}

/// The limits and the sessions open now, from [`connection_report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionReport {
    /// The configured limits.
    pub limits: ConnectionLimits,
    /// Sessions open on the server.
    pub server_sessions: u32,
    /// Sessions of the same login role, on any database.
    pub role_sessions: u32,
    /// Sessions on the same database, of any role.
    pub database_sessions: u32,
}

/// Ask the server for the connection limits and the sessions open now.
///
/// The counts are a snapshot and include sessions this process cannot see
/// otherwise. They do not affect the size of any pool.
///
/// ```no_run
/// # async fn example(pool: &djogi::pg::pool::DjogiPool) -> Result<(), djogi::DjogiError> {
/// let report = djogi::pg::limits::connection_report(pool).await?;
/// println!("{} of {} in use", report.role_sessions, report.limits.usable());
/// # Ok(())
/// # }
/// ```
///
/// # Errors
/// [`DjogiError::PoolTimeout`] or [`DjogiError::Db`] when the checkout or the
/// query fails.
#[allow(clippy::disallowed_methods)]
pub async fn connection_report(pool: &DjogiPool) -> Result<ConnectionReport, DjogiError> {
    pool.with_client(|client| {
        Box::pin(async move {
            let limits = query_limits(client).await?;
            let row = client
                .query_one(SESSIONS_SQL, &[])
                .await
                .map_err(DjogiError::from)?;
            Ok(ConnectionReport {
                limits,
                server_sessions: unsigned(&row, 0)?,
                role_sessions: unsigned(&row, 1)?,
                database_sessions: unsigned(&row, 2)?,
            })
        })
    })
    .await
}

/// Every login role can read these catalogs and settings. `reserved_connections`
/// and its role are looked up so that they may be absent: a server too old to
/// have them must still reach the version check.
const LIMITS_SQL: &str = "\
SELECT pg_catalog.current_setting('max_connections')::int4, \
       pg_catalog.current_setting('superuser_reserved_connections')::int4, \
       COALESCE(pg_catalog.current_setting('reserved_connections', true)::int4, 0), \
       r.rolsuper, \
       EXISTS (SELECT 1 FROM pg_catalog.pg_roles p \
               WHERE p.rolname = 'pg_use_reserved_connections' \
                 AND pg_catalog.pg_has_role(r.oid, p.oid, 'USAGE')), \
       r.rolconnlimit, \
       d.datconnlimit \
FROM pg_catalog.pg_roles r, pg_catalog.pg_database d \
WHERE r.rolname = session_user AND d.datname = pg_catalog.current_database()";

/// `backend_type` is hidden from other roles, so client sessions are the rows
/// that have both a user and a database.
const SESSIONS_SQL: &str = "\
SELECT pg_catalog.count(*)::int4, \
       (pg_catalog.count(*) FILTER (WHERE usename = session_user))::int4, \
       (pg_catalog.count(*) FILTER (WHERE datname = pg_catalog.current_database()))::int4 \
FROM pg_catalog.pg_stat_activity \
WHERE usename IS NOT NULL AND datname IS NOT NULL";

/// One row of [`LIMITS_SQL`].
struct LimitRow {
    max_connections: u32,
    superuser_reserved: u32,
    reserved: u32,
    superuser: bool,
    uses_reserved: bool,
    role_limit: i32,
    database_limit: i32,
}

impl From<LimitRow> for ConnectionLimits {
    fn from(row: LimitRow) -> Self {
        let reserved = match (row.superuser, row.uses_reserved) {
            (true, _) => 0,
            (false, true) => row.superuser_reserved,
            (false, false) => row.superuser_reserved.saturating_add(row.reserved),
        };
        // PostgreSQL stores "no limit" as -1 and exempts superusers.
        let limit = |value: i32| u32::try_from(value).ok().filter(|_| !row.superuser);
        Self {
            max_connections: row.max_connections,
            reserved,
            role: limit(row.role_limit),
            database: limit(row.database_limit),
        }
    }
}

fn column<'a, T: tokio_postgres::types::FromSql<'a>>(
    row: &'a tokio_postgres::Row,
    index: usize,
) -> Result<T, DjogiError> {
    row.try_get(index)
        .map_err(|e| DjogiError::Db(DbError::other(format!("connection limits: {e}"))))
}

fn unsigned(row: &tokio_postgres::Row, index: usize) -> Result<u32, DjogiError> {
    let value: i32 = column(row, index)?;
    u32::try_from(value).map_err(|_| {
        DjogiError::Db(DbError::other(format!(
            "connection limits: column {index} is negative: {value}"
        )))
    })
}

#[allow(clippy::disallowed_methods)]
async fn query_limits(client: &tokio_postgres::Client) -> Result<ConnectionLimits, DjogiError> {
    let row = client
        .query_one(LIMITS_SQL, &[])
        .await
        .map_err(DjogiError::from)?;
    Ok(LimitRow {
        max_connections: unsigned(&row, 0)?,
        superuser_reserved: unsigned(&row, 1)?,
        reserved: unsigned(&row, 2)?,
        superuser: column(&row, 3)?,
        uses_reserved: column(&row, 4)?,
        role_limit: column(&row, 5)?,
        database_limit: column(&row, 6)?,
    }
    .into())
}

/// Read the limits over a connection that is closed again. It does not come
/// from the pool: the pool does not exist yet, and a pooled connection would be
/// driven by the runtime that built the pool, which need not be the one that
/// uses it.
async fn read_limits(config: &tokio_postgres::Config) -> Result<ConnectionLimits, DjogiError> {
    let (client, driver) = StructuralNoticeConnect
        .connect(config)
        .await
        .map_err(DjogiError::from)?;
    // Closes the connection when dropped, also when the caller stops waiting.
    let client = deadpool_postgres::ClientWrapper::new(client, driver);
    query_limits(&client).await
}

/// The time between two attempts to reach a server that is not available.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

/// Repeat `attempt` for as long as it fails in a way that waiting can fix; see
/// [`DjogiError::unavailable`]. Has no limit of its own: the caller bounds it.
/// `last_failure` is cleared and then holds the reason of the last failed
/// attempt.
pub(crate) async fn until_available<T, F>(
    last_failure: &Mutex<Option<String>>,
    mut attempt: impl FnMut() -> F,
) -> Result<T, DjogiError>
where
    F: Future<Output = Result<T, DjogiError>>,
{
    *lock(last_failure) = None;
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some(reason) = error.unavailable() else {
            return Err(error);
        };
        *lock(last_failure) = Some(reason);
        tokio::time::sleep(RETRY_PAUSE).await;
    }
}

/// Which pools share a record: those with the same servers and database, as
/// written in the connection URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DatabaseKey {
    servers: Vec<(String, u16)>,
    /// With several servers this decides which of them the pool uses.
    session: Option<String>,
    /// `None` when the URL names neither a database nor a user.
    database: Option<String>,
}

impl DatabaseKey {
    fn new(config: &tokio_postgres::Config) -> Self {
        // The driver connects to `hostaddr` where it is given.
        let hosts: Vec<String> = if config.get_hostaddrs().is_empty() {
            let hosts = config.get_hosts().iter();
            hosts.map(|host| format!("{host:?}")).collect()
        } else {
            let addresses = config.get_hostaddrs().iter();
            addresses.map(ToString::to_string).collect()
        };
        // One port stands for all servers; without one it is 5432.
        let ports = config.get_ports();
        let port = |index| *ports.get(index).or(ports.first()).unwrap_or(&5432);
        let session = (hosts.len() > 1).then(|| format!("{:?}", config.get_target_session_attrs()));
        Self {
            servers: hosts
                .into_iter()
                .enumerate()
                .map(|(index, host)| (host, port(index)))
                .collect(),
            session,
            // The server uses the user's name for a missing database.
            database: config.get_dbname().or(config.get_user()).map(str::to_owned),
        }
    }
}

/// The login role in the connection URL; `None` stands for the name of the
/// operating system's user.
type Role = Option<String>;

/// The databases this process has live pools for. Each pool keeps its record
/// alive through its [`PoolShare`]; the registry holds only weak references.
#[derive(Default)]
pub(crate) struct LimitRegistry(Mutex<HashMap<DatabaseKey, Weak<DatabaseRecord>>>);

impl LimitRegistry {
    /// The registry of this process.
    pub(crate) fn global() -> &'static Self {
        static REGISTRY: OnceLock<LimitRegistry> = OnceLock::new();
        REGISTRY.get_or_init(Self::default)
    }

    fn record(&self, key: DatabaseKey) -> Arc<DatabaseRecord> {
        let mut records = lock(&self.0);
        if let Some(record) = records.get(&key).and_then(Weak::upgrade) {
            return record;
        }
        records.retain(|_, record| record.strong_count() > 0);
        let record = Arc::new(DatabaseRecord::default());
        records.insert(key, Arc::downgrade(&record));
        record
    }

    /// Check a new pool against the budget of its database and record its
    /// size. Takes at most `request.wait_timeout`.
    pub(crate) async fn admit(
        &self,
        config: &tokio_postgres::Config,
        request: PoolRequest,
    ) -> Result<PoolShare, DjogiError> {
        let record = self.record(DatabaseKey::new(config));
        let role: Role = config.get_user().map(str::to_owned);
        match record.limits(&role, config, request.wait_timeout).await {
            Ok(limits) => record.share(role, Some(limits), None, request),
            Err(error) if request.on_oversize == OnOversize::Warn => {
                let warning = format!(
                    "connection limits could not be read, so the pool size is not checked: {error}"
                );
                record.share(role, None, Some(warning), request)
            }
            Err(error) => Err(error),
        }
    }
}

/// A new pool, as far as the budget is concerned.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PoolRequest {
    pub(crate) max_size: usize,
    pub(crate) min_size: usize,
    pub(crate) headroom: u32,
    pub(crate) on_oversize: OnOversize,
    pub(crate) wait_timeout: Duration,
}

/// What is known about one database while a pool for it is alive.
#[derive(Default)]
struct DatabaseRecord {
    readings: Mutex<HashMap<Role, Arc<Reading>>>,
    usage: Mutex<Usage>,
}

/// The limits of one role on the database.
#[derive(Default)]
struct Reading {
    limits: OnceCell<ConnectionLimits>,
    /// Why the last attempt to read them failed. Kept here so that a pool that
    /// waited for another pool's attempts can also report it.
    last_failure: Mutex<Option<String>>,
}

/// The live pools of the database.
#[derive(Default)]
struct Usage {
    /// The headroom of the enforcing pools; meaningless while there are none.
    headroom: u32,
    roles: HashMap<Role, RoleUsage>,
}

#[derive(Default)]
struct RoleUsage {
    /// Sum of the `max_size` of the role's live pools.
    held: usize,
    /// How many of them enforce the budget. Those built with
    /// [`OnOversize::Warn`] do not.
    enforcing: usize,
    /// [`ConnectionLimits::shared`] of the enforcing pools.
    shared_limit: u32,
}

impl DatabaseRecord {
    /// The limits of `role`, read at most once. Concurrent first pools share
    /// one read, and each waits no longer than its own `wait_timeout`: when the
    /// one that is reading gives up, the next one takes over.
    async fn limits(
        &self,
        role: &Role,
        config: &tokio_postgres::Config,
        wait_timeout: Duration,
    ) -> Result<ConnectionLimits, DjogiError> {
        let reading = Arc::clone(lock(&self.readings).entry(role.clone()).or_default());
        let read = reading
            .limits
            .get_or_try_init(|| until_available(&reading.last_failure, || read_limits(config)));
        match tokio::time::timeout(wait_timeout, read).await {
            Ok(limits) => limits.copied(),
            Err(_) => Err(DjogiError::PoolTimeout {
                phase: "limits",
                waited: wait_timeout,
                last_failure: lock(&reading.last_failure).clone(),
            }),
        }
    }

    fn share(
        self: Arc<Self>,
        role: Role,
        limits: Option<ConnectionLimits>,
        mut warning: Option<String>,
        request: PoolRequest,
    ) -> Result<PoolShare, DjogiError> {
        let PoolRequest {
            max_size, headroom, ..
        } = request;
        let enforces = request.on_oversize != OnOversize::Warn;
        let mut usage = lock(&self.usage);
        let enforced = usage.roles.values().any(|role| role.enforcing > 0);
        if enforces && enforced && usage.headroom != headroom {
            return Err(DjogiError::Validation(format!(
                "connection headroom {headroom} differs from the {} another live pool for this \
                 database was built with; use one value for both",
                usage.headroom
            )));
        }
        let mut size = max_size;
        if let Some(limits) = limits {
            let room = Room::new(&usage, &role, limits, headroom);
            if max_size > room.left {
                let (fitted, reason) = oversize(limits, room, request)?;
                size = fitted;
                warning = Some(reason);
            }
        }
        if let Some(warning) = &warning {
            tracing::warn!(target: "djogi::pg", "{warning}");
        }
        let entry = usage.roles.entry(role.clone()).or_default();
        entry.held = entry.held.saturating_add(size);
        if enforces {
            entry.enforcing += 1;
            entry.shared_limit = limits.map_or(u32::MAX, |limits| limits.shared());
            usage.headroom = headroom;
        }
        drop(usage);
        Ok(PoolShare {
            record: self,
            role,
            size,
            enforces,
            limits,
            warning,
        })
    }
}

/// What the live pools leave for one more pool.
#[derive(Clone, Copy)]
struct Room {
    left: usize,
    /// Held by all live pools for the database.
    held: usize,
    /// Held by those of the same role.
    held_by_role: usize,
    /// A role with an enforcing pool that has a lower limit than this one.
    lower_limit: Option<u32>,
}

impl Room {
    fn new(usage: &Usage, role: &Role, limits: ConnectionLimits, headroom: u32) -> Self {
        let held = usage.roles.values().map(|role| role.held).sum();
        let held_by_role = usage.roles.get(role).map_or(0, |role| role.held);
        // A role that may use reserved slots, or ignores the database's limit,
        // must not take what the pools of another role were promised.
        let others = usage.roles.values().filter(|role| role.enforcing > 0);
        let lower_limit = others
            .map(|role| role.shared_limit)
            .min()
            .filter(|lowest| *lowest < limits.shared());
        let left = |limit: u32, held| to_usize(limit.saturating_sub(headroom)).saturating_sub(held);
        let shared = left(lower_limit.unwrap_or(limits.shared()), held);
        let own = limits
            .role
            .map_or(usize::MAX, |limit| left(limit, held_by_role));
        Self {
            left: shared.min(own),
            held,
            held_by_role,
            lower_limit,
        }
    }
}

/// The size to use for a pool that asks for more than is left, and why.
fn oversize(
    limits: ConnectionLimits,
    room: Room,
    request: PoolRequest,
) -> Result<(usize, String), DjogiError> {
    let PoolRequest {
        max_size,
        min_size,
        headroom,
        on_oversize,
        ..
    } = request;
    let left = room.left;
    let (reason, remedy) = if limits.usable() <= headroom {
        let reason = format!(
            "connection headroom {headroom} leaves no connection for a pool: the database allows \
             {limits}"
        );
        (reason, "Lower the headroom or raise the database's limit")
    } else {
        let lower_limit = room.lower_limit.map_or(String::new(), |limit| {
            format!(", another role with a live pool may use only {limit}")
        });
        let reason = format!(
            "pool max_size {max_size} does not fit: {left} connections are left. The database \
             allows {limits}{lower_limit}, the connection headroom is {headroom} and other live \
             pools of this process hold {}, {} of them for the same role",
            room.held, room.held_by_role
        );
        (
            reason,
            "Lower max_size (DJOGI_DATABASE_MAX_CONNECTIONS, [database].max_connections or \
             DjogiPoolBuilder::max_size), lower the headroom, raise the database's limit, or set \
             on_oversize to \"clamp\" or \"warn\"",
        )
    };
    match on_oversize {
        OnOversize::Warn => Ok((max_size, reason)),
        OnOversize::Clamp if left >= min_size => {
            Ok((left, format!("{reason}; using max_size {left}")))
        }
        OnOversize::Clamp => Err(DjogiError::Validation(format!(
            "{reason}. The pool needs at least {min_size}, so it cannot be clamped"
        ))),
        OnOversize::Error => Err(DjogiError::Validation(format!("{reason}. {remedy}"))),
    }
}

/// `usize` is at least 32 bits on every platform Djogi targets.
fn to_usize(value: u32) -> usize {
    value as usize
}

/// The panics these mutexes can see leave their contents consistent.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One pool's part of the budget, given back when the last clone of the pool
/// is dropped.
pub(crate) struct PoolShare {
    record: Arc<DatabaseRecord>,
    role: Role,
    size: usize,
    enforces: bool,
    limits: Option<ConnectionLimits>,
    warning: Option<String>,
}

impl PoolShare {
    pub(crate) fn size(&self) -> usize {
        self.size
    }

    pub(crate) fn limits(&self) -> Option<ConnectionLimits> {
        self.limits
    }

    pub(crate) fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

impl Drop for PoolShare {
    fn drop(&mut self) {
        let mut usage = lock(&self.record.usage);
        if let Some(role) = usage.roles.get_mut(&self.role) {
            role.held = role.held.saturating_sub(self.size);
            role.enforcing = role.enforcing.saturating_sub(usize::from(self.enforces));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(1);

    fn row(superuser: bool, uses_reserved: bool, role_limit: i32, database_limit: i32) -> LimitRow {
        LimitRow {
            max_connections: 100,
            superuser_reserved: 3,
            reserved: 5,
            superuser,
            uses_reserved,
            role_limit,
            database_limit,
        }
    }

    fn key(url: &str) -> DatabaseKey {
        DatabaseKey::new(&url.parse().expect("URL"))
    }

    fn request(max_size: usize, headroom: u32, on_oversize: OnOversize) -> PoolRequest {
        PoolRequest {
            max_size,
            min_size: 1,
            headroom,
            on_oversize,
            wait_timeout: WAIT,
        }
    }

    #[test]
    fn the_smallest_limit_that_applies_counts() {
        let usable = |row: LimitRow| ConnectionLimits::from(row).usable();
        assert_eq!(usable(row(false, false, -1, -1)), 92);
        assert_eq!(usable(row(false, true, -1, -1)), 97, "reserved_connections");
        assert_eq!(usable(row(false, false, 10, 20)), 10);
        assert_eq!(usable(row(false, false, 30, 20)), 20);
        assert_eq!(usable(row(false, false, 0, -1)), 0, "0 refuses everyone");
        assert_eq!(usable(row(true, false, 10, 20)), 100, "superuser");
    }

    #[test]
    fn pools_share_a_record_by_servers_and_database() {
        // djogi-allow-secret: invented password on a host that does not exist
        let base = key("postgres://app:secret@db:5432/main");
        for same in [
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://app:other@db:5432/main",
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://ops:secret@db:5432/main",
            "postgres://app@db/main?application_name=web",
        ] {
            assert_eq!(base, key(same), "{same}");
        }
        assert!(!format!("{base:?}").contains("secret"));
        for other in [
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://app:secret@db:5433/main",
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://app:secret@db:5432/logs",
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://app:secret@db2:5432/main",
            // djogi-allow-secret: invented password on a host that does not exist
            "postgres://app:secret@db:5432,db2:5432/main",
        ] {
            assert_ne!(base, key(other), "{other}");
        }
        assert_eq!(key("postgres://app@db"), key("postgres://ops@db/app"));
        assert_ne!(
            key("postgres://app@a,b/main?target_session_attrs=read-write"),
            key("postgres://app@a,b/main?target_session_attrs=read-only")
        );
    }

    #[test]
    fn a_record_lives_as_long_as_its_users() {
        let registry = LimitRegistry::default();
        let first = registry.record(key("postgres://a@db/one"));
        let again = registry.record(key("postgres://b@db/one"));
        assert!(Arc::ptr_eq(&first, &again));
        drop((first, again));
        let _other = registry.record(key("postgres://a@db/two"));
        assert_eq!(lock(&registry.0).len(), 1, "the unused record is gone");
    }

    /// Superusers may use the reserved slots, but not the ones promised to a
    /// live pool of an ordinary role.
    #[test]
    fn a_role_with_higher_limits_respects_the_pools_of_the_others() {
        let record = Arc::new(DatabaseRecord::default());
        let share = |name: &str, row: LimitRow, request| {
            let role = Some(name.to_owned());
            Arc::clone(&record).share(role, Some(row.into()), None, request)
        };
        let ordinary = || row(false, false, -1, 20);
        let admin = || row(true, false, -1, -1);
        let app = share("app", ordinary(), request(10, 5, OnOversize::Error)).expect("10 of 15");
        assert!(share("admin", admin(), request(6, 5, OnOversize::Error)).is_err());
        let clamped = share("admin", admin(), request(6, 5, OnOversize::Clamp));
        assert_eq!(clamped.expect("5 left").size(), 5);
        drop(app);
        share("admin", admin(), request(95, 5, OnOversize::Error)).expect("95 of 95");
    }

    #[test]
    fn the_headroom_is_compared_with_enforcing_pools_only() {
        let record = Arc::new(DatabaseRecord::default());
        let share = |request| {
            let limits = Some(row(false, false, -1, -1).into());
            Arc::clone(&record).share(None, limits, None, request)
        };
        let _unchecked = share(request(1, 40, OnOversize::Warn)).expect("warn");
        let first = share(request(1, 2, OnOversize::Error)).expect("2");
        let second = share(request(1, 2, OnOversize::Clamp)).expect("2");
        drop(first);
        assert!(share(request(1, 3, OnOversize::Error)).is_err());
        drop(second);
        share(request(1, 3, OnOversize::Error)).expect("no enforcing pool is left");
    }

    #[tokio::test]
    async fn a_new_wait_does_not_report_the_failure_of_an_earlier_one() {
        let last_failure = Mutex::new(Some("earlier".to_owned()));
        let silent = until_available(&last_failure, std::future::pending::<Result<(), _>>);
        let outcome = tokio::time::timeout(Duration::from_millis(10), silent).await;
        assert!(outcome.is_err());
        assert_eq!(*lock(&last_failure), None);
    }

    #[test]
    fn policies_are_written_in_lower_case() {
        let clamp = "clamp".parse::<OnOversize>().expect("known");
        assert_eq!(clamp, OnOversize::Clamp);
        assert!("Clamp".parse::<OnOversize>().is_err());
        assert_eq!(OnOversize::default(), OnOversize::Error);
    }
}
