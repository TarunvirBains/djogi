//! `cargo xtask check-versions`: the versions of djogi crates named in the
//! published READMEs follow `[workspace.package] version` in `Cargo.toml`.
//!
//! A version counts as naming a djogi crate when it is the requirement of a
//! dependency entry or of `crate@requirement`, the `--version` argument of a
//! `cargo install` or `cargo add` line, or the first version after the words
//! `Current release`. Any other full prerelease version also counts, unless it
//! is attributed to another crate. Other stable versions in prose are ignored.
//!
//! A full version must equal the workspace version. While the workspace is on a
//! release, a short form such as `0.1` is also accepted if that release falls
//! within it. While it is on a prerelease every short form is a mismatch,
//! because a requirement without a prerelease part never selects one.
//! Changelogs are not read.

use std::{path::Path, process::ExitCode};

use djogi::migrate::{read_workspace_file_to_string, write_workspace_file};

const READMES: &[&str] = &["README.md", "djogi-macros/README.md", "djogi-cli/README.md"];

const CRATES: &[&str] = &["djogi", "djogi-macros", "djogi-cli", "djogi-shell"];

/// What to do with the findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Report mismatches and fail.
    Check,
    /// Rewrite mismatched versions; fail only for those that cannot be rewritten.
    Write,
    /// Report mismatches as GitHub warning annotations and succeed.
    Warn,
}

/// One version statement that does not follow the workspace version.
#[derive(Debug)]
struct Finding {
    path: &'static str,
    line: usize,
    start: usize,
    found: String,
    /// `None` when the requirement is too complex to rewrite safely.
    replacement: Option<String>,
}

/// Runs the check against the workspace this `xtask` was built from.
pub fn run(mode: Mode) -> ExitCode {
    let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() else {
        eprintln!("check-versions: xtask has no parent directory");
        return ExitCode::FAILURE;
    };
    let findings = match run_in(root, mode == Mode::Write) {
        Ok(findings) => findings,
        Err(error) if mode == Mode::Warn => {
            println!("::warning::{}", annotation_text(&error));
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("check-versions: {error}");
            return ExitCode::FAILURE;
        }
    };

    let (lines, passed) = report(&findings, mode);
    for line in lines {
        println!("{line}");
    }
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The lines to print for `findings`, and whether the command succeeds.
fn report(findings: &[Finding], mode: Mode) -> (Vec<String>, bool) {
    let mut lines: Vec<String> = findings
        .iter()
        .map(|finding| {
            let Finding {
                path, line, found, ..
            } = finding;
            let message = match &finding.replacement {
                Some(expected) => format!("version `{found}` should be `{expected}`"),
                None => {
                    format!("requirement starting at `{found}` cannot be checked; edit it by hand")
                }
            };
            if mode == Mode::Warn {
                let message = annotation_text(&message);
                format!("::warning file={path},line={line}::{message}")
            } else {
                format!("{path}:{line}: {message}")
            }
        })
        .collect();
    lines.push(if findings.is_empty() {
        "check-versions: README versions follow the workspace version".to_string()
    } else {
        format!(
            "check-versions: {} mismatched version statement(s)",
            findings.len()
        )
    });
    (lines, findings.is_empty() || mode == Mode::Warn)
}

/// Escapes a workflow command message so it stays on one line.
fn annotation_text(message: &str) -> String {
    message
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Checks every README under `root`, rewriting them first when `write` is set,
/// and returns the findings that remain.
///
/// # Errors
///
/// Fails when a file cannot be read or written, or when `Cargo.toml` has no
/// `[workspace.package] version`.
fn run_in(root: &Path, write: bool) -> Result<Vec<Finding>, String> {
    let read = |path: &str| {
        read_workspace_file_to_string(root, root.join(path))
            .map_err(|error| format!("{path}: failed to read: {error}"))
    };
    let current = workspace_version(&read("Cargo.toml")?)
        .ok_or("Cargo.toml: no `[workspace.package] version`")?;

    let mut remaining = Vec::new();
    for &path in READMES {
        let mut source = read(path)?;
        let mut findings = check_source(&source, &current);
        if write && findings.iter().any(|finding| finding.replacement.is_some()) {
            // Back to front, so earlier offsets stay valid.
            for finding in findings.iter().rev() {
                if let Some(replacement) = &finding.replacement {
                    let end = finding.start + finding.found.len();
                    source.replace_range(finding.start..end, replacement);
                }
            }
            write_workspace_file(root, root.join(path), source.as_bytes())
                .map_err(|error| format!("{path}: failed to write: {error}"))?;
            println!("check-versions: rewrote {path}");
            findings = check_source(&source, &current);
        }
        remaining.extend(
            findings
                .into_iter()
                .map(|finding| Finding { path, ..finding }),
        );
    }
    Ok(remaining)
}

fn workspace_version(manifest: &str) -> Option<String> {
    let mut in_table = false;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_table = line == "[workspace.package]";
        } else if in_table
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "version"
        {
            return value
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"')
                .map(str::to_string);
        }
    }
    None
}

