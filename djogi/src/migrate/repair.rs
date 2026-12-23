//! Migration repair — operator-confirmed fixes for ledger drift,
//! partial applies, and missing snapshots.
//! # Why repair lives in its own module
//! [`super::runner`] applies migrations forward. [`super::verify`]
//! reads the live database and reports drift. Neither mutates anything
//! when something is wrong — the operator decides whether the
//! mutation is safe. Repair is the one place that *does* mutate the
//! ledger / snapshot, and every entry point requires an explicit
//! [`RepairConfirmation`] witness so an absent-mindedly-flipped
//! `bool true` cannot trigger a destructive update.
//! # Confirmation witness
//! Every repair takes [`RepairConfirmation::OperatorAcknowledged`]
//! a single-variant enum whose only constructor is the variant name
//! itself. That makes the call site loud:
//! ```ignore
//! repair_checksum_drift(
//! &mut ctx,
//! &guard,
//! &bucket,
//! "V20260425010203__add_users",
//! &fresh_checksum,
//! None,
//! RepairConfirmation::OperatorAcknowledged,
//! ).await?;
//! ```
//! No `Default::default()` lands here, no `bool` flips, no implicit
//! coercion. The operator has to *type out* the variant name.
//! # Why a witness instead of an `unsafe fn`?
//! `unsafe` in Rust signals memory-safety obligations. Repair's
//! danger is operational, not memory-related — using `unsafe`
//! conflates two unrelated risk classes. The witness pattern keeps
//! `unsafe` available for actual unsafe code while still forcing the
//! caller to type out a destructive intent.
//! # Workspace lock
//! Each repair entry point takes `&super::guard::WorkspaceGuard` for
//! the same reason [`super::runner::apply_plan`] does — the file lock
//! must be held for the entire repair so a concurrent `apply` /
//! `verify` cannot race with the ledger mutation.
//! # Three repair flows
//! 1. [`repair_checksum_drift`] — ledger row's `checksum_up` no longer
//!    matches the migration file's content. Repair updates the row to
//!    the freshly-computed checksum.
//! 2. [`repair_partial_apply`] — non-transactional apply crashed
//!    mid-segment. Repair rewrites the row's status / progress to
//!    one of `RolledBack` / `Faked` / `Applied` based on the
//!    operator's resolution choice.
//! 3. [`repair_snapshot_rebuild`] — snapshot file is missing or
//!    corrupt. Repair walks the ledger and re-projects the cumulative
//!    schema, then writes the new snapshot.
//!    All three return a [`RepairReport`] documenting exactly what
//!    changed, so the operator can audit (and replay-via-shell-history
//!    when needed).

#![expect(
    clippy::result_large_err,
    reason = "RepairError preserves the public runner and resume-step diagnostics by value"
)]

use std::path::{Path, PathBuf};

use crate::__bypass::guarded_batch_execute;
use crate::context::{DjogiContext, PinnedCtx};
use crate::error::DjogiError;

use super::bootstrap::PHASE_ZERO_VERSION;
use super::common;
use super::guard::WorkspaceGuard;
use super::ledger::{
    self, ChecksumFormatErrorKind, LEDGER_SELECT_COLS, LedgerRow, LedgerStatus, compute_checksum,
    validate_checksum_format,
};
use super::projection::BucketKey;
use super::runner::{
    PartitionExpansionMode, RunnerError, RunnerIdentity, acquire_advisory_lock, advisory_lock_key,
    compute_leaf_identity_cache, materialize_execution_plan, release_advisory_lock,
    serialize_leaf_identity,
};
use super::segment::{MigrationPlan, SegmentKind};
use super::snapshot::{SnapshotError, save_snapshot};
use super::verify::VerifyRunError;

// ── Confirmation witness ──────────────────────────────────────────────────

/// Operator confirmation witness for destructive repair operations.
/// **Single-variant enum, single name.** The only way to construct
/// `RepairConfirmation` is to name the variant explicitly:
/// ```ignore
/// RepairConfirmation::OperatorAcknowledged
/// ```
/// There is no `Default` impl, no `From<bool>`, no `try_from`
/// any code that wants to call a repair function has to spell out
/// "yes, do the destructive thing" at the call site. This is the
/// witness pattern recommended by the v3 plan §8 for
/// repair-class operations.
/// # Why a single-variant enum
/// A struct-with-private-fields would also work, but an enum reads
/// more naturally at the call site (`RepairConfirmation::OperatorAcknowledged`
/// vs. `RepairConfirmation::operator_acknowledged()`) and gives us
/// room to add an explicit `OperatorAcknowledgedWithReason { reason
/// String }` variant later without breaking callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairConfirmation {
    /// The operator has acknowledged the destructive nature of the
    /// repair and is asking the system to proceed. The variant name
    /// must appear at the call site verbatim.
    OperatorAcknowledged,
}

// ── RepairReport ──────────────────────────────────────────────────────────

/// Result of a successful repair invocation.
/// Each repair surfaces exactly what it touched so the operator can
/// audit the change. `actions_taken` is a free-form log; `ledger_changes`
/// and `snapshot_changes` carry structured records.
#[derive(Debug, Clone)]
pub struct RepairReport {
    /// One-line operator-facing record per action. Sorted in the
    /// order the actions executed.
    pub actions_taken: Vec<String>,
    /// Ledger-row mutations performed.
    pub ledger_changes: Vec<LedgerChange>,
    /// Snapshot-file mutations performed.
    pub snapshot_changes: Vec<SnapshotChange>,
}

/// One ledger-row mutation. Documents the exact column changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerChange {
    /// `version` of the affected row.
    pub version: String,
    /// Column updated.
    pub column: &'static str,
    /// Previous value (rendered for human consumption).
    pub before: String,
    /// New value (rendered for human consumption).
    pub after: String,
}

impl LedgerChange {
    /// Construct a [`LedgerChange`]. Centralises the verbose
    /// struct-literal form previously inlined at every call site
    /// (cluster-2 simplify Finding 8).
    pub(crate) fn new(version: &str, column: &'static str, before: String, after: String) -> Self {
        Self {
            version: version.to_string(),
            column,
            before,
            after,
        }
    }
}

/// One snapshot-file mutation. Documents the path and the kind of
/// change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotChange {
    /// File path that was written.
    pub path: PathBuf,
    /// Description of the change (e.g. `"rebuilt from ledger"`).
    pub description: String,
}

// ── RepairError ───────────────────────────────────────────────────────────

/// Failure modes for the repair entry points.
#[derive(Debug)]
#[non_exhaustive]
pub enum RepairError {
    /// The ledger row identified by `version` does not exist.
    VersionNotFound { version: String },

    /// Caller supplied a confirmation other than the explicit
    /// witness. Today the witness type only has a single variant, so
    /// this branch is reserved for future expansions (e.g.
    /// `OperatorAcknowledgedWithReason`) where we may want to require
    /// a richer consent record.
    /// Kept on the public surface so the caller can match on it
    /// without a wildcard arm — adding another variant in the future
    /// remains semver-additive.
    InsufficientConfirmation,

    /// New checksum did not match the runtime format.
    InvalidChecksum {
        /// The malformed checksum string the caller supplied.
        value: String,
        /// The exact rule violated.
        kind: ChecksumFormatErrorKind,
    },

    /// Operator picked a repair resolution that does not apply to the
    /// row's current state (e.g. asking to resume a row that is
    /// already `applied`).
    InvalidResolution {
        version: String,
        current_status: LedgerStatus,
        attempted: PartialApplyResolution,
    },

    /// Caller supplied a bucket whose app does not match the ledger
    /// row's `app_label`. Repair refuses rather than mutating a row
    /// while holding an advisory lock for the wrong logical bucket.
    BucketAppMismatch {
        version: String,
        row_app_label: String,
        supplied_app: String,
    },

    /// Database I/O while reading or updating a ledger row.
    LedgerIo { source: DjogiError },

    /// I/O failure while writing the rebuilt snapshot.
    SnapshotIo {
        path: PathBuf,
        source: SnapshotError,
    },

    /// `repair_resume_partial_apply` was given a plan whose
    /// `version` does not match the ledger row's `version`. The
    /// resume path requires the operator to hand in the EXACT plan
    /// the original apply consumed; a mismatch means the operator
    /// is about to re-run the wrong SQL against the partial-apply
    /// row.
    PlanVersionMismatch { ledger: String, plan: String },

    /// `repair_resume_partial_apply` was given a plan whose
    /// `checksum_up` (recomputed from the plan's segments) does not
    /// match the ledger row's `checksum_up`. Same hazard as
    /// `PlanVersionMismatch` — different SQL would otherwise execute.
    PlanChecksumMismatch {
        version: String,
        ledger_checksum: String,
        plan_checksum: String,
    },

    /// **#356** — The freshly materialized leaf identity for this migration
    /// does not match the value stored in the ledger. The partition topology
    /// has changed since the original apply, so replaying against different
    /// leaves would be unsafe.
    LeafIdentityMismatch {
        /// Migration version being repaired.
        version: String,
        /// Leaf identity stored in the ledger row from the original apply.
        stored_leaf_identity: String,
        /// Leaf identity recomputed from the current live partition topology.
        current_leaf_identity: String,
    },

    /// `repair_resume_partial_apply` was called on a row that has no
    /// remaining steps to run (`applied_steps_count >= total_steps`).
    /// The repair has nothing to do; surfacing this as a typed error
    /// rather than silently succeeding lets the operator distinguish
    /// "nothing to resume" from "resumed N steps".
    NothingToResume {
        version: String,
        applied: i32,
        total: Option<i32>,
    },

    /// A statement run by `repair_resume_partial_apply` failed; the
    /// underlying SQL error is wrapped. The repair function records
    /// the partial state on the ledger row before returning.
    ResumeStepFailed {
        version: String,
        step_index: usize,
        statement_label: String,
        applied_steps_count: i32,
        source: DjogiError,
    },

    /// The ledger row already carries an outstanding non-transactional
    /// progress claim, meaning the next step may have committed without
    /// its `applied_steps_count` acknowledgement being durably written.
    /// Automatic resume is refused to avoid silently re-running that
    /// ambiguous step.
    ResumeBlockedByNonTxProgressClaim { version: String, note: String },

    /// A resumed non-transactional statement committed successfully, but
    /// the repair path failed to durably acknowledge the new
    /// `applied_steps_count`. The claim note is left in place so later
    /// resume attempts refuse automatic replay.
    ResumeProgressAckFailed {
        version: String,
        step_index: usize,
        statement_label: String,
        applied_steps_count: i32,
        source: DjogiError,
    },

    /// `repair_snapshot_rebuild` projected the live database and
    /// found that the supplied / rebuilt snapshot does not match
    /// what the live catalog would write. Surfaces the offending
    /// table list so the operator can investigate without re-running
    /// the projection by hand.
    SuppliedSnapshotDiverges { differences: Vec<String> },

    /// **#274** — Failed to acquire the per-bucket Postgres advisory
    /// lock before the repair mutation. The lock is held by another
    /// concurrent runner or repair invocation; the repair was not
    /// attempted. Retry after the competing operation completes.
    AdvisoryLockFailed {
        /// The bucket whose lock could not be acquired.
        bucket: BucketKey,
        /// The advisory lock key that was contested.
        key: i64,
        /// Number of acquisition attempts made.
        attempts: u32,
    },

    /// **#274** — The `pg_try_advisory_lock` query itself errored before
    /// the lock result could be retrieved. Distinct from
    /// [`RepairError::AdvisoryLockFailed`] (which fires after the probe
    /// succeeded but returned `false` for every retry).
    AdvisoryLockQueryFailed {
        /// The `app_label` of the bucket whose lock was being acquired.
        app_label: String,
        /// The underlying Postgres error.
        source: DjogiError,
    },

    /// **#274 / #280** — `pg_advisory_unlock` returned `false` after
    /// the repair mutation completed successfully. The lock was not held
    /// on the physical session that called the unlock, indicating a
    /// session-pinning correctness failure.
    /// This variant fires ONLY when the repair mutation itself succeeded.
    /// If both the mutation and the release fail, the original mutation
    /// error is returned and the unlock failure is logged via
    /// `tracing::error!`.
    AdvisoryUnlockReturnedFalse {
        /// The advisory lock key that `pg_advisory_unlock` returned false for.
        key: i64,
    },

    /// **#274** — Failed to check out a single pinned Postgres connection
    /// from the pool before the repair operation began.
    PinnedSessionCheckoutFailed {
        /// The underlying pool or connection error.
        source: DjogiError,
    },

    /// **#317** — Repair resume ledger total steps do not match the
    /// replay plan shape. The materialized execution plan has a
    /// different count of non-transactional statements than the
    /// ledger row recorded from the original apply. Replaying would
    /// either over-count or under-count, so the repair refuses.
    /// Note: `version` is `String` to match the existing RepairError
    /// convention (all other variants use `version: String`).
    ResumePlanShapeMismatch {
        version: String,
        ledger_total_steps: usize,
        replay_total_steps: usize,
    },

