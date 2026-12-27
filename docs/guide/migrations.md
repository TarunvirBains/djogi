# Migrations

Djogi's migration system is **descriptor-driven**: your model definitions are the desired-state source of truth, the differ produces SQL, and the runner applies it transactionally. You don't write `CREATE TABLE` by hand — you change a `#[model]` struct and let the system emit a reviewable migration pair.

```rust
#[model(table = "users", app = Auth)]
pub struct User {
    pub email: String,
    pub display_name: String,
}
```

Add `pub bio: Option<String>` to the struct, and run `djogi migrations compose --name add_user_bio` to generate `migrations/main/auth/V<timestamp>__add_user_bio.sdjql` (and `.down.sdjql`). Review the SQL in your PR. Apply it with `djogi migrations apply` or the `djogi::migrate::apply_plan` library API. `attune` records, squashes, and publishes reviewed migration state; it does not execute migration SQL.

The system enforces three separate truths:

1. **Desired schema** — derived from `#[model]` descriptors at build time.
2. **Applied schema** — recorded in `migrations/<database>/<app>/schema_snapshot.json` after each successful apply.
3. **Operational history** — `.sdjql` files on disk + the `djogi_schema_migrations` ledger table.

Drift between any two surfaces is a typed diagnostic, not a silent recovery.

## The compose cycle

```
edit #[model]   →   cargo build   →   djogi migrations compose
                                                         ↓
                                              review V<ts>__name.sdjql + .down.sdjql
                                                         ↓
                                                   commit + open PR
                                                         ↓
                                          djogi migrations apply
                                                         ↓
                                  schema_snapshot.json updated atomically
```

`cargo build` does not tell you that your models have drifted from the snapshot: that warning is not available, because nothing writes the model inventory it would compare. The `djogi` crate's build script never writes migration files, snapshots, or the `migrations/` submodule; run `djogi migrations compose` to see the difference.

The compose step is operator-driven. Reviewers see the SQL diff in the PR; nobody approves a black box.

## Filesystem layout

```
migrations/                        ← git submodule
├── main/                          ← database name
│   ├── _global_/                  ← models with no #[model(app = ...)]
│   │   ├── V20260301000000__init.sdjql
│   │   ├── V20260301000000__init.down.sdjql
│   │   └── schema_snapshot.json
│   ├── auth/
│   │   ├── V20260315120000__add_user_bio.sdjql
│   │   ├── V20260315120000__add_user_bio.down.sdjql
│   │   └── schema_snapshot.json
│   └── billing/
│       └── ...
├── crud_log/                      ← separate database target
│   └── ...
└── event_log/
    └── ...
```

- One directory per `(database, app)` bucket. Cross-database FKs are rejected at projection time. Cross-app FKs **within the same database** are fully supported — when a compose produces multiple buckets at the same version and one references another via foreign key, Djogi automatically derives the dependency graph and orders the apply so referenced tables are created first.
- Sharing a `DjogiEnum` across apps works without special configuration: compose deduplicates shared enum types automatically, emitting exactly one `CREATE TYPE` in the first bucket (by alphabetical order when no FK edges exist). The other buckets that reference the same enum get a dependency edge pointing to the owning bucket, so they apply after the type exists. You just derive `DjogiEnum` once and use it from models in any app — compose and apply handle the rest.
- **Upgrading from global to per-bucket enum snapshots.** If your `schema_snapshot.json` files were recorded by an older Djogi version that stored enum entries globally (before per-bucket scoping was introduced), running `djogi migrations compose` once will silently advance each stale snapshot to the current scoped state and print a `snapshot converged: <database>/<app>` line per affected bucket. No migration file is generated; this is a one-time convergence step that brings the on-disk snapshots in sync with the current layout so later composes no longer report them as stale.
- Filename grammar: `V<14-digit timestamp>__<slug>.sdjql` (up) plus `.down.sdjql` (reverse).
- `_global_` is the synthetic bucket for models without an explicit `#[model(app = ...)]`.
- `schema_snapshot.json` is the per-bucket applied-state side-car. The runner persists it atomically after every transactional segment commits and the ledger row reaches `applied`.

The `migrations/` directory is a **git submodule**. It pins to a SHA in the parent repo so a checkout always matches the migration history that produced the schema. The `attune` command updates the parent's recorded pointer.

## The ledger

Every applied migration writes a row to `djogi_schema_migrations` (one ledger per database):

| Column | Purpose |
|---|---|
| `version` | The `V<ts>__<slug>` identifier from the filename |
| `app_label` | Bucket scoping — empty string for `_global_` |
| `id` | Identity primary key; follows insertion order |
| `execution_mode` | `transactional` or `non_transactional` |
| `checksum_up` / `checksum_down` | `V1:<sha256-hex>` hash of canonical operation SQL fragments |
| `description` | Human-readable summary |
| `status` | `pending`, `applied`, `baseline`, `faked`, `rolled_back` or `failed` |
| `applied_steps_count` / `total_steps` | Progress of a partial apply (see Repair) |
| `partial_apply_note` | Operator note |
| `applied_at` | Wall-clock timestamp |
| `applied_by` | Database role that ran the apply |
| `execution_time_ms` | How long the apply took |
| `out_of_order_flag` | Set when applied out of version order |
| `run_id` | Identifier of the apply run |
| `snapshot_version` | Schema snapshot version |
| `leaf_identity` | Migration leaf identity, when recorded |

The `V1:<sha256-hex>` checksum prefix is intentional: future hash algorithms can coexist (`V2:...`) without ambiguity. For Djogi-composed migrations, headers and label comments are outside the checksum domain; `checksum_down = NULL` means there is no real rollback SQL beyond comment placeholders. Operation SQL drift between disk and the ledger is detected at apply/reset time and refuses without `repair` or an explicit reset drift override.

