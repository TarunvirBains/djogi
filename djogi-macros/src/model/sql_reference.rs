//! Attribute SQL that only names stored data.
//!
//! Several attributes carry SQL the model's author writes — `#[derived]`
//! and `#[computed]` expressions, generated columns, type-change `USING`
//! expressions, index and exclusion expressions. No field codec runs on
//! what such SQL reads, so an expression that only names a column encrypted
//! at rest would return, copy or compare its ciphertext. A `#[derived]`
//! expression that only names a column with a redaction policy would
//! likewise put the stored value into a visage unredacted.
//!
//! [`parse`] recognises that shape: one column (or one whole row) of the
//! table, written in one of the forms listed below. [`expand_checks`] turns
//! each such expression into a compile-time assertion against the columns of
//! the table's storage owner, so a proxy that does not declare an encrypted
//! column cannot name it either. Redaction policies are checked for
//! `#[derived]` only, along the whole proxy chain.
//!
//! # What counts as only naming a column
//!
//! Names compare as PostgreSQL compares them: an unquoted identifier folds
//! its ASCII letters to lowercase, a double-quoted one is exact, and both
//! are cut to 63 bytes. Around the name these are looked through:
//!
//! - comments, parentheses and a table, schema or catalog qualifier;
//! - `::`, `CAST` and `TREAT` casts, to array types too (`[]`, `[n]`,
//!   repeated, `ARRAY`);
//! - a built-in type name written as a function or a member (`text(token)`,
//!   `(token).text`, `date(token)`), its array type included (`_text(token)`);
//! - `COLLATE`, and a `COALESCE`, `GREATEST` or `LEAST` of one argument;
//! - a `(SELECT token)` without a `FROM`, with `ALL`, `DISTINCT` or a column
//!   alias;
//! - the row forms `(vaults).token`, `token(vaults)` and `vaults` itself.
//!
//! [`parse`] returns `None` for any other expression. That does not mean the
//! expression computes a new value: `VALUES`, a `SELECT` with further
//! clauses, a `COALESCE` with a fallback, `CASE` and a cast function that is
//! not a built-in type name, among others, can return the stored value. What
//! such SQL reads stays its author's responsibility: the check catches direct
//! reads and is not a security boundary.
//!
//! The scanner works on bytes and tokens; it uses no regex engine and no SQL
//! parser.

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};

use super::attrs::{FieldAttrs, ModelAttrs};
use super::computed::ComputedAttr;
use super::derived::{DerivedAttr, parse_dollar_open, skip_dollar_body, skip_single_quoted};

/// Longest identifier PostgreSQL keeps, in bytes (`NAMEDATALEN - 1`).
const MAX_IDENT_BYTES: usize = 63;

/// What an expression that only names stored data names. Names are spelled as
/// PostgreSQL resolves them: folded, unescaped and cut to its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SqlReference {
    /// An unqualified name: a column, or the table's whole row when no
    /// column has the name.
    Name(String),
    /// A column named through a qualifier (`vaults.token`).
    Column(String),
    /// Every column of a row (`vaults.*`).
    WholeRow,
    /// `(row).member` or `member(row)`, which PostgreSQL treats alike: the
    /// member column of a row, or a cast when `row` is a column and `member`
    /// a type name.
    Member {
        /// The name before the dot, or the function's argument.
        row: String,
        /// The name after the dot, or the function's name.
        member: String,
        /// Whether `member` names a type, so that it casts a column.
        converts: bool,
    },
    /// The expression holds an identifier with Unicode escapes
    /// (`U&"\0074oken"`), which is not decoded here.
    UnicodeEscaped,
}

/// A parsed reference and whether a cast changes the type it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedReference {
    /// What the expression names.
    pub(super) reference: SqlReference,
    /// `true` when the value passes through at least one cast.
    pub(super) cast: bool,
}

impl ParsedReference {
    /// The column this names when it is a plain or qualified name.
    pub(super) fn column(&self) -> Option<&str> {
        match &self.reference {
            SqlReference::Name(name) | SqlReference::Column(name) => Some(name),
            _ => None,
        }
    }
}

// ── Tokens ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// An unquoted identifier or keyword, folded.
    Word(String),
    /// A double-quoted identifier, unescaped.
    Quoted(String),
    /// An identifier written `U&"..."`.
    UnicodeQuoted,
    Open,
    Close,
    OpenBracket,
    CloseBracket,
    Dot,
    Comma,
    Star,
    /// `::`.
    Cast,
    /// A run of ASCII digits.
    Number,
    /// Anything a plain reference never contains: string literals, operators
    /// and other bytes.
    Other,
}