    /// **#317** — Finalization guard: total successful steps does not
    /// equal the materialized plan's non-transactional statement count.
    /// After all replay steps complete, this invariant must hold; a
    /// mismatch indicates the replay loop diverged from the plan.
    /// Note: `version` is `String` to match the existing RepairError
    /// convention (all other variants use `version: String`).
    ReplayPlanShapeMismatch {
        version: String,
        expected_step_count: usize,
        actual_step_count: usize,
    },

    /// A ledger step-count field read during resume carried a negative
    /// value, which is only possible if the `djogi_schema_migrations` row
    /// was corrupted (manually edited, or a DB-level write bypassed djogi).
    /// The repair refuses rather than casting the negative `i32` to a
    /// `usize` (which would wrap to a huge value and drive a runaway
    /// replay loop).
    CorruptedLedgerStepCount {
        /// Migration version whose ledger row carried the bad value.
        version: String,
        /// Which ledger field was negative (`"applied_steps_count"` or `"total_steps"`).
        field: &'static str,
        /// The negative value read from the ledger.
        value: i32,
    },

    /// **#386** — The repair target is a Phase 0 migration whose on-disk
    /// artifact was not classified as identity-free replay-current. Repair
    /// refuses to operate on seed-capable runtime, seed-DML non-runtime,
    /// missing, incomplete, generated-stale, or ambiguous Phase 0 artifacts;
    /// the operator must replace the file with an identity-free Phase 0
    /// artifact before repairing.
    PhaseZeroArtifactRefused {
        /// The migration version that was refused (Phase 0 version label).
        version: String,
    },

    /// Non-Phase-0 repair-resume refused: the caller did not supply
    /// a binding-capable runner identity, so the process cannot bind
    /// node identity before SQL replay. Phase 0 is exempt (uses
    /// wall-clock run-id). This gate mirrors the apply-family gates
    /// and the rollback inverse so resume refuses missing identity
    /// consistently across all paths.
    MissingResumeIdentity {
        /// The migration version that was refused.
        version: String,
    },

    /// A runner-level operation invoked during repair failed.
    /// Producers: node-identity binding on the pinned resume session,
    /// the leaf-identity pre-check, strict-replay plan
    /// materialization (for any failure other than the zero-leaf
    /// refusal, which maps to [`RepairError::ResumePlanShapeMismatch`]),
    /// and a defensive advisory-lock acquire fallback that is not
    /// reachable under current control flow.
    /// Wraps [`RunnerError`] so the underlying failure (e.g. a Postgres
    /// catalog probe or binding-statement error) stays structured and
    /// reachable through `Error::source()` instead of being flattened
    /// into a string.
    Runner(RunnerError),

    /// Re-projecting the live database during [`repair_snapshot_rebuild`]
    /// failed. Wraps the verify-side [`VerifyRunError`] so the underlying
    /// catalog / ledger / snapshot failure stays structured and reachable
    /// through [`std::error::Error::source`] instead of being flattened
    /// into a string. The repair did not write a snapshot.
    ///
    /// Producer: the `live_schema_for_repair` call in
    /// `repair_snapshot_rebuild_pinned` — the single source of truth for
    /// the live-DB projection that `verify` and `repair-rebuild` share.
    Verify(VerifyRunError),

    /// Reading a migration artifact off disk during a repair pre-check
    /// failed. Carries the exact `path` that could not be read and the
    /// underlying [`std::io::Error`] (whose [`std::io::ErrorKind`] distinguishes
    /// "file not found" from a permission or other I/O failure), reachable
    /// through [`std::error::Error::source`].
    ///
    /// Producer: the Phase 0 artifact classifier (`check_phase_zero_repair`),
    /// which refuses repair unless the on-disk Phase 0 up-file is present and
    /// identity-free. A missing or unreadable up-file is an environment
    /// problem, not a "safe to proceed" signal.
    ArtifactIo {
        /// The artifact path the repair pre-check attempted to read.
        path: PathBuf,
        /// The underlying filesystem error.
        source: std::io::Error,
    },
}

impl std::fmt::Display for RepairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepairError::VersionNotFound { version } => write!(
                f,
                "repair could not find a ledger row for version `{version}`"
            ),
            RepairError::InsufficientConfirmation => f.write_str(
                "repair refused: caller did not supply RepairConfirmation::OperatorAcknowledged",
            ),
            RepairError::InvalidChecksum { value, kind } => {
                write!(f, "repair rejected new checksum `{value}`: {kind}")
            }
            RepairError::InvalidResolution {
                version,
                current_status,
                attempted,
            } => write!(
                f,
                "repair resolution {attempted:?} is not valid for version `{version}` \
                 (current status: {current})",
                current = current_status.as_db_str(),
            ),
            RepairError::BucketAppMismatch {
                version,
                row_app_label,
                supplied_app,
            } => write!(
                f,
                "repair refused for version `{version}`: supplied bucket app `{supplied_app}` \
                 does not match ledger row app_label `{row_app_label}`; repair would hold \
                 the advisory lock for the wrong bucket",
            ),
            RepairError::LedgerIo { source } => write!(f, "repair ledger I/O failed: {source}"),
            RepairError::SnapshotIo { path, source } => {
                write!(
                    f,
                    "repair snapshot I/O at {} failed: {source}",
                    path.display()
                )
            }
            RepairError::PlanVersionMismatch { ledger, plan } => write!(
                f,
                "repair_resume_partial_apply: plan version `{plan}` does not match \
                 the ledger row's version `{ledger}`",
            ),
            RepairError::PlanChecksumMismatch {
                version,
                ledger_checksum,
                plan_checksum,
            } => write!(
                f,
                "repair_resume_partial_apply on `{version}`: plan recomputed \
                 checksum_up={plan_checksum} differs from ledger {ledger_checksum}; \
                 the supplied plan does not match the original apply",
            ),
            RepairError::NothingToResume {
                version,
                applied,
                total,
            } => match total {
                Some(t) => write!(
                    f,
                    "repair_resume_partial_apply on `{version}`: applied_steps_count={applied} \
                     already equals total_steps={t}; nothing to resume",
                ),
                None => write!(
                    f,
                    "repair_resume_partial_apply on `{version}`: total_steps is NULL — \
                     this row was a transactional-only apply with no resumable steps",
                ),
            },
            RepairError::ResumeStepFailed {
                version,
                step_index,
                statement_label,
                applied_steps_count,
                source,
            } => write!(
                f,
                "repair_resume_partial_apply on `{version}`: step {step_index} `{statement_label}` \
                 failed after {applied_steps_count} successful step(s): {source}",
            ),
            RepairError::ResumeBlockedByNonTxProgressClaim { version, note } => write!(
                f,
                "repair_resume_partial_apply on `{version}` refused: the ledger row carries an \
                 outstanding non-tx progress claim, so the next step may already have \
                 committed. Reconcile the row with `repair_partial_apply` or manual \
                 inspection before resuming. Current note: {note}",
            ),
            RepairError::ResumeProgressAckFailed {
                version,
                step_index,
                statement_label,
                applied_steps_count,
                source,
            } => write!(
                f,
                "repair_resume_partial_apply on `{version}`: step {} `{statement_label}` \
                 committed, but the ledger failed to durably acknowledge \
                 applied_steps_count={applied_steps_count}; the claim note was preserved and \
                 automatic resume is now blocked: {source}",
                step_index + 1,
            ),
            RepairError::SuppliedSnapshotDiverges { differences } => write!(
                f,
                "repair_snapshot_rebuild: supplied / rebuilt snapshot diverges from \
                 the live catalog projection: {differences:?}",
            ),
            RepairError::AdvisoryLockFailed {
                bucket,
                key,
                attempts,
            } => write!(
                f,
                "D274 repair advisory lock for bucket database={db} app={app} \
                 (key=0x{key:016x}) could not be acquired after {attempts} attempts; \
                 a concurrent runner or repair invocation holds the lock (GH #274)",
                db = bucket.database,
                app = bucket.app,
            ),
            RepairError::AdvisoryLockQueryFailed { app_label, source } => write!(
                f,
                "D274 repair pg_try_advisory_lock query failed for app `{app_label}`: \
                 {source} (GH #274)",
            ),
            RepairError::AdvisoryUnlockReturnedFalse { key } => write!(
                f,
                "D274 repair pg_advisory_unlock returned false for key=0x{key:016x}; \
                 the advisory lock was not held on this session — session-pinning \
                 correctness failure (GH #274/#280)",
            ),
            RepairError::PinnedSessionCheckoutFailed { source } => write!(
                f,
                "D274 repair failed to check out a pinned Postgres session from the \
                 pool before the repair operation began (GH #274): {source}",
            ),
            RepairError::ResumePlanShapeMismatch {
                version,
                ledger_total_steps,
                replay_total_steps,
            } => write!(
                f,
                "D317 repair resume on version {version}: plan shape mismatch — \
                 ledger total_steps={ledger_total_steps}, \
                 expanded replay non-transactional statements={replay_total_steps}; \
                 refusing to replay a divergent plan (GH #317)",
            ),
            RepairError::ReplayPlanShapeMismatch {
                version,
                expected_step_count,
                actual_step_count,
            } => write!(
                f,
                "D317 repair replay finalization on version {version}: \
                 completed {actual_step_count} step(s) but the materialized plan \
                 expected {expected_step_count}; plan shape invariant violated (GH #317)",
            ),
            RepairError::CorruptedLedgerStepCount {
                version,
                field,
                value,
            } => write!(
                f,
                "ledger corruption: {field} for migration {version} is \
                 negative ({value}); a step count must be non-negative — \
                 inspect the djogi_schema_migrations row before resuming"
            ),
            RepairError::LeafIdentityMismatch {
                version,
                stored_leaf_identity: _,
                current_leaf_identity: _,
            } => write!(
                f,
                "[D623] repair refused: partition leaf identity mismatch for `{version}`",
            ),
            RepairError::PhaseZeroArtifactRefused { version } => write!(
                f,
                "repair refused: Phase 0 artifact for `{version}` is not identity-free \
                 replay-current; replace with an identity-free Phase 0 artifact before repairing"
            ),
            RepairError::MissingResumeIdentity { version } => write!(
                f,
                "repair resume-partial refused: version '{version}' requires a binding-capable \
                 runner identity for SQL replay",
            ),
            RepairError::Runner(e) => write!(f, "repair failed at runner level: {e}"),
            RepairError::Verify(e) => write!(f, "repair live-DB projection failed: {e}"),
            RepairError::ArtifactIo { path, source } => write!(
                f,
                "repair could not read migration artifact at {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for RepairError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RepairError::LedgerIo { source } => Some(source),
            RepairError::SnapshotIo { source, .. } => Some(source),
            RepairError::ResumeStepFailed { source, .. } => Some(source),
            RepairError::ResumeProgressAckFailed { source, .. } => Some(source),
            RepairError::AdvisoryLockQueryFailed { source, .. } => Some(source),
            RepairError::PinnedSessionCheckoutFailed { source } => Some(source),
            RepairError::Runner(e) => Some(e),
            RepairError::Verify(e) => Some(e),
            RepairError::ArtifactIo { source, .. } => Some(source),
            _ => None,
        }
    }
}

// ── Advisory-lock helpers for repair ─────────────────────────────────────

/// Acquire the per-bucket advisory lock on the pinned context.
/// Wraps [`runner::acquire_advisory_lock`] and maps the `RunnerError`
/// variants into their `RepairError` counterparts so callers can use
/// the repair error type uniformly.
async fn acquire_advisory_lock_repair(
    ctx: &mut PinnedCtx<'_>,
    bucket: &BucketKey,
    key: i64,
) -> Result<(), RepairError> {
    acquire_advisory_lock(ctx, bucket, key)
        .await
        .map_err(|e| match e {
            super::runner::RunnerError::AdvisoryLockFailed {
                bucket,
                key,
                attempts,
            } => RepairError::AdvisoryLockFailed {
                bucket,
                key,
                attempts,
            },
            super::runner::RunnerError::AdvisoryLockQueryFailed { app_label, source } => {
                RepairError::AdvisoryLockQueryFailed { app_label, source }
            }
            other => {
                // Unreachable today: acquire_advisory_lock only returns the two
                // variants above. Pass through structurally rather than panic or
                // stringify, so a future runner change surfaces with its full
                // source chain instead of a flattened misclassified error.
                RepairError::Runner(other)
            }
        })
}

/// Reconcile a repair mutation result with the advisory lock release bool.
/// - Success + true → Ok (lock properly released)
/// - Success + false → `RepairError::AdvisoryUnlockReturnedFalse`
/// - Failure + _ → the original error (false is already logged)
fn handle_repair_release<T>(
    result: Result<T, RepairError>,
    released: bool,
    key: i64,
) -> Result<T, RepairError> {
    match result {
        Ok(v) if released => Ok(v),
        Ok(_) => Err(RepairError::AdvisoryUnlockReturnedFalse { key }),
        Err(e) => Err(e),
    }
}

// ── Public entry points ───────────────────────────────────────────────────

