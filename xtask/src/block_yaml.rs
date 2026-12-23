//! A reader for the plain block-style YAML that the CI workflow and the
//! compose file are written in.
//!
//! A guard that asks "what is at this path of the file?" has to trust the
//! answer, and a line scanner that skips what it does not understand cannot
//! be trusted: YAML has several ways to write a mapping, a key or a scalar,
//! and a scanner that knows one of them reads a document that uses another
//! differently from the program that loads it. This reader therefore knows a
//! small subset and refuses everything else it meets while it walks a path,
//! naming the line and the construct, instead of skipping it or guessing.
//!
//! # The subset
//!
//! * Indentation is ASCII spaces. A tab where an entry starts is refused, and
//!   so is any character that cannot start a plain name, which includes every
//!   non-ASCII space.
//! * A mapping is a block mapping. Its entries are the lines at the
//!   indentation of its first line, and every deeper line belongs to the entry
//!   above it. A line at that indentation that is not an entry is refused,
//!   whatever it is: a sequence entry, a flow collection, a block scalar
//!   header, a stray scalar.
//! * An entry is `name:` followed by a blank (a space or a tab) or the end of
//!   the line. A name is plain (ASCII letters, digits, `_`, `-` and `.`), or
//!   quoted with single quotes, or quoted with double quotes that hold no
//!   escape sequence. The plain and the quoted spellings of a name are one key.
//!   Tags, anchors, aliases, explicit keys (`? `) and merge keys (`<<`) are
//!   refused, because each of them can hide or add a key.
//! * After the colon come blanks and then nothing, a comment, or a value. A
//!   comment is `#` after a blank. A value is a plain scalar, a quoted scalar
//!   or a flow collection that ends on its line, or the header of a block
//!   scalar. A quoted scalar or a flow collection that continues on a later
//!   line is refused, because a parser that does not check the indentation of
//!   the continuation reads the lines that follow as part of it. Tags, anchors
//!   and aliases on a value are refused.
//! * A document holds no markers (`---`, `...`) and no line break other than
//!   LF and CR LF.
//!
//! # What is read
//!
//! [`Document::root`] reads the mapping that makes up the document, and
//! [`Document::mapping_below`] reads the mapping that is the value of an
//! entry. Reading a mapping reads every line at its indentation, so a key
//! cannot hide: every spelling of a key the reader accepts is compared by name
//! ([`Mapping::get`] refuses a name that appears twice), and every spelling it
//! does not accept is refused when the mapping is read. A child must be a
//! block mapping; a flow mapping, a block scalar or a scalar where a mapping
//! is needed is refused.
//!
//! The lines below an entry that is not walked into are not read. They are the
//! value of that entry, and the reader needs only their indentation to know
//! where the value ends.
//!
//! [`Document::scalar_of`] reads the value of an entry that must be a
//! single-line plain or quoted scalar and refuses a value continued on the
//! next line.

use std::fmt;

/// Why the reader refuses to answer a question about a document.
///
/// Every variant but [`Reason::DuplicateKey`] names a construct the reader
/// does not support. A duplicate key is valid syntax with an ambiguous answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    /// A tab where an entry starts.
    TabInIndentation,
    /// `---` or `...` at the start of a line: more than one document.
    DocumentMarker,
    /// A line break other than LF and CR LF: a bare CR, NEL, LS or PS.
    UnsupportedLineBreak,
    /// `? ` where an entry starts.
    ExplicitKey,
    /// `<<` as a key.
    MergeKey,
    /// A tag, an anchor or an alias where a key starts.
    KeyProperty,
    /// A tag, an anchor or an alias where a value starts.
    ValueProperty,
    /// A `- ` entry at the indentation of a mapping's keys.
    SequenceEntry,
    /// A flow collection where block-style YAML is required.
    FlowCollection,
    /// A block scalar where a mapping or a single-line scalar is required.
    BlockScalar,
    /// A scalar where a block mapping is required.
    ScalarForMapping,
    /// A double-quoted key with an escape sequence, whose name cannot be read.
    EscapedKey,
    /// A double-quoted value with an escape sequence, which is not decoded.
    EscapedValue,
    /// A quoted scalar that does not end on its line.
    UnterminatedQuote,
    /// A flow collection that does not end on its line.
    UnterminatedFlow,
    /// Text other than a comment after a quoted scalar or a flow collection.
    TrailingText,
    /// A line at the indentation of a mapping's keys that is not an entry.
    NotAnEntry,
    /// A scalar that continues on the following line.
    ContinuedValue,
    /// A line indented more than the mapping around it and less than the
    /// mapping it follows.
    Misaligned,
    /// A key written more than once in the same mapping.
    DuplicateKey {
        /// The name of the key, as it was asked for.
        name: String,
        /// The line of the first entry with that name.
        first_line: usize,
    },
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TabInIndentation => {
                f.write_str("unsupported YAML: a tab in the indentation; indent with spaces")
            }
            Self::DocumentMarker => f.write_str(
                "unsupported YAML: a document marker (`---` or `...`); the file must hold one document",
            ),
            Self::UnsupportedLineBreak => f.write_str(
                "unsupported YAML: a line break other than LF and CR LF (a bare CR, NEL, LS or PS)",
            ),
            Self::ExplicitKey => f.write_str(
                "unsupported YAML: an explicit key (`? `); write the key as `name:`",
            ),
            Self::MergeKey => {
                f.write_str("unsupported YAML: a merge key (`<<`); write the entries out")
            }
            Self::KeyProperty => f.write_str(
                "unsupported YAML: a tag, an anchor or an alias on a key; write the key as a plain name",
            ),
            Self::ValueProperty => f.write_str(
                "unsupported YAML: a tag, an anchor or an alias on a value; write the value out",
            ),
            Self::SequenceEntry => f.write_str(
                "unsupported YAML: a sequence entry (`- `) where a `name: value` entry is required; indent a sequence below its key",
            ),
            Self::FlowCollection => f.write_str(
                "unsupported YAML: a flow collection (`{` or `[`) where block-style YAML is required",
            ),
            Self::BlockScalar => f.write_str(
                "unsupported YAML: a block scalar (`|` or `>`) where a block mapping or a single-line scalar is required",
            ),
            Self::ScalarForMapping => f.write_str(
                "unsupported YAML: a scalar where a block mapping is required; write the entries indented below the key",
            ),
            Self::EscapedKey => f.write_str(
                "unsupported YAML: a double-quoted key with an escape sequence, whose name cannot be read; write the key plainly",
            ),
            Self::EscapedValue => f.write_str(
                "unsupported YAML: a double-quoted value with an escape sequence, which is not decoded; write the value plainly",
            ),
            Self::UnterminatedQuote => {
                f.write_str("unsupported YAML: a quoted scalar that does not end on its line")
            }
            Self::UnterminatedFlow => {
                f.write_str("unsupported YAML: a flow collection that does not end on its line")
            }
            Self::TrailingText => f.write_str(
                "unsupported YAML: text after a quoted scalar or a flow collection that is not a comment",
            ),
            Self::NotAnEntry => f.write_str(
                "unsupported YAML: a line that is not a `name: value` entry; a name is plain (ASCII letters, digits, `_`, `-` and `.`) or quoted without escape sequences, and the colon is followed by a space, a tab or the end of the line",
            ),
            Self::ContinuedValue => f.write_str(
                "unsupported YAML: a value that continues on the following line; write it on the line of its key",
            ),
            Self::Misaligned => f.write_str(
                "unsupported YAML: indentation that matches no enclosing mapping",
            ),
            Self::DuplicateKey { name, first_line } => write!(
                f,
                "`{name}` is written more than once (first on line {first_line}); it must appear exactly once"
            ),
        }
    }
}

