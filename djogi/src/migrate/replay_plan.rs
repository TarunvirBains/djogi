use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::common;
use super::diff::Classification;
use super::projection::BucketKey;
use super::segment::{MigrationPlan, Segment, SegmentKind};
use super::sql::OperationSql;
use super::target::bucket_dir;

pub(crate) const COMMITTED_REPLAY_PLAN_FORMAT_VERSION: &str = "1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayPlanLoadStatus {
    Missing,
    Loaded {
        plan: MigrationPlan,
        checksum_up: String,
        checksum_down: Option<String>,
    },
    Invalid(ReplayPlanInvalidReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayPlanInvalidReason {
    Io(String),
    Parse(String),
    FormatVersion { found: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredReplayPlan {
    format_version: String,
    checksum_up: String,
    checksum_down: Option<String>,
    classification: StoredClassification,
    segments: Vec<StoredReplaySegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StoredClassification {
    NoOp,
    Additive,
    Reversible,
    Destructive,
    Lossy,
    Unsupported {
        reason: String,
    },
    PkTypeFlip {
        co_destructive: bool,
        co_lossy: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredReplaySegment {
    kind: StoredSegmentKind,
    statements: Vec<StoredReplayStatement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredSegmentKind {
    Transactional,
    NonTransactional,
    MetadataOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredReplayStatement {
    label: String,
    up: String,
}

pub(crate) fn committed_replay_plan_path(
    workspace_root: &Path,
    bucket: &BucketKey,
    version: &str,
) -> PathBuf {
    bucket_dir(workspace_root, bucket).join(committed_replay_plan_filename(version))
}

pub(crate) fn committed_replay_plan_filename(version: &str) -> String {
    format!("{version}.plan.json")
}

pub(crate) fn serialize_committed_replay_plan(
    plan: &MigrationPlan,
    checksum_up: &str,
    checksum_down: Option<&str>,
) -> Result<Vec<u8>, serde_json::Error> {
    let stored = StoredReplayPlan {
        format_version: COMMITTED_REPLAY_PLAN_FORMAT_VERSION.to_string(),
        checksum_up: checksum_up.to_string(),
        checksum_down: checksum_down.map(str::to_string),
        classification: StoredClassification::from(&plan.classification),
        segments: plan
            .segments
            .iter()
            .map(StoredReplaySegment::from)
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&stored)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Decode a manifest. The caller must reconcile both claimed checksums and
/// the decoded operations with independently loaded migration artifacts.
pub(crate) fn read_committed_replay_plan(
    workspace_root: &Path,
    bucket: &BucketKey,
    version: &str,
) -> ReplayPlanLoadStatus {
    let workspace_root = match common::canonicalize_base(workspace_root) {
        Ok(p) => p,
        Err(e) => {
            return ReplayPlanLoadStatus::Invalid(ReplayPlanInvalidReason::Io(e.to_string()));
        }
    };
    let path = committed_replay_plan_path(&workspace_root, bucket, version);
    let path = match common::resolve_within_base(
        &workspace_root,
        &path,
        common::CandidateResolutionMode::Existing,
    ) {
        Ok(path) => path,
        Err(err) => {
            if err.kind() == io::ErrorKind::NotFound {
                return ReplayPlanLoadStatus::Missing;
            }
            return ReplayPlanLoadStatus::Invalid(ReplayPlanInvalidReason::Io(
                "resolved plan path resolves outside the workspace root directory".to_owned(),
            ));
        }
    };
    let bytes = match common::read_workspace_file(&workspace_root, &path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReplayPlanLoadStatus::Missing,
        Err(e) => {
            return ReplayPlanLoadStatus::Invalid(ReplayPlanInvalidReason::Io(e.to_string()));
        }
    };

    let stored: StoredReplayPlan = match serde_json::from_slice(&bytes) {
        Ok(stored) => stored,
        Err(e) => {
            return ReplayPlanLoadStatus::Invalid(ReplayPlanInvalidReason::Parse(e.to_string()));
        }
    };

    if stored.format_version != COMMITTED_REPLAY_PLAN_FORMAT_VERSION {
        return ReplayPlanLoadStatus::Invalid(ReplayPlanInvalidReason::FormatVersion {
            found: stored.format_version,
        });
    }
    let plan = MigrationPlan {
        bucket: bucket.clone(),
        classification: stored.classification.into(),
        segments: stored
            .segments
            .into_iter()
            .map(|segment| Segment {
                kind: segment.kind.into(),
                statements: segment
                    .statements
                    .into_iter()
                    .map(|stmt| OperationSql {
                        label: stmt.label,
                        up: stmt.up,
                        down: String::new(),
                        lossy: None,
                    })
                    .collect(),
            })
            .collect(),
    };
    ReplayPlanLoadStatus::Loaded {
        plan,
        checksum_up: stored.checksum_up,
        checksum_down: stored.checksum_down,
    }
}

/// A rollback placeholder has no SQL after any line comment. Respect
/// PostgreSQL line endings without normalizing the bytes used by the ledger.
pub(super) fn is_comment_only_sql(sql: &str) -> bool {
    sql.split(['\r', '\n'])
        .map(str::trim_start)
        .all(|line| line.is_empty() || line.starts_with("--"))
}

/// Return the first non-transactional statement shape found in a SQL stream.
///
/// This scans statement-by-statement, skipping SQL comments, quoted strings,
/// quoted identifiers, and dollar-quoted bodies, and returns the classified
/// shape label for the first statement that cannot safely run inside a single
/// transaction.
///
/// This is used by rollback/reset callers that reconstruct execution from
/// committed SQL files and must fail closed before opening a transaction when
/// they encounter shapes such as `CREATE INDEX CONCURRENTLY`.
///
/// Besides concurrent index builds and drops, the maintenance and
/// administrative statements PostgreSQL refuses inside a transaction block are
/// recognised: `VACUUM`, the `REPACK` and `CLUSTER` forms that need their own
/// transaction, `REINDEX` of a schema, database or system or with
/// `CONCURRENTLY`, `ALTER TABLE ... DETACH PARTITION ... CONCURRENTLY`,
/// creating or dropping a database or tablespace, `ALTER SYSTEM` and
/// `DISCARD ALL`. The scan reads statement text only, so it cannot tell that a
/// table or index named by `REPACK`, `CLUSTER` or `REINDEX` is partitioned,
/// which the server also refuses inside a transaction block.
pub fn find_non_transactional_statement_shape(sql: &str) -> Option<&'static str> {
    find_non_transactional_statement_shape_in_sql(sql)
        .or_else(|| find_non_transactional_placeholder_shape(sql))
}

fn find_non_transactional_statement_shape_in_sql(sql: &str) -> Option<&'static str> {
    let bytes = sql.as_bytes();
    let mut stmt_start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx].is_ascii_whitespace() {
            idx += 1;
            continue;
        }
        if bytes[idx] == b'-' && idx + 1 < bytes.len() && bytes[idx + 1] == b'-' {
            idx = skip_line_comment(bytes, idx + 2);
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
            idx = skip_block_comment(bytes, idx + 2);
            continue;
        }
        if bytes[idx] == b'\'' {
            idx = skip_single_quoted(bytes, idx + 1);
            continue;
        }
        if (bytes[idx] == b'E' || bytes[idx] == b'e')
            && idx + 1 < bytes.len()
            && bytes[idx + 1] == b'\''
        {
            idx = skip_e_string(bytes, idx + 2);
            continue;
        }
        if bytes[idx] == b'"' {
            idx = skip_double_quoted(bytes, idx + 1);
            continue;
        }
        if bytes[idx] == b'$'
            && let Some(end) = skip_dollar_quoted(bytes, idx)
        {
            idx = end;
            continue;
        }
        if bytes[idx] == b';' {
            if let Some(shape) = classify_non_transactional_statement_shape(&sql[stmt_start..idx]) {
                return Some(shape);
            }
            idx += 1;
            stmt_start = idx;
            continue;
        }
        idx += 1;
    }

    classify_non_transactional_statement_shape(&sql[stmt_start..])
}

fn classify_non_transactional_statement_shape(sql: &str) -> Option<&'static str> {
    let bytes = sql.as_bytes();
    let mut idx = 0usize;
    let first = next_leading_keyword(bytes, &mut idx)?;
    let second = next_leading_keyword(bytes, &mut idx);
    let third = next_leading_keyword(bytes, &mut idx);
    let fourth = next_leading_keyword(bytes, &mut idx);

    if token_eq(first, "CREATE")
        && second.is_some_and(|tok| token_eq(tok, "INDEX"))
        && third.is_some_and(|tok| token_eq(tok, "CONCURRENTLY"))
    {
        return Some("CREATE INDEX CONCURRENTLY");
    }
    if token_eq(first, "CREATE")
        && second.is_some_and(|tok| token_eq(tok, "UNIQUE"))
        && third.is_some_and(|tok| token_eq(tok, "INDEX"))
        && fourth.is_some_and(|tok| token_eq(tok, "CONCURRENTLY"))
    {
        return Some("CREATE UNIQUE INDEX CONCURRENTLY");
    }
    if token_eq(first, "DROP")
        && second.is_some_and(|tok| token_eq(tok, "INDEX"))
        && third.is_some_and(|tok| token_eq(tok, "CONCURRENTLY"))
    {
        return Some("DROP INDEX CONCURRENTLY");
    }
    if token_eq(first, "CALL") && second.is_some_and(|tok| token_eq(tok, "HEERANJID_BULK_BACKFILL"))
    {
        return Some("CALL heeranjid_bulk_backfill");
    }
    if token_eq(first, "DO") && contains_ascii_case_insensitive(sql, "COMMIT") {
        return Some("DO block with COMMIT");
    }
    if token_eq(first, "VACUUM") {
        return Some("VACUUM");
    }
    if token_eq(first, "REPACK") {
        return classify_repack(bytes);
    }
    if token_eq(first, "CLUSTER") {
        return classify_cluster(bytes);
    }
    if token_eq(first, "REINDEX") {
        return classify_reindex(bytes);
    }
    let second = second?;
    if token_eq(first, "ALTER") && token_eq(second, "TABLE") && detaches_concurrently(bytes) {
        return Some("ALTER TABLE DETACH PARTITION CONCURRENTLY");
    }
    [
        ("CREATE", "DATABASE", "CREATE DATABASE"),
        ("DROP", "DATABASE", "DROP DATABASE"),
        ("CREATE", "TABLESPACE", "CREATE TABLESPACE"),
        ("DROP", "TABLESPACE", "DROP TABLESPACE"),
        ("ALTER", "SYSTEM", "ALTER SYSTEM"),
        ("DISCARD", "ALL", "DISCARD ALL"),
    ]
    .into_iter()
    .find_map(|(verb, object, label)| {
        (token_eq(first, verb) && token_eq(second, object)).then_some(label)
    })
}

/// `REPACK` runs in a transaction block only when it names one table and asks
/// for neither `ANALYZE` nor `CONCURRENTLY`. A named partitioned table is also
/// refused by the server, but the statement text cannot show that a table is
/// partitioned.
fn classify_repack(bytes: &[u8]) -> Option<&'static str> {
    let mut idx = "REPACK".len() + leading_offset(bytes);
    let options = parse_option_list(bytes, &mut idx);
    if option_enabled(&options, "CONCURRENTLY") {
        return Some("REPACK (CONCURRENTLY)");
    }
    if option_enabled(&options, "ANALYZE") || option_enabled(&options, "ANALYSE") {
        return Some("REPACK (ANALYZE)");
    }
    skip_leading_ws_and_comments(bytes, &mut idx);
    let no_table = idx >= bytes.len()
        || next_leading_keyword(bytes, &mut idx).is_some_and(|tok| token_eq(tok, "USING"));
    no_table.then_some("REPACK of the whole database")
}

/// `CLUSTER` without a table name processes every table and needs to run on its
/// own.
fn classify_cluster(bytes: &[u8]) -> Option<&'static str> {
    let mut idx = "CLUSTER".len() + leading_offset(bytes);
    parse_option_list(bytes, &mut idx);
    let mut after_verbose = idx;
    if next_leading_keyword(bytes, &mut after_verbose).is_some_and(|tok| token_eq(tok, "VERBOSE")) {
        idx = after_verbose;
    }
    skip_leading_ws_and_comments(bytes, &mut idx);
    (idx >= bytes.len()).then_some("CLUSTER of the whole database")
}

fn classify_reindex(bytes: &[u8]) -> Option<&'static str> {
    let mut idx = "REINDEX".len() + leading_offset(bytes);
    let options = parse_option_list(bytes, &mut idx);
    let kind = next_leading_keyword(bytes, &mut idx)?;
    if option_enabled(&options, "CONCURRENTLY")
        || next_leading_keyword(bytes, &mut idx).is_some_and(|tok| token_eq(tok, "CONCURRENTLY"))
    {
        return Some("REINDEX CONCURRENTLY");
    }
    [
        ("SCHEMA", "REINDEX SCHEMA"),
        ("DATABASE", "REINDEX DATABASE"),
        ("SYSTEM", "REINDEX SYSTEM"),
    ]
    .into_iter()
    .find_map(|(object, label)| token_eq(kind, object).then_some(label))
}

/// Byte offset of the statement's first token.
fn leading_offset(bytes: &[u8]) -> usize {
    let mut idx = 0;
    skip_leading_ws_and_comments(bytes, &mut idx);
    idx
}

/// Read a parenthesised utility-statement option list at `idx`, if there is
/// one, leaving `idx` after it. Each entry is the option name and whether it is
/// switched on (`false`, `off` and `0` switch an option off).
fn parse_option_list<'a>(bytes: &'a [u8], idx: &mut usize) -> Vec<(&'a [u8], bool)> {
    let mut options = Vec::new();
    skip_leading_ws_and_comments(bytes, idx);
    if bytes.get(*idx) != Some(&b'(') {
        return options;
    }
    *idx += 1;
    while let Some(name) = next_leading_keyword(bytes, idx) {
        skip_leading_ws_and_comments(bytes, idx);
        let start = *idx;
        while *idx < bytes.len()
            && !bytes[*idx].is_ascii_whitespace()
            && !matches!(bytes[*idx], b',' | b')' | b'/' | b'-')
        {
            *idx += 1;
        }
        let value = &bytes[start..*idx];
        let value = value
            .strip_prefix(b"'")
            .and_then(|rest| rest.strip_suffix(b"'"))
            .unwrap_or(value);
        let off = token_eq(value, "false") || token_eq(value, "off") || value == b"0";
        options.push((name, !off));
        skip_leading_ws_and_comments(bytes, idx);
        match bytes.get(*idx) {
            Some(b',') => *idx += 1,
            Some(b')') => {
                *idx += 1;
                break;
            }
            _ => break,
        }
    }
    options
}