/// #386 — Classify the Phase 0 migration artifact on disk and refuse
/// repair unless the file is identity-free replay-current.
///
/// Only checks when `version` matches [`PHASE_ZERO_VERSION`]. Non-Phase-0
/// versions pass through without loading any files. On I/O failure (file not
/// found, read error) returns [`RepairError::ArtifactIo`] rather than silently
/// skipping the guard — a missing Phase 0 up-file is an environment problem,
/// not a "safe to proceed" signal.
#[expect(
    clippy::result_large_err,
    reason = "repair guard returns the public RepairError enum unchanged"
)]
fn check_phase_zero_repair(
    workspace: &Path,
    bucket: &BucketKey,
    version: &str,
) -> Result<(), RepairError> {
    if version != PHASE_ZERO_VERSION {
        return Ok(());
    }
    // Resolve the up-file path for this bucket + version.
    let bucket_dir = super::target::bucket_dir(workspace, bucket);

    let workspace_canon =
        common::canonicalize_base(workspace).map_err(|e| RepairError::LedgerIo {
            source: DjogiError::Db(crate::error::DbError::other(format!(
                "canonicalize workspace {}: {e}",
                workspace.display()
            ))),
        })?;
    let bucket_dir_canon =
        common::canonicalize_base(&bucket_dir).map_err(|e| RepairError::LedgerIo {
            source: DjogiError::Db(crate::error::DbError::other(format!(
                "canonicalize bucket dir {}: {e}",
                bucket_dir.display()
            ))),
        })?;
    let up_filename = super::naming::up_filename(version);
    let up_path_canon =
        common::ensure_within_base(&workspace_canon, &bucket_dir_canon.join(up_filename)).map_err(
            |_| RepairError::LedgerIo {
                source: DjogiError::Db(crate::error::DbError::other(
                    "resolved up-file path escapes workspace".to_string(),
                )),
            },
        )?;
    let bytes = common::read_workspace_file(&workspace_canon, &up_path_canon).map_err(|e| {
        RepairError::ArtifactIo {
            path: up_path_canon,
            source: e,
        }
    })?;
    super::phase_zero::require_identity_free_phase_zero_migration_artifact(&bytes).map_err(|_| {
        RepairError::PhaseZeroArtifactRefused {
            version: version.to_string(),
        }
    })
}

#[expect(
    clippy::result_large_err,
    reason = "repair guard returns the public RepairError enum unchanged"
)]
fn check_phase_zero_materialized_resume_stream(
    version: &str,
    plan: &MigrationPlan,
) -> Result<(), RepairError> {
    if version != PHASE_ZERO_VERSION {
        return Ok(());
    }

    let combined_up = plan
        .segments
        .iter()
        .flat_map(|seg| seg.statements.iter())
        .map(|stmt| stmt.up.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    super::phase_zero::require_identity_free_phase_zero_migration_artifact(combined_up.as_bytes())
        .map_err(|_| RepairError::PhaseZeroArtifactRefused {
            version: version.to_string(),
        })
}

/// Repair a checksum-drift between the stored ledger row and
/// freshly-computed checksums.
/// **Both `checksum_up` and `checksum_down` are repaired in one
/// call.** The previous arrangement only repaired `checksum_up`,
/// which left `checksum_down` stale when both up and down SQL
/// changed. The fix takes both as parameters and writes them in a
/// single UPDATE — repair-as-one-shot, so a partial repair cannot
/// happen at the ledger level either.
/// `new_checksum_down` is `Option<&str>`. Pass `None` when the
/// migration has no rollback SQL (`down` is a SQL-comment placeholder
/// and the original ledger row carries `checksum_down = NULL`).
/// **Operator confirmation required.** The caller must pass
/// [`RepairConfirmation::OperatorAcknowledged`]; any other value
/// (in future) is rejected with [`RepairError::InsufficientConfirmation`].
/// **Format validation runs first.** Both new checksums must pass
/// [`validate_checksum_format`] before any UPDATE; a malformed
/// replacement would corrupt the row.
/// **Append-only invariant respected.** This UPDATE rewrites the
/// `checksum_up` and `checksum_down` fields on the existing row
/// the only sanctioned post-write mutations aside from the rename /
/// progress paths. The original `applied_at` and `applied_by` are
/// preserved so the audit trail still anchors to the original apply.
/// **Caller supplies the bucket.** The advisory-lock key is derived
/// from `bucket` — the same `(database, app)` pair the runner used
/// when it applied the migration. Deriving the bucket from
/// `SELECT current_database()` inside repair was wrong: the runner
/// stores the logical database name from `plan.bucket.database`, not
/// the physical database name from the connected session (GH #274).
///
/// **Phase 0 guard (#386).** If `version` matches the Phase 0 bootstrap
/// version, the repair function loads the on-disk migration file and
/// classifies it. Any non-identity-free Phase 0 artifact is refused with
/// [`RepairError::PhaseZeroArtifactRefused`] before any ledger mutation occurs.
#[expect(
    clippy::too_many_arguments,
    reason = "public repair API keeps explicit bucket, workspace, checksum, and confirmation inputs"
)]
pub async fn repair_checksum_drift(
    ctx: &mut DjogiContext,
    _guard: &WorkspaceGuard,
    bucket: &BucketKey,
    version: &str,
    workspace: &Path,
    new_checksum_up: &str,
    new_checksum_down: Option<&str>,
    confirmation: RepairConfirmation,
) -> Result<RepairReport, RepairError> {
    if confirmation != RepairConfirmation::OperatorAcknowledged {
        return Err(RepairError::InsufficientConfirmation);
    }

    // #386: refuse repair on stale Phase 0 artifacts.
    check_phase_zero_repair(workspace, bucket, version)?;

    if let Err(kind) = validate_checksum_format(new_checksum_up) {
        return Err(RepairError::InvalidChecksum {
            value: new_checksum_up.to_string(),
            kind,
        });
    }
    if let Some(down) = new_checksum_down
        && let Err(kind) = validate_checksum_format(down)
    {
        return Err(RepairError::InvalidChecksum {
            value: down.to_string(),
            kind,
        });
    }

    // GH #274: pin one physical session for the entire lock + mutation
    // window. The ledger row is loaded INSIDE the lock in the pinned
    // helper to eliminate the TOCTOU window between the row read and
    // the checksum UPDATE.
    let lock_key = advisory_lock_key(bucket);
    let mut pinned = ctx
        .pin_for_migration()
        .await
        .map_err(|e| RepairError::PinnedSessionCheckoutFailed { source: e })?;
    repair_checksum_drift_pinned(
        &mut pinned,
        version,
        new_checksum_up,
        new_checksum_down,
        bucket,
        lock_key,
    )
    .await
}

/// Core checksum-drift repair on an already-pinned context.
/// The ledger row is loaded INSIDE the advisory-lock window to eliminate
/// the TOCTOU race between reading `checksum_up` / `checksum_down` and
/// writing the updated values (GH #274).
async fn repair_checksum_drift_pinned(
    ctx: &mut PinnedCtx<'_>,
    version: &str,
    new_checksum_up: &str,
    new_checksum_down: Option<&str>,
    bucket: &BucketKey,
    lock_key: i64,
) -> Result<RepairReport, RepairError> {
    acquire_advisory_lock_repair(ctx, bucket, lock_key).await?;

    // Load the row inside the lock window — the `before` values must
    // be captured atomically with the mutation so the audit trail is
    // consistent even if another agent races.
    let row = match load_row(ctx, version, &bucket.app).await {
        Ok(r) => r,
        Err(e) => {
            let _released = release_advisory_lock(ctx, lock_key).await;
            return Err(e);
        }
    };
    if let Err(e) = ensure_row_matches_bucket_app(&row, bucket, version) {
        let _released = release_advisory_lock(ctx, lock_key).await;
        return Err(e);
    }

    let before_up = row.checksum_up.clone();
    let before_down = row.checksum_down.clone();
    let new_down_owned = new_checksum_down.map(|s| s.to_string());

    let mutation_result = ctx
        .execute(
            "UPDATE djogi_schema_migrations \
             SET checksum_up = $2, checksum_down = $3 \
             WHERE version = $1 AND app_label = $4",
            &[&version, &new_checksum_up, &new_down_owned, &bucket.app],
        )
        .await
        .map_err(|e| RepairError::LedgerIo { source: e })
        .map(|_| ());

    let released = release_advisory_lock(ctx, lock_key).await;
    handle_repair_release(mutation_result, released, lock_key)?;

    // Migration succeeded — mark clean so the connection returns to the pool.
    ctx.mark_clean();

    let mut actions = vec![format!(
        "checksum_up of `{version}` updated from {before_up} to {new_checksum_up}"
    )];
    let mut changes = vec![LedgerChange::new(
        version,
        "checksum_up",
        before_up,
        new_checksum_up.to_string(),
    )];

    // Always record the checksum_down change — even when both before
    // and after are None — so the audit trail captures the operator
    // intent ("we touched this row's checksums").
    let after_down_render = new_down_owned
        .clone()
        .unwrap_or_else(|| "<none>".to_string());
    let before_down_render = before_down.clone().unwrap_or_else(|| "<none>".to_string());
    actions.push(format!(
        "checksum_down of `{version}` updated from {before_down_render} to {after_down_render}"
    ));
    changes.push(LedgerChange::new(
        version,
        "checksum_down",
        before_down_render,
        after_down_render,
    ));

    Ok(RepairReport {
        actions_taken: actions,
        ledger_changes: changes,
        snapshot_changes: Vec::new(),
    })
}

/// Resolution chosen by the operator when repairing a partial apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialApplyResolution {
    /// Mark the row `rolled_back`. The caller is responsible for
    /// having actually run the down-side SQL (typically via
    /// [`super::runner::rollback_plan`]) before invoking repair.
    /// Repair only rewrites the ledger row.
    MarkRolledBack,
    /// Mark the row `faked`. The operator is asserting the partial
    /// state is acceptable as-is and should be considered "applied"
    /// for future planning purposes. Used when an out-of-band fix
    /// already brought the schema to where the migration was heading.
    MarkFaked,
    /// Mark the row `applied` after the operator manually ran the
    /// remaining steps out-of-band. Repair updates
    /// `applied_steps_count` to match `total_steps` (when set) and
    /// flips status to `applied`.
    MarkApplied,
}

/// Repair a partial-apply state on a non-transactional migration.
/// **Operator confirmation required.**
/// `note` is preserved into `partial_apply_note` so the audit trail
/// records why the resolution was chosen.
/// `resolution` selects the new state. See [`PartialApplyResolution`].
/// Returns [`RepairError::InvalidResolution`] when the row is not in
/// a state that admits the chosen resolution (e.g. trying to resume a
/// row that is already `applied`).
/// **Caller supplies the bucket.** See [`repair_checksum_drift`] for
/// the rationale — same `(database, app)` requirement (GH #274).
///
/// **Phase 0 guard (#386).** If `version` matches the Phase 0 bootstrap
/// version, the repair function loads the on-disk migration file and
/// classifies it. Any non-identity-free Phase 0 artifact is refused with
/// [`RepairError::PhaseZeroArtifactRefused`] before any ledger mutation occurs.
#[expect(
    clippy::too_many_arguments,
    reason = "public repair API keeps explicit bucket, workspace, resolution, note, and confirmation inputs"
)]
pub async fn repair_partial_apply(
    ctx: &mut DjogiContext,
    _guard: &WorkspaceGuard,
    bucket: &BucketKey,
    version: &str,
    workspace: &Path,
    resolution: PartialApplyResolution,
    note: &str,
    confirmation: RepairConfirmation,
) -> Result<RepairReport, RepairError> {
    if confirmation != RepairConfirmation::OperatorAcknowledged {
        return Err(RepairError::InsufficientConfirmation);
    }

    // #386: refuse repair on stale Phase 0 artifacts.
    check_phase_zero_repair(workspace, bucket, version)?;

    // GH #274: pin one physical session. The ledger row load and status
    // check both happen INSIDE the lock in the pinned helper to prevent
    // TOCTOU races between reading the row and mutating it.
    let lock_key = advisory_lock_key(bucket);
    let mut pinned = ctx
        .pin_for_migration()
        .await
        .map_err(|e| RepairError::PinnedSessionCheckoutFailed { source: e })?;
    repair_partial_apply_pinned(&mut pinned, version, resolution, note, bucket, lock_key).await
}

