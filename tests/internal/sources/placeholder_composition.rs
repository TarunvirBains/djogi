// Composing queries renumbers bind placeholders and leaves all other SQL text
// alone, including text that contains a dollar sign followed by digits.

use djogi::expr::Expr;
use djogi::prelude::*;

#[model(table = "placeholder_entries")]
#[derive(Debug, Clone)]
pub struct Entry {
    pub code: String,
    pub score: i64,
    #[computed(sql = "(SELECT s.rank FROM tenant$1.settings s)")]
    pub tenant_rank: i64,
    #[computed(sql = "(SELECT s.rank FROM tenant$9999999999.settings s)")]
    pub large_tenant_rank: i64,
}

#[model(
    table = "placeholder_entries",
    proxy_for = Entry,
    default_filter = |f| f.code.eq("$1"),
)]
#[derive(Debug, Clone)]
pub struct DollarEntry {
    pub code: String,
    pub score: i64,
}

#[model(table = "placeholder_notes")]
#[derive(Model, Debug, Clone)]
#[derived(
    name   = label,
    ty     = String,
    scopes = [public],
    sql    = "code || '$1'",
    rust   = "model.code.clone() + \"$1\"",
)]
pub struct Note {
    #[field(expose(public))]
    pub code: String,
    #[field(expose(public))]
    pub score: i64,
}

#[test]
fn union_keeps_dollar_digits_in_a_default_filter_literal() {
    let left = DollarEntry::objects().filter(|f| f.score().gte(10_i64));
    let right = DollarEntry::objects().filter(|f| f.score().lt(5_i64));
    let sql = left.union(right).__sql_for_test().expect("sql");
    let (left_sql, right_sql) = sql.split_once(") UNION (").expect("two arms");

    assert!(left_sql.contains("code = '$1'"), "{sql}");
    assert!(left_sql.contains("score >= $1"), "{sql}");
    assert!(right_sql.contains("code = '$1'"), "{sql}");
    assert!(right_sql.contains("score < $2"), "{sql}");
}

#[test]
fn cte_keeps_dollar_digits_in_a_schema_name() {
    let sql = Entry::objects()
        .with("recent", Entry::objects().filter(|f| f.score().gte(10_i64)))
        .expect("first term")
        .with(
            "ranked",
            Entry::objects()
                .filter_expr(|_| Entry::computed().tenant_rank().gte(Expr::literal(5_i64))),
        )
        .expect("second term")
        .from_cte("ranked")
        .expect("from_cte")
        .__sql_for_test()
        .expect("sql");

    assert!(sql.contains("score >= $1"), "{sql}");
    assert!(sql.contains("FROM tenant$1.settings s)\n) >= $2"), "{sql}");
}

#[test]
fn cte_keeps_dollar_digits_in_a_column_reference() {
    let code_is_open = FilterClause::from_lookup(
        "tenant$1.placeholder_entries.code",
        Lookup::Eq("open".to_string()),
    );
    let sql = Entry::objects()
        .with("recent", Entry::objects().filter(|f| f.score().gte(10_i64)))
        .expect("first term")
        .with(
            "open_codes",
            Entry::objects().filter_struct(code_is_open.into_condition()),
        )
        .expect("second term")
        .from_cte("open_codes")
        .expect("from_cte")
        .__sql_for_test()
        .expect("sql");

    assert!(sql.contains("score >= $1"), "{sql}");
    assert!(
        sql.contains("WHERE tenant$1.placeholder_entries.code = $2"),
        "{sql}"
    );
}

#[test]
fn cte_accepts_a_schema_name_with_a_large_number() {
    let sql = Entry::objects()
        .with("recent", Entry::objects().filter(|f| f.score().gte(10_i64)))
        .expect("first term")
        .with(
            "ranked",
            Entry::objects()
                .filter_expr(|_| Entry::computed().large_tenant_rank().gte(Expr::literal(5_i64))),
        )
        .expect("second term")
        .from_cte("ranked")
        .expect("from_cte")
        .__sql_for_test()
        .expect("sql");

    assert!(sql.contains("FROM tenant$9999999999.settings s)\n) >= $2"), "{sql}");
}

#[test]
fn nested_set_op_in_a_cte_keeps_dollar_digits() {
    let arms = DollarEntry::objects()
        .filter(|f| f.score().gte(10_i64))
        .union(DollarEntry::objects().filter(|f| f.score().lt(5_i64)));
    let sql = DollarEntry::objects()
        .with(
            "recent",
            DollarEntry::objects().filter(|f| f.score().eq(7_i64)),
        )
        .expect("first term")
        .with("combined", arms)
        .expect("second term")
        .from_cte("combined")
        .expect("from_cte")
        .__sql_for_test()
        .expect("sql");

    assert!(sql.contains("score = $1"), "{sql}");
    assert!(sql.contains("score >= $2"), "{sql}");
    assert!(sql.contains("score < $3"), "{sql}");
    let literals = sql.matches("code = '$").count();
    assert!(literals >= 3, "{sql}");
    assert_eq!(sql.matches("code = '$1'").count(), literals, "{sql}");
}

#[test]
fn lateral_keeps_dollar_digits_in_the_inner_query() {
    let outer = Entry::objects().filter(|f| f.score().gte(10_i64));
    let inner = Entry::objects()
        .filter_expr(|_| Entry::computed().tenant_rank().gte(Expr::literal(5_i64)));
    let sql = outer.join_lateral(inner).__sql_for_test().expect("sql");

    assert!(sql.contains("score >= $1"), "{sql}");
    assert!(sql.contains("FROM tenant$1.settings s)\n) >= $2"), "{sql}");
}

#[test]
fn cross_model_set_op_keeps_dollar_digits() {
    let left = Entry::objects().filter(|f| f.score().gte(10_i64));
    let right = DollarEntry::objects().filter(|f| f.score().lt(5_i64));
    let sql = djogi::query::union_as::<Entry, _, _>(left, right)
        .__sql_for_test()
        .expect("sql");
    let (_, right_sql) = sql.split_once(") UNION (").expect("two arms");

    assert!(right_sql.contains("code = '$1'"), "{sql}");
    assert!(right_sql.contains("score < $2"), "{sql}");
}

#[test]
fn visage_set_op_keeps_dollar_digits_in_derived_sql() {
    let left = NotePublic::filter(|f| f.score().gte(10_i64));
    let right = NotePublic::filter(|f| f.score().lt(5_i64));
    let sql = djogi::query::union_as::<NotePublic, _, _>(left, right)
        .__sql_for_test()
        .expect("sql");
    let (_, right_sql) = sql.split_once(") UNION (").expect("two arms");

    assert!(right_sql.contains("(code || '$1'\n) AS label"), "{sql}");
    assert!(right_sql.contains("score < $2"), "{sql}");
}
