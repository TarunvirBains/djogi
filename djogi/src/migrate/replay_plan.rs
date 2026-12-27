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

impl std::fmt::Display for ReplayPlanInvalidReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "it cannot be read: {error}"),
            Self::Parse(error) => write!(f, "it does not parse: {error}"),
            Self::FormatVersion { found } => {
                write!(f, "format_version `{found}` is not supported")
            }
        }
    }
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
/// creating or dropping a database or tablespace,
/// `ALTER DATABASE ... SET TABLESPACE`, `CREATE SUBSCRIPTION` unless its
/// options switch off `connect` or `create_slot`, `COMMIT PREPARED`,
/// `ROLLBACK PREPARED`, `ALTER SYSTEM` and `DISCARD ALL`.
///
/// The scan reads statement text only, so two groups that the server also
/// refuses are not recognised, because the refusal depends on the state of the
/// database: a partitioned table or index named by `REPACK`, `CLUSTER` or
/// `REINDEX`, and `DROP SUBSCRIPTION` or `ALTER SUBSCRIPTION` of a subscription
/// that has a replication slot or whose change refreshes its publications.
pub fn find_non_transactional_statement_shape(sql: &str) -> Option<&'static str> {
    first_statement_shape(sql, |statement| {
        server_refused_shape(statement).or_else(|| do_block_with_commit(statement))
    })
    .or_else(|| find_non_transactional_placeholder_shape(sql))
}

/// Name the first statement in `sql` that the server is certain to refuse
/// inside a transaction block.
///
/// Unlike [`find_non_transactional_statement_shape`] it does not guess from the
/// text of a `DO` block or from a placeholder comment, so apply can refuse a
/// transactional segment with it and still run every `DO` block that works.
pub(super) fn find_server_refused_shape(sql: &str) -> Option<&'static str> {
    first_statement_shape(sql, server_refused_shape)
}

/// Name the first statement in `sql` that begins, ends or prepares a
/// transaction, or that sets, releases or returns to a savepoint.
pub(super) fn find_transaction_control(sql: &str) -> Option<&'static str> {
    first_statement_shape(sql, |statement| {
        leading_shape(statement, TRANSACTION_CONTROL).or_else(|| prepare_transaction(statement))
    })
}

/// Apply `classify` to each statement of `sql` and return the first shape.
///
/// The `BEGIN ATOMIC ... END` body of a created routine belongs to the statement
/// that creates it. Every statement in the body ends with a semicolon, so the
/// `END` that closes it is the one at the start of a statement; the `END` of a
/// `CASE` never is.
fn first_statement_shape(
    sql: &str,
    classify: impl Fn(&str) -> Option<&'static str>,
) -> Option<&'static str> {
    const SEMICOLON: SqlToken<'_> = SqlToken::Symbol(b';');
    let mut start = 0usize;
    let mut in_body = false;
    let mut previous = SEMICOLON;
    let mut tokens = SqlTokens::new(sql);
    while let Some(token) = tokens.next() {
        if in_body {
            in_body = previous != SEMICOLON || !token.is_word("END");
        } else if token == SEMICOLON {
            if let Some(shape) = classify(&sql[start..tokens.idx - 1]) {
                return Some(shape);
            }
            start = tokens.idx;
        } else if previous.is_word("BEGIN")
            && token.is_word("ATOMIC")
            && leading_shape(&sql[start..], &[(&["CREATE"], "CREATE")]).is_some()
        {
            in_body = true;
            // The next token starts the first statement of the body.
            previous = SEMICOLON;
            continue;
        }
        previous = token;
    }
    classify(&sql[start..])
}

/// Leading key words of a statement and the shape they identify.
type LeadingShape = (&'static [&'static str], &'static str);