fn option_enabled(options: &[(&[u8], bool)], name: &str) -> bool {
    options
        .iter()
        .any(|&(option, enabled)| enabled && token_eq(option, name))
}

/// Whether an `ALTER TABLE` statement is `DETACH PARTITION ... CONCURRENTLY`.
/// Only words outside comments, strings and quoted identifiers count.
fn detaches_concurrently(bytes: &[u8]) -> bool {
    let mut idx = 0;
    let mut previous: &[u8] = b"";
    let mut last: &[u8] = b"";
    let mut detaches = false;
    while idx < bytes.len() {
        skip_leading_ws_and_comments(bytes, &mut idx);
        if let Some(word) = next_leading_keyword(bytes, &mut idx) {
            detaches |= token_eq(previous, "DETACH") && token_eq(word, "PARTITION");
            previous = word;
            last = word;
            continue;
        }
        match bytes.get(idx) {
            Some(b'\'') => idx = skip_single_quoted(bytes, idx + 1),
            Some(b'"') => idx = skip_double_quoted(bytes, idx + 1),
            Some(b'$') => idx = skip_dollar_quoted(bytes, idx).unwrap_or(idx + 1),
            _ => idx += 1,
        }
    }
    detaches && token_eq(last, "CONCURRENTLY")
}

fn find_non_transactional_placeholder_shape(sql: &str) -> Option<&'static str> {
    if contains_ascii_case_insensitive(sql, "PER LEAF: CREATE UNIQUE INDEX CONCURRENTLY")
        && contains_ascii_case_insensitive(sql, "ATTACH PARTITION")
    {
        return Some("PARTITIONED CONCURRENTLY placeholder");
    }
    if contains_ascii_case_insensitive(sql, "PER LEAF: CREATE INDEX CONCURRENTLY")
        && contains_ascii_case_insensitive(sql, "ATTACH PARTITION")
    {
        return Some("PARTITIONED CONCURRENTLY placeholder");
    }
    None
}