/// Returns the mismatches in one document. `Finding::start` is a byte offset
/// into `source`; `Finding::path` is left empty for the caller to fill.
fn check_source(source: &str, current: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut table = "";
    let mut offset = 0;
    for (index, raw_line) in source.split_inclusive('\n').enumerate() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(header) = line
            .trim()
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            table = header;
        } else if line.starts_with("```") || line.starts_with('#') {
            table = "";
        }
        for (start, end) in version_spans(line) {
            let found = &line[start..end];
            let Some(replacement) = judge(line, table, start, end, current) else {
                continue;
            };
            findings.push(Finding {
                path: "",
                line: index + 1,
                start: offset + start,
                found: found.to_string(),
                replacement,
            });
        }
        offset += raw_line.len();
    }
    findings
}

/// Byte ranges of the version-shaped words in `line`: digits and dots, with an
/// optional `-prerelease` or `+build` suffix.
fn version_spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let before = &bytes[..index];
        // A digit inside a word is not a version, except after a `v` prefix.
        let before = before.strip_suffix(b"v").unwrap_or(before);
        let inside_word = before
            .last()
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_');
        if !bytes[index].is_ascii_digit() || inside_word {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'+') {
            end += 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || b".-+".contains(&bytes[end]))
            {
                end += 1;
            }
        }
        let trimmed = index + line[index..end].trim_end_matches(['.', '-', '+']).len();
        spans.push((index, trimmed));
        index = end;
    }
    spans
}

/// Who a version belongs to, judged from the text around it.
#[derive(PartialEq, Eq)]
enum Owner {
    /// Stated as the version of a djogi crate.
    Djogi,
    /// Stated as the version of something else.
    Other,
    /// Plain prose.
    Unstated,
}

/// `None` when the version at `start..end` is acceptable or not djogi's;
/// otherwise the finding's replacement.
fn judge(
    line: &str,
    table: &str,
    start: usize,
    end: usize,
    current: &str,
) -> Option<Option<String>> {
    let version = &line[start..end];
    let (core, suffix) = version.split_at(version.find(['-', '+']).unwrap_or(version.len()));
    let parts: Vec<&str> = core.split('.').collect();
    // Four or more parts is an address, not a version.
    if parts.len() > 3 {
        return None;
    }
    let full = parts.len() == 3;

    let before = &line[..start];
    let before = before.strip_suffix('v').unwrap_or(before);
    let unquoted = before.trim_end_matches(['^', '~', '=', '<', '>', ' ']);
    let operator = before[unquoted.len()..].trim();

    match owner(line, table, before) {
        Owner::Other => return None,
        Owner::Unstated if !(full && suffix.starts_with('-')) => return None,
        Owner::Djogi | Owner::Unstated => {}
    }

    let rest = &line[end..];
    // Comparators, lists and non-matching wildcards have no single right answer.
    let comparator = operator.contains(['<', '>']);
    let wildcard = rest.starts_with(".*");
    let release = current.split(['-', '+']).next().unwrap_or(current);
    let prerelease = current[release.len()..].starts_with('-');
    let compatible = if full {
        version == current
    } else {
        !prerelease && suffix.is_empty() && short_form_matches(&parts, operator, current)
    };
    if comparator {
        return Some(None);
    }
    if compatible {
        return None;
    }
    if wildcard {
        return Some(None);
    }
    Some(Some(if full || release != current {
        // A short form cannot name a prerelease or build suffix.
        current.to_string()
    } else {
        release
            .split('.')
            .take(parts.len())
            .collect::<Vec<_>>()
            .join(".")
    }))
}

