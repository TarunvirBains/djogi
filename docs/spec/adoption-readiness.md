# Adoption Readiness

This document maps common app patterns to the earliest Djogi phase at which they are "safe to adopt" — meaning the needed primitives are released, are tested, and have the performance and concurrency semantics required for production app code.

**Sourcing:** this table is maintained as phases merge. Each phase plan owns the patterns it introduces; this doc aggregates them in one place. The initial population covers Phases 1 through 11 from the canonical implementation plan (`docs/spec/implementation-plan.md`) and the planned midpoint phases (4.5, 5.5, 6.5, 7.5, 8.5, 9.5).

**Canonical sequence reference:** `docs/spec/implementation-plan.md`.

---

## Per-Phase Adoption Matrix

| Pattern | Safe at Phase | Notes |
|---------|---------------|-------|
| Basic CRUD on simple models | 1 | `#[model(...)]` + `create` / `save` / `delete` / `objects().filter(...).fetch_*` |
| Typed queries (filter / order / limit) | 2 | `QuerySet<T>` + `FieldRef` closures |
| Foreign keys + prefetch / select_related | 3 | `ForeignKey<T>` + M2M through models |
| Transactions + `atomic` / `on_commit` / savepoints | 4 | `DjogiContext` + `atomic()`; foundation for concurrency-safe write paths |
| Row locks + bulk upsert / bulk update | 4 | `select_for_update` + `bulk_upsert`; critical for queue claim flows and high-write systems |
| Transactional outbox (write side) | 4 | `#[model(events)]` + ctx-aware CRUD |
| Idempotent creates | 4 | `#[model(idempotency_key)]` + `create_or_find` |
| Scoped sequence numbers | 4 | `#[field(sequence_within)]` — Phase 4 v3 Task 7.6 |
| Error classification (retry on transient) | 4 | `DjogiError::is_transient` / `is_terminal` — Phase 4 v3 Task 7.7 |
| Projection structs for HTTP boundaries | 4.5 | `#[field(expose)]` + generated DTOs; transport-safe boundary, not query-time aggregation shape |
| Dirty tracking + optimistic locking | 5 | `Tracked<T>` + `#[field(version)]`; write-side correctness under concurrency |
| Bounded string vs text schema primitives | 5 | Distinct `VARCHAR(n)` / `TEXT` modeling so migrations preserve intent instead of flattening both into generic `String` |
| Typed Postgres enums | 5 | `#[derive(DjogiEnum)]` |
| Array fields with native operators | 5 | `contains` / `contained_by` / `overlap` / `len`; keeps native Postgres operators in-framework |
| `Jsonb<T>` with unknown-field preservation | 5 | Both flat `.path::<V>("...")` and typed `#[derive(JsonbSchema)]`; keeps JSON-heavy query paths typed and native |
| Multi-tenancy (RLS + `set_tenant`) | 5 | `#[model(tenant_key)]` + `ctx.set_tenant`; you apply the RLS policy yourself (djogi#610) |
| `_insecurely()` bypass surface | 5 | Searchable + observable via `tracing::warn!` |
| Outbox worker + publishers | 5 | `NotifyPublisher` (Postgres NOTIFY) plus the `Publisher` trait for custom transports; exponential backoff on retryable failures. Redis / Kafka / NATS publishers are not available yet |
| Cursor-backed streaming terminals | 5 | `QuerySet::stream` / `DjogiContext::raw_stream` over Postgres named cursors; transaction-scoped |
| Full-text search | 5 | `#[model(fts(source = "...", dictionary = "..."))]` + `TsVector` / `TsQuery`; GIN index emitted for the tsvector column |
| Authentication substrate | 5.5 | `DjogiAuth` (`authenticate` / `verify`) + `AuthContext` + `AuthError`, attached to a context with `DjogiContext::with_auth` |
| Session management | Planned | Session stores, token providers, and cookie handling are application-owned today; Djogi provides the authentication trait and context only |
| Password hashing (Argon2) | 5.5 | `PasswordHash` (feature `auth-argon2`) |
| Axum integration | Planned | Per-framework adapters (for example `FromRequestParts` for Axum) are planned; today adopters wire `DjogiContext` into their handlers directly |
| Spatial (GeoPoint + ST_DWithin + GIST auto-index) | 6 | PostGIS-backed |
| Production migrations | 7 | Descriptor differ + `djogi migrations apply`/`compose`/`status`/`attune`/`verify`/`repair`/`baseline`/`rollback`, and target-scoped ledger/snapshot |
| Protected-data metadata + field codecs | 7.5 | `#[field(protected(sensitivity, rationale, codec))]` |
| Live-migration planning/classification substrate | 7.5 | Expand/contract classification and backfill planning substrate; operator execution is deferred |
| Online-safe staged live migrations | Not available | `djogi live` cannot produce or run a plan; use `djogi migrations compose` and `apply` |
| Lifecycle hooks + computed properties + composition | 8 | `soft_deletable` / `auditable` model attributes (`#[abstract_model]` is not available) |
| Partition-aware QuerySet | 8 | Not available (`#[model(partition_by)]` is not accepted) |
| Shell + analyzer + djqry | 9 | Rhai REPL (planned; `djogi shell` is not available in this release) + static query analyzer; the `djqry` SQL override registry is not available |
| Lifecycle governance + data purge / anonymize / archive | 9.5 | `djogi plan` → `show` → `apply` |
| Maahi (admin console) | 10 | Visage-RBAC, Dioxus full-stack, multi-tenancy, M2M with bulk threshold |
| CRUD log + observability + optional Redis cache | 11 | Three-DB architecture + `#[model(cache_ttl)]` |
| Distributed topology + read modes + residency | 12 | Topology metadata + migration guardrails |

---

## Methodology

A pattern is "safe at Phase N" when all four of the following hold:

1. The required primitives are in Phase N's merged code.
2. The primitives pass Phase N's test suite including integration tests.
3. The canonical guide (`docs/guide/*.md`) documents the pattern with a runnable example.
4. No explicit deferral marker in Phase N's plan points at a later phase as the home.

For performance-sensitive patterns, "safe" also means the phase exposes the efficient Postgres form in-framework. If the only practical way to keep query count, lock behavior, or write throughput acceptable is to fall back to raw SQL for routine cases, the pattern is not yet safe to adopt.

Patterns that straddle phases (e.g., "outbox" — write side lands in Phase 4, worker side lands in Phase 5) are listed at the phase where the full end-to-end flow becomes usable in app code.

The table is intentionally primitive-first, but several large-scale workload families depend on multiple rows together rather than one isolated feature:

- High-volume feed reads depend on typed queries, explicit eager loading, expression power, aggregation, and efficient pagination.
- Concurrent engagement writes depend on transactions, row locks, bulk/upsert primitives, idempotency, and retry classification.
- Queue/job systems depend on row locks, `skip_locked`-style claim flows, chunked reads, and outbox/event plumbing.
- Multi-tenant SaaS depends on RLS, scoped bypasses, and later topology/read-mode phases.

---

## Updating this Doc

**Whenever a phase merges, the merging worker MUST update this table** with:

- New patterns that became safe at that phase.
- Patterns that were tentatively safe at an earlier phase but required fixes that landed in this phase (note the history in the "Notes" column).
- Removal of patterns that were deferred to a later phase during implementation.

This is codified in the `/complete-phase` skill. Skipping the update is a merge blocker — the skill checks this file's mtime against the merged phase's plan mtime and refuses to close out the phase if the spec doc is older.

---

## Cross-References

- `docs/spec/implementation-plan.md` — canonical phase sequence and scope definitions.
- `docs/spec/scope.md` — public vs internal API boundaries (determines what's safe to depend on).
- `docs/spec/architecture-principles.md` — design principles that frame "safe to adopt".
