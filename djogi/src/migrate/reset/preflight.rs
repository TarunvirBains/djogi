//! Resolve every replay input while the original database still exists.
//! The only inputs to the post-drop runner are the validated, owned plans.
use super::*;
use crate::migrate::bootstrap::PHASE_ZERO_VERSION;

#[derive(Debug)]
pub(super) struct PreparedMigration {
    pub(super) version: String,
    pub(super) plan: MigrationPlan,
    pub(super) checksum_up: String,
    pub(super) checksum_down: Option<String>,
}

fn refuse(reason: impl Into<String>) -> ResetError {
    ResetError::Refused(ResetRefusal::UnreplayableHistory {
        reason: reason.into(),
    })
}

pub(super) fn prepare_replay(
    workspace: &Path,
    database: &str,
    history: &[HistoricalReplayEntry],
    allow_drift: bool,
) -> Result<Vec<PreparedMigration>, ResetError> {
    let buckets = scan_committed_migrations(workspace, database)?;
    let order = build_historical_order(history);
    if history.len() != order.len() {
        return Err(refuse("duplicate migration in live history"));
    }
    let mut prepared = Vec::new();
    let mut issues = Vec::new();

    for entry in history {
        let missing = !buckets
            .get(&entry.bucket)
            .is_some_and(|versions| versions.contains(&entry.version));
        let problem = match entry.status.as_str() {
            "baseline" => Some(ResetChecksumParityProblem::UnsupportedBaseline),
            "applied" | "faked" if missing => Some(ResetChecksumParityProblem::MissingFile),
            "applied" | "faked" => None,
            _ => {
                return Err(refuse(format!(
                    "{} has incomplete ledger status {}",
                    entry.version, entry.status
                )));
            }
        };
        if let Some(problem) = problem {
            issues.push(ResetChecksumParityIssue {
                bucket: entry.bucket.clone(),
                version: entry.version.clone(),
                sql_side: ResetSqlSide::Up,
                ledger_checksum: entry.checksum_up.clone(),
                on_disk_checksum: None,
                problem,
            });
        }
    }
    for (bucket, version) in build_replay_plan(&buckets, &order) {
        let sql = read_replay_sql_files(workspace, &bucket, &version)?;
        let migration = resolve_replay(workspace, &bucket, &version, &sql)?;
        if let Some(rank) = order.get(&(bucket, version)) {
            let entry = &history[*rank];
            if entry.status != "baseline" {
                compare_ledger(entry, &migration, &mut issues);
            }
        }
        prepared.push(migration);
    }

    if !issues.is_empty() && !allow_drift {
        return Err(ResetError::Refused(ResetRefusal::ChecksumParity { issues }));
    }
    Ok(prepared)
}

fn compare_ledger(
    entry: &HistoricalReplayEntry,
    migration: &PreparedMigration,
    issues: &mut Vec<ResetChecksumParityIssue>,
) {
    for (side, expected, actual) in [
        (
            ResetSqlSide::Up,
            Some(&entry.checksum_up),
            Some(&migration.checksum_up),
        ),
        (
            ResetSqlSide::Down,
            entry.checksum_down.as_ref(),
            migration.checksum_down.as_ref(),
        ),
    ] {
        if expected != actual {
            issues.push(ResetChecksumParityIssue {
                bucket: entry.bucket.clone(),
                version: entry.version.clone(),
                sql_side: side,
                ledger_checksum: expected.cloned().unwrap_or_else(|| "NULL".to_owned()),
                on_disk_checksum: actual.cloned(),
                problem: if actual.is_none() {
                    ResetChecksumParityProblem::MissingFile
                } else {
                    ResetChecksumParityProblem::Drift
                },
            });
        }
    }
}