/// A refusal to answer, at one line of the document.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The 1-based number of the line the refusal is about.
    pub line: usize,
    /// What the reader refuses.
    pub reason: Reason,
}

impl Refusal {
    fn new(line: usize, reason: Reason) -> Self {
        Self { line, reason }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, f)
    }
}

/// A line of the document that carries content: not blank, not a comment.
#[derive(Clone, Copy, Debug)]
struct Line<'a> {
    /// The 1-based line number in the source.
    number: usize,
    /// The count of leading ASCII spaces.
    indent: usize,
    /// The line after those spaces, without its CR LF line ending. It can
    /// start with a tab.
    text: &'a str,
}

/// What follows the colon of an entry, on the entry's line.
#[derive(Debug)]
enum Value<'a> {
    /// Nothing, or a comment: the value, if any, is on the lines below.
    Empty,
    /// A plain scalar, without its trailing blanks and comment.
    Plain(&'a str),
    /// A single-quoted scalar, between its quotes.
    SingleQuoted(&'a str),
    /// A double-quoted scalar, between its quotes.
    DoubleQuoted {
        inner: &'a str,
        /// Whether the text holds a backslash, which opens an escape sequence.
        escaped: bool,
    },
    /// The header of a block scalar; its text is on the lines below.
    BlockScalar,
    /// A flow collection that ends on the line.
    Flow,
}

/// One entry of a mapping.
#[derive(Debug)]
pub struct Entry<'a> {
    /// The name of the key: the text itself for a plain key, the text between
    /// the quotes for a quoted one.
    pub name: &'a str,
    /// The 1-based number of the line the entry is written on.
    pub line: usize,
    /// The position of the entry's line among the document's lines.
    index: usize,
    /// The indentation of the mapping the entry belongs to.
    indent: usize,
    /// The value written after the colon.
    value: Value<'a>,
}

/// The entries of one block mapping.
#[derive(Debug)]
pub struct Mapping<'a> {
    entries: Vec<Entry<'a>>,
}

impl<'a> Mapping<'a> {
    /// Read the mapping made of `region`, whose first line is at position
    /// `base` among the document's lines.
    ///
    /// The first line of the region sets the indentation of the mapping. A
    /// line indented less than that is refused: it belongs to no enclosing
    /// mapping, because the region ends where the enclosing entry does.
    fn read(region: &[Line<'a>], base: usize) -> Result<Self, Refusal> {
        let Some(first) = region.first() else {
            return Ok(Self {
                entries: Vec::new(),
            });
        };
        let indent = first.indent;
        let mut entries = Vec::new();
        for (offset, line) in region.iter().enumerate() {
            if line.indent < indent {
                return Err(Refusal::new(line.number, Reason::Misaligned));
            }
            if line.indent > indent {
                continue;
            }
            let (name, rest) =
                read_entry(line.text).map_err(|reason| Refusal::new(line.number, reason))?;
            let value = read_value(rest).map_err(|reason| Refusal::new(line.number, reason))?;
            entries.push(Entry {
                name,
                line: line.number,
                index: base + offset,
                indent,
                value,
            });
        }
        Ok(Self { entries })
    }

    /// The entries of the mapping, in the order they are written.
    pub fn entries(&self) -> &[Entry<'a>] {
        &self.entries
    }

    /// The entry named `name`, if there is one.
    ///
    /// The plain and the quoted spellings of a name are one key. Refuses a
    /// name written more than once, so that neither the first nor the last
    /// value is taken for the answer.
    pub fn get(&self, name: &str) -> Result<Option<&Entry<'a>>, Refusal> {
        let mut matching = self.entries.iter().filter(|entry| entry.name == name);
        let first = matching.next();
        if let (Some(first), Some(second)) = (first, matching.next()) {
            return Err(Refusal::new(
                second.line,
                Reason::DuplicateKey {
                    name: name.to_string(),
                    first_line: first.line,
                },
            ));
        }
        Ok(first)
    }
}

/// A document split into the lines that carry content.
#[derive(Debug)]
pub struct Document<'a> {
    lines: Vec<Line<'a>>,
}

impl<'a> Document<'a> {
    /// Split `source` into lines and check what holds for the whole document.
    ///
    /// Refuses a line break other than LF and CR LF anywhere, comments
    /// included, because a loader that reads it as a line break reads the text
    /// after it as a line of its own; and refuses a document marker.
    pub fn parse(source: &'a str) -> Result<Self, Refusal> {
        let mut lines = Vec::new();
        for (index, raw) in source.split('\n').enumerate() {
            let number = index + 1;
            // One trailing CR belongs to a CR LF line ending. Any other CR is
            // a line break of its own.
            let raw = raw.strip_suffix('\r').unwrap_or(raw);
            if raw.contains(['\r', '\u{85}', '\u{2028}', '\u{2029}']) {
                return Err(Refusal::new(number, Reason::UnsupportedLineBreak));
            }
            let indent = raw.bytes().take_while(|&byte| byte == b' ').count();
            let text = &raw[indent..];
            let content = skip_blanks(text);
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            if indent == 0 && is_document_marker(text) {
                return Err(Refusal::new(number, Reason::DocumentMarker));
            }
            lines.push(Line {
                number,
                indent,
                text,
            });
        }
        Ok(Self { lines })
    }

