//! `SqlAccumulator` — a typed SQL builder with positional `$n` bind parameters.
//! # What
//! `SqlAccumulator` is the SQL construction layer inside Djogi. It accumulates:
//! 1. An SQL string with `$1`, `$2`, ... placeholders for every bound value.
//! 2. A `Vec<Box<dyn postgres_types::ToSql + Sync + Send>>` carrying the bound
//!    values in positional order.
//!    The caller calls `into_parts()` to get `(String, Vec<Box<dyn ToSql...>>)`,
//!    then executes the query via `tokio_postgres::Client::query` or similar.
//! # Design rationale
//! `postgres_types::ToSql` is the bind trait for tokio-postgres. `SqlAccumulator`
//! stores bound values as `Box<dyn ToSql + Sync + Send>` so the caller can push
//! heterogeneous types into one list without repeated dynamic dispatch at query
//! execution time. The accumulator owns the values for the lifetime of the query.
//! # Parameter counter
//! Postgres uses 1-indexed positional parameters (`$1`, `$2`, ...). Each call to
//! `push_bind` appends `$<next_param>` to the SQL string and increments the counter.
//! The accumulator is always created fresh per top-level query, so the counter
//! resets naturally. For nested subqueries that share the outer accumulator (e.g.
//! `SubqueryNode` in `expr::sql`), the counter continues incrementing globally
//! matching `tokio_postgres::Client::query`'s parameter semantics.
//! # SQL injection guarantee
//! Only `push_sql` inserts raw text, and its callers are restricted to:
//! - SQL keywords (e.g. `" WHERE "`, `" ORDER BY "`, `" AND "`)
//! - `&'static str` names and SQL expressions baked by `#[model]` macros
//!   User data always flows through `push_bind` as a parameterised value.
//!   `push_null_literal` is the one special case — it appends the literal token
//!   `NULL` (not a bind slot) because Postgres's three-valued logic means
//!   `col = $1` with `NULL` bound is never `TRUE`, whereas `col IS NULL` is the
//!   correct SQL for null-equality checks.

use postgres_types::ToSql;
use std::fmt::Write;
use std::ops::Range;

/// Panic message for overflow of the placeholder counter in
/// [`SqlAccumulator`]. Reaching it means a query tried to allocate more than
/// `u32::MAX` bind slots, far past the parameter ceiling of any real query:
/// a framework-internal invariant break, not a user input error.
const ACCUMULATOR_OVERFLOW_MSG: &str = "djogi accumulator exceeded u32::MAX bind positions -- this is a framework-internal invariant break";

/// A positional-parameter SQL accumulator for Postgres.
/// Collects raw SQL fragments (keywords, identifiers) and typed bind values
/// into a `(String, Vec<Box<dyn ToSql + Sync + Send>>)` pair ready to be
/// dispatched via `tokio_postgres::Client::query` or `Client::execute`.
/// `#[doc(hidden)]` — internal SQL-emission substrate used by the
/// `#[model]` macro (via `::djogi::__private::pg::SqlAccumulator`) and
/// the framework's QuerySet emitter. Adopters reach raw SQL through
/// [`crate::context::DjogiContext::raw_query`] /
/// [`crate::context::DjogiContext::raw_execute`], which take a string
/// + bind slice directly — they never construct an accumulator.
#[doc(hidden)]
pub struct SqlAccumulator {
    /// The accumulated SQL text. Contains `$1`, `$2`, ... placeholders wherever
    /// `push_bind` was called.
    sql: String,

    /// Bound values in positional order matching the `$1`, `$2`, ... placeholders.
    binds: Vec<Box<dyn ToSql + Sync + Send>>,

    /// Byte range in `sql` of each placeholder, in positional order. Splicing
    /// rewrites these ranges and nothing else.
    placeholders: Vec<Range<usize>>,

    /// The next positional parameter index. Starts at 1 (Postgres is 1-indexed).
    next_param: u32,
}