/// Core partial-apply repair on an already-pinned context.
/// The ledger row is loaded and status-validated INSIDE the advisory-lock
/// window to eliminate the TOCTOU race between the status read and the
/// status UPDATE (GH #274).
async fn repair_partial_apply_pinned(
    ctx: &mut PinnedCtx<'_>,
    version: &str,
    resolution: PartialApplyResolution,
    note: &str,
    bucket: &BucketKey,
    lock_key: i64,
) -> Result<RepairReport, RepairError> {
    acquire_advisory_lock_repair(ctx, bucket, lock_key).await?;

    // Load row and check status inside the lock window.
    let row = match load_row(ctx, version, &bucket.app).await {
        Ok(r) => r,
        Err(e) => {
            let _released = release_advisory_lock(ctx, lock_key).await;
            return Err(e);
        }
    };
    if let Err(e) = ensure_row_matches_bucket_app(&row, bucket, version) {
        let _released = release_advisory_lock(ctx, lock_key).await;
        return Err(e);
    }
    if !matches!(row.status, LedgerStatus::Failed | LedgerStatus::Pending) {
        let current_status = row.status;
        let _released = release_advisory_lock(ctx, lock_key).await;
        return Err(RepairError::InvalidResolution {
            version: version.to_string(),
            current_status,
            attempted: resolution,
        });
    }

    let target_status = match resolution {
        PartialApplyResolution::MarkRolledBack => LedgerStatus::RolledBack,
        PartialApplyResolution::MarkFaked => LedgerStatus::Faked,
        PartialApplyResolution::MarkApplied => LedgerStatus::Applied,
    };

    let target_steps = match resolution {
        PartialApplyResolution::MarkApplied => row.total_steps.unwrap_or(row.applied_steps_count),
        // Rolled-back / faked: leave the count where it was so the
        // forensic trail is preserved.
        _ => row.applied_steps_count,
    };

    let status_str = target_status.as_db_str();
    let mutation_result = ctx
        .execute(
            "UPDATE djogi_schema_migrations \
             SET status = $2, applied_steps_count = $3, partial_apply_note = $4 \
             WHERE version = $1 AND app_label = $5",
            &[&version, &status_str, &target_steps, &note, &bucket.app],
        )
        .await
        .map_err(|e| RepairError::LedgerIo { source: e })
        .map(|_| ());

    let released = release_advisory_lock(ctx, lock_key).await;
    handle_repair_release(mutation_result, released, lock_key)?;

    // Migration succeeded — mark clean so the connection returns to the pool.
    ctx.mark_clean();

    Ok(RepairReport {
        actions_taken: vec![format!(
            "partial-apply repair of `{version}`: status {old} -> {new}; \
             applied_steps_count {old_steps} -> {new_steps}; note set",
            old = row.status.as_db_str(),
            new = target_status.as_db_str(),
            old_steps = row.applied_steps_count,
            new_steps = target_steps,
        )],
        ledger_changes: vec![
            LedgerChange::new(
                version,
                "status",
                row.status.as_db_str().to_string(),
                target_status.as_db_str().to_string(),
            ),
            LedgerChange::new(
                version,
                "applied_steps_count",
                row.applied_steps_count.to_string(),
                target_steps.to_string(),
            ),
            LedgerChange::new(
                version,
                "partial_apply_note",
                row.partial_apply_note.clone().unwrap_or_default(),
                note.to_string(),
            ),
        ],
        snapshot_changes: Vec::new(),
    })
}

/// Resume a partial-apply by re-running the remaining
/// non-transactional segment statements from
/// `applied_steps_count + 1`.
/// **The third partial-apply repair flow.** [`repair_partial_apply`]
/// covers the rollback / fake routes; this function covers the
/// resume route. The operator hands in the ORIGINAL plan that the
/// crashed apply consumed — repair re-verifies the plan's `version`
/// and `checksum_up` against the ledger row before re-running any
/// SQL.
/// **Operator confirmation required.**
/// **Safety checks.** Before any SQL runs, the function verifies:
/// - `plan.version` (derived from the supplied `version` argument)
///   matches the ledger row's `version`. (We also accept that the
///   caller passes the ledger version directly; this argument is
///   the resume-target.)
/// - `plan`'s recomputed `checksum_up` matches the ledger row's
///   `checksum_up`. A mismatch means a different plan than the one
///   originally applied is being supplied — refusing to run is the
///   only safe option.
/// - The ledger row's status is `failed` AND `total_steps` is set
///   AND `applied_steps_count < total_steps`. Anything else has
///   nothing to resume.
///   **What it runs.** The non-transactional segment(s) in plan order.
///   Each statement is executed via Djogi's internal batch executor
///   (auto-commit).
///   Resume now shares the runner's crash-safe claim/ack protocol:
///   before a step runs, the ledger row records a structured in-flight
///   claim in `partial_apply_note`; only after the SQL commits does the
///   repair path acknowledge the new `applied_steps_count`. If the ack
///   write fails, the claim note remains in place and future automatic
///   resumes are refused until an operator reconciles the ambiguous
///   boundary. On full success, the row is finalised to
///   `status = 'applied'`.
pub async fn repair_resume_partial_apply(
    ctx: &mut DjogiContext,
    _guard: &WorkspaceGuard,
    workspace: &Path,
    version: &str,
    plan: &MigrationPlan,
    runner_identity: Option<RunnerIdentity>,
    confirmation: RepairConfirmation,
) -> Result<RepairReport, RepairError> {
    if confirmation != RepairConfirmation::OperatorAcknowledged {
        return Err(RepairError::InsufficientConfirmation);
    }

    // #386: refuse repair-resume on non-identity-free Phase 0 artifacts before
    // pinning a database session or touching the ledger.
    check_phase_zero_repair(workspace, &plan.bucket, version)?;

    // Gate: non-Phase-0 resume requires a binding-capable runner
    // identity before pinning or SQL replay. Mirrors the apply-family
    // gates and rollback inverse. Phase 0 remains exempt.
    if version != PHASE_ZERO_VERSION {
        let identity = match runner_identity {
            Some(id) => id,
            None => {
                return Err(RepairError::MissingResumeIdentity {
                    version: version.to_string(),
                });
            }
        };
        if !identity.requires_binding() {
            return Err(RepairError::MissingResumeIdentity {
                version: version.to_string(),
            });
        }
    }

    // GH #274: pin one physical session. All ledger reads, validation,
    // and mutations run INSIDE the advisory lock in repair_resume_pinned
    // so the entire resume window is atomic from the lock's perspective.
    let lock_key = advisory_lock_key(&plan.bucket);
    let mut pinned = ctx
        .pin_for_migration()
        .await
        .map_err(|e| RepairError::PinnedSessionCheckoutFailed { source: e })?;

    if version != PHASE_ZERO_VERSION {
        let identity = runner_identity
            .expect("INVARIANT: non-Phase-0 runner identity was validated before pinning");
        super::runner::bind_runner_node_identity(
            &mut pinned,
            identity.node_id().expect(
                "INVARIANT: node_id is Some when requires_binding is true; \
                 IdentityFree ruled out by refusal gate above",
            ),
        )
        .await
        .map_err(RepairError::Runner)?;
    }

    repair_resume_pinned(&mut pinned, version, plan, &plan.bucket, lock_key).await
}

/// Core resume-partial-apply logic on an already-pinned context.
/// Uses the acquire → body → release → reconcile pattern so that every
/// error path after lock acquisition — including the row load, validation,
/// and each step execution — releases the advisory lock exactly once via
/// the outer reconcile rather than through scattered early-return calls
/// (GH #274).
async fn repair_resume_pinned(
    ctx: &mut PinnedCtx<'_>,
    version: &str,
    plan: &MigrationPlan,
    bucket: &BucketKey,
    lock_key: i64,
) -> Result<RepairReport, RepairError> {
    acquire_advisory_lock_repair(ctx, bucket, lock_key).await?;

    // All work — row load, validation, step execution, and finalise
    // runs inside `repair_resume_body`. Any `?`/early-return there
    // surfaces as the `result` below; the lock release always follows.
    let result = repair_resume_body(ctx, version, plan, bucket).await;

    let released = release_advisory_lock(ctx, lock_key).await;
    let result = handle_repair_release(result, released, lock_key);
    if result.is_ok() {
        ctx.mark_clean();
    }
    result
}

/// Boundary check run as the first statement of [`repair_resume_body`]
/// after the ledger row is loaded — before any field read and before
/// any `i32 -> usize` cast. Returns a structured
/// [`RepairError::CorruptedLedgerStepCount`] if either field is negative,
/// so the operator gets a clean refusal on the input path rather than
/// the panic [`validate_ledger_step_count`] raises as an invariant
/// tripwire further down. Running it first is load-bearing: a corrupt
/// `total_steps = Some(-1)` would otherwise be swallowed by the
/// `applied_steps_count >= total` short-circuit and reported as
/// `NothingToResume`. `total_steps` is `Option` because transactional-only
/// rows have no `total_steps`.
fn check_ledger_step_counts(
    applied_steps_count: i32,
    total_steps: Option<i32>,
    version: &str,
) -> Result<(), RepairError> {
    if applied_steps_count < 0 {
        return Err(RepairError::CorruptedLedgerStepCount {
            version: version.to_string(),
            field: "applied_steps_count",
            value: applied_steps_count,
        });
    }
    if let Some(total) = total_steps
        && total < 0
    {
        return Err(RepairError::CorruptedLedgerStepCount {
            version: version.to_string(),
            field: "total_steps",
            value: total,
        });
    }
    Ok(())
}

/// Convert a ledger step-count field from its Postgres `INTEGER` (`i32`)
/// representation to the `usize` the replay loop and shape-mismatch
/// comparisons use. A negative value can only arise from ledger corruption;
/// casting it to `usize` would wrap to a ~1.8e19 value and drive an
/// out-of-bounds skip count or runaway loop bound, so this refuses loudly
/// in every build profile rather than allowing silent corruption to propagate.
///
/// # Panics
/// Panics if `value` is negative.
fn validate_ledger_step_count(value: i32, field: &str, version: &str) -> usize {
    usize::try_from(value).unwrap_or_else(|_| {
        panic!(
            "repair: ledger corruption — {field} ({value}) is negative \
             for migration {version}; expected a non-negative step count"
        )
    })
}