    /// The mapping that makes up the document. Empty when the document has no
    /// content.
    pub fn root(&self) -> Result<Mapping<'a>, Refusal> {
        Mapping::read(&self.lines, 0)
    }

    /// The lines that belong to the value of `entry`: the lines that follow
    /// it and are indented more than it.
    fn beneath(&self, entry: &Entry<'a>) -> &[Line<'a>] {
        let after = self.lines.get(entry.index + 1..).unwrap_or_default();
        let len = after
            .iter()
            .take_while(|line| line.indent > entry.indent)
            .count();
        &after[..len]
    }

    /// The mapping that is the value of `entry`. Empty when the entry has no
    /// value.
    ///
    /// Refuses a value that is not a block mapping: a scalar, a flow
    /// collection or a block scalar written after the colon, and anything but
    /// a `name: value` entry on the first line below.
    pub fn mapping_below(&self, entry: &Entry<'a>) -> Result<Mapping<'a>, Refusal> {
        let reason = match entry.value {
            Value::Empty => {
                return Mapping::read(self.beneath(entry), entry.index + 1);
            }
            Value::Plain(_) | Value::SingleQuoted(_) | Value::DoubleQuoted { .. } => {
                Reason::ScalarForMapping
            }
            Value::BlockScalar => Reason::BlockScalar,
            Value::Flow => Reason::FlowCollection,
        };
        Err(Refusal::new(entry.line, reason))
    }

    /// The value of `entry` as the text of a single-line scalar. `None` when
    /// the entry has no value.
    ///
    /// Refuses a value that is not a plain or simply quoted scalar written on
    /// the line of its key: a flow collection, a block scalar, a double-quoted
    /// scalar with an escape sequence, and any text indented below the entry,
    /// which YAML folds into the scalar.
    pub fn scalar_of(&self, entry: &Entry<'a>) -> Result<Option<String>, Refusal> {
        let below = self.beneath(entry).first();
        let text = match &entry.value {
            Value::Empty => {
                return match below {
                    Some(line) => Err(Refusal::new(line.number, Reason::ContinuedValue)),
                    None => Ok(None),
                };
            }
            Value::Plain(text) => (*text).to_string(),
            Value::SingleQuoted(inner) => inner.replace("''", "'"),
            Value::DoubleQuoted {
                inner,
                escaped: false,
            } => (*inner).to_string(),
            Value::DoubleQuoted { escaped: true, .. } => {
                return Err(Refusal::new(entry.line, Reason::EscapedValue));
            }
            Value::BlockScalar => return Err(Refusal::new(entry.line, Reason::BlockScalar)),
            Value::Flow => return Err(Refusal::new(entry.line, Reason::FlowCollection)),
        };
        match below {
            Some(line) => Err(Refusal::new(line.number, Reason::ContinuedValue)),
            None => Ok(Some(text)),
        }
    }
}