When a migration is applied, the "already applied" check is scoped per `(version, app_label)` — the same version string can exist in multiple buckets independently. A `compose` run stamps one version across all affected buckets, and each bucket's migration applies and is tracked in its own ledger stream.

## CLI commands

### `djogi migrations compose`

```
djogi migrations compose [--name <slug>] [--allow-destructive] [--force-overwrite]
                         [--adopt-codec-identities] [--workspace <path>]
```

Composes a new migration from descriptor diff against the last committed snapshot.

- `--name <slug>` — operator-facing migration name. Sanitised to a strict identifier.
- `--allow-destructive` — required when the diff produces drops or touches a tombstoned app. Without this flag, destructive deltas refuse with a structural error.
- `--force-overwrite` — discards hand-edits to existing migration files (D013 override). The byte-equality check that gates this flag is purely structural — the deterministic emitter produces identical bytes on identical inputs, so any manual edit shows up as a difference.

A change to a model's primary key kind must be composed on its own. When the same app has another change in the same compose, compose refuses with exit code `2` and lists those changes; see [PK-type flip migrations](#pk-type-flip-migrations) for the order to use and for the cases that compose does not detect.

Output: `V<timestamp>__<slug>.sdjql` + `.down.sdjql` per affected bucket, plus per-bucket pending staging under `target/djogi_pending/<database>/<app>.json`. Auto-emitted Phase 0 uses the hidden namespace `target/djogi_pending/<database>/.phase_zero/<version>.json` so it can coexist with normal global pending and diagnostics can name the hidden artifact distinctly from `_global_.json`. New compose output never writes Phase 0 to `_global_.json`; legacy normal-global Phase 0 pending is read only by the bootstrap emitter as a compatibility fallback when the hidden file is absent.

### `djogi migrations apply`

```
djogi migrations apply [--fake --reason "<text>"]
```

Applies pending migrations discovered from `target/djogi_pending/`.

- `djogi migrations apply` applies SQL and snapshots exactly as composed.
- `djogi migrations apply --fake --reason "<text>"` records the migration as
  `faked` in the ledger without executing SQL; `--reason` is required and
  must be non-empty.
- When there are no pending migrations, the command is a no-op and exits `0`
  (no identity or pool validation).
- Exit codes: `0` success, `1` transient runtime error (connection, pool,
  SQL execution failure — CI may retry), `2` refusal — the condition is
  deterministic and requires operator action: a missing or invalid node
  identity, a checksum mismatch or format error on a committed migration,
  a version collision, a stale Phase 0 artifact, a segment execution-mode
  conflict, a relpages threshold refusal, a target-table-not-found, an
  out-of-order rejection under `Reject` policy, a PK-flip pre-flight
  hazard, a snapshot persist failure after the ledger row was applied, or
  an advisory-unlock correctness failure.

### `djogi migrations status`

```
djogi migrations status
```

Read-only. Prints the ledger rows grouped by app: version, status, apply time,
who applied it, run id, duration, and an `[ooo]` marker for out-of-order rows.
It warns about ledger apps that are not registered, and exits `1` when any row
is pending or failed. On a database to which no migration was applied it prints
`No migrations recorded.` and exits `0`. It does not compare against the files
on disk, checksums or indexes; use `attune` and `verify` for drift.

Status does NOT acquire the workspace lock, so it is safe to run while another operator is mid-apply.

### `djogi migrations attune`

```
djogi migrations attune [<git-target>]
                              [--apply]
                              [--record-ledger] [--record-reason "<note>"]
                              [--squash --from <version> [--app <label>]]
                              [--publish]
                              [--record]
```

Reconciles the local migration history with the ledger. Default mode is **read-only diff** — pass `--apply` to commit any mutation.

Three operational modes:

**Reconcile (default).** Scans on-disk SQL files vs ledger rows and prints discrepancies. With `<git-target>` (a local branch, tag, or remote ref), reconciles against that target; resolution tries local first, then falls back to `git fetch --all` + retry. With `--apply` AND a resolved `<git-target>` AND `--record`, also updates the parent repo's recorded submodule pointer to the target SHA.

**Record-ledger** (`--record-ledger`). Inserts ledger rows for SQL files that exist on disk but have no ledger entry. Records the operator-supplied `--record-reason` in `partial_apply_note`. Does NOT execute the SQL — assumes the migrations were applied out-of-band (typical recovery flow after a manual `psql` apply).

**Squash** (`--squash --from <version>`). Coalesces every committed migration from `<version>` onward into a single squashed migration. **History rewrite** — gated on localhost + dev profile + `dev_mode = true` + `DJOGI_ENV=dev`. Use `--app <label>` to disambiguate when `<version>` exists in multiple buckets. `--publish` pushes the rewritten submodule to its remote; without it, the rewrite stays local.

A range of two or more versions that contains a primary key change is refused, also without `--apply`, and nothing is changed: the statements of such a migration are only in its `.plan.json`, which a squash does not keep. So is a range in which a `.plan.json` cannot be read. Pass a later `--from`, after the primary key change. A `--from` version that is missing, or that exists in more than one app without `--app`, is refused with or without `--apply`.

Exit codes: `0` on success, `1` on runtime error (config / network / SQL / git), `2` on refusal (gate failure or arg validation).

## Library APIs

The `apply` command is available as `djogi migrations apply` (with `--fake` / `--reason` flags for existing-database adoption). The `verify` command is available as `djogi migrations verify`. The `repair` family is available as `djogi migrations repair <checksum-drift|partial-apply|resume-partial|snapshot-rebuild>` (see **Repair Commands** below). The `baseline` command is available as `djogi migrations baseline` (see **Baseline Command** below). The `rollback` command is available as `djogi migrations rollback` (see **Rollback Command** below). The library entry points remain available for programmatic callers:

```rust
use djogi::migrate::{
    apply_plan, rollback_plan, fake_apply_plan, baseline_plan,
    verify, RunnerCtx, WorkspaceGuard,
};
use djogi::migrate::repair::{
    repair_checksum_drift, repair_partial_apply,
    repair_resume_partial_apply, repair_snapshot_rebuild,
};
```

| API | What it does |
|---|---|
| `apply_plan(ctx, plan, runner_ctx, guard)` | Acquires advisory lock, inserts pending ledger row, dispatches segments transactionally / non-transactionally per `Classification`, marks the ledger row `applied`, then persists the snapshot. Snapshot persistence failure is post-`applied`: the row remains applied and the operator repairs the snapshot separately. |
| `rollback_plan(ctx, plan, runner_ctx, guard, lossy_policy, prior_snapshot)` | Replays the down-side SQL in reverse segment order, marks the ledger row `rolled_back`, and applies the caller-selected `LossyRollbackPolicy` for ops that cannot be cleanly reversed. |
| `fake_apply_plan(ctx, plan, runner_ctx, guard, reason)` | Inserts the ledger row WITHOUT executing SQL — for migrations applied out-of-band (e.g. via a hot-fix `psql` script). Equivalent to `attune --record-ledger` for one version, with the operator reason persisted in the ledger note. |
| `baseline_plan(ctx, bucket, runner_ctx, guard, reason)` | Projects the bucket's live database catalog into a single `baseline` ledger row (no SQL runs against user tables; `checksum_up` is content-addressed over the projection) and persists that projection as the bucket's canonical snapshot. Used when adopting Djogi against a pre-existing database whose schema already exists. Refuses a caller-supplied `runner_ctx.snapshot` (it always projects fresh, so a stale snapshot cannot poison future diffs). Exposed on the CLI as `djogi migrations baseline`. |
| `verify(ctx, snapshot)` | Compares live `pg_catalog` shape against the snapshot. Returns a `VerifyReport` with per-diagnostic severity. |
| `repair_*` | Four typed repair flows: checksum drift, partial-apply cleanup, resume after interrupted apply, snapshot rebuild from ledger. |

All apply paths require a `WorkspaceGuard` — a typed witness that the caller holds the workspace file lock. The lock prevents two concurrent CLI invocations from racing on the same `migrations/` tree.

**Out-of-order policy enforcement:** `fake_apply_plan` enforces the same out-of-order policy gate as `apply_plan`. A faked row with a suppressed `out_of_order_flag` would misrepresent the version-ordering state. If the policy is `Reject`, fake-apply on an out-of-order version is rejected.

**Snapshot failure recovery:** If `fake_apply_plan` reports a snapshot persistence error, the migration was successfully recorded in the ledger as `faked`. Run `djogi migrations repair snapshot-rebuild --app <label>` to rebuild the snapshot from the ledger and the live database.

## Node Identity for Migration Commands

Djogi migration commands that execute user SQL or generate run IDs require an explicit node identity. There are four separate identity boundaries:

1. **Runtime application pools** — caller-owned via `post_connect`. The Djogi runtime library and pool constructors (`DjogiPool::connect`, `from_database_config`) do NOT read `HEER_NODE_ID` automatically. Wire node GUCs explicitly in your `post_connect` hook.
2. **Migration CLI resolver** — identity-bearing CLI commands (`migrations apply`, `migrations rollback`, `migrations baseline`, `db reset`, `repair resume-partial`) support `--node-id <id>` and `--single-node-dev` flags. The resolver selects explicit `--node-id` over `HEER_NODE_ID` env var. Values outside `0..=511` refuse with exit code 2 before database work.
3. **Migration runner library** — the runner binds the selected node on the pinned migration session before non-Phase-0 `generate_run_id` / `HeeRanjID` calls and before user SQL execution. Missing identity is refused before session pinning or ledger mutation.
4. **Phase 0 bootstrap** — production/cluster Phase 0 installs HeeRanjID schema/functions without node seed or database-level defaults. The canonical Phase 0 SQL remains identity-free; explicit `--single-node-dev` provisions node 1 after Phase 0 SQL succeeds and before the ledger row is marked applied.

### CLI Identity Flags

```bash
# Selected-node mode (requires pre-registered active node in heer_nodes)
djogi migrations apply --node-id 7

# Single-node development mode (provisions node 1, uses database-level fallbacks)
djogi migrations apply --single-node-dev

# Environment fallback (explicit --node-id wins over HEER_NODE_ID)
HEER_NODE_ID=3 djogi migrations apply

# Refused: conflicting flags
djogi migrations apply --node-id 7 --single-node-dev  # error

# Refused: missing identity for non-dev mode (exit code 2)
djogi migrations apply  # error — requires --node-id, HEER_NODE_ID, or --single-node-dev

# Refused: single-node-dev in production (exit code 2)
DJOGI_ENV=production djogi migrations apply --single-node-dev  # error
```

### Identity-Free Paths

These paths do NOT require node identity because they neither execute user migration SQL nor call non-Phase-0 run ID generation: `migrations status`, `migrations verify`, all `migrations attune` modes, `migrations rollback --dry-run`, `repair checksum-drift`, `repair partial-apply` status updates, and `repair snapshot-rebuild`. When no pending migrations exist, `migrations apply` prints a no-op message without identity resolution.

### Phase 0 Bootstrap Modes

Production/cluster Phase 0 installs HeeRanjID schema, functions, and required extensions only — no node seed, no database-level GUC defaults.

Explicit `--single-node-dev` keeps the on-disk Phase 0 SQL identity-free, then the runner provisions node 1 with dynamic `current_database()` database defaults after Phase 0 SQL succeeds and before `mark_applied`. If that provisioning fails, the ledger row is marked `failed` and the snapshot is not written. `db reset --single-node-dev` inherits the same replay behavior, leaving node 1 usable after reset.

### Stale Phase 0 Protection

