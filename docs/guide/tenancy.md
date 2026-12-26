> [Back to Guides](./index.md) · [Back to README](../../README.md)

Spec: [`docs/spec/models.md`](../spec/models.md) — Phase 5 RLS / tenant-key contract.

# Tenancy

Djogi's tenancy support is built on Postgres Row-Level Security (RLS). You
declare which column is the tenant discriminator, and
`DjogiContext::set_tenant(...)` passes the tenant to the database for a
transaction.

> **Djogi does not create the RLS policy.** No migration and no `sync_models`
> call enables row-level security or runs `CREATE POLICY`
> ([djogi#610](https://github.com/TarunvirBains/djogi/issues/610)). A model with
> `tenant_key` has **no database isolation** until you apply the policy
> yourself.

With an `AuthContext` attached, the tenant is passed for you: every query run
through a queryset or a visage, and every generated model method, sets
`app.tenant_id` to the auth context's tenant first, whether or not the model
has a `tenant_key`. See the
[auth guide](./auth.md#auto-set_tenant-integration). Once you have applied a
policy, PostgreSQL enforces it only for a role it applies to: not a
superuser, not a role with `BYPASSRLS`, and not the table's owner unless the
table has `FORCE ROW LEVEL SECURITY`. Framework middleware and provider
adapters are the application's concern.

---

## Contract

- You declare `#[model(tenant_key = "col_name")]` on a model. The named column
  must exist as a user-declared field on the struct.
- You write and apply the tenant policy yourself, with your own database
  tooling. The macro writes a copy of the statements to
  `target/djogi_rls/<table>_rls.sql`; nothing reads that file. They have this
  form:
  ```sql
  ALTER TABLE posts ENABLE ROW LEVEL SECURITY;
  CREATE POLICY posts_tenant_isolation ON posts
      USING (org_id = current_setting('app.tenant_id', true)::bigint);
  ```
- `ctx.set_tenant(tenant_id)` issues
  `SELECT set_config('app.tenant_id', $1, true)` against the current connection,
  scoped to the current transaction (`is_local = true`). The GUC resets when the
  transaction ends.
- `ctx.set_tenant(...)` must be called inside an `atomic()` scope. Called on a
  pool-backed context outside a transaction, the GUC lasts only for the duration
  of the single `set_config` statement, not across subsequent queries on the
  same context.
- `set_tenant` marks an internal flag on the context. Framework code can inspect
  this flag; future phases may use it for RLS-active checks.
- `_insecurely()` suffix methods are generated only on tenant-keyed models and
  emit a `tracing::warn!` on every call. The async variants (`get_insecurely`,
  `create_insecurely`, `save_insecurely`, `delete_insecurely`,
  `bulk_*_insecurely`) issue `SET LOCAL row_security = off` before their
  query. **That setting does not bypass RLS:** see
  [Cross-tenant access](#admin-override-using-_insecurely).

---

## Example

```rust
use djogi::prelude::*;

#[model(table = "posts", tenant_key = "org_id")]
#[derive(Debug, Clone)]
pub struct Post {
    pub org_id: i64,
    pub title: String,
    pub body: String,
}

async fn list_posts_for_org(pool: &DjogiPool, org_id: i64) -> Result<Vec<Post>, DjogiError> {
    djogi::transaction::atomic(pool, |ctx| Box::pin(async move {
        // Activate tenant isolation for this transaction.
        ctx.set_tenant(&org_id.to_string()).await?;

        // All queries inside atomic() now see only rows where org_id matches.
        let posts = Post::objects().fetch_all(ctx).await?;
        Ok(posts)
    })).await
}

async fn create_post_for_org(
    pool: &DjogiPool,
    org_id: i64,
    title: String,
    body: String,
) -> Result<Post, DjogiError> {
    djogi::transaction::atomic(pool, |ctx| Box::pin(async move {
        ctx.set_tenant(&org_id.to_string()).await?;

        let post = Post::create(ctx, Post {
            org_id,
            title,
            body,
            ..Default::default()
        }).await?;

        Ok(post)
    })).await
}
```

---

## Common Patterns

### Admin override using `_insecurely`

Tenant-keyed models gain `_insecurely`-suffixed variants of the CRUD methods.
Each call emits a `tracing::warn!` with the model name, method name and caller
location, so `grep -r _insecurely src/` finds them.

They do **not** give a restricted role access to other tenants' rows. In
PostgreSQL, `SET LOCAL row_security = off` does not skip a policy: it makes a
query that a policy would filter fail with an error. Only a role that bypasses
RLS anyway (a superuser, a role with `BYPASSRLS`, or the table owner when RLS
is not forced) sees every row, with or without these methods. For admin tooling
and cross-tenant analytics, connect with such a role.

### Interaction with `FORCE ROW LEVEL SECURITY`

By default, Postgres table owners bypass RLS. To enforce the policy even for
the database role that owns the table (useful in applications where a single
role owns everything), add `FORCE ROW LEVEL SECURITY` to the table:

```sql
ALTER TABLE posts FORCE ROW LEVEL SECURITY;
```

With `FORCE ROW LEVEL SECURITY`, every connection — including application roles —
must satisfy the policy. `set_tenant` supplies the value the policy compares
against. A read with no tenant set, such as one outside `atomic()`, returns no
tenant's rows, in one of two ways. On a connection that never set the GUC,
`current_setting(..., true)` returns `NULL`, the comparison is not true, and the
read returns no rows without raising an error. On a connection where an earlier
transaction set it, it reads as an empty string afterwards; a policy that casts
it, as the `::bigint` above does, then fails the query with an error. A pooled
connection can be in either state. A relation to such a table, loaded by
`prefetch` or `select_related`, is therefore absent, or the query fails.

> **Note on superusers.** `FORCE ROW LEVEL SECURITY` covers the **owner**
> bypass but does NOT cover Postgres **superusers** — superuser bypass is a
> Postgres-level guarantee, not a djogi one. If your test harness connects
> as a superuser (common when the test-DB owner is also a cluster superuser
> in local dev / CI environments), RLS is silently bypassed regardless of
> `FORCE ROW LEVEL SECURITY`, and tenant-isolation tests can pass with all
> rows visible — a false-positive green.
>
> Two safe paths:
>
> - **Production:** connect the application pool as a non-owner, non-superuser
>   role per the "Restricted roles" subsection below. RLS is always active for
>   such roles.
> - **Test harness:** if connecting as the owner is unavoidable, drop privilege
>   inside the test scope with `SET LOCAL ROLE <restricted_role>` issued via
>   `ctx.raw_execute(...)` before the `set_tenant(...)` call. The `LOCAL`
>   keyword scopes the role change to the current transaction, so it
>   automatically reverts at commit / rollback.

### Restricted roles (recommended production setup)

For tighter isolation, create a restricted database role that does not own the
tables and therefore is not a policy bypass candidate:

```sql
CREATE ROLE app_role;
GRANT SELECT, INSERT, UPDATE, DELETE ON posts TO app_role;
```

Connect the application pool as `app_role`. RLS is always active for
non-owner roles; `FORCE ROW LEVEL SECURITY` is only needed for the owner role.