/// Cut `name` to the bytes PostgreSQL keeps, on a character boundary.
fn truncated(mut name: String) -> String {
    if name.len() > MAX_IDENT_BYTES {
        let mut end = MAX_IDENT_BYTES;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// Whether `byte` separates tokens. PostgreSQL also accepts the vertical
/// tab, which `is_ascii_whitespace` leaves out.
fn is_space(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

fn starts_word(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn continues_word(byte: u8) -> bool {
    starts_word(byte) || byte.is_ascii_digit() || byte == b'$'
}

/// The index past a double-quoted identifier that opens at `start`, and its
/// unescaped text; `None` when it never closes.
fn read_quoted(sql: &str, start: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            return Some((i + 1, sql[start + 1..i].replace("\"\"", "\"")));
        }
        i += 1;
    }
    None
}

/// The index past the block comment that opens at `start`. PostgreSQL nests
/// block comments. `None` when it never closes.
fn skip_block_comment(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'/', b'*') => {
                depth += 1;
                i += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// The index past an `E'...'` body whose quote opens at `start`: a backslash
/// escapes the next byte, a quote included.
fn skip_escape_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
            b'\'' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Split `sql` into tokens; `None` when a comment or a quoted identifier
/// never closes, which PostgreSQL refuses too.
fn tokenize(sql: &str) -> Option<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        let next = bytes.get(i + 1).copied();
        if is_space(byte) {
            i += 1;
        } else if byte == b'-' && next == Some(b'-') {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if byte == b'/' && next == Some(b'*') {
            i = skip_block_comment(bytes, i)?;
        } else if matches!(byte, b'u' | b'U')
            && next == Some(b'&')
            && bytes.get(i + 2) == Some(&b'"')
        {
            i = read_quoted(sql, i + 2)?.0;
            tokens.push(Token::UnicodeQuoted);
        } else if byte == b'"' {
            let (end, name) = read_quoted(sql, i)?;
            i = end;
            tokens.push(Token::Quoted(truncated(name)));
        } else if matches!(byte, b'e' | b'E') && next == Some(b'\'') {
            i = skip_escape_string(bytes, i + 1);
            tokens.push(Token::Other);
        } else if byte == b'\'' {
            i = skip_single_quoted(bytes, i);
            tokens.push(Token::Other);
        } else if byte == b'$'
            && let Some((tag_len, body_start)) = parse_dollar_open(bytes, i)
        {
            i = skip_dollar_body(bytes, body_start, &bytes[i..i + tag_len]);
            tokens.push(Token::Other);
        } else if starts_word(byte) {
            let start = i;
            while i < bytes.len() && continues_word(bytes[i]) {
                i += 1;
            }
            tokens.push(Token::Word(truncated(sql[start..i].to_ascii_lowercase())));
        } else if byte.is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(Token::Number);
        } else if byte == b':' && next == Some(b':') {
            i += 2;
            tokens.push(Token::Cast);
        } else {
            i += 1;
            tokens.push(match byte {
                b'(' => Token::Open,
                b')' => Token::Close,
                b'[' => Token::OpenBracket,
                b']' => Token::CloseBracket,
                b'.' => Token::Dot,
                b',' => Token::Comma,
                b'*' => Token::Star,
                _ => Token::Other,
            });
        }
    }
    Some(tokens)
}

// ── Grammar ───────────────────────────────────────────────────────────────

/// The built-in type names PostgreSQL accepts in function or member notation,
/// where each casts its argument: `date(token)` and `(token).date`. `citext`,
/// `geography` and `geometry` come from extensions djogi supports.
const CONVERSIONS: &[&str] = &[
    "aclitem",
    "any",
    "anyarray",
    "anycompatible",
    "anycompatiblearray",
    "anycompatiblemultirange",
    "anycompatiblenonarray",
    "anycompatiblerange",
    "anyelement",
    "anyenum",
    "anymultirange",
    "anynonarray",
    "anyrange",
    "bit",
    "bool",
    "box",
    "bpchar",
    "bytea",
    "char",
    "cid",
    "cidr",
    "circle",
    "citext",
    "cstring",
    "date",
    "datemultirange",
    "daterange",
    "float4",
    "float8",
    "geography",
    "geometry",
    "gtsvector",
    "inet",
    "int2",
    "int2vector",
    "int4",
    "int4multirange",
    "int4range",
    "int8",
    "int8multirange",
    "int8range",
    "interval",
    "json",
    "jsonb",
    "jsonpath",
    "line",
    "lseg",
    "macaddr",
    "macaddr8",
    "money",
    "name",
    "numeric",
    "nummultirange",
    "numrange",
    "oid",
    "oid8",
    "oidvector",
    "path",
    "pg_brin_bloom_summary",
    "pg_brin_minmax_multi_summary",
    "pg_ddl_command",
    "pg_dependencies",
    "pg_lsn",
    "pg_mcv_list",
    "pg_ndistinct",
    "pg_node_tree",
    "pg_snapshot",
    "point",
    "polygon",
    "record",
    "refcursor",
    "regclass",
    "regcollation",
    "regconfig",
    "regdatabase",
    "regdictionary",
    "regnamespace",
    "regoper",
    "regoperator",
    "regproc",
    "regprocedure",
    "regrole",
    "regtype",
    "text",
    "tid",
    "time",
    "timestamp",
    "timestamptz",
    "timetz",
    "tsmultirange",
    "tsquery",
    "tsrange",
    "tstzmultirange",
    "tstzrange",
    "tsvector",
    "txid_snapshot",
    "unknown",
    "uuid",
    "varbit",
    "varchar",
    "void",
    "xid",
    "xid8",
    "xml",
];

/// Whether a one-argument call or a member access named `name` casts its
/// value. A leading underscore names the array type of a type (`_text`).
fn is_conversion(name: &str) -> bool {
    CONVERSIONS.contains(&name.strip_prefix('_').unwrap_or(name))
}

/// Words that continue a type name after its first word
/// (`character varying`). None of them can follow a complete expression.
fn continues_type(word: &str) -> bool {
    matches!(
        word,
        "char"
            | "character"
            | "precision"
            | "time"
            | "varying"
            | "with"
            | "without"
            | "zone"
            | "year"
            | "month"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "to"
    )
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    /// Consume the next token when it equals `token`.
    fn eat(&mut self, token: &Token) -> bool {
        let found = self.peek() == Some(token);
        if found {
            self.at += 1;
        }
        found
    }

    /// Consume the next token when it is the unquoted word `word`.
    fn eat_word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Word(w)) if w == word);
        if found {
            self.at += 1;
        }
        found
    }

    /// Consume an identifier.
    fn name(&mut self) -> Option<String> {
        let name = match self.peek()? {
            Token::Word(name) | Token::Quoted(name) => name.clone(),
            _ => return None,
        };
        self.at += 1;
        Some(name)
    }

    /// Consume identifiers joined by dots.
    fn path(&mut self) -> Option<Vec<String>> {
        let mut path = vec![self.name()?];
        while self.eat(&Token::Dot) {
            path.push(self.name()?);
        }
        Some(path)
    }

    /// Consume a type name with its optional modifier list and array suffix.
    fn type_name(&mut self) -> Option<()> {
        self.path()?;
        loop {
            match self.peek() {
                Some(Token::Word(word)) if continues_type(word) => self.at += 1,
                Some(Token::Open) => {
                    self.at += 1;
                    loop {
                        if !self.eat(&Token::Number) {
                            return None;
                        }
                        if self.eat(&Token::Close) {
                            break;
                        }
                        if !self.eat(&Token::Comma) {
                            return None;
                        }
                    }
                }
                _ => break,
            }
        }
        self.array_suffix()
    }

    /// Consume what makes a type an array type: `ARRAY`, `ARRAY[n]`, or any
    /// number of `[]` and `[n]`.
    fn array_suffix(&mut self) -> Option<()> {
        if self.eat_word("array") {
            if self.eat(&Token::OpenBracket) {
                (self.eat(&Token::Number) && self.eat(&Token::CloseBracket)).then_some(())?;
            }
            return Some(());
        }
        while self.eat(&Token::OpenBracket) {
            self.eat(&Token::Number);
            self.eat(&Token::CloseBracket).then_some(())?;
        }
        Some(())
    }

    /// Consume a reference with the casts and collations that follow it.
    fn expression(&mut self) -> Option<ParsedReference> {
        let mut parsed = self.primary()?;
        loop {
            if self.eat(&Token::Cast) {
                self.type_name()?;
                parsed.cast = true;
            } else if self.eat_word("collate") {
                self.path()?;
            } else {
                return Some(parsed);
            }
        }
    }

    /// Consume an expression and the parenthesis that closes it.
    fn closed_expression(&mut self) -> Option<ParsedReference> {
        let parsed = self.expression()?;
        self.eat(&Token::Close).then_some(parsed)
    }

    /// Consume the rest of a `(SELECT ...)` that reads one expression and has
    /// no further clauses, with the parenthesis that closes it.
    fn selected(&mut self) -> Option<ParsedReference> {
        let _quantified = self.eat_word("all") || self.eat_word("distinct");
        let parsed = self.expression()?;
        // A column alias, with or without `AS`, leaves the value as it is.
        if self.eat_word("as") {
            self.name()?;
        } else if self.peek() != Some(&Token::Close) {
            // `isnull` and `notnull` are operators here, not aliases.
            if matches!(self.peek(), Some(Token::Word(w)) if w == "isnull" || w == "notnull") {
                return None;
            }
            self.name()?;
        }
        self.eat(&Token::Close).then_some(parsed)
    }

    fn primary(&mut self) -> Option<ParsedReference> {
        if self.eat(&Token::Open) {
            let inner = if self.eat_word("select") {
                self.selected()?
            } else {
                self.closed_expression()?
            };
            return self.members(inner);
        }
        let quoted = matches!(self.peek(), Some(Token::Quoted(_)));
        let mut path = vec![self.name()?];
        if !quoted && self.eat(&Token::Open) {
            match path[0].as_str() {
                "cast" | "treat" => {
                    let mut parsed = self.expression()?;
                    if !self.eat_word("as") {
                        return None;
                    }
                    self.type_name()?;
                    parsed.cast = true;
                    return self.eat(&Token::Close).then_some(parsed);
                }
                "coalesce" | "greatest" | "least" => return self.closed_expression(),
                _ => self.at -= 1,
            }
        }
        while self.eat(&Token::Dot) {
            if self.eat(&Token::Star) {
                return Some(ParsedReference {
                    reference: SqlReference::WholeRow,
                    cast: false,
                });
            }
            path.push(self.name()?);
        }
        let last = path.pop()?;
        if self.eat(&Token::Open) {
            let argument = self.closed_expression()?;
            return member_of(argument, last);
        }
        let reference = if path.is_empty() {
            SqlReference::Name(last)
        } else {
            SqlReference::Column(last)
        };
        Some(ParsedReference {
            reference,
            cast: false,
        })
    }

    /// Apply the member accesses that follow a parenthesized expression.
    fn members(&mut self, mut parsed: ParsedReference) -> Option<ParsedReference> {
        while self.eat(&Token::Dot) {
            if self.eat(&Token::Star) {
                parsed.reference = SqlReference::WholeRow;
                return Some(parsed);
            }
            let member = self.name()?;
            parsed = member_of(parsed, member)?;
        }
        Some(parsed)
    }
}