fn next_leading_keyword<'a>(bytes: &'a [u8], idx: &mut usize) -> Option<&'a [u8]> {
    skip_leading_ws_and_comments(bytes, idx);
    if *idx >= bytes.len() || !is_ident_start(bytes[*idx]) {
        return None;
    }
    let start = *idx;
    *idx += 1;
    while *idx < bytes.len() && is_ident_continue(bytes[*idx]) {
        *idx += 1;
    }
    Some(&bytes[start..*idx])
}

fn skip_leading_ws_and_comments(bytes: &[u8], idx: &mut usize) {
    loop {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
        if *idx + 1 < bytes.len() && bytes[*idx] == b'-' && bytes[*idx + 1] == b'-' {
            *idx = skip_line_comment(bytes, *idx + 2);
            continue;
        }
        if *idx + 1 < bytes.len() && bytes[*idx] == b'/' && bytes[*idx + 1] == b'*' {
            *idx = skip_block_comment(bytes, *idx + 2);
            continue;
        }
        return;
    }
}

pub(super) fn skip_line_comment(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && !matches!(bytes[idx], b'\n' | b'\r') {
        idx += 1;
    }
    idx
}

fn skip_block_comment(bytes: &[u8], mut idx: usize) -> usize {
    let mut depth = 1usize;
    while idx < bytes.len() && depth > 0 {
        if idx + 1 < bytes.len() && bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
            depth += 1;
            idx += 2;
            continue;
        }
        if idx + 1 < bytes.len() && bytes[idx] == b'*' && bytes[idx + 1] == b'/' {
            depth -= 1;
            idx += 2;
            continue;
        }
        idx += 1;
    }
    idx
}