Phase 0 artifact preflight is scoped to paths that would replay or record Phase 0 SQL. `apply`, `fake apply`, `repair resume`, reset replay, and CLI reapply cleanup allow only identity-free replay-current Phase 0 artifacts before mutation; seed-capable runtime helper SQL and seed-DML non-runtime artifacts are refused for replay. `rollback` preflights the authoritative materialized down SQL before changing ledger status or running down-side SQL, so seed-capable, seed-DML non-runtime, ambiguous/comment-only, and generated-stale Phase 0 down payloads refuse early. `migrations attune` remains identity-free; only Record/Squash with `--apply` refuse seed-capable, seed-DML non-runtime, ambiguous, or generated-stale Phase 0 files before ledger/file mutation. `baseline` does not broaden into Phase 0 artifact preflight; it keeps its snapshot refusal and identity checks.

The Phase 0 classifier recognizes only exact banner lines for the current and legacy production/seeded banners. Identity-free production artifacts are the only replay-current shape; seeded current artifacts are runtime-only. Banner text embedded in SQL literals, suffixed banner strings, mixed literal/dynamic database defaults, seed-free incomplete generation, generated-stale literal database defaults, and non-runtime top-level seed-table mutation against HeeRanjID seed tables all fail closed on replay paths. The seed mutation scanner covers direct `INSERT`/`UPDATE`/`DELETE`, CTE-led data mutations, `MERGE INTO`, and `COPY ... FROM`, while skipping comments, strings, quoted identifiers, and dollar-quoted bodies. Rollback is stricter still: Phase 0 rollback requires a non-empty down payload that classifies as identity-free replay-current before any transactional or non-transactional down SQL or ledger mutation begins.

## Rollback Command

`djogi migrations rollback` executes committed down SQL for the selected
bucket in reverse ledger insertion order. Without `--to`, it rolls back the
single newest rollbackable row. With `--to <version>`, it keeps `<version>`
applied and rolls back every newer applied row above it.

```bash
djogi migrations rollback --single-node-dev
djogi migrations rollback --to V20260101000000__init --node-id 7
djogi migrations rollback --dry-run
```

- The command reads the committed `migrations/<database>/<app>/<version>.down.sdjql`
  file under the workspace lock, checks it against the ledger row's recorded
  checksums, and refuses before execution if the files drifted.
- Missing down files, comment-only down files, and down files containing
  non-transactional statement shapes refuse with exit code `2`. If the rollback
  already happened out of band, use
  `djogi migrations repair partial-apply <version> rolled-back` to rewrite the
  ledger state explicitly instead of pretending an empty down file did work.
- `--dry-run` is read-only: it prints the committed down SQL for the current
  target set and then exits. The real run re-reads the ledger after acquiring
  the workspace lock and refuses with "rerun the command" if the target set
  changed while it was waiting.
- Lossy down files refuse unless you pass `--allow-data-loss --reason "<why>"`.
  The reason is recorded in the rolled-back ledger row's note.
- After any run in which at least one rollback committed, Djogi re-projects the
  bucket snapshot from the live database so `schema_snapshot.json` reflects the
  actual post-rollback catalog even if a later rollback target fails.

Exit codes: `0` success, `1` runtime error, `2` refusal (unsupported shape,
missing identity, checksum drift, lossy without opt-in, or lock/ledger drift).

> **Warning:** Rollback executes committed down SQL and may permanently remove
> data or schema state. Review the down file before using
> `--allow-data-loss`.

## Repair Commands

`djogi migrations repair <subcommand>` exposes the four operator-confirmed
repair flows from the CLI. Invoking the subcommand IS the operator
acknowledgment — there is no separate `--confirm` flag. Each command pins one
Postgres session, takes the per-bucket advisory lock, and holds the workspace
file lock for its duration. Exit codes: `0` success, `1` runtime/I/O error
(retryable), `2` refusal or structural mismatch (operator must intervene).

```bash
# Re-checksum a ledger row after its committed SQL was edited. Omitting
# --checksum-up / --checksum-down recomputes them from the committed files
# (a missing down file is a no-op).
djogi migrations repair checksum-drift V20260101000000__add_users \
  --checksum-up V1:<hex> --checksum-down V1:<hex>

# Resolve a partial-apply row by rewriting its status. Does NOT execute SQL.
djogi migrations repair partial-apply V20260101000000__add_users rolled-back \
  --note "reverted by hot-fix psql script"

# Resume an interrupted non-transactional apply by replaying remaining steps
# from the committed <version>.plan.json.
djogi migrations repair resume-partial V20260101000000__add_index_concurrently

# Rebuild a bucket's schema snapshot from the ledger + live database.
djogi migrations repair snapshot-rebuild --app billing
```

All four accept `--app` (bucket app label; empty for the global bucket),
`--database` (defaults to `main`), and `--workspace` (workspace-root override).

## Baseline Command

`djogi migrations baseline <version> --reason "<why>"` adopts an existing
database under Djogi's migration ledger. Use it when the schema already exists
(from a prior tool, manual DDL, or a restored backup) and `compose` + `apply`
cannot run against the populated database without a starting point.

```bash
# Establish a baseline for the global bucket of the main database.
djogi migrations baseline V00000000000000__baseline \
  --reason "schema pre-exists from prior tooling"

# Baseline a specific app bucket in a non-default database, with a
# custom ledger description.
djogi migrations baseline V00000000000000__baseline \
  --reason "imported from legacy system" \
  --description "legacy billing schema" \
  --app billing --database crud_log
```

What it does: projects the bucket's **live** Postgres catalog into a single
ledger row with `status = 'baseline'`, computes `checksum_up` as a
content-addressed hash of that projection, and persists the projection as the
bucket's canonical `schema_snapshot.json`. **No SQL runs against user tables** —
the schema is captured exactly as Postgres currently holds it, and future
`compose` / `verify` runs diff against that captured snapshot. The command pins
one Postgres session, takes the per-bucket advisory lock, and holds the
workspace file lock for its duration. Invoking the command IS the operator
acknowledgment.