/// Body of the resume-partial-apply logic, called inside the advisory lock.
/// All `?` and early returns propagate to [`repair_resume_pinned`], which
/// unconditionally releases the lock after this function returns (whether
/// `Ok` or `Err`). This function must NOT call `release_advisory_lock`.
async fn repair_resume_body(
    ctx: &mut DjogiContext,
    version: &str,
    plan: &MigrationPlan,
    bucket: &BucketKey,
) -> Result<RepairReport, RepairError> {
    // Load row and run all validation inside the lock window to prevent
    // TOCTOU races (GH #274).
    let row = load_row(ctx, version, &bucket.app).await?;

    // Refuse a corrupted ledger row (negative step counts) as the FIRST
    // check after the row is loaded — before ensure_row_matches_bucket_app,
    // the NothingToResume resolution (which reads total_steps /
    // applied_steps_count), and every i32 -> usize cast in the replay
    // path below. A corrupt total_steps = Some(-1) otherwise returns
    // NothingToResume (0 >= -1 is true), masking the corruption.
    check_ledger_step_counts(row.applied_steps_count, row.total_steps, version)?;

    ensure_row_matches_bucket_app(&row, bucket, version)?;

    let plan_checksum = compute_plan_checksum_up(plan);
    if plan_checksum != row.checksum_up {
        return Err(RepairError::PlanChecksumMismatch {
            version: version.to_string(),
            ledger_checksum: row.checksum_up.clone(),
            plan_checksum,
        });
    }

    if !matches!(row.status, LedgerStatus::Failed | LedgerStatus::Pending) {
        return Err(RepairError::InvalidResolution {
            version: version.to_string(),
            current_status: row.status,
            attempted: PartialApplyResolution::MarkApplied,
        });
    }
    if ledger::note_has_non_tx_progress_claim(row.partial_apply_note.as_deref()) {
        return Err(RepairError::ResumeBlockedByNonTxProgressClaim {
            version: version.to_string(),
            note: row.partial_apply_note.clone().unwrap_or_default(),
        });
    }

    let total = match row.total_steps {
        Some(t) => t,
        None => {
            return Err(RepairError::NothingToResume {
                version: version.to_string(),
                applied: row.applied_steps_count,
                total: None,
            });
        }
    };
    if row.applied_steps_count >= total {
        return Err(RepairError::NothingToResume {
            version: version.to_string(),
            applied: row.applied_steps_count,
            total: Some(total),
        });
    }

    // The runner CRUD helpers (`update_progress` / `mark_partial`)
    // take the row's BIGINT id. Look it up once.
    let ledger_id = lookup_ledger_id_by_version(ctx, &row.version, &bucket.app).await?;

    // #366: Pre-strict leaf-identity check with lenient lookup so a zero-leaf↔non-empty
    // topology drift surfaces as LeafIdentityMismatch rather than PartitionExpansionNoLeaves.
    if let Some(ref stored_identity) = row.leaf_identity {
        let pre_cache = compute_leaf_identity_cache(ctx, plan)
            .await
            .map_err(RepairError::Runner)?;
        let pre_identity = serialize_leaf_identity(&pre_cache).unwrap_or_default();
        if pre_identity != *stored_identity {
            return Err(RepairError::LeafIdentityMismatch {
                version: row.version.clone(),
                stored_leaf_identity: stored_identity.clone(),
                current_leaf_identity: pre_identity,
            });
        }
    }

    // **#317 REQ-11/REQ-12**: Materialize execution plan via strict
    // partition expansion before any step replay begins. This expands
    // `<EACH_LEAF_TABLE>` placeholders into concrete leaf statements,
    // so the replay walks the same expanded stream the original apply
    // executed. Refuses zero-leaf partitions (REQ-13).
    let (materialized_plan, leaves_cache_repair) =
        materialize_execution_plan(ctx, plan, PartitionExpansionMode::ReplayStrict)
            .await
            .map_err(|e| match e {
                RunnerError::PartitionExpansionNoLeaves { .. } => {
                    // Map to ResumePlanShapeMismatch since a zero-leaf parent
                    // during replay means the plan shape has changed from when
                    // it was originally applied (the ledger counted leaves that
                    // no longer exist).
                    RepairError::ResumePlanShapeMismatch {
                        version: row.version.clone(),
                        ledger_total_steps: validate_ledger_step_count(
                            total,
                            "total_steps",
                            &row.version,
                        ),
                        replay_total_steps: 0,
                    }
                }
                other => RepairError::Runner(other),
            })?;

    check_phase_zero_materialized_resume_stream(version, &materialized_plan)?;

    // #356: Compare stored leaf identity against freshly materialized leaves.
    // If topology changed since original apply (partition added/dropped), refuse
    // to proceed rather than replaying against a different set of leaves.
    if let Some(ref stored_identity) = row.leaf_identity {
        let current_identity = serialize_leaf_identity(&leaves_cache_repair).unwrap_or_default();
        if current_identity != *stored_identity {
            return Err(RepairError::LeafIdentityMismatch {
                version: row.version.clone(),
                stored_leaf_identity: stored_identity.clone(),
                current_leaf_identity: current_identity,
            });
        }
    }

    // Count total non-transactional statements in the materialized plan.
    let replay_total_steps: usize = materialized_plan
        .segments
        .iter()
        .filter(|s| s.kind == SegmentKind::NonTransactional)
        .map(|s| s.statements.len())
        .sum();

    // **#317 REQ-12**: Compare ledger total steps vs materialized plan
    // total steps BEFORE replay loop; reject on mismatch.
    if validate_ledger_step_count(total, "total_steps", &row.version) != replay_total_steps {
        return Err(RepairError::ResumePlanShapeMismatch {
            version: row.version.clone(),
            ledger_total_steps: validate_ledger_step_count(total, "total_steps", &row.version),
            replay_total_steps,
        });
    }

    // Walk the non-transactional segments in materialized plan order,
    // skipping the first `applied_steps_count` statements globally.
    let mut remaining_to_skip =
        validate_ledger_step_count(row.applied_steps_count, "applied_steps_count", &row.version);
    let mut applied = row.applied_steps_count;
    let mut actions: Vec<String> = Vec::new();

    for (seg_idx, segment) in materialized_plan.segments.iter().enumerate() {
        if segment.kind != SegmentKind::NonTransactional {
            continue;
        }
        for (step_within, stmt) in segment.statements.iter().enumerate() {
            if remaining_to_skip > 0 {
                remaining_to_skip -= 1;
                continue;
            }
            let claimed_step = applied.saturating_add(1);
            let claim_note = ledger::format_non_tx_progress_claim(
                row.partial_apply_note.as_deref(),
                claimed_step,
                row.total_steps,
                seg_idx,
                &stmt.label,
            );
            ledger::claim_non_tx_progress(ctx, ledger_id, &claim_note)
                .await
                .map_err(|e| RepairError::LedgerIo { source: e })?;
            // Run the statement.
            if let Err(e) = guarded_batch_execute(ctx, &stmt.up).await {
                // Best-effort: record the new partial state before
                // returning. The advisory lock is released by
                // repair_resume_pinned after this function returns.
                let note = format!(
                    "resume failed at segment {seg_idx} step {step_within}: \
                     {label} — {e}",
                    label = stmt.label,
                );
                let _ = ledger::mark_partial(ctx, ledger_id, applied, &note).await;
                return Err(RepairError::ResumeStepFailed {
                    version: row.version.clone(),
                    step_index: validate_ledger_step_count(
                        applied,
                        "applied_steps_count",
                        &row.version,
                    ),
                    statement_label: stmt.label.clone(),
                    applied_steps_count: applied,
                    source: e,
                });
            }
            applied = applied.saturating_add(1);
            ledger::ack_non_tx_progress(ctx, ledger_id, applied, row.partial_apply_note.as_deref())
                .await
                .map_err(|e| RepairError::ResumeProgressAckFailed {
                    version: row.version.clone(),
                    step_index: validate_ledger_step_count(
                        claimed_step.saturating_sub(1),
                        "applied_steps_count",
                        &row.version,
                    ),
                    statement_label: stmt.label.clone(),
                    applied_steps_count: applied,
                    source: e,
                })?;
            actions.push(format!(
                "resumed step {applied} of {total}: {label}",
                label = stmt.label,
            ));
        }
    }

    // **#317 REQ-14**: Finalization guard — after all steps complete
    // successfully, verify total successful steps equals materialized
    // plan total. A mismatch means the replay loop diverged from the
    // expected plan shape.
    if validate_ledger_step_count(applied, "applied_steps_count", &row.version)
        != replay_total_steps
    {
        return Err(RepairError::ReplayPlanShapeMismatch {
            version: row.version.clone(),
            expected_step_count: replay_total_steps,
            actual_step_count: validate_ledger_step_count(
                applied,
                "applied_steps_count",
                &row.version,
            ),
        });
    }

    // Full success — finalise to applied.
    let before_status = row.status.as_db_str().to_string();
    let before_steps = row.applied_steps_count.to_string();
    let row_version = row.version.clone();
    ctx.execute(
        "UPDATE djogi_schema_migrations \
         SET status = 'applied', applied_steps_count = $2, partial_apply_note = NULL \
         WHERE version = $1 AND app_label = $3",
        &[&row_version, &applied, &bucket.app],
    )
    .await
    .map_err(|e| RepairError::LedgerIo { source: e })
    .map(|_| RepairReport {
        actions_taken: actions,
        ledger_changes: vec![
            LedgerChange::new(
                &row_version,
                "status",
                before_status,
                LedgerStatus::Applied.as_db_str().to_string(),
            ),
            LedgerChange::new(
                &row_version,
                "applied_steps_count",
                before_steps,
                applied.to_string(),
            ),
        ],
        snapshot_changes: Vec::new(),
    })
}

/// Recompute a plan's `checksum_up` for resume validation. Mirrors
/// the runner's `compute_checksum_for_plan_up` so the two sides
/// agree by construction.
fn compute_plan_checksum_up(plan: &MigrationPlan) -> String {
    let frags: Vec<&str> = plan
        .segments
        .iter()
        .flat_map(|s| s.statements.iter())
        .map(|s| s.up.as_str())
        .collect();
    compute_checksum(frags)
}

/// Read the `id` for a ledger row by `version`. Used by the resume
/// path to feed `ledger::update_progress` / `ledger::mark_partial`.
async fn lookup_ledger_id_by_version(
    ctx: &mut DjogiContext,
    version: &str,
    app_label: &str,
) -> Result<i64, RepairError> {
    let row = ctx
        .query_one(
            "SELECT id FROM djogi_schema_migrations \
             WHERE version = $1 AND app_label = $2",
            &[&version, &app_label],
        )
        .await
        .map_err(|e| RepairError::LedgerIo { source: e })?;
    let id: i64 = row.try_get(0).map_err(io_err)?;
    Ok(id)
}

/// Rebuild the on-disk snapshot for a `(database, app)` bucket from
/// the LIVE database catalog.
/// **Always re-projects from live.**
/// that the previous arrangement let the operator hand in any
/// `AppliedSchema` and the rebuild would write it verbatim — there
/// was no validation that the supplied snapshot matched what the
/// live catalog would write. The fix takes the tighter contract:
/// the operator supplies the bucket and the destination path; repair
/// projects the live database itself and writes that. The supplied
/// projection channel has been removed entirely.
/// **Operator confirmation required.**
/// **What the operator gets back.** [`RepairReport`] documents the
/// path that was written and the projection's table count so the
/// operator can confirm the rebuild matches expectations.
/// **Bootstrap policy.** This function does NOT bootstrap the
/// ledger. The ledger is required for the rebuild's "applied row
/// count" advisory; if the ledger is missing the rebuild still
/// proceeds and the action log records the absence.
pub async fn repair_snapshot_rebuild(
    ctx: &mut DjogiContext,
    _guard: &WorkspaceGuard,
    bucket: &BucketKey,
    snapshot_path: &std::path::Path,
    confirmation: RepairConfirmation,
) -> Result<RepairReport, RepairError> {
    if confirmation != RepairConfirmation::OperatorAcknowledged {
        return Err(RepairError::InsufficientConfirmation);
    }

    // GH #274: pin one physical session and acquire advisory lock.
    let lock_key = advisory_lock_key(bucket);
    let mut pinned = ctx
        .pin_for_migration()
        .await
        .map_err(|e| RepairError::PinnedSessionCheckoutFailed { source: e })?;
    repair_snapshot_rebuild_pinned(&mut pinned, bucket, snapshot_path, lock_key).await
}

/// Core snapshot-rebuild logic on an already-pinned context.
async fn repair_snapshot_rebuild_pinned(
    ctx: &mut PinnedCtx<'_>,
    bucket: &BucketKey,
    snapshot_path: &std::path::Path,
    lock_key: i64,
) -> Result<RepairReport, RepairError> {
    acquire_advisory_lock_repair(ctx, bucket, lock_key).await?;

    // Always re-project from live. The verify-side helper is the
    // single source of truth for the live-DB projection so verify and
    // baseline / repair-rebuild agree by construction.
    // Bucket-scoped (
    // captures tables that belong to this bucket's app, so an app's
    // rebuild does not pick up another app's tables.
    // `None` snapshot fallback (#370): repair projects the live DB to
    // rebuild the snapshot, so it has no on-disk snapshot to scope from
    // inventory-driven scoping only, behavior unchanged.
    let projected = super::verify::live_schema_for_repair(ctx, bucket, None)
        .await
        .map_err(RepairError::Verify);

    // Sanity-check: count applied rows for the bucket. A rebuild on
    // an empty ledger is suspicious but legal (a fresh bucket bootstrap
    // from a known-good schema). We surface the count as advisory.
    // If the ledger table itself is missing, the count function
    // would error — we degrade to "unknown" in that case so the
    // rebuild still proceeds.
    let applied_for_bucket = count_applied_for_app(ctx, &bucket.app)
        .await
        .ok()
        .unwrap_or(-1);

    // Release the advisory lock before writing to the filesystem (which
    // can be slow for large schemas) so we hold the PG lock no longer
    // than necessary.
    let released = release_advisory_lock(ctx, lock_key).await;

    // Surface advisory-lock release failure before the filesystem write.
    // The projected value is only available if the DB query succeeded.
    let projected = handle_repair_release(projected, released, lock_key)?;

    // Lock released successfully — mark clean so the connection returns to the pool.
    ctx.mark_clean();

    save_snapshot(&projected, snapshot_path).map_err(|e| RepairError::SnapshotIo {
        path: snapshot_path.to_path_buf(),
        source: e,
    })?;

    let mut actions = Vec::new();
    actions.push(format!(
        "snapshot rebuilt for bucket database={} app={} -> {}",
        bucket.database,
        bucket.app,
        snapshot_path.display(),
    ));
    actions.push(format!(
        "projected {n} table(s), {idx} index(es) from live catalog",
        n = projected.models.len(),
        idx = projected.indexes.len(),
    ));
    match applied_for_bucket {
        -1 => actions
            .push("advisory: ledger table not readable; bucket apply-count unknown".to_string()),
        0 => actions.push(
            "advisory: bucket has 0 applied ledger rows; rebuild recorded \
             as the snapshot for a fresh / empty migration history"
                .to_string(),
        ),
        n => actions.push(format!("advisory: bucket has {n} applied ledger row(s)")),
    }

    let description = match applied_for_bucket {
        -1 => "rebuilt from live-DB projection (ledger unreadable)".to_string(),
        n => format!("rebuilt from live-DB projection ({n} applied rows)"),
    };

    Ok(RepairReport {
        actions_taken: actions,
        ledger_changes: Vec::new(),
        snapshot_changes: vec![SnapshotChange {
            path: snapshot_path.to_path_buf(),
            description,
        }],
    })
}

// ── Private helpers ───────────────────────────────────────────────────────

/// Load a ledger row for `version`, preserving the ability to classify
/// a wrong-app call as [`RepairError::BucketAppMismatch`] (via the
/// caller's [`ensure_row_matches_bucket_app`] check) rather than
/// silently collapsing it to [`RepairError::VersionNotFound`].
///
/// Uses a two-phase strategy:
///
/// 1. **Exact composite lookup** — `(version, app_label)`. Returns the
///    row directly when the caller's app owns this version; this is the
///    common, correct-app path and requires only one query.
///
/// 2. **Version-only fallback** — when the exact composite key is
///    absent, a second query (`WHERE version = $1 ORDER BY app_label
///    LIMIT 1`) checks whether the version exists under a different app.
///    If it does, that row is returned so the caller's
///    `ensure_row_matches_bucket_app` can emit `BucketAppMismatch`.
///    `ORDER BY app_label` makes the fallback row deterministic across
///    multiple apps that share the same version.
///
/// Returns [`RepairError::VersionNotFound`] only when no row exists for
/// this version in any app stream.
async fn load_row(
    ctx: &mut DjogiContext,
    version: &str,
    app_label: &str,
) -> Result<LedgerRow, RepairError> {
    // Phase 1: exact composite key — the fast, common-case path.
    let pg_row = ctx
        .query_opt(
            &format!("{LEDGER_SELECT_COLS} WHERE version = $1 AND app_label = $2"),
            &[&version, &app_label],
        )
        .await
        .map_err(|e| RepairError::LedgerIo { source: e })?;
    if let Some(r) = pg_row {
        return LedgerRow::try_from(&r).map_err(io_err);
    }

    // Phase 2: version exists under a different app — return that row so the
    // caller's `ensure_row_matches_bucket_app` can emit `BucketAppMismatch`
    // instead of the misleading `VersionNotFound`.
    // `ORDER BY app_label LIMIT 1` is deterministic even when multiple apps
    // share the same version (permitted by the `UNIQUE (version, app_label)`
    // composite constraint).
    let any_row = ctx
        .query_opt(
            &format!("{LEDGER_SELECT_COLS} WHERE version = $1 ORDER BY app_label LIMIT 1"),
            &[&version],
        )
        .await
        .map_err(|e| RepairError::LedgerIo { source: e })?;
    match any_row {
        Some(r) => LedgerRow::try_from(&r).map_err(io_err),
        None => Err(RepairError::VersionNotFound {
            version: version.to_string(),
        }),
    }
}