/// Statements whose leading key words alone show that the server refuses them
/// in a transaction block. The backfill procedure commits after every batch.
const REFUSED_BY_LEADING_WORDS: &[LeadingShape] = &[
    (
        &["CREATE", "INDEX", "CONCURRENTLY"],
        "CREATE INDEX CONCURRENTLY",
    ),
    (
        &["CREATE", "UNIQUE", "INDEX", "CONCURRENTLY"],
        "CREATE UNIQUE INDEX CONCURRENTLY",
    ),
    (
        &["DROP", "INDEX", "CONCURRENTLY"],
        "DROP INDEX CONCURRENTLY",
    ),
    (
        &["CALL", "HEERANJID_BULK_BACKFILL"],
        "CALL heeranjid_bulk_backfill",
    ),
    (&["VACUUM"], "VACUUM"),
    (&["CREATE", "DATABASE"], "CREATE DATABASE"),
    (&["DROP", "DATABASE"], "DROP DATABASE"),
    (&["CREATE", "TABLESPACE"], "CREATE TABLESPACE"),
    (&["DROP", "TABLESPACE"], "DROP TABLESPACE"),
    (&["COMMIT", "PREPARED"], "COMMIT PREPARED"),
    (&["ROLLBACK", "PREPARED"], "ROLLBACK PREPARED"),
    (&["ALTER", "SYSTEM"], "ALTER SYSTEM"),
    (&["DISCARD", "ALL"], "DISCARD ALL"),
];

/// Statements whose leading key words alone show that they control a
/// transaction. `COMMIT`, `END`, `ROLLBACK` and `ABORT` may be followed by
/// `WORK`, `TRANSACTION`, `AND CHAIN` or, for `ROLLBACK`, `TO` a savepoint.
/// `PREPARE TRANSACTION` needs [`prepare_transaction`].
const TRANSACTION_CONTROL: &[LeadingShape] = &[
    (&["BEGIN"], "BEGIN"),
    (&["START", "TRANSACTION"], "START TRANSACTION"),
    (&["COMMIT", "PREPARED"], "COMMIT PREPARED"),
    (&["COMMIT"], "COMMIT"),
    (&["END"], "END"),
    (&["ROLLBACK", "PREPARED"], "ROLLBACK PREPARED"),
    (&["ROLLBACK"], "ROLLBACK"),
    (&["ABORT"], "ABORT"),
    (&["SAVEPOINT"], "SAVEPOINT"),
    (&["RELEASE"], "RELEASE SAVEPOINT"),
];

/// Return the shape of the first entry whose key words start the statement.
/// Comments between the words are ignored.
fn leading_shape(statement: &str, shapes: &[LeadingShape]) -> Option<&'static str> {
    shapes.iter().find_map(|&(words, shape)| {
        let mut tokens = SqlTokens::new(statement);
        words
            .iter()
            .all(|word| tokens.next().is_some_and(|token| token.is_word(word)))
            .then_some(shape)
    })
}

/// `PREPARE TRANSACTION 'id'` ends the transaction. A prepared statement may
/// also be named `transaction`: `AS` or a parameter list follows its name.
fn prepare_transaction(statement: &str) -> Option<&'static str> {
    let mut tokens = SqlTokens::new(statement);
    (tokens.next()?.is_word("PREPARE")
        && tokens.next()?.is_word("TRANSACTION")
        && !tokens
            .next()
            .is_some_and(|token| token.is_word("AS") || token == SqlToken::Symbol(b'(')))
    .then_some("PREPARE TRANSACTION")
}

fn server_refused_shape(statement: &str) -> Option<&'static str> {
    if let Some(shape) = leading_shape(statement, REFUSED_BY_LEADING_WORDS) {
        return Some(shape);
    }
    let mut tokens = SqlTokens::new(statement);
    let verb = tokens.next()?;
    if verb.is_word("REPACK") {
        return classify_repack(tokens);
    }
    if verb.is_word("CLUSTER") {
        return classify_cluster(tokens);
    }
    if verb.is_word("REINDEX") {
        return classify_reindex(tokens);
    }
    let object = tokens.next()?;
    if verb.is_word("ALTER") && object.is_word("TABLE") {
        return (has_adjacent_words(tokens.clone(), "DETACH", "PARTITION")
            && tokens
                .last()
                .is_some_and(|token| token.is_word("CONCURRENTLY")))
        .then_some("ALTER TABLE DETACH PARTITION CONCURRENTLY");
    }
    if verb.is_word("ALTER") && object.is_word("DATABASE") {
        return has_adjacent_words(tokens, "SET", "TABLESPACE")
            .then_some("ALTER DATABASE SET TABLESPACE");
    }
    if verb.is_word("CREATE") && object.is_word("SUBSCRIPTION") {
        return classify_create_subscription(tokens);
    }
    None
}