/// A space or a tab: the separation YAML allows inside a line.
const fn is_blank(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

/// A byte a plain name is made of.
const fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

/// `text` without its leading spaces and tabs. Only those two characters
/// count as blank: Unicode spaces are text.
fn skip_blanks(text: &str) -> &str {
    text.trim_start_matches([' ', '\t'])
}

/// Whether the byte at `at` is a blank, or the line ends there.
fn blank_or_end(bytes: &[u8], at: usize) -> bool {
    bytes.get(at).is_none_or(|&byte| is_blank(byte))
}

/// Whether `text`, at the start of a line, is `---` or `...` on its own or
/// followed by a blank.
fn is_document_marker(text: &str) -> bool {
    ["---", "..."].iter().any(|marker| {
        text.strip_prefix(marker)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    })
}

/// Whether `text` is `<<` and then a colon that ends the key.
fn is_merge_key(text: &str) -> bool {
    text.strip_prefix("<<")
        .map(skip_blanks)
        .and_then(|after| after.strip_prefix(':'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// Split the line of an entry into its key name and the text after its colon.
///
/// The text after the colon is empty or starts with a blank.
fn read_entry(text: &str) -> Result<(&str, &str), Reason> {
    let bytes = text.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(Reason::NotAnEntry);
    };
    match first {
        b'\t' => return Err(Reason::TabInIndentation),
        b'-' if blank_or_end(bytes, 1) => return Err(Reason::SequenceEntry),
        b'?' if blank_or_end(bytes, 1) => return Err(Reason::ExplicitKey),
        b'!' | b'&' | b'*' => return Err(Reason::KeyProperty),
        b'{' | b'[' => return Err(Reason::FlowCollection),
        b'|' | b'>' => return Err(Reason::BlockScalar),
        b'"' | b'\'' => return read_quoted_key(text),
        b'<' if is_merge_key(text) => return Err(Reason::MergeKey),
        _ => {}
    }
    let name_len = bytes.iter().take_while(|&&byte| is_name_byte(byte)).count();
    if name_len == 0 {
        return Err(Reason::NotAnEntry);
    }
    let (name, after_name) = text.split_at(name_len);
    split_at_colon(name, after_name)
}

/// A quoted key: single quotes, or double quotes without an escape sequence.
fn read_quoted_key(text: &str) -> Result<(&str, &str), Reason> {
    let end = quoted_end(text.as_bytes(), 0).ok_or(Reason::UnterminatedQuote)?;
    let name = &text[1..end];
    if text.starts_with('"') && name.contains('\\') {
        return Err(Reason::EscapedKey);
    }
    split_at_colon(name, &text[end + 1..])
}

/// `after_key` is the text after a key: blanks, the colon, and then a blank or
/// the end of the line.
fn split_at_colon<'a>(name: &'a str, after_key: &'a str) -> Result<(&'a str, &'a str), Reason> {
    let rest = skip_blanks(after_key)
        .strip_prefix(':')
        .ok_or(Reason::NotAnEntry)?;
    if rest.is_empty() || rest.starts_with([' ', '\t']) {
        Ok((name, rest))
    } else {
        Err(Reason::NotAnEntry)
    }
}

/// The position of the quote that closes the quoted scalar opened at `open`,
/// if it closes in `bytes`.
///
/// A backslash escapes the next byte in a double-quoted scalar, and a doubled
/// quote is one literal quote in a single-quoted scalar.
fn quoted_end(bytes: &[u8], open: usize) -> Option<usize> {
    let quote = *bytes.get(open)?;
    let mut index = open + 1;
    loop {
        match *bytes.get(index)? {
            b'\\' if quote == b'"' => index += 2,
            byte if byte == quote => {
                if quote == b'\'' && bytes.get(index + 1) == Some(&b'\'') {
                    index += 2;
                } else {
                    return Some(index);
                }
            }
            _ => index += 1,
        }
    }
}

/// The length of the flow collection `text` starts with, if it ends on the
/// line.
///
/// Every quote inside is read as the start of a quoted scalar, which can only
/// make the reader refuse more.
fn flow_collection_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                // A closer ends the scan when it closes the outermost opener, so
                // it always finds an open one unless the text did not start with an
                // opener; refuse that instead of underflowing.
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            b'"' | b'\'' => index = quoted_end(bytes, index)?,
            // A comment inside a flow collection swallows the rest of the line.
            b'#' if index > 0 && is_blank(bytes[index - 1]) => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

/// Only blanks, or blanks and a comment, may follow a quoted scalar or a flow
/// collection on its line.
fn ensure_line_ends(tail: &str) -> Result<(), Reason> {
    let rest = skip_blanks(tail);
    // A comment needs a blank in front of its `#`.
    if rest.is_empty() || (rest.starts_with('#') && rest.len() < tail.len()) {
        Ok(())
    } else {
        Err(Reason::TrailingText)
    }
}

/// A plain scalar ends at the first `#` that follows a blank, and its trailing
/// blanks are not part of it.
fn plain_text(text: &str) -> &str {
    let bytes = text.as_bytes();
    let end = (1..bytes.len())
        .find(|&index| bytes[index] == b'#' && is_blank(bytes[index - 1]))
        .unwrap_or(bytes.len());
    text[..end].trim_end_matches([' ', '\t'])
}

/// A quoted scalar that starts `text`, and nothing but a comment after it.
fn read_quoted_value(text: &str) -> Result<Value<'_>, Reason> {
    let end = quoted_end(text.as_bytes(), 0).ok_or(Reason::UnterminatedQuote)?;
    ensure_line_ends(&text[end + 1..])?;
    let inner = &text[1..end];
    Ok(if text.starts_with('"') {
        Value::DoubleQuoted {
            inner,
            escaped: inner.contains('\\'),
        }
    } else {
        Value::SingleQuoted(inner)
    })
}

/// Classify what follows the colon of an entry, which is empty or starts with
/// a blank.
fn read_value(rest: &str) -> Result<Value<'_>, Reason> {
    let after = skip_blanks(rest);
    match after.as_bytes().first() {
        // `rest` starts with a blank, so a `#` that opens `after` is a comment.
        None | Some(b'#') => Ok(Value::Empty),
        Some(b'"' | b'\'') => read_quoted_value(after),
        Some(b'|' | b'>') => Ok(Value::BlockScalar),
        Some(b'{' | b'[') => {
            let end = flow_collection_len(after).ok_or(Reason::UnterminatedFlow)?;
            ensure_line_ends(&after[end..])?;
            Ok(Value::Flow)
        }
        Some(b'&' | b'*' | b'!') => Err(Reason::ValueProperty),
        Some(_) => Ok(Value::Plain(plain_text(after))),
    }
}

#[cfg(test)]
mod tests {
    use super::{Document, Reason, Refusal};

    /// Walk `path` from the root, through mappings, and read the scalar at its
    /// end. `None` when a name on the path is absent.
    fn scalar_at(source: &str, path: &[&str]) -> Result<Option<String>, Refusal> {
        let document = Document::parse(source)?;
        let mut mapping = document.root()?;
        let Some((last, parents)) = path.split_last() else {
            return Ok(None);
        };
        for name in parents {
            let Some(entry) = mapping.get(name)? else {
                return Ok(None);
            };
            mapping = document.mapping_below(entry)?;
        }
        let Some(entry) = mapping.get(last)? else {
            return Ok(None);
        };
        document.scalar_of(entry)
    }

    /// What a walk refused: the line and the reason.
    fn refused(source: &str, path: &[&str]) -> (usize, Reason) {
        match scalar_at(source, path) {
            Err(refusal) => (refusal.line, refusal.reason),
            Ok(answer) => panic!("expected a refusal, read {answer:?} from {source:?}"),
        }
    }

    fn some(text: &str) -> Result<Option<String>, Refusal> {
        Ok(Some(text.to_string()))
    }

    #[test]
    fn walks_nesting_and_ignores_comments_blank_lines_and_siblings() {
        let source = "\
# leading comment
jobs:
  other:
    services:
      postgres:
        image: other/image:1
      nested:
        postgres:
          image: nested/image:3
  test:
    # comment between entries

# a comment at column zero never closes the block around it
    services: # inline comment after a key
      cache:
        image: cache/image:1
      postgres:
        image: wanted/image:2   # trailing comment
        ports:
          - 5432:5432
";
        let image = |job: &str, service: &str| {
            scalar_at(source, &["jobs", job, "services", service, "image"])
        };
        assert_eq!(image("test", "postgres"), some("wanted/image:2"));
        assert_eq!(image("test", "cache"), some("cache/image:1"));
        assert_eq!(image("other", "postgres"), some("other/image:1"));
        // A key of the same name nested deeper in a sibling is not a child.
        assert_eq!(
            scalar_at(
                source,
                &["jobs", "other", "services", "nested", "postgres", "image"]
            ),
            some("nested/image:3")
        );
        assert_eq!(image("absent", "postgres"), Ok(None));
        assert_eq!(image("test", "absent"), Ok(None));
        // The empty path names nothing.
        assert_eq!(scalar_at(source, &[]), Ok(None));
    }