| Argument / flag | Description |
|---|---|
| `<version>` | Version label for the baseline ledger row (e.g. `V00000000000000__baseline`). Must be unique in the ledger. |
| `--reason TEXT` | **Required, non-empty.** Recorded in the ledger row's audit note (`partial_apply_note`). An empty reason is refused (exit 2). |
| `--description TEXT` | One-line ledger description. Defaults to `existing database schema baseline`. |
| `--app LABEL` | Bucket app label. Defaults to the global bucket (empty string). |
| `--database NAME` | Database name. Defaults to `main`. `crud_log` / `event_log` route to their configured per-database URLs. |
| `--workspace PATH` | Workspace-root override. Defaults to the current working directory. |

Exit codes: `0` success, `1` runtime error (config / pool / SQL failure), `2`
refusal — empty `--reason`, an unresolvable database URL, a duplicate version
that already carries a ledger row, a snapshot persist failure after the ledger
row was applied, a session-pinning correctness failure (`pg_advisory_unlock`
returned false), or a Postgres server below version 19.

> **One baseline per bucket.** A bucket should carry at most one `baseline` row.
> Re-running `baseline` with a version that already exists in the ledger refuses
> (exit 2); choose a fresh version string if you genuinely need to re-baseline.

## Classifications

Every `SchemaDelta` carries a `Classification` that determines runner behaviour:

| Classification | Meaning | Runner behaviour |
|---|---|---|
| `NoOp` | Schemas compared equal | No segments emitted |
| `Additive` | Only `AddTable` / `AddColumn` (nullable or default-having) / `AddIndex` / `AddEnum` / `AddEnumVariant` / `AddForeignKey` | Applied without gating |
| `Reversible` | At least one rename, no drops | Applied without gating; clean inverse |
| `Destructive` | Contains drops (`DropTable`, `DropColumn`, `DropIndex`, `DropForeignKey`, `DropEnum`) | Refused unless `--allow-destructive` |
| `Lossy` | Drops a non-nullable, non-default column (data loss with no fallback) | Composing it needs `--allow-destructive`, as for `Destructive`; rollback paths route through `LossyRollbackPolicy::Allow { reason }` to opt in |
| `Unsupported { reason }` | Differ cannot lower the change safely | Operator must hand-edit the migration |
| `PkTypeFlip { co_destructive, co_lossy }` | A primary key kind change | Applied through the primary key change plan (shadow column, backfill, concurrent index, cutover). A primary key change composes alone, so a composed migration records `false` for both flags |

Phase 7.5 layered a second classification dimension (`OnlineSafe` / `FastLockDestructiveGuarded` / `ExpandContract` / `OfflineOnly`) that captures lock-time and live-row impact orthogonally. The two dimensions compose: a change can be `Reversible` on the structural axis and `ExpandContract` on the online-safety axis (typical of FK additions). The runner does not act on the online-safety classification.

## PK-type flip migrations

Djogi changes a primary key in place between ascending and recency-biased order: `HeerId` and `HeerIdRecencyBiased`, or `RanjId` and `RanjIdRecencyBiased`, in either direction. The backfill updates every row of the table and of each table in the app that references it, in batches, so plan for the run time and the extra disk space. The differ detects the change, the segment planner emits the expand/contract sequence (shadow column → backfill → concurrent unique index → NOT NULL proof → cutover), and the runner walks the segments transactionally where safe and non-transactionally where required.

```rust
// Before
#[model(table = "events", pk = HeerId)]
pub struct Event { /* ... */ }

// After — flip to recency-biased
#[model(table = "events", pk = HeerIdRecencyBiased)]
pub struct Event { /* ... */ }
```

`djogi migrations compose` produces one migration for the change. Its cutover drops and re-creates the foreign keys that the app's models declare to that table, so self-references, tables in the same app that reference it, join tables, foreign-key cycles and partitioned tables are handled together. Foreign keys from other apps, from other schemas or from tables that Djogi does not manage are not part of the plan: PostgreSQL then refuses to drop the old key, and the cutover rolls back. The columns, triggers and indexes of the earlier steps stay, and the migration is recorded as `failed`. The cutover fails in the same way when another table has two or more foreign keys to the changed table (a join table between rows of that table included), and it can fail when join tables link three or more changed tables. Compose accepts both, so do not change the primary key of such tables yet. A primary key change also leaves an index `idx_<table>_<column>_desc` on every column that references the changed table (#593): drop these indexes before you change the same primary key again, or building them fails. PK flips that involve a **custom** PK (declared via `djogi::primary_key!`) — either a Custom-to-Custom shape change or a Custom↔built-in transition — are explicitly rejected at compose time in v0.1.0 with a typed `SchemaOperation::Unsupported` diagnostic that surfaces the `type_name`, `sql_type`, and `default_sql` of both sides; adopters who genuinely need such a flip must write the migration by hand. See `docs/spec/migrations.md` §10.10a (Primary-Key Flip Support Matrix) for the full reject rationale and the post-v0.1.0 extensibility plan.