/// `member` read out of `row`, by either notation.
fn member_of(row: ParsedReference, member: String) -> Option<ParsedReference> {
    let converts = is_conversion(&member);
    let cast = row.cast || converts;
    let reference = match row.reference {
        SqlReference::Name(row) | SqlReference::Column(row) => SqlReference::Member {
            row,
            member,
            converts,
        },
        // The row is one of the table's own, so its member is a column.
        SqlReference::WholeRow => SqlReference::Column(member),
        // A cast of a member (`text(token(vaults))`) returns that member;
        // anything else computes a new value.
        reference @ SqlReference::Member { .. } if converts => reference,
        SqlReference::Member { .. } | SqlReference::UnicodeEscaped => return None,
    };
    Some(ParsedReference { reference, cast })
}

/// What `sql` names, for the forms the module documentation recognises as only
/// naming stored data; `None` for any other expression, including ones that
/// still return the stored value.
///
/// An expression with a Unicode-escaped identifier anywhere in it is
/// [`SqlReference::UnicodeEscaped`], whatever its shape.
pub(super) fn parse(sql: &str) -> Option<ParsedReference> {
    let tokens = tokenize(sql)?;
    if tokens.contains(&Token::UnicodeQuoted) {
        return Some(ParsedReference {
            reference: SqlReference::UnicodeEscaped,
            cast: false,
        });
    }
    let mut parser = Parser {
        tokens: &tokens,
        at: 0,
    };
    let parsed = parser.expression()?;
    (parser.at == tokens.len()).then_some(parsed)
}