    #[test]
    fn crlf_line_endings_read_like_lf() {
        let source =
            "services:\r\n  postgres:\r\n    image: a # note\r\n    ports:\r\n      - 1:1\r\n";
        assert_eq!(
            scalar_at(source, &["services", "postgres", "image"]),
            some("a")
        );
    }

    #[test]
    fn a_document_without_content_has_an_empty_root() {
        for source in ["", "\n\n", "# only a comment\n", "   \n\t\n"] {
            let root = Document::parse(source).and_then(|document| document.root());
            let root = root.unwrap_or_else(|refusal| panic!("{source:?}: {refusal:?}"));
            assert!(root.entries.is_empty(), "{source:?}");
        }
    }

    #[test]
    fn line_breaks_other_than_lf_and_crlf_are_refused_even_in_comments() {
        for (source, line) in [
            ("a: 1\rb: 2\n", 1),
            ("a: 1\n# note\rimage: x\n", 2),
            ("a: 1\n# note\u{85}image: x\n", 2),
            ("a: 1\nb: 2\u{2028}image: x\n", 2),
            ("a: 1\n\n# note\u{2029}image: x\n", 3),
        ] {
            let refusal = Document::parse(source).expect_err(source);
            assert_eq!(
                (refusal.line, refusal.reason),
                (line, Reason::UnsupportedLineBreak),
                "{source:?}"
            );
        }
    }

    #[test]
    fn document_markers_are_refused() {
        for source in [
            "---\na: 1\n",
            "a: 1\n---\nb: 2\n",
            "a: 1\n...\n",
            "--- # c\na: 1\n",
        ] {
            let refusal = Document::parse(source).expect_err(source);
            assert_eq!(refusal.reason, Reason::DocumentMarker, "{source:?}");
        }
        // Only a marker on its own or followed by a blank is a marker; indented
        // dashes and longer words are text.
        assert!(Document::parse("a:\n  ---\n  ...\n").is_ok());
        let document = Document::parse("---x: 1\n...y: 2\n").expect("not markers");
        let root = document.root().expect("both lines are entries");
        let names: Vec<&str> = root.entries.iter().map(|entry| entry.name).collect();
        assert_eq!(names, ["---x", "...y"]);
    }

    #[test]
    fn plain_and_quoted_spellings_of_a_name_are_one_key() {
        let path = ["services", "postgres", "image"];
        let spellings = [
            "image:",
            "\"image\":",
            "'image':",
            "image :",
            "\"image\" :",
            "'image' :",
            "image\t:",
        ];
        // Written twice in any combination, the first value must not win.
        for first in spellings {
            for second in spellings {
                let source = format!("services:\n  postgres:\n    {first} a\n    {second} b\n");
                let (line, reason) = refused(&source, &path);
                assert_eq!(
                    (line, reason),
                    (
                        4,
                        Reason::DuplicateKey {
                            name: "image".to_string(),
                            first_line: 3
                        }
                    ),
                    "{first} then {second}"
                );
            }
        }
        // Written once, every spelling is the key with its value.
        for spelling in spellings {
            let source = format!("services:\n  postgres:\n    {spelling} a\n");
            assert_eq!(scalar_at(&source, &path), some("a"), "{spelling}");
        }
        // A parent on the path may be the repeated key, with entries between
        // its two spellings.
        let parent = "services:\n  postgres:\n    image: a\n  cache:\n    image: a\n  \"postgres\":\n    image: a\n";
        let (line, reason) = refused(parent, &path);
        assert_eq!(line, 6);
        assert!(matches!(reason, Reason::DuplicateKey { .. }), "{reason:?}");
        // The same key name under different parents is not a repeat.
        let apart = "services:\n  postgres:\n    image: a\n  cache:\n    image: b\n";
        assert_eq!(scalar_at(apart, &path), some("a"));
    }

    #[test]
    fn a_tab_after_the_colon_still_separates_a_second_image() {
        let source = "services:\n  postgres:\n    image: a\n    image:\tb\n";
        let (line, reason) = refused(source, &["services", "postgres", "image"]);
        assert_eq!(line, 4);
        assert!(matches!(reason, Reason::DuplicateKey { .. }), "{reason:?}");
    }

    #[test]
    fn other_names_stay_other_keys_quoted_or_not() {
        let path = ["services", "postgres", "image"];
        let others = "services:\n  postgres:\n    image: a\n    \"image-tag\": b\n    'image2': c\n    \"image tag\": d\n    'image:': e\n    'it''s': f\n";
        assert_eq!(scalar_at(others, &path), some("a"));
    }

    #[test]
    fn a_double_quoted_key_with_an_escape_sequence_is_refused_but_single_quotes_have_none() {
        let path = ["services", "postgres", "image"];
        for spelling in [
            "\"i\\x6dage\":",
            "\"\\u0069mage\":",
            "\"a\\tb\" :",
            "\"a\\\"b\":",
        ] {
            let source = format!("services:\n  postgres:\n    image: a\n    {spelling} b\n");
            assert_eq!(
                refused(&source, &path),
                (4, Reason::EscapedKey),
                "{spelling}"
            );
        }
        // The backslash is part of the name in single quotes, which is not
        // `image`.
        let single = "services:\n  postgres:\n    image: a\n    'i\\x6dage': b\n";
        assert_eq!(scalar_at(single, &path), some("a"));
    }