fn skip_single_quoted(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() {
        if bytes[idx] == b'\'' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                idx += 2;
                continue;
            }
            return idx + 1;
        }
        idx += 1;
    }
    idx
}

fn skip_e_string(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() {
        if bytes[idx] == b'\\' {
            idx = idx.saturating_add(2);
            continue;
        }
        if bytes[idx] == b'\'' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'\'' {
                idx += 2;
                continue;
            }
            return idx + 1;
        }
        idx += 1;
    }
    idx
}

fn skip_double_quoted(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() {
        if bytes[idx] == b'"' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'"' {
                idx += 2;
                continue;
            }
            return idx + 1;
        }
        idx += 1;
    }
    idx
}

fn skip_dollar_quoted(bytes: &[u8], idx: usize) -> Option<usize> {
    let mut tag_end = idx + 1;
    while tag_end < bytes.len() {
        let byte = bytes[tag_end];
        if byte == b'$' {
            break;
        }
        if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            return None;
        }
        tag_end += 1;
    }
    if tag_end >= bytes.len() || bytes[tag_end] != b'$' {
        return None;
    }
    let tag = &bytes[idx..=tag_end];
    let mut search = tag_end + 1;
    while search + tag.len() <= bytes.len() {
        if &bytes[search..search + tag.len()] == tag {
            return Some(search + tag.len());
        }
        search += 1;
    }
    Some(bytes.len())
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn token_eq(token: &[u8], expected: &str) -> bool {
    token.eq_ignore_ascii_case(expected.as_bytes())
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_uppercase()
        .contains(&needle.to_ascii_uppercase())
}