/// Cargo's caret rule for a one- or two-part requirement, or the narrower
/// `~` and `=` rules.
fn short_form_matches(parts: &[&str], operator: &str, current: &str) -> bool {
    let release = current.split(['-', '+']).next().unwrap_or(current);
    let numbers =
        |text: &[&str]| -> Option<Vec<u64>> { text.iter().map(|part| part.parse().ok()).collect() };
    let release: Vec<&str> = release.split('.').collect();
    let (Some(wanted), Some(have)) = (numbers(parts), numbers(&release)) else {
        return false;
    };
    if have.len() != 3 || wanted.is_empty() {
        return false;
    }
    if matches!(operator, "~" | "=") || wanted[0] == 0 {
        have.starts_with(&wanted)
    } else {
        have[0] == wanted[0] && have[1..] >= wanted[1..]
    }
}

/// Reads the text before a version to find what it is the version of.
fn owner(line: &str, table: &str, before: &str) -> Owner {
    let named = |name: &str| {
        if CRATES.contains(&name) {
            Owner::Djogi
        } else {
            Owner::Other
        }
    };
    if let Some(prefix) = before.strip_suffix('@') {
        return named(trailing_name(prefix));
    }

    // `name = "requirement"`, possibly with an operator inside the quotes.
    let requirement = before.trim_end_matches(['^', '~', '=', '<', '>', ' ']);
    if let Some(assignment) = requirement
        .strip_suffix('"')
        .and_then(|text| text.trim_end().strip_suffix('='))
    {
        let assignment = assignment.trim_end();
        let key = trailing_name(assignment);
        if key != "version" {
            return named(key);
        }
        if let Some((_, rest)) = line.split_once("package = \"") {
            return named(rest.split('"').next().unwrap_or_default());
        }
        if let Some((entry, _)) = assignment.split_once('{') {
            return named(trailing_name(
                entry.trim_end().trim_end_matches('=').trim_end(),
            ));
        }
        if let Some((_, name)) = table.rsplit_once("dependencies.") {
            return named(name);
        }
        return if table.ends_with("package") {
            Owner::Other
        } else {
            Owner::Unstated
        };
    }

    let argument = before.trim_end_matches(['"', '\'', '^', '~', '=', '<', '>', ' ']);
    if (argument.ends_with("--version") || argument.ends_with("--vers"))
        && (line.contains("cargo install") || line.contains("cargo add"))
    {
        let djogi = line
            .split(|c: char| c.is_whitespace() || c == '`')
            .any(|word| CRATES.contains(&word));
        return if djogi { Owner::Djogi } else { Owner::Other };
    }

    if let Some((_, after_marker)) = before.split_once("Current release")
        && !after_marker.bytes().any(|b| b.is_ascii_digit())
    {
        return Owner::Djogi;
    }
    Owner::Unstated
}