pub(super) fn validate_replay_sequence(
    prepared: &[PreparedMigration],
    history: &[HistoricalReplayEntry],
) -> Result<(), ResetError> {
    let Some((first, rest)) = prepared.split_first() else {
        return Err(refuse("no committed migrations for this database"));
    };
    if first.version != PHASE_ZERO_VERSION
        || !first.plan.bucket.app.is_empty()
        || rest.iter().any(|m| m.version == PHASE_ZERO_VERSION)
    {
        return Err(refuse(
            "expected exactly one global phase-zero migration first",
        ));
    }
    let sql = first
        .plan
        .segments
        .iter()
        .flat_map(|s| &s.statements)
        .map(|statement| statement.up.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    crate::migrate::phase_zero::require_identity_free_phase_zero_migration_artifact(sql.as_bytes())
        .map_err(refuse)?;

    // The v1 manifest does not include pending-plan depends_on information.
    // Never guess the order of two new buckets in one release.
    let order = build_historical_order(history);
    let mut pending_version = None;
    for migration in prepared {
        if order.contains_key(&(migration.plan.bucket.clone(), migration.version.clone())) {
            continue;
        }
        if pending_version == Some(&migration.version) {
            return Err(refuse(format!(
                "apply {} with its pending dependency plan before resetting",
                migration.version
            )));
        }
        pending_version = Some(&migration.version);
    }
    Ok(())
}

pub(super) fn resolve_replay(
    workspace: &Path,
    bucket: &BucketKey,
    version: &str,
    sql: &ReplaySqlFiles,
) -> Result<PreparedMigration, ResetError> {
    let invalid = |problem| {
        ResetError::Refused(ResetRefusal::ReplaySemantics {
            issues: vec![ResetReplaySemanticsIssue {
                bucket: bucket.clone(),
                version: version.to_owned(),
                statement_shape: replay_find_non_transactional_statement_shape(&sql.up_sql)
                    .unwrap_or("inconsistent migration artifacts")
                    .to_owned(),
                problem,
            }],
        })
    };
    for (text, side) in [
        (&sql.up_sql, ResetSqlSide::Up),
        (&sql.down_sql, ResetSqlSide::Down),
    ] {
        if text.starts_with("-- Djogi composed migration")
            && canonical_composed_labeled_fragments(text, side).is_none()
        {
            return Err(refuse(format!(
                "{version} has malformed composed SQL framing"
            )));
        }
    }
    let (plan, checksum_up, checksum_down) =
        match read_committed_replay_plan(workspace, bucket, version) {
            ReplayPlanLoadStatus::Loaded {
                plan,
                checksum_up,
                checksum_down,
            } => {
                if !matches_files(&plan, sql, &checksum_up, checksum_down.as_deref()) {
                    return Err(invalid(ResetReplaySemanticsProblem::InvalidReplayPlan));
                }
                (plan, checksum_up, checksum_down)
            }
            ReplayPlanLoadStatus::Invalid(_) => {
                return Err(invalid(ResetReplaySemanticsProblem::InvalidReplayPlan));
            }
            ReplayPlanLoadStatus::Missing => {
                let fallback =
                    canonical_fallback_replay_plan(bucket, version, &sql.up_sql, &sql.down_sql)
                        .map_err(|_| invalid(ResetReplaySemanticsProblem::MissingReplayPlan))?;
                (fallback.plan, fallback.checksum_up, fallback.checksum_down)
            }
        };
    if !valid_segments(&plan) {
        return Err(invalid(ResetReplaySemanticsProblem::InvalidReplayPlan));
    }
    crate::migrate::runner::preflight_segment_sql_execution_compatibility(&plan).map_err(
        |source| {
            refuse(format!(
                "{version} cannot be executed by the migration runner ({source})"
            ))
        },
    )?;
    Ok(PreparedMigration {
        version: version.to_owned(),
        plan,
        checksum_up,
        checksum_down,
    })
}

/// Keep the planner's segments. SQL shape only provides a safety check for
/// impossible tags, never an instruction to change transaction boundaries.
fn valid_segments(plan: &MigrationPlan) -> bool {
    if plan.segments.is_empty()
        || matches!(
            plan.classification,
            crate::migrate::Classification::PkTypeFlip { .. }
                | crate::migrate::Classification::Unsupported { .. }
                | crate::migrate::Classification::NoOp
        )
    {
        return false;
    }
    for segment in &plan.segments {
        if segment.statements.is_empty() {
            return false;
        }
        for op in &segment.statements {
            let metadata =
                op.label.starts_with("RenameApp ") || op.label.starts_with("MoveModelBetweenApps ");
            if op.up.trim().is_empty()
                || op.label.trim().is_empty()
                || metadata != (segment.kind == SegmentKind::MetadataOnly)
                || (metadata
                    && (!op.up.starts_with("-- METADATA-ONLY:") || !is_comment_only_sql(&op.up)))
                || op.label.starts_with("PkFlip")
                || (segment.kind != SegmentKind::NonTransactional
                    && replay_find_non_transactional_statement_shape(&op.up).is_some())
            {
                return false;
            }
        }
    }
    true
}

/// Compose renders the original diff for review and computes both digests
/// from the execution plan. Match each operation once, carrying its own
/// down fragment along when applying the dependency permutation.
fn matches_files(
    plan: &MigrationPlan,
    sql: &ReplaySqlFiles,
    checksum_up: &str,
    checksum_down: Option<&str>,
) -> bool {
    let ops = plan
        .segments
        .iter()
        .flat_map(|s| &s.statements)
        .collect::<Vec<_>>();
    if compute_checksum(ops.iter().map(|op| op.up.as_str())) != checksum_up {
        return false;
    }
    let Some(up) = canonical_composed_labeled_fragments(&sql.up_sql, ResetSqlSide::Up) else {
        // A legacy whole-file digest can only be replayed as that exact file.
        return ops.len() == 1
            && ops[0].up == sql.up_sql
            && sql.checksum_up == checksum_up
            && sql.checksum_down.as_deref() == checksum_down;
    };
    if ops.len() != up.len() || up.is_empty() {
        return false;
    }
    let down = canonical_composed_labeled_fragments(&sql.down_sql, ResetSqlSide::Down);
    let mut slots = BTreeMap::new();
    for (index, fragment) in up.iter().enumerate() {
        if slots
            .insert((&fragment.label, &fragment.sql), index)
            .is_some()
        {
            return false;
        }
    }
    let mut positions = Vec::with_capacity(ops.len());
    for op in ops {
        let Some(index) = slots.remove(&(&op.label, &op.up)) else {
            return false;
        };
        positions.push(index);
    }
    let Some(down) = down else {
        return sql.down_sql.is_empty() && checksum_down.is_none();
    };
    if up.len() != down.len() || up.iter().zip(&down).any(|(a, b)| a.label != b.label) {
        return false;
    }
    let real = down
        .iter()
        .any(|fragment| !is_comment_only_sql(&fragment.sql));
    let computed = real.then(|| compute_checksum(positions.iter().map(|&i| down[i].sql.as_str())));
    computed.as_deref() == checksum_down
}