impl SqlAccumulator {
    /// Create a new accumulator, pre-populated with an initial SQL fragment,
    /// typically the static query prefix. It must never contain user data.
    pub fn new(initial_sql: &str) -> Self {
        SqlAccumulator {
            sql: initial_sql.to_owned(),
            binds: Vec::new(),
            placeholders: Vec::new(),
            next_param: 1,
        }
    }

    /// Push a raw SQL fragment: trusted SQL text only, never user data.
    /// Allocates no bind slot. The text is copied unchanged when this
    /// accumulator is spliced, so a placeholder must come from `push_bind`.
    pub fn push_sql(&mut self, s: &str) {
        self.sql.push_str(s);
    }

    /// Push one typed bind value. Appends `$<next_param>` to the SQL string,
    /// stores the value in the bind vector, and increments the parameter counter.
    /// # Panics
    /// Panics with [`ACCUMULATOR_OVERFLOW_MSG`] if `next_param` would exceed
    /// `u32::MAX`. Reaching this state requires more than four billion bind
    /// slots in a single accumulator — far past any realistic Postgres query
    /// and indicates a framework-internal invariant break.
    pub fn push_bind<T>(&mut self, v: T)
    where
        T: ToSql + Sync + Send + 'static,
    {
        self.binds.push(Box::new(v));
        self.push_placeholder();
    }

    /// Write the next `$n` placeholder and record where it is.
    /// Every placeholder is written here, so [`Self::extend_with`] never has
    /// to look for one in the text.
    fn push_placeholder(&mut self) {
        let start = self.sql.len();
        // `write!` into `String` cannot fail, so the result is discarded.
        let _ = write!(self.sql, "${}", self.next_param);
        self.placeholders.push(start..self.sql.len());
        self.next_param = self
            .next_param
            .checked_add(1)
            .expect(ACCUMULATOR_OVERFLOW_MSG);
    }

    /// Push one already type-erased bind value.
    /// This is reserved for framework-owned dynamic emit paths where the
    /// value type is recovered from a runtime registry rather than named in a
    /// macro-generated generic call. It emits the same `$n` placeholder shape
    /// as [`Self::push_bind`] and stores the supplied boxed value directly.
    #[doc(hidden)]
    pub fn push_boxed_bind(&mut self, v: Box<dyn ToSql + Sync + Send>) {
        self.binds.push(v);
        self.push_placeholder();
    }

    /// Push a list of bind values separated by commas, for `IN (...)` / `NOT IN (...)` lists.
    /// Each element gets its own `$n` slot. The caller is responsible for emitting
    /// the opening `(` before calling this and `)` after — this method emits only
    /// the comma-separated `$n, $m, ...` list, not the surrounding parentheses.
    /// Empty iterators are a no-op. Callers that need `IN ()` short-circuit
    /// behaviour (which is a Postgres syntax error) should check `is_empty()` and
    /// emit `FALSE` or `TRUE` before calling this.
    pub fn push_list_binds<T, I>(&mut self, iter: I)
    where
        T: ToSql + Sync + Send + 'static,
        I: IntoIterator<Item = T>,
    {
        let mut first = true;
        for v in iter {
            if !first {
                self.sql.push_str(", ");
            }
            first = false;
            self.push_bind(v);
        }
    }

    /// Push an iterator of string fragments separated by `, ` — for column
    /// lists, GROUPING SETS, and any place an SQL emitter walks an iterator
    /// of identifiers under a parenthesized comma-separated shape.
    /// Each item is `push_sql`'d directly; the caller is responsible for
    /// ensuring items contain only trusted SQL text (column names baked by
    /// `#[model]` / `FieldRef::column()` — `&'static str` either way).
    /// Empty iterators are a no-op.
    pub fn push_csv<'a, I: IntoIterator<Item = &'a str>>(&mut self, items: I) {
        let mut first = true;
        for s in items {
            if !first {
                self.sql.push_str(", ");
            }
            first = false;
            self.sql.push_str(s);
        }
    }

    /// Push the literal token `NULL` — NOT a bind slot.
    /// Used for `IS NULL` / `IS NOT NULL` operator emission and for
    /// `FilterValue::Null` in the condition emitter. Postgres's three-valued
    /// logic means `col = $1` (with `NULL` bound as a parameter) is always
    /// `FALSE` (not `NULL`) — the correct way to check for null is the SQL
    /// keyword `NULL` in the context of `IS NULL` / `IS NOT NULL` clauses.
    /// Does NOT increment the parameter counter.
    pub fn push_null_literal(&mut self) {
        self.sql.push_str("NULL");
    }