    #[test]
    fn a_line_that_is_not_an_entry_is_refused_with_the_construct() {
        for (line, reason) in [
            ("[a, b]", Reason::FlowCollection),
            ("{a: b}", Reason::FlowCollection),
            ("| x", Reason::BlockScalar),
            (">-", Reason::BlockScalar),
            ("- a", Reason::SequenceEntry),
            ("-", Reason::SequenceEntry),
            ("? a", Reason::ExplicitKey),
            ("?", Reason::ExplicitKey),
            ("!!str a: b", Reason::KeyProperty),
            ("!tag a: b", Reason::KeyProperty),
            ("&anchor a: b", Reason::KeyProperty),
            ("*alias: b", Reason::KeyProperty),
            ("<<: *a", Reason::MergeKey),
            ("<< : *a", Reason::MergeKey),
            ("<<:\t*a", Reason::MergeKey),
            ("\ta: b", Reason::TabInIndentation),
            ("stray text", Reason::NotAnEntry),
            ("a b: c", Reason::NotAnEntry),
            ("a:b: c", Reason::NotAnEntry),
            ("a:b", Reason::NotAnEntry),
            ("a #b: c", Reason::NotAnEntry),
            ("a", Reason::NotAnEntry),
            (": a", Reason::NotAnEntry),
            ("\u{a0}a: b", Reason::NotAnEntry),
            ("a\u{a0}: b", Reason::NotAnEntry),
            ("a:\u{a0}b", Reason::NotAnEntry),
            ("\u{e9}: b", Reason::NotAnEntry),
            ("\u{feff}a: b", Reason::NotAnEntry),
            ("~: b", Reason::NotAnEntry),
            ("%YAML 1.2", Reason::NotAnEntry),
            ("?a: b", Reason::NotAnEntry),
            ("<a: b", Reason::NotAnEntry),
            ("<<a: b", Reason::NotAnEntry),
            ("\"a\" b: c", Reason::NotAnEntry),
            ("'a'b: c", Reason::NotAnEntry),
            ("\"a\"", Reason::NotAnEntry),
            ("\"unterminated: a", Reason::UnterminatedQuote),
            ("'unterminated: a", Reason::UnterminatedQuote),
            ("\"a\\\": b", Reason::UnterminatedQuote),
        ] {
            let source = format!("ok: 1\n{line}\n");
            let refusal = Document::parse(&source)
                .and_then(|document| document.root())
                .expect_err(&source);
            assert_eq!((refusal.line, refusal.reason), (2, reason), "{line:?}");
        }
    }

    #[test]
    fn names_that_look_like_other_syntax_but_are_not_are_entries() {
        let source =
            "-odd-key: 1\n.dot.name: 2\n_under: 3\nCamel-Case9: 4\n'it''s': 5\n\"two words\": 6\n";
        let document = Document::parse(source).expect("parses");
        let root = document.root().expect("every line is an entry");
        let names: Vec<&str> = root.entries.iter().map(|entry| entry.name).collect();
        assert_eq!(
            names,
            [
                "-odd-key",
                ".dot.name",
                "_under",
                "Camel-Case9",
                "it''s",
                "two words"
            ]
        );
    }

    #[test]
    fn every_line_at_the_indentation_of_a_mapping_must_be_an_entry() {
        // The mapping is read as a whole: a stray line after the entry that is
        // asked for is refused as well.
        let source = "services:\n  postgres:\n    image: a\n    stray\n";
        assert_eq!(
            refused(source, &["services", "postgres", "image"]),
            (4, Reason::NotAnEntry)
        );
    }

    #[test]
    fn values_are_plain_quoted_or_empty() {
        let path = ["k"];
        for (written, expected) in [
            ("abc", Some("abc")),
            ("abc  ", Some("abc")),
            ("abc\t", Some("abc")),
            ("abc # comment", Some("abc")),
            ("abc\t# comment", Some("abc")),
            ("abc#not-a-comment", Some("abc#not-a-comment")),
            ("a b  c", Some("a b  c")),
            ("a:b", Some("a:b")),
            ("${{ !env.ACT }}", Some("${{ !env.ACT }}")),
            ("\"abc\"", Some("abc")),
            ("'abc'", Some("abc")),
            ("'it''s'", Some("it's")),
            ("\"abc\" # comment", Some("abc")),
            ("\"abc\"\t# comment", Some("abc")),
            ("'abc' # comment", Some("abc")),
            ("\"\"", Some("")),
            ("", None),
            ("   ", None),
            ("# only a comment", None),
            ("\t# only a comment", None),
        ] {
            let source = format!("k: {written}\n");
            assert_eq!(
                scalar_at(&source, &path),
                Ok(expected.map(str::to_string)),
                "value written as {written:?}"
            );
        }
        // Unicode spaces are text, not blanks: nothing is trimmed.
        assert_eq!(scalar_at("k: a\u{a0}\n", &path), some("a\u{a0}"));
        // A tab separates the colon from the value.
        assert_eq!(scalar_at("k:\ta\n", &path), some("a"));
    }

    #[test]
    fn a_quoted_value_must_end_on_its_line_and_be_followed_by_nothing_but_a_comment() {
        for (written, reason) in [
            ("\"abc", Reason::UnterminatedQuote),
            ("'abc", Reason::UnterminatedQuote),
            ("\"abc\\\"", Reason::UnterminatedQuote),
            ("\"abc\\", Reason::UnterminatedQuote),
            ("\"abc\"#c", Reason::TrailingText),
            ("\"abc\" x", Reason::TrailingText),
            ("'abc' 'def'", Reason::TrailingText),
        ] {
            let source = format!("k: {written}\n");
            assert_eq!(refused(&source, &["k"]), (1, reason), "{written:?}");
        }
    }

    #[test]
    fn escape_sequences_in_a_double_quoted_value_are_not_decoded() {
        assert_eq!(
            refused("k: \"a\\x37\"\n", &["k"]),
            (1, Reason::EscapedValue)
        );
        assert_eq!(
            refused("k: \"a\\\"b\"\n", &["k"]),
            (1, Reason::EscapedValue)
        );
        // A backslash is an ordinary character in single quotes and plain text.
        assert_eq!(scalar_at("k: 'a\\x37'\n", &["k"]), some("a\\x37"));
        assert_eq!(scalar_at("k: a\\x37\n", &["k"]), some("a\\x37"));
    }

    #[test]
    fn tags_anchors_and_aliases_on_a_value_are_refused_for_every_entry() {
        // The sibling is refused too: any entry of a mapping that is read.
        for written in ["&a x", "*a", "!!str x", "!tag", "&a", "&a [x]"] {
            let source = format!("first: 1\nk: {written}\nlast: 2\n");
            assert_eq!(
                refused(&source, &["last"]),
                (2, Reason::ValueProperty),
                "{written:?}"
            );
        }
    }