impl From<&Classification> for StoredClassification {
    fn from(value: &Classification) -> Self {
        match value {
            Classification::NoOp => StoredClassification::NoOp,
            Classification::Additive => StoredClassification::Additive,
            Classification::Reversible => StoredClassification::Reversible,
            Classification::Destructive => StoredClassification::Destructive,
            Classification::Lossy => StoredClassification::Lossy,
            Classification::Unsupported { reason } => StoredClassification::Unsupported {
                reason: reason.clone(),
            },
            Classification::PkTypeFlip {
                co_destructive,
                co_lossy,
            } => StoredClassification::PkTypeFlip {
                co_destructive: *co_destructive,
                co_lossy: *co_lossy,
            },
        }
    }
}

impl From<StoredClassification> for Classification {
    fn from(value: StoredClassification) -> Self {
        match value {
            StoredClassification::NoOp => Classification::NoOp,
            StoredClassification::Additive => Classification::Additive,
            StoredClassification::Reversible => Classification::Reversible,
            StoredClassification::Destructive => Classification::Destructive,
            StoredClassification::Lossy => Classification::Lossy,
            StoredClassification::Unsupported { reason } => Classification::Unsupported { reason },
            StoredClassification::PkTypeFlip {
                co_destructive,
                co_lossy,
            } => Classification::PkTypeFlip {
                co_destructive,
                co_lossy,
            },
        }
    }
}