    /// Splice another accumulator's SQL and binds into this one.
    /// `other`'s placeholders are renumbered to continue this accumulator's
    /// sequence, so the merged SQL stays positional. Their positions were
    /// recorded when they were written, so the SQL text is never searched for
    /// them: a `$1` inside a string literal, a name such as `tenant$1`, and any
    /// other text passed to [`Self::push_sql`] are copied unchanged.
    /// # Panics
    /// Panics with [`ACCUMULATOR_OVERFLOW_MSG`] if the merged SQL would need
    /// more than `u32::MAX` placeholders.
    pub fn extend_with(&mut self, other: SqlAccumulator) {
        let SqlAccumulator {
            sql: other_sql,
            binds: other_binds,
            placeholders: other_placeholders,
            next_param: _,
        } = other;
        // A lower bound: renumbering can add digits to a placeholder.
        self.sql.reserve(other_sql.len());
        let mut copied = 0;
        for placeholder in other_placeholders {
            self.sql.push_str(&other_sql[copied..placeholder.start]);
            self.push_placeholder();
            copied = placeholder.end;
        }
        self.sql.push_str(&other_sql[copied..]);
        self.binds.extend(other_binds);
    }

    /// Consume the accumulator and return the `(sql_text, binds_vec)` pair.
    /// The binds vec is in positional order matching the `$1`, `$2`, ... slots
    /// in the SQL text. The caller uses [`as_params`] to reborrow the boxed
    /// vec as the `&[&(dyn ToSql + Sync)]` slice `tokio_postgres` expects:
    /// ```ignore
    /// let (sql, binds) = acc.into_parts();
    /// let params = djogi::pg::accumulator::as_params(&binds);
    /// conn.query(&sql, &params).await?
    /// ```
    pub fn into_parts(self) -> (String, Vec<Box<dyn ToSql + Sync + Send>>) {
        (self.sql, self.binds)
    }

    /// Read-only view of the accumulated SQL text.
    /// Used by unit tests that assert SQL shape without executing, and by
    /// any internal helper that needs to inspect the current SQL string.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Number of bind slots pushed so far (`next_param - 1`).
    /// Used by tests and by helpers that need to know the current `$n` position
    /// before composing a subquery or conditional clause.
    pub fn bind_count(&self) -> u32 {
        self.next_param - 1
    }

    /// Pop a known SQL suffix from the accumulated text. Returns `true`
    /// if the suffix matched and was removed, `false` otherwise.
    /// Used by emitters that need to splice content inside a previously-
    /// emitted scalar wrapper. Specifically, the spatial-aggregate
    /// emission appends an outer cast (e.g. `::geography`) inline; when
    /// the same expression is rendered with a window clause, the OVER
    /// must fall *inside* the cast (`(AGG(...) OVER (...))::geography`),
    /// so the windowed-emission path pops the suffix, appends OVER,
    /// then re-appends the suffix.
    /// Does not affect bind slots: a suffix that would cut into a placeholder
    /// is left in place and the call returns `false`.
    pub fn pop_sql_suffix(&mut self, suffix: &str) -> bool {
        let Some(rest) = self.sql.strip_suffix(suffix) else {
            return false;
        };
        let new_len = rest.len();
        if self
            .placeholders
            .last()
            .is_some_and(|placeholder| placeholder.end > new_len)
        {
            return false;
        }
        self.sql.truncate(new_len);
        true
    }
}