// ── Checks ────────────────────────────────────────────────────────────────

/// One attribute whose SQL reads the table.
struct Site {
    /// The attribute, as the diagnostic names it.
    attribute: String,
    sql: String,
    span: Span,
    /// What reading the ciphertext here does, and what to write instead.
    consequence: &'static str,
    /// Whether the SQL's result leaves the database in a visage, so that a
    /// redaction policy applies to it.
    presented: bool,
}

const DERIVED_CONSEQUENCE: &str = "the visage would carry the stored ciphertext, and its `rust` \
     expression the decrypted value, without the presentation codec `expose(...)` requires \
     (E_DJG_VDF_018). \
     Expose the field itself with a presentation codec instead, or derive a value that does not \
     return the stored one, such as `<column> IS NOT NULL`";
const REDACTED_CONSEQUENCE: &str = "the visage would carry the stored value, without the \
     presentation codec `expose(...)` requires (E_DJG_VDF_018). \
     Expose the field itself with a presentation codec instead, or derive a value that does not \
     return the stored one, such as `<column> IS NOT NULL`";
const COMPUTED_CONSEQUENCE: &str = "a query would read or compare the stored ciphertext as a \
     plain value. Use the field's own handle, which offers the operations an encrypted column \
     supports";
const GENERATED_CONSEQUENCE: &str =
    "Postgres would copy the stored ciphertext into this column, which no codec decrypts";
