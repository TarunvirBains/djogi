> [Back to roadmap index](./index.md) | [User guides](../guide/index.md)

# Security

> **Status: PARTLY IMPLEMENTED.** `#[model(tenant_key = "...")]`, the
> `DjogiAuth` trait, `AuthContext`, password hashing and auto-`set_tenant`
> exist. Djogi does **not** create or enable any row-level security policy
> (djogi#610): until you write and apply the policy yourself, tenant rows are
> not isolated. The authoritative current API is in
> [`docs/guide/auth.md`](../guide/auth.md) and
> [`docs/guide/tenancy.md`](../guide/tenancy.md). The rest of this page is
> design history; its snippets may not match the current surface.

This guide covers Row Level Security (RLS) isolation for multi-tenant models, the `_insecurely()` escape hatch, the `DjogiAuth` trait, role switching, schema snapshot signing, and common security anti-patterns.

Isolation between tenants is enforced by PostgreSQL only once you have applied a row-level security policy to the table.

---

## 1. Row Level Security Overview

PostgreSQL Row Level Security restricts which rows a connection can see and modify based on session-level variables. For models annotated with `#[model(tenant_key = "...")]`, Djogi sets the tenant variable that your policy reads.

**When to use RLS:**

- Your application serves multiple tenants (organizations, workspaces, accounts) and the data for different tenants must be isolated at the database level.
- You want isolation that holds even if application code has a bug — a query that forgets a `WHERE org_id = $1` clause should return zero rows, not all tenants' data.
- You need a compliance guarantee that cross-tenant data leaks are structurally impossible, not just policy-enforced.

**When not to use RLS:**

- Single-tenant applications where all data belongs to one owner.
- Reference data tables (country codes, fuel types) that are intentionally shared across all tenants.
- Tables that RLS would complicate with no security benefit (internal infrastructure tables).

RLS adds a Postgres policy check to every query on the table. The performance cost is a single config variable read per query — negligible in practice. The safety benefit is that even a SQL injection attack against your query layer cannot cross tenant boundaries.

---

## 2. `#[model(tenant_key = "field")]`

Annotating a model with `tenant_key` tells Djogi to:

1. Treat the named field, which you declare yourself, as the tenant column
2. Issue `set_tenant` automatically when the context carries an `AuthContext` with a `tenant_id`
3. Generate `_insecurely()` helpers, which do not bypass a policy (see section 5)

```rust
use djogi::prelude::*;

#[model(table = "invoices", tenant_key = "org_id")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invoice {
    pub org_id: HeerId,          // tenant discriminator — explicit field, not injected
    pub number: String,
    pub total_cents: i64,
    pub status: String,
    pub due_date: time::Date,
}
```

Neither `djogi migrations compose` nor `sync_models` emits a policy. Write it
in your own migration, for example:

```sql
ALTER TABLE invoices ENABLE ROW LEVEL SECURITY;
ALTER TABLE invoices FORCE ROW LEVEL SECURITY;

CREATE POLICY invoices_tenant_isolation ON invoices
    USING (org_id = current_setting('app.tenant_id', true)::bigint)
    WITH CHECK (org_id = current_setting('app.tenant_id', true)::bigint);
```

---

## 3. `DjogiContext::set_tenant(tenant_id)`

For RLS to work, every database transaction that accesses tenant-scoped tables must set the tenant context before any query fires. When a context carries an `AuthContext` with `tenant_id`, tenant-keyed CRUD/QuerySet operations auto-issue `set_tenant`; code that does not attach auth context must set it explicitly inside the transaction.

```rust
use djogi::prelude::*;

async fn list_invoices(
    State(pool): State<DjogiPool>,
    Extension(current_org): Extension<HeerId>,  // set by your auth middleware
) -> impl IntoResponse {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    let invoices = atomic(&mut ctx, |tx| Box::pin(async move {
        // Set the tenant context — all queries in this transaction see only org's rows.
        tx.set_tenant(&current_org.to_string()).await?;

        Invoice::objects()
            .filter(|f| f.status().eq("open"))
            .order_by(|f| f.due_date().asc())
            .fetch_all(tx).await
    })).await?;

    Json(invoices).into_response()
}
```

Under the hood, `set_tenant()` executes:

```sql
SET LOCAL app.tenant_id = '8312847293';
```

`SET LOCAL` means the variable is scoped to the current transaction — it is cleared automatically when the transaction ends (commit or rollback). You cannot accidentally leak a tenant context between requests.

> **Warning:** Never call `SET app.tenant_id` without `LOCAL`. A session-level `SET` persists on the connection for the lifetime of the connection pool slot — if the connection is reused for a different tenant's request, the wrong tenant context will be active. Always use `DjogiContext::set_tenant(...)` inside `atomic(...)`; it uses transaction-local state.

### Using `DjogiContext::set_tenant(...)` in middleware

The standard pattern is a web-framework middleware layer that extracts the tenant from the authenticated session and injects it into the request. The example below uses Axum; the same pattern works with any other Rust web framework. Djogi has no per-framework Cargo features, so you wire the middleware yourself.

```rust
// auth/middleware.rs — Axum example (application code; add `axum` to your own dependencies)
use axum::{extract::State, middleware::Next, response::Response};
use axum::http::Request;

pub async fn tenant_context_middleware<B>(
    State(pool): State<DjogiPool>,
    mut request: Request<B>,
    next: Next<B>,
) -> Response {
    // Your auth logic — extract org_id from JWT, session, API key, etc.
    let org_id: HeerId = extract_org_id_from_request(&request)?;

    // Inject into request extensions for handlers to use
    request.extensions_mut().insert(org_id);

    next.run(request).await
}
```

Individual handlers then start a transaction and set the tenant:

```rust
async fn create_invoice(
    State(pool): State<DjogiPool>,
    Extension(org_id): Extension<HeerId>,
    Json(input): Json<CreateInvoiceInput>,
) -> impl IntoResponse {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    let invoice = atomic(&mut ctx, |tx| Box::pin(async move {
        tx.set_tenant(&org_id.to_string()).await?;

        Invoice::create(tx, Invoice {
            org_id,
            number: input.number,
            total_cents: input.total_cents,
            status: "open".into(),
            due_date: input.due_date,
            ..Default::default()
        }).await
    })).await?;

    Json(invoice).into_response()
}
```

---

## 4. `TenantScoped<T>`

Not implemented: Djogi has no `TenantScoped<T>` type. Pass the tenant id to your
service methods as an ordinary argument.

---

## 5. `_insecurely()` Methods

Tenant-keyed models get `_insecurely()` helpers. Despite the name they do **not**
bypass row-level security. The model-level helpers issue
`SET LOCAL row_security = off`, which makes a statement that a policy would
filter fail with an error; only a role that already bypasses RLS (a superuser,
or a role with `BYPASSRLS`) sees every row. `objects_insecurely()` returns the
same queryset as `objects()`.

Each model-level helper emits a `tracing::warn!` with the model, the method and
the caller's source location. Nothing is written to the event-log database, and
no SQL or stack trace is recorded.

Keep these helpers in reviewed administrative code.

---

## 6. `DJOGI_ENV` Toggle

Setting `DJOGI_ENV=production` makes destructive or development-only commands
refuse, such as `djogi db reset` and `djogi migrations attune --squash`. It does
not require snapshot signing, raise alerts or change how queries run.

---

## 7. `DjogiAuth` Trait

`DjogiAuth` is the extension point for swapping credential sources — database users, API keys, JWT claims, session tokens. Applications extract credentials through their HTTP framework and pass the token to `DjogiAuth::authenticate`, which resolves it to an `AuthContext`; providers implement `authenticate` and `verify`. Djogi does not supply automatic HTTP credential extraction or per-framework adapters. See the [authentication guide](../guide/auth.md).

---

## 8. Role Switching with `DjogiContext::set_role()`

Djogi supports Postgres role switching for fine-grained permission control. This is distinct from RLS — role switching changes which Postgres permissions apply, while RLS restricts row visibility. They can be used together.

```rust
use djogi::context::DjogiContext;

async fn admin_report(State(pool): State<DjogiPool>) -> impl IntoResponse {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    let all_invoices = atomic(&mut ctx, |tx| Box::pin(async move {
        // Switch to an admin role that your own policies and grants allow
        tx.set_role("djogi_admin").await?;

        Invoice::objects()
            .fetch_all(tx).await
    })).await?;
    Json(all_invoices).into_response()
}
```

**Use role switching when:**

- You have database objects with permission grants tied to specific Postgres roles
- You need the database-level audit trail (Postgres logs) to reflect which role performed an operation
- You are managing schema objects that require elevated privileges

**Do not use role switching as a substitute for RLS.** RLS provides row-level isolation that persists even if the application has a bug. Role switching is a privilege mechanism, not an isolation mechanism.

---

## 9. Schema Snapshot Signing

`migrations/schema_snapshot.json` is the source of truth for the migration differ.
An HMAC-SHA256 signature of the snapshot is recorded in the DDL audit table when
migrations are applied, keyed by `DJOGI_SNAPSHOT_SIGNING_KEY`:

```bash
# 64 hex characters (32 bytes); keep it in a secrets manager
export DJOGI_SNAPSHOT_SIGNING_KEY="..."
```

`djogi verify` compares the snapshots on disk with the recorded signatures.
`djogi migrations status` does not check signatures.

> **Warning:** When the key is unset, signing falls back to an all-zero key and
> nothing refuses to start. Such a signature detects accidental edits, not
> deliberate tampering.

---

## 10. Security Anti-Patterns

The following patterns are common mistakes that compromise isolation, auditability, or correctness.

### Anti-pattern: Skipping `set_tenant()` and filtering manually

```rust
// WRONG — application-layer filtering is not defense in depth
let mut ctx = DjogiContext::from_pool(pool.clone());
Invoice::objects()
    .filter(|f| f.org_id().eq(org_id))
    .fetch_all(&mut ctx).await?;  // pool-backed ctx — no transaction, no RLS context
```

If the filter is accidentally removed, or if there is a bug in the org_id extraction, all tenants' data is exposed. The fix is to use `DjogiContext::set_tenant(...)` inside a transaction so a policy you have applied enforces isolation:

```rust
// CORRECT — your applied RLS policy enforces isolation at the database level
let mut ctx = DjogiContext::from_pool(pool.clone());
atomic(&mut ctx, |tx| Box::pin(async move {
    tx.set_tenant(&org_id.to_string()).await?;
    Invoice::objects()
        .filter(|f| f.org_id().eq(org_id))  // belt-and-suspenders; RLS is the real guard
        .fetch_all(tx).await
})).await?;
```

### Anti-pattern: `_insecurely()` in request handlers

```rust
// WRONG — bypasses tenant isolation in a user-facing endpoint
async fn get_invoice(Path(id): Path<HeerIdRecencyBiased>, State(pool): State<DjogiPool>) -> impl IntoResponse {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    let invoice = Invoice::objects_insecurely()
        .filter(|f| f.id().eq(id))
        .fetch_one(&mut ctx).await?;  // any user can access any org's invoice
    Json(invoice)
}
```

Any user who guesses or enumerates an invoice ID can access any organization's invoice. The fix is to set tenant context:

```rust
// CORRECT
async fn get_invoice(
    Path(id): Path<HeerId>,
    State(pool): State<DjogiPool>,
    Extension(org_id): Extension<HeerId>,
) -> impl IntoResponse {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    let invoice = atomic(&mut ctx, |tx| Box::pin(async move {
        tx.set_tenant(&org_id.to_string()).await?;
        Invoice::get(tx, id).await  // isolated by the policy you applied
    })).await?;
    Json(invoice)
}
```

### Anti-pattern: Committing secrets in `Djogi.toml`

```toml
# WRONG — never put secrets in Djogi.toml
[database]
url = "postgres://djogi:supersecretpassword@prod.db.example.com/myapp"
```

`Djogi.toml` is committed to version control. Every database credential, API key, and signing key belongs in environment variables or a secrets manager — never in a config file.

```toml
# CORRECT — non-secret configuration only
[database]
max_connections = 10
wait_timeout_ms = 5000
connection_headroom = 5
dev_mode = false
```

```bash
# Secrets in environment
export DATABASE_URL="postgres://djogi:$(vault read secret/db-password)@prod.db.example.com/myapp"
export DJOGI_SNAPSHOT_SIGNING_KEY="$(vault read secret/djogi-signing-key)"
```

### Anti-pattern: Reusing a pool connection across tenant boundaries

```rust
// WRONG — SET LOCAL is transaction-scoped, but this misses that the pool reuses connections
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#rls-leak-demo): intentionally demonstrates the forbidden session-level SET anti-pattern.
async fn batch_job(pool: &DjogiPool, tenant_ids: Vec<HeerId>) -> djogi::Result<()> {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    for tenant_id in tenant_ids {
        // Issuing a session-level SET against a pool-backed context — no transaction boundary.
        // The SET persists on whichever connection the pool hands out, then leaks to the next
        // caller once this ctx releases it.
        ctx.raw_execute(
            "SET app.tenant_id = ",
            &[&tenant_id.to_string()],
        ).await?;
        let _invoices = Invoice::objects().fetch_all(&mut ctx).await?;
    }
    Ok(())
}
```

Always use `DjogiContext::set_tenant(...)` with a transaction-backed context, never a pool-backed one:

```rust
// CORRECT
async fn batch_job(pool: &DjogiPool, tenant_ids: Vec<HeerId>) {
    let mut ctx = DjogiContext::from_pool(pool.clone());
    for tenant_id in tenant_ids {
        atomic(&mut ctx, |tx| Box::pin(async move {
            tx.set_tenant(&tenant_id.to_string()).await?;  // SET LOCAL — clears on commit
            Invoice::objects().fetch_all(tx).await?;
            Ok(())
        })).await?;
    }
}
```

### Anti-pattern: Using `query_insecurely()` to avoid expressing the correct query

```rust
// WRONG — "I couldn't figure out the filter syntax so I bypassed it"
// Reaching for raw_query on a pool-backed context skips both
// the typed surface and the RLS / tenant guards in one move.
#[djogi::deliberately_bypass_convention_with_raw_sql]
// JUSTIFICATION (djogi#raw-query-anti-pattern): intentionally demonstrates a forbidden raw-query shortcut.
async fn list_open_invoices_insecurely(ctx: &mut DjogiContext) -> djogi::Result<Vec<Invoice>> {
    ctx.raw_query::<Invoice>(
        "SELECT * FROM invoices WHERE status = 'open'",
        &[],
    ).await
}
```

The `raw_*` escape hatches exist for admin tooling and migrations — not as a workaround for query complexity. If you cannot express a query in `QuerySet`, push the gap upstream as a djogi issue rather than reaching for raw SQL.

```rust
// CORRECT — raw query inside an atomic() scope so RLS / tenant context apply
async fn list_open_invoices(
    ctx: &mut DjogiContext,
    org_id: HeerId,
) -> djogi::Result<Vec<Invoice>> {
    atomic(ctx, |tx| Box::pin(async move {
        tx.set_tenant(&org_id.to_string()).await?;

        // Under #[djogi::deliberately_bypass_convention_with_raw_sql]
        // on the enclosing helper if you really do need raw SQL.
        // See docs/spec/raw-sql-escape-hatches.md.
        Invoice::objects()
            .filter(|f| f.status().eq("open").and_with(f.org_id().eq(org_id)))
            .fetch_all(tx).await
    })).await
}
```