/// Reborrow a `&[Box<dyn ToSql + Sync + Send>]` as a `Vec<&(dyn ToSql + Sync)>`.
/// The query layer accumulates bind values as `Box<dyn ToSql + Sync + Send>`
/// for storage flexibility, but `tokio_postgres::Client::query` takes
/// `&[&(dyn ToSql + Sync)]`. Every terminal in `query::*` performs the same
/// reborrow; centralising it here keeps the call sites uniform.
pub fn as_params(binds: &[Box<dyn ToSql + Sync + Send>]) -> Vec<&(dyn ToSql + Sync)> {
    binds
        .iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_accumulator_starts_empty() {
        let acc = SqlAccumulator::new("SELECT 1");
        assert_eq!(acc.sql(), "SELECT 1");
        assert_eq!(acc.bind_count(), 0);
    }

    #[test]
    fn push_sql_appends_raw_text() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t");
        acc.push_sql(" WHERE active = ");
        acc.push_sql("TRUE");
        assert_eq!(acc.sql(), "SELECT * FROM t WHERE active = TRUE");
        assert_eq!(acc.bind_count(), 0);
    }

    #[test]
    fn push_bind_inserts_positional_placeholder() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE id = ");
        acc.push_bind(42_i64);
        assert_eq!(acc.sql(), "SELECT * FROM t WHERE id = $1");
        assert_eq!(acc.bind_count(), 1);

        acc.push_sql(" AND name = ");
        acc.push_bind("alice".to_owned());
        assert_eq!(acc.sql(), "SELECT * FROM t WHERE id = $1 AND name = $2");
        assert_eq!(acc.bind_count(), 2);
    }

    #[test]
    fn push_list_binds_produces_comma_separated_params() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE id IN (");
        acc.push_list_binds([1_i32, 2, 3]);
        acc.push_sql(")");
        assert_eq!(acc.sql(), "SELECT * FROM t WHERE id IN ($1, $2, $3)");
        assert_eq!(acc.bind_count(), 3);
    }

    #[test]
    fn push_list_binds_empty_is_noop() {
        let mut acc = SqlAccumulator::new("SELECT 1");
        acc.push_list_binds(std::iter::empty::<i32>());
        assert_eq!(acc.sql(), "SELECT 1");
        assert_eq!(acc.bind_count(), 0);
    }

    #[test]
    fn push_null_literal_does_not_allocate_slot() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE col IS ");
        acc.push_null_literal();
        assert_eq!(acc.sql(), "SELECT * FROM t WHERE col IS NULL");
        assert_eq!(acc.bind_count(), 0);
    }

    #[test]
    fn into_parts_returns_sql_and_binds() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE id = ");
        acc.push_bind(99_i64);
        let (sql, binds) = acc.into_parts();
        assert_eq!(sql, "SELECT * FROM t WHERE id = $1");
        assert_eq!(binds.len(), 1);
    }

    #[test]
    fn extend_with_renumbers_inner_dollar_n_relative_to_outer_offset() {
        let mut inner = SqlAccumulator::new("SELECT * FROM t WHERE id = ");
        inner.push_bind(7_i64);
        inner.push_sql(" AND name = ");
        inner.push_bind("alice");

        let mut outer = SqlAccumulator::new("SELECT * FROM (");
        outer.push_sql("inline ");
        outer.push_bind(99_i32);
        outer.push_sql(", ");
        outer.extend_with(inner);
        outer.push_sql(") WHERE rank <= ");
        outer.push_bind(3_i32);

        let (sql, binds) = outer.into_parts();
        assert!(
            sql.starts_with("SELECT * FROM (inline $1, SELECT * FROM t WHERE id = $2"),
            "got: {sql}"
        );
        assert!(sql.contains("AND name = $3"), "got: {sql}");
        assert!(sql.ends_with("WHERE rank <= $4"), "got: {sql}");
        assert_eq!(binds.len(), 4);
    }

    #[test]
    fn extend_with_at_offset_zero_preserves_inner_dollar_numbers() {
        let mut inner = SqlAccumulator::new("SELECT a = ");
        inner.push_bind(1_i64);
        inner.push_sql(", b = ");
        inner.push_bind(2_i64);

        let mut outer = SqlAccumulator::new("");
        outer.extend_with(inner);
        let (sql, binds) = outer.into_parts();
        assert_eq!(sql, "SELECT a = $1, b = $2");
        assert_eq!(binds.len(), 2);
    }

    #[test]
    fn bind_count_tracks_push_bind_calls() {
        let mut acc = SqlAccumulator::new("");
        assert_eq!(acc.bind_count(), 0);
        acc.push_bind(1_i32);
        assert_eq!(acc.bind_count(), 1);
        acc.push_bind(2_i32);
        assert_eq!(acc.bind_count(), 2);
        acc.push_null_literal(); // does not increment
        assert_eq!(acc.bind_count(), 2);
    }

    // ── Injection-safety tests ────────────────────────────────────────────────
    // These three tests verify the SQL-injection safety contract of
    // `SqlAccumulator`. Each test documents a distinct injection-safety
    // invariant that the accumulator must uphold regardless of the value
    // supplied by the caller.

    /// Bound values must never appear verbatim in the SQL text — only
    /// positional `$n` placeholders may appear. A caller supplying a
    /// value that looks like SQL (e.g. `"'; DROP TABLE users; --"`) must
    /// not see that text in the emitted SQL string.
    #[test]
    fn push_bind_never_leaks_into_sql_text() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE name = ");
        acc.push_bind("'; DROP TABLE users; --".to_owned());
        let sql = acc.sql();
        // The SQL string must contain the placeholder, not the raw value.
        assert!(
            sql.contains("$1"),
            "expected $1 placeholder in SQL, got: {sql}"
        );
        assert!(
            !sql.contains("DROP"),
            "user-supplied value leaked into SQL text: {sql}"
        );
        // The bind vector carries the actual value; SQL carries only the placeholder.
        let (sql_out, binds) = acc.into_parts();
        assert_eq!(sql_out, "SELECT * FROM t WHERE name = $1");
        assert_eq!(binds.len(), 1);
    }

    /// `push_list_binds` must emit exactly one `$n` placeholder per element,
    /// comma-separated, and never inline any element's text into the SQL.
    #[test]
    fn push_list_binds_emits_one_placeholder_per_element() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE id IN (");
        // Supply values that look like SQL — none should appear in the SQL text.
        acc.push_list_binds(["1 OR 1=1".to_owned(), "2".to_owned(), "3".to_owned()]);
        acc.push_sql(")");
        let sql = acc.sql();
        assert_eq!(
            sql, "SELECT * FROM t WHERE id IN ($1, $2, $3)",
            "expected exactly three placeholders, got: {sql}"
        );
        assert!(
            !sql.contains("OR"),
            "user-supplied value leaked into SQL text: {sql}"
        );
        assert_eq!(acc.bind_count(), 3);
    }

    /// `push_null_literal` emits the SQL keyword `NULL` directly — NOT a
    /// bind slot. The parameter counter must not increment, and no extra
    /// `$n` placeholder must appear.
    #[test]
    fn push_null_literal_emits_sql_null_not_placeholder() {
        let mut acc = SqlAccumulator::new("SELECT * FROM t WHERE col IS ");
        acc.push_null_literal();
        let sql = acc.sql();
        assert_eq!(
            sql, "SELECT * FROM t WHERE col IS NULL",
            "expected literal NULL in SQL, got: {sql}"
        );
        // No bind slot allocated — the counter must still be zero.
        assert_eq!(
            acc.bind_count(),
            0,
            "push_null_literal must not allocate a bind slot"
        );
        let (_, binds) = acc.into_parts();
        assert!(
            binds.is_empty(),
            "no bind values expected after push_null_literal"
        );
    }

    // ── Splicing and suffix tests ─────────────────────────────────────────────

    /// Strings, names, comments, JSON paths and casts can all hold a dollar
    /// sign followed by digits. Only the bind between them is renumbered.
    #[test]
    fn extend_with_renumbers_only_pushed_placeholders() {
        for text in [
            "'$1'",
            "'it''s $1'",
            "$tag$ $1 $tag$",
            "\"tenant$1\".name",
            "tenant$1.settings",
            "/* $1 */ id",
            "payload #>> '{$1}'",
            "NULL::tenant$1.status",
        ] {
            let mut inner = SqlAccumulator::new("SELECT ");
            inner.push_sql(text);
            inner.push_sql(" WHERE id = ");
            inner.push_bind(7_i64);
            inner.push_sql(" AND code = ");
            inner.push_sql(text);

            let mut outer = SqlAccumulator::new("SELECT ");
            outer.push_bind(1_i64);
            outer.push_sql(" UNION ");
            outer.extend_with(inner);

            assert_eq!(
                outer.sql(),
                format!("SELECT $1 UNION SELECT {text} WHERE id = $2 AND code = {text}")
            );
            assert_eq!(outer.bind_count(), 2);
        }
    }

    /// Positions stay right when an accumulator is spliced twice and its
    /// placeholders gain a digit on the way.
    #[test]
    fn extend_with_tracks_placeholders_through_nested_splices() {
        let mut inner = SqlAccumulator::new("tenant$1 = ");
        inner.push_bind(1_i64);

        let mut middle = SqlAccumulator::new("(");
        middle.push_list_binds(2_i64..=10);
        middle.push_sql(") ");
        middle.extend_with(inner);

        let mut outer = SqlAccumulator::new("");
        outer.push_bind(0_i64);
        outer.push_sql(" ");
        outer.extend_with(middle);
        outer.push_sql(" LIMIT ");
        outer.push_bind(99_i64);

        let (sql, binds) = outer.into_parts();
        assert_eq!(
            sql,
            "$1 ($2, $3, $4, $5, $6, $7, $8, $9, $10) tenant$1 = $11 LIMIT $12"
        );
        assert_eq!(binds.len(), 12);
        assert_eq!(format!("{:?}", binds[0]), "0");
        assert_eq!(format!("{:?}", binds[10]), "1");
        assert_eq!(format!("{:?}", binds[11]), "99");
    }

    /// A suffix that overlaps a placeholder is left in place, so a bind can
    /// never lose its placeholder.
    #[test]
    fn pop_sql_suffix_refuses_to_cut_a_placeholder() {
        let mut acc = SqlAccumulator::new("ST_Union(");
        acc.push_bind(1_i64);
        assert!(!acc.pop_sql_suffix("1"));
        assert!(!acc.pop_sql_suffix("($1"));
        assert_eq!(acc.sql(), "ST_Union($1");

        acc.push_sql(")::geography");
        assert!(acc.pop_sql_suffix("::geography"));
        assert!(acc.pop_sql_suffix(")"));
        assert_eq!(acc.sql(), "ST_Union($1");
    }

    /// One part of a generated statement.
    enum Part {
        Text(&'static str),
        Bind(i64),
        /// A statement built on its own and spliced in.
        Splice(Vec<Part>),
    }

    fn build(parts: &[Part]) -> SqlAccumulator {
        let mut acc = SqlAccumulator::new("");
        for part in parts {
            match part {
                Part::Text(text) => acc.push_sql(text),
                Part::Bind(value) => acc.push_bind(*value),
                Part::Splice(inner) => acc.extend_with(build(inner)),
            }
        }
        acc
    }

    /// Write the same statement without an accumulator: text as it is, binds
    /// numbered from one in reading order.
    fn write_out(parts: &[Part], sql: &mut String, values: &mut Vec<String>) {
        for part in parts {
            match part {
                Part::Text(text) => sql.push_str(text),
                Part::Bind(value) => {
                    values.push(value.to_string());
                    let _ = write!(sql, "${}", values.len());
                }
                Part::Splice(inner) => write_out(inner, sql, values),
            }
        }
    }

    /// A repeatable choice below `bound`: the same seed always builds the same
    /// statement.
    fn choose(state: &mut u64, bound: usize) -> usize {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) as usize % bound
    }

    fn random_parts(state: &mut u64, depth: u32) -> Vec<Part> {
        const TEXTS: [&str; 10] = [
            " ",
            "1",
            "'$1'",
            "'$10.00'::money",
            "tenant$1.settings",
            "\"tenant$1\".name",
            "$tag$ $1 $tag$",
            "/* $2 */",
            "$9999999999",
            "é$1",
        ];
        let kinds = if depth == 0 { 2 } else { 3 };
        let mut parts = Vec::new();
        for _ in 0..choose(state, 8) {
            parts.push(match choose(state, kinds) {
                0 => Part::Text(TEXTS[choose(state, TEXTS.len())]),
                1 => Part::Bind(choose(state, 1_000) as i64),
                _ => Part::Splice(random_parts(state, depth - 1)),
            });
        }
        parts
    }

    /// Splicing changes placeholder numbers and no other byte. The expected
    /// statement is written out separately, so neither side searches the text.
    #[test]
    fn splicing_changes_placeholder_numbers_and_nothing_else() {
        for lead in [0_i64, 1, 8, 9, 10, 98, 99, 100] {
            for seed in 0..500_u64 {
                let mut state = seed;
                let mut parts: Vec<Part> = (0..lead).map(Part::Bind).collect();
                parts.push(Part::Splice(random_parts(&mut state, 3)));
                parts.push(Part::Bind(-1));

                let mut expected = String::new();
                let mut values = Vec::new();
                write_out(&parts, &mut expected, &mut values);

                let acc = build(&parts);
                assert_eq!(acc.sql(), expected, "lead {lead}, seed {seed}");
                let places: Vec<&str> = acc
                    .placeholders
                    .iter()
                    .map(|place| &acc.sql[place.clone()])
                    .collect();
                let numbers: Vec<String> = (1..=values.len()).map(|n| format!("${n}")).collect();
                assert_eq!(places, numbers, "lead {lead}, seed {seed}");
                let bound: Vec<String> = acc.binds.iter().map(|bind| format!("{bind:?}")).collect();
                assert_eq!(bound, values, "lead {lead}, seed {seed}");
            }
        }
    }

    // ── Bind-position overflow tests (issue #76) ──────────────────────────────
    // Two of these tests pin that the bind counter panics on overflow instead of
    // wrapping silently. The other two pin that text no bind wrote never reaches
    // the counter. The tests reach into the private `next_param` field because
    // the parent module grants child modules access to private items;
    // synthesising a multi-billion-bind accumulator through the public API
    // would be impractical and is not what's under test here.

    /// Pushing a bind when `next_param == u32::MAX` must panic instead of
    /// wrapping the counter. The placeholder text and bind value are still
    /// committed before the panic — this test verifies only that the panic
    /// occurs at the increment site.
    #[test]
    #[should_panic(expected = "djogi accumulator exceeded u32::MAX bind positions")]
    fn push_bind_panics_on_counter_overflow_at_u32_max() {
        let mut acc = SqlAccumulator::new("");
        acc.next_param = u32::MAX;
        acc.push_bind(1_i64);
    }

    /// Text that no bind wrote is copied as it is, even when its digits do not
    /// fit in a `u32`.
    #[test]
    fn extend_with_copies_oversized_dollar_digits_unchanged() {
        let mut inner = SqlAccumulator::new("");
        inner.push_sql("tenant$9999999999.settings");

        let mut outer = SqlAccumulator::new("");
        outer.next_param = 2;
        outer.extend_with(inner);
        assert_eq!(outer.sql(), "tenant$9999999999.settings");
    }

    /// The outer bind count is never added to text that no bind wrote.
    #[test]
    fn extend_with_copies_dollar_digits_unchanged_at_the_largest_offset() {
        let mut inner = SqlAccumulator::new("");
        inner.push_sql("'$2'");

        let mut outer = SqlAccumulator::new("");
        outer.next_param = u32::MAX;
        outer.extend_with(inner);
        assert_eq!(outer.sql(), "'$2'");
    }

    /// Each spliced placeholder advances the counter. With
    /// `outer.next_param == u32::MAX` and one inner bind, the placeholder itself
    /// still fits, numbered exactly `u32::MAX`, and advancing past it must panic.
    #[test]
    #[should_panic(expected = "djogi accumulator exceeded u32::MAX bind positions")]
    fn extend_with_panics_on_post_splice_bind_count_overflow() {
        let mut inner = SqlAccumulator::new("");
        inner.push_bind(1_i64); // inner.sql == "$1", inner.binds.len() == 1

        let mut outer = SqlAccumulator::new("");
        outer.next_param = u32::MAX;
        outer.extend_with(inner);
    }
}