impl From<&Segment> for StoredReplaySegment {
    fn from(value: &Segment) -> Self {
        Self {
            kind: value.kind.into(),
            statements: value
                .statements
                .iter()
                .map(|stmt| StoredReplayStatement {
                    label: stmt.label.clone(),
                    up: stmt.up.clone(),
                })
                .collect(),
        }
    }
}

impl From<SegmentKind> for StoredSegmentKind {
    fn from(value: SegmentKind) -> Self {
        match value {
            SegmentKind::Transactional => StoredSegmentKind::Transactional,
            SegmentKind::NonTransactional => StoredSegmentKind::NonTransactional,
            SegmentKind::MetadataOnly => StoredSegmentKind::MetadataOnly,
        }
    }
}

impl From<StoredSegmentKind> for SegmentKind {
    fn from(value: StoredSegmentKind) -> Self {
        match value {
            StoredSegmentKind::Transactional => SegmentKind::Transactional,
            StoredSegmentKind::NonTransactional => SegmentKind::NonTransactional,
            StoredSegmentKind::MetadataOnly => SegmentKind::MetadataOnly,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::find_non_transactional_statement_shape as shape;

    #[test]
    fn statements_postgres_refuses_in_a_transaction_block_are_named() {
        let cases = [
            ("VACUUM", "VACUUM"),
            ("vacuum widgets", "VACUUM"),
            ("VACUUM(FULL) widgets", "VACUUM"),
            ("VACUUM ANALYZE widgets", "VACUUM"),
            ("REPACK", "REPACK of the whole database"),
            ("repack (verbose)", "REPACK of the whole database"),
            ("REPACK USING INDEX", "REPACK of the whole database"),
            (
                "REPACK (VERBOSE) USING INDEX",
                "REPACK of the whole database",
            ),
            ("REPACK (ANALYZE) widgets", "REPACK (ANALYZE)"),
            ("REPACK (ANALYSE true) widgets", "REPACK (ANALYZE)"),
            (
                "REPACK (VERBOSE, ANALYZE on) widgets (id)",
                "REPACK (ANALYZE)",
            ),
            ("REPACK (CONCURRENTLY) widgets", "REPACK (CONCURRENTLY)"),
            (
                "REPACK (/* note */ concurrently 1) widgets",
                "REPACK (CONCURRENTLY)",
            ),
            ("CLUSTER", "CLUSTER of the whole database"),
            ("CLUSTER VERBOSE", "CLUSTER of the whole database"),
            ("CLUSTER (VERBOSE)", "CLUSTER of the whole database"),
            ("REINDEX TABLE CONCURRENTLY widgets", "REINDEX CONCURRENTLY"),
            (
                "REINDEX (VERBOSE) INDEX CONCURRENTLY idx",
                "REINDEX CONCURRENTLY",
            ),
            (
                "REINDEX (CONCURRENTLY) TABLE widgets",
                "REINDEX CONCURRENTLY",
            ),
            ("REINDEX SCHEMA public", "REINDEX SCHEMA"),
            ("REINDEX DATABASE", "REINDEX DATABASE"),
            ("REINDEX (VERBOSE) SYSTEM", "REINDEX SYSTEM"),
            (
                "ALTER TABLE \"p\" DETACH PARTITION p1 CONCURRENTLY",
                "ALTER TABLE DETACH PARTITION CONCURRENTLY",
            ),
            (
                "ALTER TABLE IF EXISTS ONLY public.p DETACH PARTITION public.p1 /* x */ CONCURRENTLY",
                "ALTER TABLE DETACH PARTITION CONCURRENTLY",
            ),
            ("CREATE DATABASE other", "CREATE DATABASE"),
            ("DROP DATABASE IF EXISTS other", "DROP DATABASE"),
            ("CREATE TABLESPACE s LOCATION '/x'", "CREATE TABLESPACE"),
            ("DROP TABLESPACE s", "DROP TABLESPACE"),
            ("ALTER SYSTEM SET work_mem = '8MB'", "ALTER SYSTEM"),
            ("DISCARD ALL", "DISCARD ALL"),
        ];
        for (statement, expected) in cases {
            assert_eq!(shape(statement), Some(expected), "{statement}");
            let later = format!("SELECT 1;\n-- note\n{statement};\nSELECT 2;");
            assert_eq!(shape(&later), Some(expected), "{later}");
        }
    }

    #[test]
    fn statements_postgres_accepts_in_a_transaction_block_pass() {
        let cases = [
            "ANALYZE widgets",
            "REPACK widgets",
            "REPACK public.widgets USING INDEX idx",
            "REPACK \"widgets\"",
            "REPACK (VERBOSE) widgets",
            "REPACK (ANALYZE false) widgets",
            "REPACK (ANALYZE off) widgets",
            "REPACK (ANALYZE 0) widgets",
            "REPACK (CONCURRENTLY 'off') widgets",
            "CLUSTER widgets USING idx",
            "CLUSTER VERBOSE widgets",
            "CLUSTER (VERBOSE) \"widgets\"",
            "REINDEX TABLE widgets",
            "REINDEX (CONCURRENTLY false) TABLE widgets",
            "REINDEX (VERBOSE) INDEX idx",
            "ALTER TABLE p DETACH PARTITION p1",
            "ALTER TABLE p DETACH PARTITION p1 FINALIZE",
            "ALTER TABLE widgets SET TABLESPACE fast",
            "ALTER TABLE widgets ADD COLUMN note text DEFAULT 'DETACH PARTITION x CONCURRENTLY'",
            "DISCARD PLANS",
            "CREATE TABLE vacuum_log (id int)",
            "SELECT 'VACUUM; REPACK'",
        ];
        for statement in cases {
            assert_eq!(shape(statement), None, "{statement}");
        }
    }
}