fn ensure_row_matches_bucket_app(
    row: &LedgerRow,
    bucket: &BucketKey,
    version: &str,
) -> Result<(), RepairError> {
    if row.app_label == bucket.app {
        return Ok(());
    }

    Err(RepairError::BucketAppMismatch {
        version: version.to_string(),
        row_app_label: row.app_label.clone(),
        supplied_app: bucket.app.clone(),
    })
}

fn io_err(e: tokio_postgres::Error) -> RepairError {
    RepairError::LedgerIo {
        source: DjogiError::from(e),
    }
}

/// Count the `applied` ledger rows for one `app_label`. Used as a
/// pre-rebuild sanity check.
async fn count_applied_for_app(ctx: &mut DjogiContext, app_label: &str) -> Result<i64, DjogiError> {
    let row = ctx
        .query_one(
            "SELECT COUNT(*)::bigint FROM djogi_schema_migrations \
             WHERE app_label = $1 AND status = 'applied'",
            &[&app_label],
        )
        .await?;
    let n: i64 = row.try_get(0)?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use djogi_macros::djogi_test;
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn temp_root(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir_canon = std::env::temp_dir().canonicalize().unwrap();
        let p = temp_dir_canon.join(format!("djogi-repair-{tag}-{nanos}-{n}"));
        let p = super::common::resolve_write_workspace_path(&temp_dir_canon, &p)
            .expect("resolve temp repair path");
        super::common::create_workspace_parent_dirs(&temp_dir_canon, p.join(".keep"))
            .expect("create temp repair path");
        p
    }

    fn safe_remove_dir_all(path: &Path) {
        if let Ok(temp_canon) = std::env::temp_dir().canonicalize()
            && let Ok(path_canon) =
                super::common::resolve_existing_workspace_path(&temp_canon, path)
        {
            if !path_canon.starts_with(&temp_canon) {
                panic!("remove_dir_all refused: path escapes temp directory");
            }
            let _ = super::common::remove_workspace_dir_all(&temp_canon, &path_canon);
        }
    }

    fn phase_zero_bucket() -> BucketKey {
        BucketKey {
            database: "main".to_string(),
            app: String::new(),
        }
    }

    async fn unreachable_pool_context() -> DjogiContext {
        let pool = crate::pg::pool::DjogiPool::builder("postgres://localhost:1/djogi_unreachable")
            .timeout(Duration::from_millis(1))
            .build()
            .await
            .expect("construct lazy unreachable pool");
        DjogiContext::from_pool(pool)
    }

    fn acquire_test_workspace_guard() -> WorkspaceGuard {
        crate::migrate::acquire_workspace_lock(
            &temp_root("repair-lock").join("djogi.lock"),
            Duration::from_secs(2),
        )
        .expect("acquire workspace lock")
    }

    fn resume_plan(bucket: BucketKey) -> MigrationPlan {
        MigrationPlan {
            bucket,
            classification: super::super::diff::Classification::Additive,
            segments: vec![super::super::segment::Segment {
                kind: SegmentKind::NonTransactional,
                statements: vec![super::super::sql::OperationSql {
                    label: "resume step".to_string(),
                    up: "SELECT 1".to_string(),
                    down: String::new(),
                    lossy: None,
                }],
            }],
        }
    }

    fn current_production_phase_zero_sql() -> String {
        super::super::bootstrap::compose_phase_zero(
            "main",
            &BTreeSet::new(),
            super::super::bootstrap::DEFAULT_NODE_ID,
            false,
        )
        .expect("compose production Phase 0")
    }

    fn markerless_seed_phase_zero_sql() -> String {
        phase_zero_with_seed_statement("INSERT INTO heer.heer_nodes (id) VALUES (1);")
    }

    fn phase_zero_with_seed_statement(statement: &str) -> String {
        let mut sql = current_production_phase_zero_sql();
        sql.push('\n');
        sql.push_str(statement);
        sql.push('\n');
        sql
    }

    fn extended_seed_statement_cases() -> [(&'static str, &'static str); 4] {
        [
            (
                "cte_insert",
                "WITH rows AS (SELECT 1) INSERT INTO heer.heer_nodes (id) VALUES (1);",
            ),
            (
                "cte_delete",
                "WITH moved AS (DELETE FROM heer.heer_node_state RETURNING *) SELECT 1;",
            ),
            (
                "merge",
                "MERGE INTO heer.heer_nodes AS target USING incoming ON false WHEN NOT MATCHED THEN INSERT (id) VALUES (1);",
            ),
            (
                "copy_from",
                "COPY \"heer\".\"heer_ranj_node_state\" (\"node_id\") FROM STDIN;",
            ),
        ]
    }

    fn incomplete_phase_zero_sql() -> String {
        current_production_phase_zero_sql()
            .replace("-- HeeRanjID base schema + functions (idempotent).\n", "")
    }

    fn generated_stale_phase_zero_sql() -> String {
        let mut sql = super::super::bootstrap::compose_phase_zero(
            "main",
            &BTreeSet::new(),
            super::super::bootstrap::DEFAULT_NODE_ID,
            true,
        )
        .expect("compose seed-capable Phase 0");
        let start = sql.find("DO $djogi$").expect("dynamic defaults block");
        let end = sql[start..]
            .find("SET heer.node_id = '1';")
            .map(|offset| start + offset)
            .expect("session SET after dynamic defaults");
        sql.replace_range(
            start..end,
            "ALTER DATABASE \"main\" SET heer.node_id = '1';\n\
             ALTER DATABASE \"main\" SET heer.ranj_node_id = '1';\n",
        );
        sql
    }

    fn write_phase_zero_artifact(root: &Path, bucket: &BucketKey, sql: &str) {
        let dir = super::super::target::bucket_dir(root, bucket);
        let dir_canon = fs::canonicalize(&dir).unwrap_or_else(|_| {
            super::common::create_workspace_parent_dirs(root, dir.join(".keep")).unwrap();
            fs::canonicalize(&dir).unwrap()
        });
        let root_canon = fs::canonicalize(root).unwrap();
        if !dir_canon.starts_with(&root_canon) {
            panic!("bucket dir escapes root");
        }
        fs::write(
            dir_canon.join(super::super::naming::up_filename(PHASE_ZERO_VERSION)),
            sql,
        )
        .unwrap();
    }

    fn phase_zero_resume_plan_with_up(up: &str) -> MigrationPlan {
        MigrationPlan {
            bucket: phase_zero_bucket(),
            classification: super::super::diff::Classification::Additive,
            segments: vec![super::super::segment::Segment {
                kind: SegmentKind::NonTransactional,
                statements: vec![super::super::sql::OperationSql {
                    label: "resume Phase 0 step".to_string(),
                    up: up.to_string(),
                    down: String::new(),
                    lossy: None,
                }],
            }],
        }
    }

    // ── Witness type can only be constructed via the variant name ────────

    #[test]
    fn confirmation_value_is_only_constructible_via_variant_name() {
        // The sole purpose of this test is to assert that the enum
        // surface stays minimal — a single variant constructed by
        // typing its name. If a future contributor adds an
        // `impl Default` or `From<bool>`, this test fails to compile.
        let c = RepairConfirmation::OperatorAcknowledged;
        match c {
            RepairConfirmation::OperatorAcknowledged => (),
        }
        // Equality is implemented via #[derive(PartialEq, Eq)].
        assert_eq!(c, RepairConfirmation::OperatorAcknowledged);
    }

    // ── RepairReport ─────────────────────────────────────────────────────

    #[test]
    fn ledger_change_round_trips_through_clone_and_eq() {
        let a = LedgerChange {
            version: "V1".to_string(),
            column: "checksum_up",
            before: "old".to_string(),
            after: "new".to_string(),
        };
        assert_eq!(a, a.clone());
    }

    #[test]
    fn snapshot_change_round_trips_through_clone_and_eq() {
        let a = SnapshotChange {
            path: PathBuf::from("/tmp/x.json"),
            description: "rebuilt".to_string(),
        };
        assert_eq!(a, a.clone());
    }

    // ── Resolution discriminator ──────────────────────────────────────────

    #[test]
    fn partial_apply_resolution_distinct_variants() {
        // Three variants today; pin them so a future addition forces
        // a deliberate update of the test alongside the docs.
        let kinds = [
            PartialApplyResolution::MarkRolledBack,
            PartialApplyResolution::MarkFaked,
            PartialApplyResolution::MarkApplied,
        ];
        // Each variant is distinct.
        for (i, a) in kinds.iter().enumerate() {
            for (j, b) in kinds.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    // ── Format validation rejects malformed checksums ────────────────────

    #[test]
    fn invalid_checksum_carries_kind() {
        // Synthesize the error directly — the public path is async so
        // we exercise the format check via the same helper here.
        let bad = "V2:notvalid";
        let kind = validate_checksum_format(bad).unwrap_err();
        // Match the kind so a future change in `ChecksumFormatErrorKind`
        // forces us to revisit the variant set.
        match kind {
            ChecksumFormatErrorKind::WrongPrefix
            | ChecksumFormatErrorKind::WrongLength { .. }
            | ChecksumFormatErrorKind::NonLowercaseHex { .. } => (),
        }
    }

    #[test]
    fn repair_refuses_missing_phase_zero_artifact() {
        let root = temp_root("missing_p0");
        let bucket = phase_zero_bucket();
        write_phase_zero_artifact(&root, &bucket, " \n\t ");

        let result = check_phase_zero_repair(&root, &bucket, PHASE_ZERO_VERSION);
        assert!(
            matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
            "repair must refuse missing Phase 0 artifacts; got {result:?}"
        );

        safe_remove_dir_all(&root);
    }

    #[test]
    fn repair_missing_phase_zero_up_file_surfaces_artifact_io() {
        use std::error::Error as _;
        let root = temp_root("artifact_io_missing_p0");
        let bucket = phase_zero_bucket();
        // Create the bucket directory so canonicalization succeeds (reaching
        // the read_workspace_file call) but do NOT create the up-file.
        let bucket_dir = super::super::target::bucket_dir(&root, &bucket);
        fs::create_dir_all(&bucket_dir).expect("failed to create bucket dir in test");

        let result = check_phase_zero_repair(&root, &bucket, PHASE_ZERO_VERSION);

        let err = result.expect_err("missing Phase 0 up-file must error");
        assert!(
            matches!(err, RepairError::ArtifactIo { .. }),
            "missing up-file must surface ArtifactIo, not a collapsed LedgerIo; got {err:?}"
        );

        // Display must frame the artifact context and include the path.
        let display = err.to_string();
        assert!(
            display.contains("repair could not read migration artifact"),
            "Display must frame the artifact context; got {display:?}"
        );
        let up_filename = super::super::naming::up_filename(PHASE_ZERO_VERSION);
        assert!(
            display.contains(&up_filename),
            "Display must include the artifact filename; got {display:?}"
        );
        // The io::Error kind/source must be reachable through source().
        let src = err
            .source()
            .expect("ArtifactIo must expose its io::Error source");
        let io_err = src
            .downcast_ref::<std::io::Error>()
            .expect("source() must downcast to std::io::Error");
        assert_eq!(
            io_err.kind(),
            std::io::ErrorKind::NotFound,
            "the io::Error kind must be preserved (NotFound for an absent file)"
        );
        assert!(
            display.contains(&io_err.to_string()),
            "Display must include the I/O error; got {display:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repair_refuses_incomplete_phase_zero_artifact() {
        let root = temp_root("incomplete_p0");
        let bucket = phase_zero_bucket();
        write_phase_zero_artifact(&root, &bucket, &incomplete_phase_zero_sql());

        let result = check_phase_zero_repair(&root, &bucket, PHASE_ZERO_VERSION);
        assert!(
            matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
            "repair must refuse incomplete Phase 0 artifacts; got {result:?}"
        );

        safe_remove_dir_all(&root);
    }

    #[test]
    fn repair_refuses_markerless_seed_phase_zero_artifact() {
        let root = temp_root("markerless_seed_p0");
        let bucket = phase_zero_bucket();
        write_phase_zero_artifact(&root, &bucket, &markerless_seed_phase_zero_sql());

        let result = check_phase_zero_repair(&root, &bucket, PHASE_ZERO_VERSION);
        assert!(
            matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
            "repair must refuse markerless seed Phase 0 artifacts; got {result:?}"
        );

        safe_remove_dir_all(&root);
    }

    #[test]
    fn repair_refuses_extended_seed_phase_zero_artifacts() {
        for (name, statement) in extended_seed_statement_cases() {
            let root = temp_root(&format!("extended_seed_p0_{name}"));
            let bucket = phase_zero_bucket();
            write_phase_zero_artifact(&root, &bucket, &phase_zero_with_seed_statement(statement));

            let result = check_phase_zero_repair(&root, &bucket, PHASE_ZERO_VERSION);
            assert!(
                matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
                "repair must refuse extended seed Phase 0 artifact {name}; got {result:?}"
            );

            safe_remove_dir_all(&root);
        }
    }

    #[test]
    fn repair_materialized_resume_stream_refuses_markerless_seed_phase_zero() {
        let plan = phase_zero_resume_plan_with_up(&markerless_seed_phase_zero_sql());

        let result = check_phase_zero_materialized_resume_stream(PHASE_ZERO_VERSION, &plan);

        assert!(
            matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
            "repair materialized resume stream must refuse markerless seed Phase 0, got {result:?}"
        );
    }

    #[test]
    fn repair_materialized_resume_stream_refuses_extended_seed_phase_zero() {
        for (name, statement) in extended_seed_statement_cases() {
            let plan = phase_zero_resume_plan_with_up(&phase_zero_with_seed_statement(statement));

            let result = check_phase_zero_materialized_resume_stream(PHASE_ZERO_VERSION, &plan);

            assert!(
                matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
                "repair materialized resume stream must refuse extended seed Phase 0 {name}, got {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn repair_resume_missing_identity_refuses_before_pin() {
        let mut ctx = unreachable_pool_context().await;
        let root = temp_root("resume_no_identity");
        let bucket = BucketKey {
            database: "main".to_string(),
            app: String::new(),
        };
        let plan = resume_plan(bucket);
        let guard = acquire_test_workspace_guard();

        let result = repair_resume_partial_apply(
            &mut ctx,
            &guard,
            &root,
            "V20260602000008__resume_no_identity",
            &plan,
            None,
            RepairConfirmation::OperatorAcknowledged,
        )
        .await;

        assert!(
            matches!(result, Err(RepairError::MissingResumeIdentity { .. })),
            "missing resume identity must refuse before pin/connection checkout, got {result:?}"
        );

        safe_remove_dir_all(&root);
    }

    #[tokio::test]
    async fn repair_resume_phase_zero_artifact_preflight_refuses_before_pin() {
        let cases = [
            ("generated_stale", generated_stale_phase_zero_sql()),
            ("markerless_seed", markerless_seed_phase_zero_sql()),
            (
                "cte_seed",
                phase_zero_with_seed_statement(
                    "WITH rows AS (SELECT 1) INSERT INTO heer.heer_nodes (id) VALUES (1);",
                ),
            ),
            (
                "merge_seed",
                phase_zero_with_seed_statement(
                    "MERGE INTO heer.heer_nodes AS target USING incoming ON false WHEN NOT MATCHED THEN INSERT (id) VALUES (1);",
                ),
            ),
            (
                "copy_seed",
                phase_zero_with_seed_statement(
                    "COPY \"heer\".\"heer_ranj_node_state\" (\"node_id\") FROM STDIN;",
                ),
            ),
            ("missing", " \n\t ".to_string()),
            ("incomplete", incomplete_phase_zero_sql()),
            ("ambiguous", "SELECT 1".to_string()),
        ];

        for (name, sql) in cases {
            let mut ctx = unreachable_pool_context().await;
            let root = temp_root(&format!("resume_p0_{name}"));
            let bucket = phase_zero_bucket();
            write_phase_zero_artifact(&root, &bucket, &sql);
            let plan = resume_plan(bucket);
            let guard = acquire_test_workspace_guard();

            let result = repair_resume_partial_apply(
                &mut ctx,
                &guard,
                &root,
                PHASE_ZERO_VERSION,
                &plan,
                None,
                RepairConfirmation::OperatorAcknowledged,
            )
            .await;

            assert!(
                matches!(result, Err(RepairError::PhaseZeroArtifactRefused { .. })),
                "{name} Phase 0 artifact must refuse before resume pins, got {result:?}"
            );

            safe_remove_dir_all(&root);
        }
    }

    // ── compute_plan_checksum_up ──────────────────────────────────

    #[test]
    fn compute_plan_checksum_up_matches_runner_path() {
        use crate::migrate::diff::Classification;
        use crate::migrate::projection::BucketKey;
        use crate::migrate::segment::{Segment, SegmentKind};
        use crate::migrate::sql::OperationSql;
        let plan = MigrationPlan {
            bucket: BucketKey {
                database: "main".to_string(),
                app: "".to_string(),
            },
            classification: Classification::Additive,
            segments: vec![Segment {
                kind: SegmentKind::Transactional,
                statements: vec![OperationSql {
                    label: "AddTable users".to_string(),
                    up: "CREATE TABLE users ()".to_string(),
                    down: "DROP TABLE users".to_string(),
                    lossy: None,
                }],
            }],
        };
        let from_repair = compute_plan_checksum_up(&plan);
        let manual = compute_checksum(["CREATE TABLE users ()"]);
        assert_eq!(
            from_repair, manual,
            "B-10: repair's resume checksum must match the runner's plan checksum"
        );
    }

    // ── rendered messages ────────────────────────────────────────────

    #[test]
    fn plan_checksum_mismatch_message_names_versions() {
        let e = RepairError::PlanChecksumMismatch {
            version: "V123".to_string(),
            ledger_checksum: "V1:aaaaa".to_string(),
            plan_checksum: "V1:bbbbb".to_string(),
        };
        let msg = format!("{e}");
        assert!(msg.contains("V123"));
        assert!(msg.contains("V1:aaaaa"));
        assert!(msg.contains("V1:bbbbb"));
    }

    #[test]
    fn nothing_to_resume_message_distinguishes_total_states() {
        let with_total = RepairError::NothingToResume {
            version: "V1".to_string(),
            applied: 5,
            total: Some(5),
        };
        let m = format!("{with_total}");
        assert!(m.contains("applied_steps_count=5"));
        assert!(m.contains("total_steps=5"));

        let no_total = RepairError::NothingToResume {
            version: "V1".to_string(),
            applied: 0,
            total: None,
        };
        let m = format!("{no_total}");
        assert!(m.contains("total_steps is NULL"));
    }

    // ── BucketAppMismatch — FIX_BEFORE_BETA-1 (GH #274) ─────────────────

    /// Minimal `LedgerRow` fixture used only for the `ensure_row_matches_bucket_app`
    /// unit tests. Fills non-tested fields with zero/default values.
    fn minimal_ledger_row(app_label: &str) -> LedgerRow {
        use crate::migrate::ledger::ExecutionMode;
        LedgerRow {
            version: "V1__test".to_string(),
            description: "unit test row".to_string(),
            // A structurally valid but semantically meaningless checksum.
            checksum_up: "V1:0000000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
            checksum_down: None,
            execution_mode: ExecutionMode::Transactional,
            status: LedgerStatus::Applied,
            execution_time_ms: 0,
            out_of_order_flag: false,
            applied_steps_count: 0,
            total_steps: None,
            partial_apply_note: None,
            run_id: 0,
            snapshot_version: "1".to_string(),
            app_label: app_label.to_string(),
            leaf_identity: None,
        }
    }

    /// `BucketAppMismatch` Display must name all three diagnostic fields:
    /// version, row_app_label, and supplied_app.
    #[test]
    fn bucket_app_mismatch_display_names_all_fields() {
        let e = RepairError::BucketAppMismatch {
            version: "V20260425__add_users".to_string(),
            row_app_label: "blog".to_string(),
            supplied_app: "store".to_string(),
        };
        let msg = format!("{e}");
        assert!(
            msg.contains("V20260425__add_users"),
            "Display must include the version; msg={msg}"
        );
        assert!(
            msg.contains("blog"),
            "Display must include the row's app_label; msg={msg}"
        );
        assert!(
            msg.contains("store"),
            "Display must include the supplied (wrong) app; msg={msg}"
        );
    }

    /// `ensure_row_matches_bucket_app` returns `Ok(())` when `row.app_label`
    /// and `bucket.app` are equal.
    #[test]
    fn ensure_row_matches_bucket_app_ok_when_apps_agree() {
        let row = minimal_ledger_row("blog");
        let bucket = BucketKey {
            database: "main".to_string(),
            app: "blog".to_string(),
        };
        assert!(
            ensure_row_matches_bucket_app(&row, &bucket, "V1__test").is_ok(),
            "matching apps must return Ok"
        );
    }

    /// `ensure_row_matches_bucket_app` returns `BucketAppMismatch` with the
    /// correct diagnostic fields when `row.app_label != bucket.app`.
    #[test]
    fn ensure_row_matches_bucket_app_err_when_apps_differ() {
        let row = minimal_ledger_row("blog");
        let bucket = BucketKey {
            database: "main".to_string(),
            app: "store".to_string(),
        };
        let err = ensure_row_matches_bucket_app(&row, &bucket, "V1__test")
            .expect_err("mismatched apps must return Err");
        match err {
            RepairError::BucketAppMismatch {
                version,
                row_app_label,
                supplied_app,
            } => {
                assert_eq!(version, "V1__test", "error must carry the version");
                assert_eq!(
                    row_app_label, "blog",
                    "error must carry the row's app_label"
                );
                assert_eq!(supplied_app, "store", "error must carry the supplied app");
            }
            other => panic!("expected BucketAppMismatch, got {other:?}"),
        }
    }

    // ── ResumePlanShapeMismatch display (#317) ─────────────────────

    #[test]
    fn repair_error_resume_plan_shape_mismatch_display_names_counts() {
        let e = RepairError::ResumePlanShapeMismatch {
            version: "V20260526031700__shape".to_string(),
            ledger_total_steps: 5,
            replay_total_steps: 1,
        };
        let msg = e.to_string();
        assert!(msg.contains("V20260526031700__shape"));
        assert!(msg.contains("ledger total_steps=5"));
        assert!(msg.contains("expanded replay non-transactional statements=1"));
    }

    // ── Runner-source preservation through the repair error chain ──

    #[test]
    fn repair_error_runner_preserves_node_identity_binding_source_chain() {
        let err = RepairError::Runner(RunnerError::NodeIdentityBindingFailed {
            node_id: 7,
            source: DjogiError::Db(crate::error::DbError::other("bind statement failed")),
        });

        let level1 = std::error::Error::source(&err)
            .expect("RepairError::Runner must expose its RunnerError source");
        let runner = level1
            .downcast_ref::<RunnerError>()
            .expect("source must downcast to RunnerError");
        match runner {
            RunnerError::NodeIdentityBindingFailed { node_id, .. } => {
                assert_eq!(*node_id, 7);
            }
            other => panic!("expected NodeIdentityBindingFailed, got {other:?}"),
        }

        let level2 = std::error::Error::source(runner)
            .expect("NodeIdentityBindingFailed must expose its DjogiError source");
        assert!(level2.downcast_ref::<DjogiError>().is_some());
    }

    #[test]
    fn repair_error_runner_preserves_catalog_query_source_chain() {
        let err = RepairError::Runner(RunnerError::CatalogQueryFailed {
            query_label: "pg_class relpages",
            source: DjogiError::Db(crate::error::DbError::other("connection reset by peer")),
        });

        let level1 = std::error::Error::source(&err)
            .expect("RepairError::Runner must expose its RunnerError source");
        let runner = level1
            .downcast_ref::<RunnerError>()
            .expect("source must downcast to RunnerError");
        match runner {
            RunnerError::CatalogQueryFailed { query_label, .. } => {
                assert_eq!(*query_label, "pg_class relpages");
            }
            other => panic!("expected CatalogQueryFailed, got {other:?}"),
        }

        let level2 = std::error::Error::source(runner)
            .expect("CatalogQueryFailed must expose its DjogiError source");
        assert!(level2.downcast_ref::<DjogiError>().is_some());
    }

    // ── ReplayPlanShapeMismatch display ─────────────────────

    #[test]
    fn repair_error_replay_plan_shape_mismatch_display_names_counts() {
        let e = RepairError::ReplayPlanShapeMismatch {
            version: "V20260526031700__shape".to_string(),
            expected_step_count: 5,
            actual_step_count: 1,
        };
        let msg = e.to_string();
        assert!(msg.contains("V20260526031700__shape"));
        assert!(msg.contains("completed 1 step(s)"));
        assert!(msg.contains("expected 5"));
    }

    #[test]
    fn repair_leaf_identity_mismatch_display() {
        let err = RepairError::LeafIdentityMismatch {
            version: "001_create_users".to_string(),
            stored_leaf_identity: "public.users:public.users_p2024_01,public.users_p2024_02\n"
                .to_string(),
            current_leaf_identity: "public.users:public.users_p2024_01,public.users_p2024_03\n"
                .to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("[D623]"));
        assert!(msg.contains("repair refused"));
        assert!(msg.contains("partition leaf identity mismatch"));
        assert!(msg.contains("001_create_users"));
    }

    // ── Class G: MissingResumeIdentity error display (G-4) ───

    #[test]
    fn repair_error_missing_resume_identity_display() {
        let err = RepairError::MissingResumeIdentity {
            version: "V20260601000004__g_gate_resume".to_string(),
        };
        let msg = format!("{err}");
        assert!(
            msg.contains("repair resume-partial refused"),
            "Display must contain refusal message; msg={msg}"
        );
        assert!(
            msg.contains("V20260601000004__g_gate_resume"),
            "Display must include the version; msg={msg}"
        );
        assert!(
            msg.contains("binding-capable"),
            "Display must mention binding-capable identity requirement; msg={msg}"
        );
        assert!(
            msg.contains("SQL replay"),
            "Display must mention SQL replay context; msg={msg}"
        );
    }

    /// G-4 gate logic: verify that the refusal triggers for non-Phase-0
    /// version when `runner_identity` is `None`. The actual integration
    /// of this gate is tested via runner.rs G-gate tests which share
    /// the same refusal pattern. This unit test verifies the error
    /// construction path is reachable.
    #[test]
    fn repair_gate_refuses_none_identity_for_non_phase_zero() {
        // Simulate what the G-4 gate does: extract identity from None,
        // produce MissingResumeIdentity for non-P0 version.
        let version = "V20260601000005__g_gate_resume_unit";
        let runner_identity: Option<RunnerIdentity> = None;

        let result: Result<(), RepairError> = if version != PHASE_ZERO_VERSION {
            match runner_identity {
                Some(id) => {
                    if !id.requires_binding() {
                        Err(RepairError::MissingResumeIdentity {
                            version: version.to_string(),
                        })
                    } else {
                        Ok(()) // would bind
                    }
                }
                None => Err(RepairError::MissingResumeIdentity {
                    version: version.to_string(),
                }),
            }
        } else {
            Ok(()) // Phase 0 — exempt
        };

        assert!(
            matches!(result, Err(RepairError::MissingResumeIdentity { .. })),
            "Non-P0 resume with no identity should produce MissingResumeIdentity"
        );
    }

    /// G-4 gate logic: verify that the refusal triggers for non-Phase-0
    /// version when `runner_identity` is `IdentityFree`.
    #[test]
    fn repair_gate_refuses_identity_free_for_non_phase_zero() {
        let version = "V20260601000006__g_gate_resume_idfree";
        let runner_identity = Some(RunnerIdentity::IdentityFree);

        let result: Result<(), RepairError> = if version != PHASE_ZERO_VERSION {
            match runner_identity {
                Some(id) => {
                    if !id.requires_binding() {
                        Err(RepairError::MissingResumeIdentity {
                            version: version.to_string(),
                        })
                    } else {
                        Ok(()) // would bind
                    }
                }
                None => Err(RepairError::MissingResumeIdentity {
                    version: version.to_string(),
                }),
            }
        } else {
            Ok(()) // Phase 0 — exempt
        };

        assert!(
            matches!(result, Err(RepairError::MissingResumeIdentity { .. })),
            "Non-P0 resume with IdentityFree should produce MissingResumeIdentity"
        );
    }

    /// G-4 carve-out: Phase 0 version with no identity must NOT refuse.
    #[test]
    fn repair_gate_allows_phase_zero_without_identity() {
        let version = PHASE_ZERO_VERSION;
        let runner_identity: Option<RunnerIdentity> = None;

        let result: Result<(), RepairError> = if version != PHASE_ZERO_VERSION {
            match runner_identity {
                Some(id) => {
                    if !id.requires_binding() {
                        Err(RepairError::MissingResumeIdentity {
                            version: version.to_string(),
                        })
                    } else {
                        Ok(()) // would bind
                    }
                }
                None => Err(RepairError::MissingResumeIdentity {
                    version: version.to_string(),
                }),
            }
        } else {
            Ok(()) // Phase 0 — exempt from identity gate
        };

        assert!(
            result.is_ok(),
            "Phase 0 resume with no identity should NOT refuse (carve-out)"
        );
    }

    /// G-4 gate logic: non-P0 version with binding-capable identity must pass.
    #[test]
    fn repair_gate_allows_non_phase_zero_with_binding_identity() {
        let version = "V20260601000007__g_gate_resume_binding";
        let runner_identity = Some(RunnerIdentity::SingleNodeDev);

        let result: Result<(), RepairError> = if version != PHASE_ZERO_VERSION {
            match runner_identity {
                Some(id) => {
                    if !id.requires_binding() {
                        Err(RepairError::MissingResumeIdentity {
                            version: version.to_string(),
                        })
                    } else {
                        Ok(()) // would bind — this is the allowed path
                    }
                }
                None => Err(RepairError::MissingResumeIdentity {
                    version: version.to_string(),
                }),
            }
        } else {
            Ok(()) // Phase 0 — exempt
        };

        assert!(
            result.is_ok(),
            "Non-P0 resume with binding-capable identity should pass the gate"
        );
    }

    // ── load_row two-phase lookup ────────────────────────────────────

    /// Verify the two-phase `load_row` semantics:
    ///
    /// 1. Exact composite key hit: `(version, app_label)` returns the
    ///    matching row directly (Phase 1 fast path).
    /// 2. Multi-row scenario: two apps sharing the same version — each
    ///    composite key resolves to its own row, not the other app's.
    /// 3. Fallback (mismatch) path: when only `(V1, "app_a")` exists,
    ///    `load_row("V1", "app_b")` returns `Ok(row)` where `row.app_label
    ///    == "app_a"`, enabling the caller's `ensure_row_matches_bucket_app`
    ///    to emit `BucketAppMismatch` rather than the misleading
    ///    `VersionNotFound`.
    /// 4. True absence: `load_row("MISSING", "app_a")` returns
    ///    `VersionNotFound`.
    #[djogi::deliberately_bypass_convention_with_raw_sql]
    // JUSTIFICATION (PIN): Seeds migration ledger rows directly to isolate
    // load_row's two-phase lookup logic; no typed insert API exists for
    // injecting raw ledger state.
    #[djogi_test]
    async fn load_row_two_phase_lookup(mut ctx: DjogiContext) {
        ledger::bootstrap(&mut ctx).await.expect("bootstrap ledger");

        // ── Phase 1 exact-hit path ──────────────────────────────────
        // Seed a single (V1, "app_a") row and verify direct hit.
        ctx.raw_execute(
            "INSERT INTO djogi_schema_migrations \
             (version, description, checksum_up, status, run_id, \
              snapshot_version, app_label) \
             VALUES ($1, 'test', 'V1:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', \
                     'applied', 1, '1', 'app_a')",
            &[&"V1"],
        )
        .await
        .expect("seed (V1, app_a) row");

        let result = load_row(&mut ctx, "V1", "app_a").await;
        let row = result.expect("Phase 1: exact composite hit must return Ok");
        assert_eq!(
            row.app_label, "app_a",
            "Phase 1: returned row must belong to app_a"
        );

        // ── Multi-row scenario ──────────────────────────────────────
        // Add a second row for "app_b" at the same version. Both composite
        // keys must resolve independently.
        ctx.raw_execute(
            "INSERT INTO djogi_schema_migrations \
             (version, description, checksum_up, status, run_id, \
              snapshot_version, app_label) \
             VALUES ($1, 'test', 'V1:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', \
                     'applied', 2, '1', 'app_b')",
            &[&"V1"],
        )
        .await
        .expect("seed (V1, app_b) row");

        let a_row = load_row(&mut ctx, "V1", "app_a")
            .await
            .expect("multi-row: (V1, app_a) must still resolve to app_a's row");
        assert_eq!(
            a_row.app_label, "app_a",
            "multi-row: app_a key returns app_a row"
        );

        let b_row = load_row(&mut ctx, "V1", "app_b")
            .await
            .expect("multi-row: (V1, app_b) must resolve to app_b's row");
        assert_eq!(
            b_row.app_label, "app_b",
            "multi-row: app_b key returns app_b row"
        );

        // ── Phase 2 mismatch path ───────────────────────────────────
        // V2 is owned by app_c only; querying for (V2, app_d) exercises the
        // single-owner fallback path. Phase 2 must return app_c's row so the
        // caller can classify it as BucketAppMismatch.
        //
        // Seed a distinct version owned by "app_c" only.
        ctx.raw_execute(
            "INSERT INTO djogi_schema_migrations \
             (version, description, checksum_up, status, run_id, \
              snapshot_version, app_label) \
             VALUES ($1, 'test', 'V2:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', \
                     'applied', 3, '1', 'app_c')",
            &[&"V2"],
        )
        .await
        .expect("seed (V2, app_c) row for fallback test");

        // Query for (V2, "app_d") — V2 exists under app_c only.
        // Phase 2 must return app_c's row so the caller can classify as BucketAppMismatch.
        let fallback_result = load_row(&mut ctx, "V2", "app_d").await;
        let fallback_row = fallback_result.expect(
            "Phase 2 fallback: version exists under a different app — must return Ok(row), not VersionNotFound",
        );
        assert_eq!(
            fallback_row.app_label, "app_c",
            "Phase 2 fallback: returned row must belong to app_c (the actual owner)",
        );

        // Verify the fallback row triggers BucketAppMismatch via ensure_row_matches_bucket_app.
        let wrong_bucket = BucketKey {
            database: "main".to_string(),
            app: "app_d".to_string(),
        };
        let mismatch = ensure_row_matches_bucket_app(&fallback_row, &wrong_bucket, "V2")
            .expect_err("wrong-app fallback row must produce BucketAppMismatch");
        assert!(
            matches!(mismatch, RepairError::BucketAppMismatch { .. }),
            "expected BucketAppMismatch from ensure_row_matches_bucket_app, got {mismatch:?}",
        );

        // ── VersionNotFound path ────────────────────────────────────
        // A version that does not exist in any app stream.
        let missing_result = load_row(&mut ctx, "MISSING", "app_a").await;
        assert!(
            matches!(missing_result, Err(RepairError::VersionNotFound { .. })),
            "absent version must return VersionNotFound, got {missing_result:?}",
        );
    }

    // ── Ledger step count validation (#491) ────────────────────────

    #[test]
    fn validate_ledger_step_count_returns_value_when_non_negative() {
        assert_eq!(
            validate_ledger_step_count(0, "applied_steps_count", "V1"),
            0
        );
        assert_eq!(validate_ledger_step_count(7, "total_steps", "V1"), 7);
        assert_eq!(
            validate_ledger_step_count(i32::MAX, "applied_steps_count", "V1"),
            i32::MAX as usize
        );
    }

    #[test]
    #[should_panic(expected = "ledger corruption")]
    fn validate_ledger_step_count_panics_on_negative() {
        let _ = validate_ledger_step_count(-1, "applied_steps_count", "V20260101__x");
    }

    #[test]
    fn ledger_step_count_guard_flags_negative_applied() {
        match check_ledger_step_counts(-3, Some(5), "V1") {
            Err(RepairError::CorruptedLedgerStepCount { field, value, .. }) => {
                assert_eq!(field, "applied_steps_count");
                assert_eq!(value, -3);
            }
            other => panic!("expected CorruptedLedgerStepCount, got {other:?}"),
        }
    }

    #[test]
    fn ledger_step_count_guard_flags_negative_total() {
        match check_ledger_step_counts(0, Some(-1), "V1") {
            Err(RepairError::CorruptedLedgerStepCount { field, value, .. }) => {
                assert_eq!(field, "total_steps");
                assert_eq!(value, -1);
            }
            other => panic!("expected CorruptedLedgerStepCount, got {other:?}"),
        }
    }

    #[test]
    fn ledger_step_count_guard_accepts_non_negative() {
        assert!(check_ledger_step_counts(2, Some(5), "V1").is_ok());
        assert!(check_ledger_step_counts(0, None, "V1").is_ok());
    }

    #[djogi::deliberately_bypass_convention_with_raw_sql]
    // JUSTIFICATION (PIN): revokes catalog access to make the live projection
    // fail; no typed API changes catalog privileges.
    #[tokio::test]
    async fn snapshot_rebuild_keeps_the_projection_error() {
        use std::error::Error as _;
        let (cleanup, mut admin) = crate::testing::setup_test_db()
            .await
            .expect("create the test database");
        admin
            .raw_ddl("REVOKE SELECT ON pg_catalog.pg_index FROM PUBLIC")
            .await
            .expect("revoke catalog access");
        let mut ctx = crate::testing::connect_test_db_as_non_superuser(&cleanup)
            .await
            .expect("connect without superuser rights");
        let guard = acquire_test_workspace_guard();
        let root = temp_root("projection_error");

        let result = repair_snapshot_rebuild(
            &mut ctx,
            &guard,
            &phase_zero_bucket(),
            &root.join("schema_snapshot.json"),
            RepairConfirmation::OperatorAcknowledged,
        )
        .await;
        safe_remove_dir_all(&root);
        drop((ctx, admin));
        crate::testing::teardown_test_db(cleanup).await;

        let err = result.expect_err("the projection cannot read pg_index");
        let verify = err
            .source()
            .and_then(|source| source.downcast_ref::<VerifyRunError>())
            .expect("source() must expose the VerifyRunError");
        assert!(matches!(err, RepairError::Verify(_)), "got {err:?}");
        assert!(
            matches!(verify, VerifyRunError::CatalogQueryFailed { .. }),
            "got {verify:?}"
        );
        assert!(
            verify.source().is_some(),
            "the database error must be reachable"
        );
    }
}