    #[test]
    fn flow_collections_must_end_on_their_line_and_are_not_scalars() {
        for written in [
            "[a, b]",
            "{a: b}",
            "[]",
            "{}",
            "[a, [b, c], {d: e}]",
            "[a, \"b]\"]",
            "[a, 'b}']",
            "{a: \"x # y\"}",
            "[a, b] # comment",
            "[a, b]\t# comment",
        ] {
            let source = format!("k: {written}\nnext: 1\n");
            assert_eq!(scalar_at(&source, &["next"]), some("1"), "{written:?}");
            assert_eq!(refused(&source, &["k"]), (1, Reason::FlowCollection));
        }
        for (written, reason) in [
            ("[a, b", Reason::UnterminatedFlow),
            ("{a: [b, c}", Reason::UnterminatedFlow),
            ("{", Reason::UnterminatedFlow),
            ("[a, \"b]", Reason::UnterminatedFlow),
            ("[a, b # ]", Reason::UnterminatedFlow),
            ("[a] x", Reason::TrailingText),
            ("[a]#c", Reason::TrailingText),
            ("{a: b} {c: d}", Reason::TrailingText),
        ] {
            let source = format!("k: {written}\n");
            assert_eq!(refused(&source, &["next"]), (1, reason), "{written:?}");
        }
    }

    #[test]
    fn a_flow_scan_that_does_not_start_at_an_opener_finds_no_collection() {
        // `read_value` only calls the scan on `{` or `[`; started anywhere
        // else, a closer has nothing to close and must not end a collection.
        assert_eq!(super::flow_collection_len("a]"), None);
        assert_eq!(super::flow_collection_len("}"), None);
        assert_eq!(super::flow_collection_len("[a]"), Some(3));
        assert_eq!(super::flow_collection_len("[a] [b]"), Some(3));
    }

    #[test]
    fn block_scalars_are_accepted_as_siblings_and_their_text_is_not_read() {
        let source = "\
services:
  postgres:
    options: >-
      image: not-an-entry
      \tTabs and \u{a0} odd text are text here
    run: |
      services:
        postgres:
          image: also-text
    image: wanted
";
        assert_eq!(
            scalar_at(source, &["services", "postgres", "image"]),
            some("wanted")
        );
        assert_eq!(
            refused(source, &["services", "postgres", "options"]),
            (3, Reason::BlockScalar)
        );
        for header in [
            "|",
            ">",
            "|-",
            ">+",
            "|2",
            ">-1",
            "|\t# comment",
            "> # comment",
        ] {
            let source = format!("k: {header}\n  text\nnext: 1\n");
            assert_eq!(scalar_at(&source, &["next"]), some("1"), "{header:?}");
        }
    }

    #[test]
    fn the_value_below_a_walked_entry_must_be_a_block_mapping() {
        let image = ["services", "postgres", "image"];
        for (below, reason) in [
            ("    { image: x }\n", Reason::FlowCollection),
            ("    [image, x]\n", Reason::FlowCollection),
            ("    |\n    image: a\n", Reason::BlockScalar),
            ("    >-\n    image: a\n", Reason::BlockScalar),
            ("    |2\n    image: a\n", Reason::BlockScalar),
            ("    - image: a\n", Reason::SequenceEntry),
            ("    plain text\n    image: a\n", Reason::NotAnEntry),
            ("    ? image\n    : a\n", Reason::ExplicitKey),
            ("    !!map\n    image: a\n", Reason::KeyProperty),
            ("    &anchor\n    image: a\n", Reason::KeyProperty),
        ] {
            let source = format!("services:\n  postgres:\n{below}");
            assert_eq!(refused(&source, &image), (3, reason), "{below:?}");
        }
        // A flow mapping opened on the line below the key: the line that looks
        // like the image is an inner entry, not the service's.
        let nested = "services:\n  postgres:\n    { image: 'postgres:17', environment: {\n    image: 'postgis/postgis:19-3.7'\n    } }\n";
        assert_eq!(refused(nested, &image), (3, Reason::FlowCollection));
    }

    #[test]
    fn a_walked_entry_that_holds_a_value_is_not_a_mapping() {
        let image = ["services", "postgres", "image"];
        for (written, reason) in [
            ("postgis/postgis:19-3.7", Reason::ScalarForMapping),
            ("\"postgis/postgis:19-3.7\"", Reason::ScalarForMapping),
            ("'postgis/postgis:19-3.7'", Reason::ScalarForMapping),
            ("~", Reason::ScalarForMapping),
            ("{image: postgis/postgis:19-3.7}", Reason::FlowCollection),
            ("[image]", Reason::FlowCollection),
            ("|", Reason::BlockScalar),
            (">-", Reason::BlockScalar),
        ] {
            let source = format!("services:\n  postgres: {written}\n    image: a\n");
            assert_eq!(refused(&source, &image), (2, reason), "{written:?}");
        }
    }

    #[test]
    fn an_entry_without_a_value_has_an_empty_mapping_and_no_scalar() {
        let image = ["services", "postgres", "image"];
        assert_eq!(scalar_at("services:\n  postgres:\n", &image), Ok(None));
        assert_eq!(
            scalar_at("services:\n  postgres: # nothing\nvolumes:\n", &image),
            Ok(None)
        );
        assert_eq!(scalar_at("services:\n", &image), Ok(None));
        assert_eq!(
            scalar_at("services:\n  postgres:\n    image:\n", &image),
            Ok(None)
        );
        // A scalar read from an entry with a mapping below it is refused.
        assert_eq!(
            refused("services:\n  postgres:\n    image:\n      id: a\n", &image),
            (4, Reason::ContinuedValue)
        );
    }