A primary key change does not yet keep every rule of the columns it replaces (#540). Foreign keys of self-references and join tables come back without their `ON DELETE` action, and those columns lose `NOT NULL`. If the changed table references a table that also references it, the foreign key to the changed table comes back as `DEFERRABLE INITIALLY DEFERRED`. A one-to-one reference loses its `UNIQUE` constraint. Any other index or `UNIQUE` constraint that includes a replaced column (the table's own `id`, or a column that references it) is gone. `djogi migrations verify` reports these, and the next `djogi migrations apply` of that app refuses until you restore the rules with SQL. CHECK constraints, exclusion constraints and comments on these columns are lost as well, and `verify` does not report that: compare them yourself and restore them with SQL.

### A primary key change is a migration of its own

The primary key change runs as its own multi-step plan, and that plan carries no other change. When the same app changes anything else in the same compose — a table, a column, an index, an enum type, the app's label, or another model that moves into the app — `djogi migrations compose` refuses with exit code `2`, lists those changes and writes no file for any app. Compose them as separate migrations: keep only one of the two sets of changes in the models, compose and apply it, then restore the rest and compose again. If you have more than one database for the same models, for example staging and production, apply the first migration to all of them before you compose the second: compose keeps one pending file per app, so a database that has not applied the first migration cannot get it afterwards. `apply` compares the database with `schema_snapshot.json` and then replaces that file, so put the file back as it was before the migration when you go on to the next database.

The order matters in three cases:

- **App rename.** Apply the primary key change first, while the app still has its old label. `renamed_from` makes every later compose repeat the rename (#613), so a primary key change after it is refused again. If the rename is already applied, remove `renamed_from`. After an applied rename, also delete `target/djogi_pending/<database>/<old label>.json` if it is still there: `apply` would look for that migration in the folder of the old label and refuse.
- **A model that moves between apps.** The primary key change covers only foreign keys from models of the same app. A model that references the changed table must therefore be in that app when the primary key changes, or the cutover fails: apply a move into the app first, and a move out of the app afterwards. Compose does not always refuse a move out of the app beside the primary key change, so check for it. In every other case, apply the primary key change first.
- **A primary key change that loses a rule, as described above.** Apply the other changes first, because the next `apply` after the primary key change refuses.

If several cases apply, use this order: a move that the primary key change needs, the other changes, the primary key change, the lost rules with SQL, and last the rename and the remaining moves.

Before you compose a move, cut the table, its `<table>_outbox` table if it has one, and their indexes out of the `schema_snapshot.json` of the app that the model leaves, paste them, unchanged, into the file of its new app together with a copy of the enum types they use, and commit both files. If the new app has no such file yet, create it as a copy of the old one that lists only these tables, indexes and enum types.

Without this step the move goes wrong in one or more of these ways: `apply` refuses the move, because the file of the new app does not list the table; every later compose repeats the move for as long as the file of the old app lists it (#652); compose refuses, because the old app has no other model; compose reports a destructive change for the old app, because the table has indexes or an outbox table (#665); or compose takes a table with an enum column out of the old app's file by itself (#666). Do not pass `--allow-destructive` to get past the destructive change: the migration would drop the outbox table and the indexes and create them again in the new app, so the outbox table would come back empty. Doing the step afterwards does not make that migration safe: `apply` can then run the drop. Do not compose again either: the next compose can plan to create the table that already exists. As long as neither the old app's nor the new app's migration of that compose, or of any compose since, is applied to any database, undo it instead: delete the three files and the pending file of every migration that it, or any compose since, wrote and no database has applied, put both snapshot files back as they were before it, do the step, and compose again. If one database has applied a migration that drops the outbox table, do not apply it to any other.

If the move is already applied, delete the table, its `<table>_outbox` table if it has one, and their indexes from the file of the old app. Do not remove `moved_from_app` before that: compose would plan to drop the table.

If you leave a table in the file of the app it left and later move the model back to that app, the two files describe different versions of the table. Compose would compare the models with the outdated one: it would add a column that already exists, leave out a column to drop, or miss that the values of an [encrypted column](encrypted-at-rest.md#renaming-a-model-or-an-encrypted-column) belong to another model. It therefore refuses with exit code `2`, names the outdated file and says which entries to replace or delete. It also refuses while the file of the old app records another identity for an encrypted column than the model has now.

If `DJOGI_SNAPSHOT_SIGNING_KEY` is set, `djogi verify` (the signature check, not `djogi migrations verify`) compares each `schema_snapshot.json` with the signature that `apply` last recorded for its app. A file that you edited by hand, here or in the repair steps below, no longer matches the signature recorded for its app: `djogi verify` reports `MISMATCH` and exits with code `1` until `apply` records a new signature for that app. A migration that runs no SQL, such as a move, records none (#670). A new app has no signature yet, so its file is skipped with a warning.

Compose a move to another app and a primary key change of the same model as separate migrations: compose refuses the two together. A change to the model's columns is composed with the move. Releases before `0.1.0-alpha.22` composed only the move when the file of the old app still listed the table, and recorded every other change to it, a new primary key kind included, as if it had been applied (#588). A database that applied such a migration lacks those changes: repair it as described below.

A primary key change in one app composes beside changes in other apps; each app's migration is checked on its own.

### Migrations composed by earlier releases

Releases before `0.1.0-alpha.20` composed a primary key change together with other changes in the same app and then applied only the primary key change, while recording every change as applied. The `model_snapshot.djogi_version` field in a pending file says which release composed it.

If no database has applied such a migration, read its `V…__<name>.sdjql` first. If its only entries beside the primary key change (`PkTypeFlip…` and the `id` DEFAULT of each changed table) are `RenameApp…` and `MoveModelBetweenApps…`, and no model that moves was changed in the same compose (#588), nothing is missing: apply it as usual. Otherwise do not apply it. Delete its three files under `migrations/<database>/<app>/` (`V…__<name>.sdjql`, `V…__<name>.down.sdjql` and `V…__<name>.plan.json`). Delete the pending file `target/djogi_pending/<database>/<app>.json` as well if the `version` in it is this migration's; a later compose replaces that file. If another migration was composed after it and is also still pending, it was derived from the same recorded snapshot and repeats the same changes: delete its three files and the pending file too. If the migration renames the app, compose has already moved the app's folder to the new label: rename `migrations/<database>/<new label>/` back to `migrations/<database>/<old label>/`, or compose refuses the old label. Then compose the two sets of changes as two migrations, as described under [A primary key change is a migration of its own](#a-primary-key-change-is-a-migration-of-its-own).

If one database has applied it and another has not, keep the files, because the first database's ledger refers to them, and apply the migration to the other database too:

- `apply` runs whatever migration the pending file names. Check first that the `version` in `target/djogi_pending/<database>/<app>.json` is this migration's. If a later compose has replaced that file, restore it from the machine, build or deployment that still has it. Do not apply the later migration instead: it would record the primary key change as applied although it never ran.
- `apply` compares the database with `schema_snapshot.json` before it runs anything. Put that file in place as it was before this migration.
- If this migration removes or renames a table of a named app, do step 3 below on this database before you run `apply`, because `apply` would refuse otherwise (#618).

Then repair every database as follows.

A database that applied it lacks the other changes. They are the operations listed in the migration's `V…__<name>.sdjql`, except the `PkTypeFlip…`, `RenameApp…` and `MoveModelBetweenApps…` entries and the `id` DEFAULT of each table whose primary key changed. If a model moved between apps and changed in the same compose, its other changes are missing too, and the file does not list them (#588). `djogi migrations verify` does not report all missing changes. Make the recorded snapshot describe the database, then let compose emit what is missing:

1. Take `migrations/<database>/<app>/schema_snapshot.json` as it was before that migration from version control. If the migration renamed the app, that file was in the folder of the old label. If later migrations were applied too, start from the current file instead and take back each of those operations.
2. For each table whose primary key changed, set `primary_key.kind` to the new kind and the `default_sql` of its `id` column to the new default (`heerid_next()`, `heerid_next_desc()`, `ranjid_next()` or `ranjid_next_desc()`).
3. If one of those operations removes or renames a table of a named app, run that statement yourself and record the result in the file. `verify` and `apply` compare a named app only with the tables its models declare now, so they would report the old table as missing and refuse (#618).
4. Run `djogi migrations verify` and correct the file until it reports no error. An error about a rule that the primary key change itself lost, as described above, is different: restore that rule in the database with SQL.
5. Delete the three files of any later migration that was composed but not applied to any database, because compose repeats its changes. Check that a renamed table or column still has its `renamed_from` annotation; without it, compose plans a drop and an add. Then run `djogi migrations compose` (with `--allow-destructive` if the missing changes drop something or introduce a `NOT NULL`).
6. Commit the edited snapshot together with the new migration, then run `djogi migrations apply`, which replaces the snapshot. On another database that needs the repair, run the same statements there too, unless you already did, and put the edited snapshot back before you run `apply`.

`verify` does not compare the primary key kind, CHECK constraints, comments, enum types, exclusion constraints, generated and identity columns, storage parameters, tablespaces, or the expression, predicate, `INCLUDE` columns, sort order, NULL handling and operator class of an index. It reports a changed column type, a changed index method and an index that should be gone only as warnings. Compare those entries yourself, the primary key kind first: with the old kind in the file, compose plans the primary key change again, and applying it converts every identifier back. Do not use `djogi migrations repair snapshot-rebuild` for this: it does not record the primary key kind, the app, enum types, CHECK constraints or comments, so the next compose would be wrong.

## Out-of-order policy

Operators sometimes apply migrations in a different order than they were composed (typical scenario: feature branch A composed migration `V100`, branch B composed `V101`, B merged first). The runner's policy field controls how this is handled:

| Policy | Behaviour |
|---|---|
| `Reject` | Refuse with a structural error. Default on `production` profile and CI. |
| `AllowWithDiagnostic` | Apply but log a diagnostic. Default on `dev` profile. |
| `AllowExplicit { override_reason }` | Apply, log, and record the reason in the ledger row. Manual override only. |

The policy lives in `RunnerCtx::out_of_order_policy` and defaults from `Djogi.toml::profile`.

## RolledBack Recovery

After a migration is rolled back, the ledger row has status `rolled_back`. This is a non-terminal status — the DDL effects are gone from the database, but the audit trail remains.

To re-apply a rolled-back migration, run `djogi migrations apply` again. The CLI apply path:
1. Detects the existing `rolled_back` row for the version
2. Deletes the reapply-blocking row as cleanup before invoking the runner
3. Invokes the runner to apply the migration SQL and create a new `applied` ledger row

This preserves the original version-to-schema-operation binding without requiring the operator to invent a new version string.

## `djogi db reset`

```
djogi db reset --yes --single-node-dev [--allow-checksum-drift-reset] [--maintenance-database <name>]
```

Drops, recreates, and replays every committed migration against the application database. **Requires explicit `--single-node-dev`** — selected-node reset (`--node-id` or `HEER_NODE_ID`) refuses before destructive operations because drop/create removes the old `heer_nodes` registration.

**Triple-gated**:

1. `DATABASE_URL` resolves to a localhost connection (`127.0.0.1` / `::1` / `localhost`).
2. `Djogi.toml::profile != "production"`.
3. `--yes` is passed (or the operator confirms an interactive y/N prompt).

Only the application database is touched. Logging databases (`crud_log`, `event_log`) survive — they hold cross-incident audit trails that should outlast schema iteration.

`--maintenance-database <name>` selects the admin DB used for the `DROP DATABASE` / `CREATE DATABASE` round-trip. Defaults to `postgres`. Override for clusters that use a different admin DB (e.g. AWS RDS uses `rdsadmin`).

URL paths are percent-decoded and validated against the strict Postgres-identifier grammar before splicing into DDL — defence-in-depth against URL-injection.

Before `DROP DATABASE`, reset validates the committed plans and SQL files against the live ledger. It matches each operation to its rollback fragment and checks both in execution order. The reviewed SQL can list a child table before its parent. The plan preserves the dependency order and transaction boundaries chosen by compose. Reset holds the verified plans in memory through replay.

A changed checksum, new executable rollback where the ledger records none, missing historical file or incomparable baseline refuses with exit code `2`. The explicit `--allow-checksum-drift-reset` override applies only to the ledger comparison. An empty target, incomplete history, invalid bootstrap, inconsistent manifest or ambiguous replay still stops reset.

Reset preserves historical apply order. New files follow in version order. For a new release spanning several apps, apply the pending plans first so the ledger records the cross-app order. Version 1 replay manifests omit those dependencies. If the planner rewrote the operation set, as with some cyclic foreign keys and primary-key flips, reset refuses when it cannot reconcile each executable operation with the committed SQL.

Exit codes: `0` success, `1` runtime error, `2` gate refusal.

## `djogi db seed`

```
djogi db seed [--database <name>] [--allow-non-localhost]
```

Runs operator-authored SQL seed files in `seeds/<database>/*.sql` alphabetically. The runner pins one session, takes a per-database advisory lock, records a claim-first `djogi_seed_runs` row before each seed body executes, and then finalises that row to `applied` or `failed`. Re-runs skip seeds whose `V1:<sha256>` checksum already matches an `applied` row, refuse on checksum drift, and also refuse on stale `running` claims or prior `failed` claims so non-idempotent seed SQL is never silently replayed.

`--database <name>` selects the seed directory and the database. `main`, the default, is the database in the configured URL. `crud_log` and `event_log` use `crud_log_url` and `event_log_url` when set. Any other name replaces the database in the configured URL. The URL must name a database. A URL with no database name, or one that names more than one server or database, is refused with exit code `1`.

The `djogi_seed_runs` ledger records a seed by its file name alone. To move files from another seeds directory into `seeds/main/`, move them unchanged, so that seeds already applied are recognised. Keep file names unique among the seeds that run against one physical database.

`--allow-non-localhost` opens the gate for CI integration suites seeding remote test databases. The gate is lighter than `db reset`'s — seeds are intentionally additive and idempotent.

Exit codes: `0` success, `1` runtime error (config / network / SQL / checksum drift / malformed URL), `2` gate refusal (non-localhost without `--allow-non-localhost`).

## `djogi docs`

```
djogi docs [--output <path>]
```

Renders Markdown reference pages from the descriptor inventory — one file per registered model under `<output>/<app>/`, plus a top-level `README.md` index. Output defaults to `target/djogi-docs/` and is byte-deterministic against the same descriptor set.

Each page covers the table name, every field's name + Rust type + SQL type + nullable + default, declared indexes, and FK targets. The `Default` column is populated from the PK strategy via the projection mirror, so descriptor-emitted defaults (for example `heerid_next_desc()` for the default `HeerIdRecencyBiased` PK or `heerid_next()` for explicit `pk = HeerId`) appear on every model that uses them.

## Test-time helpers

`#[djogi_test(sync_models = [...])]` materialises a model set into the per-test ephemeral database without going through the full migration pipeline:

```rust
#[djogi_test(sync_models = [User, Post, Tag])]
async fn user_can_create_post(mut ctx: DjogiContext) {
    let u = User::create(&mut ctx, ...).await.unwrap();
    let p = Post::create(&mut ctx, ...).await.unwrap();
    /* ... */
}
```

`sync_models` reuses Phase 7's `project_from_iters → diff_bucket_maps → plan_delta` pipeline (the same code paths the production runner uses), then executes the additive plan directly without ledger writes, advisory locks, or classification gating. The Phase 7 test suite includes a parity test (`tests/internal/sync_models_parity.rs`) that runs both `sync_models` and `apply_plan` against fresh databases and asserts byte-identical `pg_catalog` shape — drift between the two execution wrappers is caught before merge.

`sync_models` first installs the extensions that the indexes and exclusion constraints of the set depend on, for example `btree_gist` for a GiST exclusion constraint that compares with `=`. An extension that provides a column type, such as `postgis`, or one that only your queries use, still has to be listed in `extensions = [...]`.

The pre-flight FK validator refuses if any model in the supplied set references a target that isn't also in the set (FK-target-missing error names both the source column and the missing target).

For multi-database tests, `setup_test_db()` / `teardown_test_db()` are also exported as `pub` from `djogi::testing` for hand-written harnesses that need more than one ephemeral DB.

## Escape hatches

Three intentional escape hatches sit alongside the descriptor-driven flow:

1. **Author-edited `.sdjql`.** The compose flow generates SQL files; nothing prevents an operator from editing them before commit. The byte-equality check at compose time catches accidental edits when re-composing the same delta. Re-composing refuses to overwrite a hand-edited file; `--force-overwrite` discards the edits and writes the generated SQL again.

2. **`fake_apply_plan` / `attune --record-ledger`.** Insert ledger rows for migrations applied out-of-band. Used after a manual `psql` recovery: the SQL has already run, the ledger needs to catch up.

3. **`djogi migrations baseline` / `baseline_plan`.** Project an existing database's live schema into a single `baseline` ledger row + canonical snapshot when adopting Djogi against a pre-existing database. No SQL runs against user tables — the live catalog is captured as-is and becomes the starting point future migrations diff against.

Repair flows (`repair_checksum_drift`, `repair_partial_apply`, `repair_resume_partial_apply`, `repair_snapshot_rebuild`) cover the four scenarios where state has drifted between disk / ledger / snapshot and need explicit operator intervention to converge.

## Exit code matrix

Every `db` / `migrations` subcommand follows a uniform exit-code convention:

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Runtime error — config, network, SQL, replay, malformed URL |
| `2` | Refusal — policy gate (not localhost, production profile, missing `--yes`, etc.) OR clap-style argument validation |

`1` and `2` bundle slightly differently than typical CLIs: argument-validation errors land at `2` rather than `1` so CI scripts can treat any `2` as a soft "operator must intervene" skip without disambiguating gate-vs-arg.

## Further reading

- [Apps](./apps.md) — `(database, app)` bucketing, retirement flow with tombstones.
- [Migrations spec](../spec/migrations.md) — full design rationale, T1–T10 task scope, decision log.