/// The crate or key name that `text` ends with.
fn trailing_name(text: &str) -> &str {
    let start = text
        .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        .len();
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::{Finding, Mode, check_source, report, run_in, workspace_version};

    const CURRENT: &str = "0.1.0-alpha.24";

    fn found(source: &str) -> Vec<String> {
        check_source(source, CURRENT)
            .into_iter()
            .map(|finding| finding.found)
            .collect()
    }

    #[test]
    fn accepts_matching_and_compatible_statements() {
        for line in [
            r#"djogi = "0.1.0-alpha.24""#,
            r#"djogi-cli = "=0.1.0-alpha.24""#,
            "cargo add djogi@0.1.0-alpha.24",
            "cargo install djogi-cli --version 0.1.0-alpha.24",
            "**Current release:** `v0.1.0-alpha.24` (may change before v0.1.0 stable)",
            "[docs](https://docs.rs/djogi/0.1.0-alpha.24/djogi/)",
        ] {
            assert_eq!(found(line), Vec::<String>::new(), "{line}");
        }
    }

    #[test]
    fn short_forms_are_reported_while_the_workspace_is_a_prerelease() {
        for line in [
            r#"djogi = "0.1""#,
            r#"djogi = "0""#,
            r#"djogi = "~0.1""#,
            r#"djogi = "=0.1""#,
            r#"djogi = { version = "^0.1", features = ["spatial"] }"#,
            "cargo add djogi@0.1",
            "cargo install djogi-cli --version 0.1",
        ] {
            let findings = check_source(line, CURRENT);
            assert_eq!(findings.len(), 1, "{line}");
            assert_eq!(findings[0].replacement.as_deref(), Some(CURRENT), "{line}");
        }
        assert_eq!(found(r#"djogi = "0.1.*""#), ["0.1"]);
    }

    #[test]
    fn compatible_short_forms_are_accepted_for_a_release() {
        for line in [
            r#"djogi = "0.1""#,
            r#"djogi = { version = "^0.1", features = ["spatial"] }"#,
            r#"djogi = "~0.1""#,
            r#"djogi = "0.1.*""#,
            "cargo add djogi@0.1",
        ] {
            assert!(check_source(line, "0.1.3").is_empty(), "{line}");
        }
    }

    #[test]
    fn reports_stale_statements_in_every_form() {
        for (line, stale) in [
            (r#"djogi = "0.1.0-alpha.23""#, "0.1.0-alpha.23"),
            (r#"djogi = "0.1.0""#, "0.1.0"),
            (r#"djogi = "0.2""#, "0.2"),
            (r#"djogi = "~0.0""#, "0.0"),
            (
                r#"djogi-macros = { version = "0.1.0-alpha.2" }"#,
                "0.1.0-alpha.2",
            ),
            (r#"orm = { package = "djogi", version = "0.2" }"#, "0.2"),
            ("[dependencies.djogi]\nversion = \"0.2\"", "0.2"),
            ("cargo add djogi@0.2", "0.2"),
            (
                "cargo install djogi-cli --version 0.1.0-alpha.23",
                "0.1.0-alpha.23",
            ),
            ("cargo install --version=0.2 djogi-cli", "0.2"),
            ("**Current release:** `v0.1.0-alpha.23`", "0.1.0-alpha.23"),
            ("**Current release:** `v0.1.0`", "0.1.0"),
            ("Added in 0.1.0-alpha.3.", "0.1.0-alpha.3"),
        ] {
            assert_eq!(found(line), [stale], "{line}");
        }
    }

    #[test]
    fn ignores_versions_of_other_things() {
        for line in [
            r#"sassi = "0.1.0-beta.6""#,
            r#"tokio = { version = "1.48", features = ["full"] }"#,
            "[dependencies.sassi]\nversion = \"0.0.1-beta.1\"",
            "[package]\nversion = \"0.0.1-dev\"",
            "rust-version = \"1.95\"",
            "cargo install lihaaf --version 0.3.0-rc.1",
            "cargo add sassi@0.1.0-beta.6",
            "Requires Postgres 19.0 and PostGIS 3.7; address 127.0.0.1.",
            "stable at v0.1.0 and later",
        ] {
            assert_eq!(found(line), Vec::<String>::new(), "{line}");
        }
    }

    #[test]
    fn reports_requirements_it_cannot_compare_and_leaves_them_alone() {
        for line in [
            r#"djogi = ">=0.1, <0.3""#,
            r#"djogi = "<0.1.0-alpha.24""#,
            r#"djogi = "0.0.*""#,
        ] {
            let findings = check_source(line, CURRENT);
            assert_eq!(findings.len(), 1, "{line}");
            assert_eq!(findings[0].replacement, None, "{line}");
        }
    }

    #[test]
    fn short_forms_follow_caret_compatibility() {
        let ok = |requirement: &str, current: &str| {
            check_source(&format!("djogi = \"{requirement}\""), current).is_empty()
        };
        assert!(ok("0", "0.4.0"));
        assert!(ok("1", "1.4.2"));
        assert!(ok("1.2", "1.4.0"));
        assert!(!ok("1.5", "1.4.0"));
        assert!(!ok("0.1", "0.2.0"));
        assert!(!ok("~1.2", "1.4.0"));
        assert!(!ok("=1.2", "1.4.0"));
    }

    #[test]
    fn replacement_keeps_the_short_form_only_for_a_stable_release() {
        let replacement = |current: &str| {
            let findings: Vec<Finding> = check_source(r#"djogi = "0.1""#, current);
            findings[0].replacement.clone()
        };
        assert_eq!(replacement("0.2.3").as_deref(), Some("0.2"));
        assert_eq!(
            replacement("0.2.0-alpha.1").as_deref(),
            Some("0.2.0-alpha.1")
        );
    }

    #[test]
    fn only_warn_mode_succeeds_on_a_mismatch() {
        let findings = check_source(r#"djogi = "0.2""#, CURRENT);
        let (lines, passed) = report(&findings, Mode::Warn);
        assert!(passed);
        assert_eq!(
            lines[0],
            "::warning file=,line=1::version `0.2` should be `0.1.0-alpha.24`"
        );
        for mode in [Mode::Check, Mode::Write] {
            assert!(!report(&findings, mode).1);
            assert!(report(&[], mode).1);
        }
    }

    #[test]
    fn reads_the_workspace_package_version() {
        let manifest = "[package]\nversion = \"9.9.9\"\n[workspace.package] # shared\nedition = \"2024\"\nversion = \"0.1.0-alpha.24\"\n";
        assert_eq!(workspace_version(manifest).as_deref(), Some(CURRENT));
        assert_eq!(workspace_version("[workspace]\nmembers = []\n"), None);
    }

    #[test]
    fn write_rewrites_every_readme_and_then_passes() {
        let root =
            std::env::temp_dir().join(format!("djogi-check-versions-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("fixture has a parent"))
                .expect("create fixture directory");
            djogi::migrate::write_workspace_file(&root, path, text.as_bytes())
                .expect("write fixture");
        };
        std::fs::create_dir_all(&root).expect("create fixture root");
        write("Cargo.toml", "[workspace.package]\nversion = \"0.2.0\"\n");
        write(
            "README.md",
            "**Current release:** `v0.1.0`\r\nno final newline: djogi@0.1",
        );
        write("djogi-macros/README.md", "nothing here\n");
        write(
            "djogi-cli/README.md",
            "djogi = \"0.1.0\"\ndjogi-cli = \"0.1\"\n",
        );

        assert_eq!(run_in(&root, false).expect("check").len(), 4);
        assert_eq!(run_in(&root, true).expect("write").len(), 0);
        assert_eq!(run_in(&root, false).expect("recheck").len(), 0);
        let read = |path: &str| std::fs::read_to_string(root.join(path)).expect("read fixture");
        assert_eq!(
            read("README.md"),
            "**Current release:** `v0.2.0`\r\nno final newline: djogi@0.2"
        );
        assert_eq!(
            read("djogi-cli/README.md"),
            "djogi = \"0.2.0\"\ndjogi-cli = \"0.2\"\n"
        );

        write(
            "Cargo.toml",
            "[workspace.package]\nversion = \"0.2.0-rc.1\"\n",
        );
        assert_eq!(run_in(&root, true).expect("write").len(), 0);
        assert_eq!(
            read("djogi-cli/README.md"),
            "djogi = \"0.2.0-rc.1\"\ndjogi-cli = \"0.2.0-rc.1\"\n"
        );
        std::fs::remove_dir_all(&root).expect("remove fixture root");
    }
}