    #[test]
    fn a_mapping_ends_at_the_first_line_that_is_not_deeper() {
        let image = ["jobs", "test", "services", "postgres", "image"];
        // Whatever ordinary spelling the next job uses, it closes the block
        // before it: the image below belongs to the sibling, never to `test`.
        for sibling in [
            "\"quoted-sibling\":",
            "'single-quoted':",
            "\"quoted sibling with spaces\":",
            "other-job:",
        ] {
            let source = format!(
                "jobs:\n  test:\n    services:\n      postgres:\n        ports:\n          - 5432:5432\n  {sibling}\n    services:\n      postgres:\n        image: wanted/image:1\n"
            );
            assert_eq!(scalar_at(&source, &image), Ok(None), "sibling {sibling}");
        }
        // A sibling written with syntax the reader does not read is refused
        // where the mapping around it is read: it can neither close the block
        // quietly nor pass for part of it.
        for (sibling, reason) in [
            ("&shared anchored-sibling:", Reason::KeyProperty),
            ("{flow-key: x}: value", Reason::FlowCollection),
            ("? complex-key", Reason::ExplicitKey),
            ("<<: *merged", Reason::MergeKey),
        ] {
            let source = format!(
                "jobs:\n  test:\n    services:\n      postgres:\n        ports:\n          - 5432:5432\n  {sibling}\n    services:\n      postgres:\n        image: wanted/image:1\n"
            );
            assert_eq!(refused(&source, &image), (7, reason), "sibling {sibling}");
        }
    }

    #[test]
    fn sequences_are_not_mappings_and_are_not_descended_into() {
        let source = "\
jobs:
  test:
    steps:
      - name: a sequence indented under its key
        with:
          image: sequence/image:1
    image: wanted
";
        assert_eq!(
            scalar_at(source, &["jobs", "test", "image"]),
            some("wanted")
        );
        assert_eq!(
            refused(source, &["jobs", "test", "steps", "with", "image"]),
            (4, Reason::SequenceEntry)
        );
        // A sequence written at the indentation of its key is not skipped
        // either: the line is not an entry of the mapping it is in.
        let flush = "jobs:\n  test:\n    steps:\n    - name: x\n      with:\n        image: y\n";
        assert_eq!(
            refused(flush, &["jobs", "test", "steps"]),
            (4, Reason::SequenceEntry)
        );
    }

    #[test]
    fn a_line_between_two_indentations_is_refused() {
        // `b` belongs to `a`, so it sets the indentation of `a`'s mapping. A
        // line indented less than `b` but more than `a` fits neither.
        let source = "a:\n      b: 1\n    c: 2\n";
        assert_eq!(refused(source, &["a", "c"]), (3, Reason::Misaligned));
        // The first line of the document sets the indentation of the root.
        let root = "  a: 1\nb: 2\n";
        assert_eq!(refused(root, &["a"]), (2, Reason::Misaligned));
        assert_eq!(scalar_at("  a: 1\n  b: 2\n", &["b"]), some("2"));
    }

    #[test]
    fn the_text_below_an_entry_that_is_not_walked_into_is_not_read() {
        // Only the indentation of these lines matters.
        let source = "\
a:
  \"never closed
  \t# tabs and \u{a0} odd text
  - - [
b: found
";
        assert_eq!(scalar_at(source, &["b"]), some("found"));
    }

    #[test]
    fn a_scalar_continued_below_its_key_is_refused() {
        let path = ["services", "postgres", "image"];
        for (below, line) in [
            ("      more\n", 4),
            ("      # a comment does not end the value\n      more\n", 5),
            ("\n      more\n", 5),
            ("      more\n      and more\n", 4),
        ] {
            let source = format!("services:\n  postgres:\n    image: a\n{below}");
            assert_eq!(
                refused(&source, &path),
                (line, Reason::ContinuedValue),
                "{below:?}"
            );
        }
        // The value on the line below its key is a continuation of nothing.
        assert_eq!(
            refused("services:\n  postgres:\n    image:\n      a\n", &path),
            (4, Reason::ContinuedValue)
        );
        // A comment alone below the value continues nothing.
        assert_eq!(
            scalar_at(
                "services:\n  postgres:\n    image: a\n      # note\n",
                &path
            ),
            some("a")
        );
        // A sibling at the indentation of the key does not continue the value.
        assert_eq!(
            scalar_at(
                "services:\n  postgres:\n    image: a\n    ports: b\n",
                &path
            ),
            some("a")
        );
    }

    #[test]
    fn the_indentation_of_an_entry_is_ascii_spaces_only() {
        let path = ["services", "postgres", "image"];
        // A tab at the start of the line is not indentation at all: the line
        // is a top-level one, and it starts with a tab.
        assert_eq!(
            refused("services:\n  postgres:\n    image: a\n\timage: b\n", &path),
            (4, Reason::TabInIndentation)
        );
        // Four spaces then a tab: the line is at the indentation of the keys
        // and the tab does not continue it.
        assert_eq!(
            refused(
                "services:\n  postgres:\n    image: a\n    \timage: b\n",
                &path
            ),
            (4, Reason::TabInIndentation)
        );
        // Non-breaking spaces are not indentation: the line starts at column
        // zero and is text there.
        let nbsp = "\u{a0}".repeat(4);
        let source = format!("services:\n  postgres:\n    image: a\n{nbsp}image: b\n");
        assert_eq!(refused(&source, &path), (4, Reason::NotAnEntry));
        // Spaces then non-breaking spaces: still at the indentation of the
        // keys, and not an entry.
        let source = format!("services:\n  postgres:\n    image: a\n    {nbsp}image: b\n");
        assert_eq!(refused(&source, &path), (4, Reason::NotAnEntry));
        // Tabs and non-breaking spaces on a line of their own are not content.
        let source = "services:\n  postgres:\n  \t \n    image: a\n";
        assert_eq!(scalar_at(source, &path), some("a"));
    }

    #[test]
    fn refusals_display_the_construct() {
        let text = |reason: Reason| reason.to_string();
        assert!(text(Reason::KeyProperty).contains("tag, an anchor or an alias on a key"));
        assert!(text(Reason::ExplicitKey).contains("explicit key"));
        assert!(text(Reason::MergeKey).contains("merge key"));
        assert!(text(Reason::FlowCollection).contains("flow collection"));
        assert!(text(Reason::BlockScalar).contains("block scalar"));
        assert!(text(Reason::ContinuedValue).contains("continues on the following line"));
        assert!(text(Reason::TabInIndentation).contains("tab in the indentation"));
        assert_eq!(
            text(Reason::DuplicateKey {
                name: "image".to_string(),
                first_line: 7
            }),
            "`image` is written more than once (first on line 7); it must appear exactly once"
        );
        let refusal = Refusal {
            line: 3,
            reason: Reason::MergeKey,
        };
        assert_eq!(refusal.to_string(), Reason::MergeKey.to_string());
    }
}