const TYPE_CHANGE_CONSEQUENCE: &str =
    "the migration would copy the stored ciphertext into this column, which no codec decrypts";
const INDEX_CONSEQUENCE: &str =
    "no query can compare, order or search the ciphertext, so the index could never serve one";
const EXCLUSION_CONSEQUENCE: &str = "the constraint's operators would compare ciphertext";

/// The compile-time assertions that no attribute SQL of the model only names
/// data encrypted at rest, and no `#[derived]` SQL only names a redacted
/// column.
///
/// `struct_item` must still hold only the user-declared fields, with their
/// `#[field(...)]` attributes, aligned positionally with `field_attrs`. The
/// result is empty for a model whose table cannot hold an encrypted or a
/// redacted column: one that declares neither and is not a proxy. A proxy is
/// checked against the columns of its table's storage owner, which its own
/// declaration need not list.
///
/// The direct checks in [`super::protected::validate_encrypted_field_roles`]
/// run first and own the plain spellings of an exclusion operand.
pub(super) fn expand_checks(
    struct_item: &syn::ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
    derived: &[DerivedAttr],
    computed: &[(syn::Ident, ComputedAttr)],
) -> TokenStream {
    let is_encrypted = |attrs: &FieldAttrs| {
        attrs
            .protected
            .as_ref()
            .is_some_and(|protected| protected.codec.is_some())
    };
    let is_proxy = model_attrs.proxy_for.is_some();
    let may_encrypt = is_proxy || field_attrs.iter().any(is_encrypted);
    let may_redact = is_proxy || field_attrs.iter().any(FieldAttrs::is_redacted);
    if !may_encrypt && !may_redact {
        return TokenStream::new();
    }

    let mut sites: Vec<Site> = Vec::new();
    for entry in derived {
        sites.push(Site {
            attribute: format!("`#[derived(name = {})]`", entry.name),
            sql: entry.sql.clone(),
            span: entry.sql_span,
            consequence: DERIVED_CONSEQUENCE,
            presented: true,
        });
    }
    for (name, entry) in computed {
        sites.push(Site {
            attribute: format!("`#[computed]` field `{name}`"),
            sql: entry.sql.clone(),
            span: entry.sql_span,
            consequence: COMPUTED_CONSEQUENCE,
            presented: false,
        });
    }
    for (field, attrs) in struct_item.fields.iter().zip(field_attrs) {
        let Some(ident) = field.ident.as_ref() else {
            continue;
        };
        if let Some(generated) = &attrs.generated {
            sites.push(Site {
                attribute: format!("`generated` on field `{ident}`"),
                sql: generated.value(),
                span: generated.span(),
                consequence: GENERATED_CONSEQUENCE,
                presented: false,
            });
        }
        if let Some(using) = &attrs.type_change_using {
            // Converting an encrypted column from its own stored bytes is
            // what a type change without `USING` does.
            let column = crate::syn_util::column_name_from_ident(ident);
            let own = is_encrypted(attrs)
                && parse(using).is_some_and(|parsed| parsed.column() == Some(&column));
            if !own {
                let span = super::protected::field_attr_key(field, "type_change_using")
                    .map_or_else(|| ident.span(), |meta| syn::spanned::Spanned::span(&meta));
                sites.push(Site {
                    attribute: format!("`type_change_using` on field `{ident}`"),
                    sql: using.clone(),
                    span,
                    consequence: TYPE_CHANGE_CONSEQUENCE,
                    presented: false,
                });
            }
        }
    }
    for index in &model_attrs.indexes {
        if let super::indexes::IndexDeclTarget::Expr(sql) = &index.body.target {
            sites.push(Site {
                attribute: "an `indexes(...)` expression".to_owned(),
                sql: sql.clone(),
                span: index.head_span,
                consequence: INDEX_CONSEQUENCE,
                presented: false,
            });
        }
    }
    for exclusion in &model_attrs.exclusions {
        for element in &exclusion.elements {
            sites.push(Site {
                attribute: format!("an element of `exclusion(name = \"{}\")`", exclusion.name),
                sql: element.expr.clone(),
                span: element.span,
                consequence: EXCLUSION_CONSEQUENCE,
                presented: false,
            });
        }
    }

    let model = &struct_item.ident;
    sites
        .iter()
        .filter_map(|site| {
            let redaction = may_redact && site.presented;
            if !may_encrypt && !redaction {
                return None;
            }
            let parsed = parse(&site.sql)?;
            Some(emit_check(
                model,
                site,
                &parsed.reference,
                may_encrypt,
                redaction,
            ))
        })
        .collect()
}