/// A `DO` block may commit, which the server refuses inside a transaction
/// block. The text cannot show whether the `COMMIT` is reached, so only callers
/// that must fail closed use this rule.
fn do_block_with_commit(statement: &str) -> Option<&'static str> {
    (SqlTokens::new(statement).next()?.is_word("DO")
        && contains_ascii_case_insensitive(statement, "COMMIT"))
    .then_some("DO block with COMMIT")
}

/// `REPACK` runs in a transaction block only when it names one table and asks
/// for neither `ANALYZE` nor `CONCURRENTLY`. A named partitioned table is also
/// refused by the server, but the statement text cannot show that a table is
/// partitioned.
fn classify_repack(mut tokens: SqlTokens<'_>) -> Option<&'static str> {
    let options = read_option_list(&mut tokens);
    if option_setting(&options, &["concurrently"]) == Some(true) {
        return Some("REPACK (CONCURRENTLY)");
    }
    if option_setting(&options, &["analyze", "analyse"]) == Some(true) {
        return Some("REPACK (ANALYZE)");
    }
    tokens
        .next()
        .is_none_or(|token| token.is_word("USING"))
        .then_some("REPACK of the whole database")
}

/// `CLUSTER` without a table name processes every table and needs to run on its
/// own.
fn classify_cluster(mut tokens: SqlTokens<'_>) -> Option<&'static str> {
    read_option_list(&mut tokens);
    let mut target = tokens.next();
    if target.is_some_and(|token| token.is_word("VERBOSE")) {
        target = tokens.next();
    }
    target.is_none().then_some("CLUSTER of the whole database")
}

fn classify_reindex(mut tokens: SqlTokens<'_>) -> Option<&'static str> {
    let options = read_option_list(&mut tokens);
    let kind = tokens.next()?;
    if option_setting(&options, &["concurrently"]) == Some(true)
        || tokens
            .next()
            .is_some_and(|token| token.is_word("CONCURRENTLY"))
    {
        return Some("REINDEX CONCURRENTLY");
    }
    [
        ("SCHEMA", "REINDEX SCHEMA"),
        ("DATABASE", "REINDEX DATABASE"),
        ("SYSTEM", "REINDEX SYSTEM"),
    ]
    .into_iter()
    .find_map(|(object, label)| kind.is_word(object).then_some(label))
}

/// `CREATE SUBSCRIPTION` creates a replication slot on the publisher unless
/// told not to, and the server refuses that inside a transaction block.
/// `connect = false` also switches the slot off.
fn classify_create_subscription(mut tokens: SqlTokens<'_>) -> Option<&'static str> {
    let options = if tokens.any(|token| token.is_word("WITH")) {
        read_option_list(&mut tokens)
    } else {
        Vec::new()
    };
    let switched_off = |name| option_setting(&options, &[name]) == Some(false);
    (!switched_off("connect") && !switched_off("create_slot"))
        .then_some("CREATE SUBSCRIPTION with a replication slot")
}

/// Whether `first` is directly followed by `second` somewhere in the statement.
fn has_adjacent_words(tokens: SqlTokens<'_>, first: &str, second: &str) -> bool {
    let mut after_first = false;
    for token in tokens {
        if after_first && token.is_word(second) {
            return true;
        }
        after_first = token.is_word(first);
    }
    false
}

/// Read the parenthesised option list at the reader's position, if there is
/// one, leaving the reader after it. Each entry is the option name and whether
/// it is switched on. Both `name value` and `name = value` are read; `false`,
/// `off` and zero switch an option off, as they do on the server.
fn read_option_list<'a>(tokens: &mut SqlTokens<'a>) -> Vec<(SqlToken<'a>, bool)> {
    let mut options = Vec::new();
    let mut ahead = tokens.clone();
    if ahead.next() != Some(SqlToken::Symbol(b'(')) {
        return options;
    }
    *tokens = ahead;
    let mut name = None;
    let mut value = Vec::new();
    for token in tokens.by_ref() {
        match token {
            SqlToken::Symbol(b',' | b')') => {
                if let Some(name) = name.take() {
                    options.push((name, !is_off(&value)));
                }
                value.clear();
                if token == SqlToken::Symbol(b')') {
                    break;
                }
            }
            _ if name.is_none() => name = Some(token),
            SqlToken::Symbol(b'=' | b'+' | b'-') => {}
            _ => value.push(token),
        }
    }
    options
}

/// Whether an option value means "off".
fn is_off(value: &[SqlToken<'_>]) -> bool {
    match value {
        [SqlToken::Word(text) | SqlToken::QuotedName(text) | SqlToken::Text(text)] => {
            text.eq_ignore_ascii_case(b"false") || text.eq_ignore_ascii_case(b"off")
        }
        [] => false,
        digits => digits.iter().all(|token| *token == SqlToken::Symbol(b'0')),
    }
}

/// The setting of the option called by one of `names`, which are lower case.
/// When a list repeats an option, the server uses the last entry.
fn option_setting(options: &[(SqlToken<'_>, bool)], names: &[&str]) -> Option<bool> {
    options
        .iter()
        .rev()
        .find(|(option, _)| {
            names.iter().any(|name| match option {
                SqlToken::Word(text) => text.eq_ignore_ascii_case(name.as_bytes()),
                SqlToken::QuotedName(text) => *text == name.as_bytes(),
                SqlToken::Text(_) | SqlToken::Symbol(_) => false,
            })
        })
        .map(|&(_, on)| on)
}

/// One lexical unit of a SQL statement, as far as the statement scan needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlToken<'a> {
    /// A key word or an unquoted identifier.
    Word(&'a [u8]),
    /// The text between the double quotes of a quoted identifier.
    QuotedName(&'a [u8]),
    /// The content of a string: plain, escape or dollar-quoted.
    Text(&'a [u8]),
    /// Any other byte, such as a parenthesis, a semicolon or a digit.
    Symbol(u8),
}

impl SqlToken<'_> {
    /// Whether this is the unquoted word `expected`, in any letter case.
    fn is_word(&self, expected: &str) -> bool {
        matches!(self, SqlToken::Word(word) if word.eq_ignore_ascii_case(expected.as_bytes()))
    }
}

/// Reads SQL text token by token, skipping white space and comments.
#[derive(Clone)]
struct SqlTokens<'a> {
    bytes: &'a [u8],
    idx: usize,
}

impl<'a> SqlTokens<'a> {
    fn new(sql: &'a str) -> Self {
        Self {
            bytes: sql.as_bytes(),
            idx: 0,
        }
    }

    /// Take the quoted text that starts at `start` and ends, closing delimiter
    /// included, at `end`. Text without a closing delimiter runs to the end.
    fn take_quoted(&mut self, start: usize, end: usize, delimiter: &[u8]) -> &'a [u8] {
        let end = end.min(self.bytes.len());
        self.idx = end;
        let text = &self.bytes[start.min(end)..end];
        text.strip_suffix(delimiter).unwrap_or(text)
    }
}

impl<'a> Iterator for SqlTokens<'a> {
    type Item = SqlToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.bytes;
        skip_leading_ws_and_comments(bytes, &mut self.idx);
        let start = self.idx;
        let token = match *bytes.get(start)? {
            b'\'' => {
                let end = skip_single_quoted(bytes, start + 1);
                SqlToken::Text(self.take_quoted(start + 1, end, b"'"))
            }
            b'E' | b'e' if bytes.get(start + 1) == Some(&b'\'') => {
                let end = skip_e_string(bytes, start + 2);
                SqlToken::Text(self.take_quoted(start + 2, end, b"'"))
            }
            b'"' => {
                let end = skip_double_quoted(bytes, start + 1);
                SqlToken::QuotedName(self.take_quoted(start + 1, end, b"\""))
            }
            byte if is_ident_start(byte) => {
                let length = bytes[start..]
                    .iter()
                    .take_while(|&&byte| is_ident_continue(byte))
                    .count();
                self.idx = start + length;
                SqlToken::Word(&bytes[start..self.idx])
            }
            byte => match dollar_quote_tag(bytes, start) {
                Some(tag) => {
                    let body = start + tag.len();
                    let end = skip_dollar_quoted(bytes, body, tag);
                    SqlToken::Text(self.take_quoted(body, end, tag))
                }
                None => {
                    self.idx = start + 1;
                    SqlToken::Symbol(byte)
                }
            },
        };
        Some(token)
    }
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

/// The opening delimiter of a dollar-quoted string at `idx`, such as `$$` or
/// `$body$`. A tag cannot start with a digit, so `$1` is a parameter.
fn dollar_quote_tag(bytes: &[u8], idx: usize) -> Option<&[u8]> {
    let rest = bytes[idx..].strip_prefix(b"$")?;
    let length = rest.iter().position(|&byte| byte == b'$')?;
    let tag = &rest[..length];
    let valid = tag.iter().all(|&byte| is_ident_continue(byte))
        && tag.first().is_none_or(|&byte| is_ident_start(byte));
    valid.then(|| &bytes[idx..idx + length + 2])
}

fn skip_dollar_quoted(bytes: &[u8], idx: usize, tag: &[u8]) -> usize {
    bytes[idx..]
        .windows(tag.len())
        .position(|window| window == tag)
        .map_or(bytes.len(), |offset| idx + offset + tag.len())
}

/// PostgreSQL also reads every byte above the ASCII range as a letter.
fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii()
}

fn is_ident_continue(byte: u8) -> bool {
    is_ident_start(byte) || byte.is_ascii_digit() || byte == b'$'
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
            (
                "ALTER DATABASE app SET TABLESPACE fast",
                "ALTER DATABASE SET TABLESPACE",
            ),
            (
                "ALTER DATABASE \"app\" SET /* note */ tablespace \"fast disk\"",
                "ALTER DATABASE SET TABLESPACE",
            ),
            ("COMMIT PREPARED 'a'", "COMMIT PREPARED"),
            ("ROLLBACK PREPARED 'a'", "ROLLBACK PREPARED"),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p",
                "CREATE SUBSCRIPTION with a replication slot",
            ),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p \
                 WITH (copy_data = false)",
                "CREATE SUBSCRIPTION with a replication slot",
            ),
            (
                "CREATE SUBSCRIPTION s CONNECTION 'WITH (connect = false)' PUBLICATION p \
                 WITH (slot_name = 'a', create_slot)",
                "CREATE SUBSCRIPTION with a replication slot",
            ),
            ("REPACK (\"concurrently\") widgets", "REPACK (CONCURRENTLY)"),
            ("REPACK (\"analyze\" on) widgets", "REPACK (ANALYZE)"),
            (
                "REPACK (ANALYZE false, ANALYZE) widgets",
                "REPACK (ANALYZE)",
            ),
            (
                "REINDEX (TABLESPACE \"fast disk\", CONCURRENTLY) TABLE widgets",
                "REINDEX CONCURRENTLY",
            ),
            (
                "REINDEX (TABLESPACE 'a, (b', \"concurrently\") TABLE widgets",
                "REINDEX CONCURRENTLY",
            ),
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
            "ALTER DATABASE app SET work_mem = '8MB'",
            "ALTER DATABASE app SET search_path TO tablespace",
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)",
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p \
             WITH (slot_name = 'a b', \"connect\" = 'off')",
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p \
             WITH (enabled = false, create_slot = 0)",
            "REPACK (ANALYZE, ANALYZE false) widgets",
            "REPACK (CONCURRENTLY, CONCURRENTLY off) widgets",
            "REPACK (ANALYZE \"false\") widgets",
            "REPACK (ANALYZE E'false') widgets",
            "REPACK (ANALYZE $$off$$) widgets",
            "REPACK (ANALYZE +0) widgets",
            "REINDEX (CONCURRENTLY, CONCURRENTLY false) TABLE widgets",
            "ALTER TABLE t ADD CHECK (x <> E'it\\'s DETACH PARTITION x CONCURRENTLY')",
        ];
        for statement in cases {
            assert_eq!(shape(statement), None, "{statement}");
        }
    }

    /// `ESCAPE'\'` is a plain string after a keyword, not an escape string, so
    /// the backslash does not hide the closing quote.
    #[test]
    fn a_keyword_ending_in_e_does_not_start_an_escape_string() {
        let sql = "CREATE VIEW v AS SELECT 1 WHERE 'a' LIKE 'b' ESCAPE'\\'; VACUUM;";
        assert_eq!(shape(sql), Some("VACUUM"));
    }
}