/// The assertion for one site: `encryption` and `redaction` say which of the
/// two the SQL is checked for. A column that is both reports the encryption.
fn emit_check(
    model: &syn::Ident,
    site: &Site,
    reference: &SqlReference,
    encryption: bool,
    redaction: bool,
) -> TokenStream {
    let Site {
        attribute,
        sql,
        span,
        consequence,
        ..
    } = site;
    let sql = sql.trim();
    // Every token carries the SQL's span: the error points there, and no lint
    // takes the braces below for the author's.
    let span = *span;
    let escaped = matches!(reference, SqlReference::UnicodeEscaped);
    let reference = match reference {
        SqlReference::Name(name) => quote_spanned! {span=> Name(#name) },
        SqlReference::Column(name) => quote_spanned! {span=> Column(#name) },
        SqlReference::Member {
            row,
            member,
            converts,
        } => {
            quote! { Member { row: #row, member: #member, converts: #converts } }
        }
        SqlReference::WholeRow => quote_spanned! {span=> WholeRow },
        SqlReference::UnicodeEscaped => quote_spanned! {span=> UnicodeEscaped },
    };
    let message = |stored: &str, data: &str, consequence: &str| {
        if escaped {
            format!(
                "model `{model}`: the SQL of {attribute}, `{sql}`, holds a Unicode-escaped \
                 identifier (`U&\"...\"`), and the table stores {stored}. \
                 Escaped names are not decoded here, so the SQL could name that column \
                 unnoticed; write the identifier without escapes"
            )
        } else {
            format!(
                "model `{model}`: the SQL of {attribute}, `{sql}`, only names stored data \
                 that {data} (the column, or a whole row holding it): {consequence}"
            )
        }
    };
    let table =
        quote_spanned! {span=> <#model as ::djogi::__private::StorageModel>::STORAGE_TABLE };
    let columns =
        quote_spanned! {span=> <#model as ::djogi::__private::StorageModel>::TABLE_COLUMNS };
    let reference = quote_spanned! {span=> ::djogi::__private::StorageReference::#reference };
    let mut checks = Vec::new();
    if encryption {
        let message = message(
            "a column encrypted at rest",
            "is encrypted at rest",
            consequence,
        );
        checks.push(quote_spanned! {span=>
            if ::djogi::__private::storage_reads_encrypted(#table, #columns, #reference,) {
                ::core::panic!("{}", #message);
            }
        });
    }
    if redaction {
        let message = message(
            "a column with a redaction policy",
            "has a redaction policy",
            REDACTED_CONSEQUENCE,
        );
        checks.push(quote_spanned! {span=>
            if ::djogi::__private::storage_reads_redacted(
                #table,
                #columns,
                <#model as ::djogi::__private::StorageModel>::REDACTIONS,
                #reference,
            ) {
                ::core::panic!("{}", #message);
            }
        });
    }
    // Chained, so that one declaration is reported once.
    quote_spanned! {span=>
        const _: () = {
            #(#checks)else*
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(value: &str) -> SqlReference {
        SqlReference::Name(value.to_owned())
    }

    fn column(value: &str) -> SqlReference {
        SqlReference::Column(value.to_owned())
    }

    fn member(row: &str, member: &str) -> SqlReference {
        SqlReference::Member {
            row: row.to_owned(),
            member: member.to_owned(),
            converts: is_conversion(member),
        }
    }

    #[track_caller]
    fn assert_reads(sql: &str, reference: SqlReference, cast: bool) {
        assert_eq!(
            parse(sql),
            Some(ParsedReference { reference, cast }),
            "{sql}"
        );
    }

    #[test]
    fn names_resolve_as_postgres_resolves_them() {
        for sql in [
            "token",
            "TOKEN",
            "  Token\n",
            "\"token\"",
            "\u{b}token\u{c}",
            "token -- a comment",
            "-- one\ntoken /* two /* nested */ */",
        ] {
            assert_reads(sql, name("token"), false);
        }
        assert_reads("\"TOKEN\"", name("TOKEN"), false);
        assert_reads("\"to\"\"ken\"", name("to\"ken"), false);
        assert_reads("tenant$1", name("tenant$1"), false);
        let long = "a".repeat(80);
        assert_reads(&long, name(&"a".repeat(63)), false);
        assert_reads(&format!("\"{long}\""), name(&"a".repeat(63)), false);
        // The cut never splits a character.
        let wide = format!("{}é", "a".repeat(62));
        assert_reads(&wide, name(&"a".repeat(62)), false);
    }

    #[test]
    fn qualifiers_and_wrappers_are_looked_through() {
        for sql in [
            "vaults.token",
            "Vaults . \"token\"",
            "public.vaults.token",
            "main.public.vaults.token",
            "(vaults.*).token",
            "token(vaults.*)",
        ] {
            assert_reads(sql, column("token"), false);
        }
        for sql in [
            "(token)",
            "((token))",
            "(SELECT token)",
            "(SELECT ALL token)",
            "(select distinct token)",
            "(SELECT token AS e)",
            "(SELECT token \"E\")",
            "(SELECT token \"isnull\")",
            "(SELECT token AS notnull)",
            "coalesce(token)",
            "GREATEST((token))",
            "least(token)",
        ] {
            assert_reads(sql, name("token"), false);
        }
        for sql in [
            "token::bytea",
            "token :: text :: varchar(20)",
            "token::pg_catalog.\"text\"",
            "token::character varying (10)",
            "token::numeric(10, 2)",
            "(token)::text COLLATE \"C\"",
            "token::text collate pg_catalog.\"C\"",
            "CAST(token AS text)",
            "cast((token::bytea) as character varying(5))",
            "treat(token AS text)",
            "token::text[]",
            "token::text [ ] [ ]",
            "token::varchar(20)[3]",
            "CAST(token AS text ARRAY)",
            "token::text array[4]",
            "token::interval day to second",
        ] {
            assert_reads(sql, name("token"), true);
        }
    }

    #[test]
    fn built_in_type_names_cast_in_function_and_member_notation() {
        for conversion in [
            "bool",
            "bytea",
            "date",
            "int2",
            "int4",
            "int8",
            "float4",
            "float8",
            "uuid",
            "json",
            "jsonb",
            "time",
            "timestamp",
            "timestamptz",
            "numeric",
            "inet",
            "cidr",
            "text",
            "varchar",
            "interval",
            "int8range",
            "aclitem",
            "anyelement",
            "cstring",
            "int2vector",
            "pg_node_tree",
            "pg_snapshot",
            "refcursor",
            "regdatabase",
            "tid",
            "unknown",
            "_text",
            "citext",
            "geometry",
        ] {
            for sql in [
                format!("{conversion}(token)"),
                format!("(token).{conversion}"),
            ] {
                assert_reads(&sql, member("token", conversion), true);
                assert!(is_conversion(conversion), "{conversion}");
            }
        }
        for function in ["upper", "lower", "trim", "length", "_upper", "__text"] {
            assert!(!is_conversion(function), "{function}");
        }
        // A cast of a cast still reads the column, and a cast of a computed
        // value reads none of them unchanged.
        assert_reads("text(date(token))", member("token", "date"), true);
        assert_reads("int4(length(token))", member("token", "length"), true);
    }

    #[test]
    fn rows_and_their_members_are_references() {
        assert_reads("vaults.*", SqlReference::WholeRow, false);
        assert_reads("(vaults).*", SqlReference::WholeRow, false);
        assert_reads("(vaults.*)::text", SqlReference::WholeRow, true);
        for sql in [
            "(vaults).token",
            "((vaults)).token",
            "token(vaults)",
            "\"token\"(vaults)",
        ] {
            assert_reads(sql, member("vaults", "token"), false);
        }
        assert_reads("(vaults::vaults).token", member("vaults", "token"), true);
        for sql in [
            "text(token)",
            "pg_catalog.text(token)",
            "text(vaults.token)",
            "(token).text",
            "\"text\"(token)",
        ] {
            assert_reads(sql, member("token", "text"), true);
        }
        assert_reads("text(token(vaults))", member("vaults", "token"), true);
        // An ordinary call has the same shape; whether it reads a member
        // depends on the table's columns.
        assert_reads(
            "octet_length(token)",
            member("token", "octet_length"),
            false,
        );
    }

    #[test]
    fn unicode_escaped_identifiers_are_reported() {
        for sql in [
            "U&\"token\"",
            "u&\"\\0074oken\"",
            "U&\"!0074oken\" UESCAPE '!'",
            "octet_length(vaults.U&\"\\0074oken\")",
        ] {
            assert_reads(sql, SqlReference::UnicodeEscaped, false);
        }
        // Inside a string literal the same bytes are data.
        for sql in ["'U&\"a\"'", "E'\\'U&\"a\"'", "$$U&\"a\"$$", "$t$U&\"a\"$t$"] {
            assert_eq!(parse(sql), None, "{sql}");
        }
    }

    #[test]
    fn expressions_that_compute_a_value_are_not_references() {
        for sql in [
            "",
            "   ",
            "1",
            "'token'",
            "$$token$$",
            "token IS NOT NULL",
            "token::text IS NOT NULL",
            "token || ''",
            "-token",
            "encode(token, 'hex')",
            "upper(octet_length(token)::text)",
            "coalesce(token, other)",
            "count(*)",
            "now()",
            "token::text[",
            "token::text]",
            "token::text[a]",
            "token[1]",
            "ARRAY[token]",
            "(token AS e)",
            "(SELECT token AS)",
            "(SELECT token ISNULL)",
            "(SELECT token notnull)",
            "(SELECT token FROM vaults)",
            "CASE WHEN true THEN token END",
            "vaults.",
            ".token",
            "(token",
            "token)",
            "CAST(token text)",
            "CAST(token AS text",
            "token::",
            "token /* open",
            "\"token",
            "a, b",
            "jsonb_build_object('a', token)",
        ] {
            assert_eq!(parse(sql), None, "{sql}");
        }
    }

    fn checks(attr: TokenStream, item: TokenStream) -> String {
        crate::model::expand(attr, item)
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// Redaction applies to what a visage presents: `#[derived]`, and not the
    /// SQL that stays in the database.
    #[test]
    fn redaction_is_checked_for_derived_sql_only() {
        let expanded = checks(
            quote! { table = "vaults", indexes(index(expr = "(email)")) },
            quote! {
                #[derived(name = copied, ty = "String", scopes = [public], sql = "email", rust = "String::new()")]
                pub struct Vault {
                    #[field(protected(sensitivity = "pii", rationale = "contact", redaction = "mask"))]
                    pub email: String,
                }
            },
        );
        assert_eq!(
            expanded.matches("storage_reads_redacted(").count(),
            1,
            "{expanded}"
        );
        assert!(!expanded.contains("storage_reads_encrypted"), "{expanded}");
    }

    /// The assertion is emitted for a table that can hold an encrypted
    /// column — the model declares one, or is a proxy — and for no other.
    #[test]
    fn checks_are_emitted_only_where_a_column_can_be_encrypted() {
        let plain = checks(
            quote! { table = "vaults" },
            quote! {
                #[derived(name = copied, ty = "String", scopes = [public], sql = "label", rust = "String::new()")]
                pub struct Vault { pub label: String }
            },
        );
        assert!(!plain.contains("storage_reads_encrypted"), "{plain}");

        let proxy = checks(
            quote! { table = "vaults", proxy_for = Vault },
            quote! {
                #[derived(name = copied, ty = "String", scopes = [public], sql = "LABEL", rust = "String::new()")]
                #[derived(name = size, ty = "i32", scopes = [public], sql = "length(label) + 1", rust = "0")]
                pub struct Labels { pub label: String }
            },
        );
        assert_eq!(
            proxy.matches("storage_reads_encrypted(").count(),
            1,
            "{proxy}"
        );
        assert!(
            proxy.contains(
                "<Labelsas::djogi::__private::StorageModel>::TABLE_COLUMNS,\
                 ::djogi::__private::StorageReference::Name(\"label\"),"
            ),
            "{proxy}"
        );
    }

    /// Changing the type of an encrypted column from its own stored bytes
    /// is what the statement does without `USING`.
    #[test]
    fn an_encrypted_column_may_convert_from_itself() {
        let encrypted = |using: &str| {
            checks(
                quote! { table = "vaults" },
                quote! {
                    pub struct Vault {
                        #[field(type_change_using = #using, protected(
                            sensitivity = "secret",
                            rationale = "encrypted token",
                            codec = "aes256_gcm_v1"
                        ))]
                        pub token: String,
                    }
                },
            )
            .contains("storage_reads_encrypted")
        };
        assert!(!encrypted("TOKEN::bytea"));
        assert!(encrypted("other_token"));
    }
}
