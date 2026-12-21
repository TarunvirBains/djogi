use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

const CARGO_TOML: &str = "djogi/Cargo.toml";
const COMPOSE: &str = "docker-compose.yml";
const MANIFEST: &str = "tests/spatial-ci-tests.txt";
const WORKFLOW: &str = ".github/workflows/ci.yml";
/// The one image every database service lane must run.
const POSTGIS_IMAGE: &str = "postgis/postgis:19-3.7";
/// Workflow jobs that start a `services.postgres` container.
const DB_JOBS: [&str; 5] = [
    "test",
    "feature-tests",
    "adopter-cli-tests-1",
    "adopter-cli-tests-2",
    "spatial",
];

#[derive(Debug, Default)]
struct CargoTest {
    name: Option<String>,
    path: Option<String>,
    required_spatial: bool,
    cargo_block: String,
}

pub fn run() -> ExitCode {
    match run_inner() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_inner() -> Result<(), String> {
    let tests = parse_cargo_tests(Path::new(CARGO_TOML))
        .map_err(|error| format!("{CARGO_TOML}: failed to read: {error}"))?;
    let manifest = parse_manifest(Path::new(MANIFEST))
        .map_err(|error| format!("{MANIFEST}: failed to read: {error}"))?;

    let by_name: BTreeMap<&str, &CargoTest> = tests
        .iter()
        .filter_map(|test| test.name.as_deref().map(|name| (name, test)))
        .collect();

    let mut failures = Vec::new();

    for name in &manifest {
        if !by_name.contains_key(name.as_str()) {
            failures.push(format!(
                "{MANIFEST}: listed test {name:?} is not a djogi Cargo test"
            ));
        }
    }

    for test in &tests {
        let Some(name) = &test.name else { continue };
        if is_spatial_ci_required(test)? && !manifest.contains(name) {
            failures.push(format!(
                "{MANIFEST}: missing spatial/all-features test {name:?}"
            ));
        }
    }

    let workflow = fs::read_to_string(WORKFLOW)
        .map_err(|error| format!("{WORKFLOW}: failed to read: {error}"))?;
    let active_workflow_lines = active_yaml_lines(&workflow);
    if !active_workflow_lines
        .iter()
        .any(|line| line == "run: cargo xtask check-spatial-ci")
    {
        failures.push(format!(
            "{WORKFLOW}: check job must run `cargo xtask check-spatial-ci`"
        ));
    }
    failures.extend(workflow_image_findings(&workflow));
    let compose = fs::read_to_string(COMPOSE)
        .map_err(|error| format!("{COMPOSE}: failed to read: {error}"))?;
    failures.extend(compose_image_findings(&compose));
    if !active_workflow_lines
        .iter()
        .any(|line| line == &format!("done < {MANIFEST}"))
    {
        failures.push(format!(
            "{WORKFLOW}: spatial job must read {MANIFEST} instead of hard-coding test steps"
        ));
    }
    if !active_workflow_lines.iter().any(|line| {
        line.starts_with("cargo test -p djogi")
            && line.contains("\"${tests_args[@]}\"")
            && line.contains("--all-features")
    }) {
        failures.push(format!(
            "{WORKFLOW}: spatial manifest command must run with collected arguments and --all-features"
        ));
    }

    if failures.is_empty() {
        println!(
            "check-spatial-ci: {} manifest entries cover all spatial-gated Cargo tests",
            manifest.len()
        );
        Ok(())
    } else {
        for failure in failures {
            eprintln!("{failure}");
        }
        Err("check-spatial-ci: manifest/workflow contract failed".to_string())
    }
}

/// Outcome of looking up one scalar in a block-style YAML document.
#[derive(Debug, PartialEq, Eq)]
enum YamlLookup {
    /// The path names exactly one scalar: its text, unquoted and without a
    /// trailing comment.
    Scalar(String),
    /// The path does not exist, runs through a scalar, a sequence or a flow
    /// collection, or ends in a key that has no value on its own line.
    Missing,
    /// A key on the path is written more than once under the same parent,
    /// whether plainly or in quotes.
    Duplicate(String),
    /// A mapping on the path holds a double-quoted key with an escape
    /// sequence. Such a key can spell any name, including a key on the path,
    /// so the lookup cannot tell whether that key is written twice.
    EscapedKey,
}

/// A line of a YAML document that is neither blank nor a comment.
struct YamlLine<'a> {
    /// Width of the leading whitespace, in bytes; only compared between lines.
    indent: usize,
    /// The line without its surrounding whitespace.
    text: &'a str,
}

fn yaml_lines(source: &str) -> Vec<YamlLine<'_>> {
    source
        .lines()
        .filter_map(|line| {
            let text = line.trim_start();
            if text.is_empty() || text.starts_with('#') {
                return None;
            }
            Some(YamlLine {
                indent: line.len() - text.len(),
                text: text.trim_end(),
            })
        })
        .collect()
}

/// What the key of a mapping entry reads as.
#[derive(Debug, PartialEq, Eq)]
enum EntryKey<'a> {
    /// A key whose name is known: written plainly, or in single or double
    /// quotes around the same characters.
    Named(&'a str),
    /// A double-quoted key with an escape sequence, which can spell any name.
    Escaped,
}

/// Split a mapping entry written as `key: rest`. A name is made of ASCII
/// letters, digits, `_` and `-`, and may be written plainly or inside one pair
/// of single or double quotes, with optional spaces before the colon; the
/// plain and the quoted spellings are the same key. Sequence entries, other
/// keys (they cannot equal a name of that shape) and every line that is not a
/// mapping entry return `None`.
fn split_entry(text: &str) -> Option<(EntryKey<'_>, &str)> {
    let (token, rest) = text.split_once(':')?;
    if !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    let token = token.trim_end();
    let name = if let Some(inner) = token
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
    {
        if inner.contains('\\') {
            return Some((EntryKey::Escaped, rest));
        }
        inner
    } else if let Some(inner) = token
        .strip_prefix('\'')
        .and_then(|inner| inner.strip_suffix('\''))
    {
        inner
    } else {
        token
    };
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    plain.then_some((EntryKey::Named(name), rest))
}

/// What follows `key:` on the same line, without a trailing comment.
fn inline_value(rest: &str) -> &str {
    let rest = rest.trim_start();
    if rest.starts_with('#') {
        return "";
    }
    rest.split_once(" #")
        .map_or(rest, |(value, _)| value.trim_end())
}

/// A sequence entry opens with a dash that is followed by a space or ends
/// the line.
fn is_sequence_entry(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

/// Look up the scalar at `path` in a block-style YAML mapping.
///
/// The scanner reads only what the workflow and compose files need, and fails
/// closed on everything else:
/// - each path component is a key that is an immediate child of the
///   preceding mapping, and it must appear exactly once there. The whole
///   parent is scanned, so a repeated key is reported rather than resolved to
///   its first occurrence, and the plain and the quoted spellings of a name
///   (`image`, `"image"`, `'image'`) are one key. A double-quoted key with an
///   escape sequence can spell any name, so it makes the lookup fail instead
///   of being guessed at;
/// - a mapping ends at the first line that is not indented deeper than the
///   key that opened it, whatever syntax that line uses, so an entry written
///   with syntax the scanner does not read (an anchor, a tag, an explicit
///   `?` key, a flow collection) still closes the block before it. Such an
///   entry is not read as a key, so it can be neither found nor counted as a
///   repeat;
/// - the scan never descends through a scalar, a flow collection or a
///   sequence, so lines inside a block scalar or a step list are never taken
///   for mapping entries.
fn yaml_scalar_at(source: &str, path: &[&str]) -> YamlLookup {
    let lines = yaml_lines(source);
    let mut scope: &[YamlLine<'_>] = &lines;
    for (depth, &key) in path.iter().enumerate() {
        // The entries of a mapping are the lines at the indentation of its
        // first line; anything deeper belongs to one of those entries.
        let Some(entry_indent) = scope.first().map(|line| line.indent) else {
            return YamlLookup::Missing;
        };
        let mut found = None;
        for (index, line) in scope.iter().enumerate() {
            if line.indent != entry_indent {
                continue;
            }
            match split_entry(line.text) {
                Some((EntryKey::Named(name), rest)) if name == key => {
                    if found.is_some() {
                        return YamlLookup::Duplicate(key.to_string());
                    }
                    found = Some((index, inline_value(rest)));
                }
                Some((EntryKey::Escaped, _)) => return YamlLookup::EscapedKey,
                _ => {}
            }
        }
        let Some((index, value)) = found else {
            return YamlLookup::Missing;
        };
        if depth + 1 == path.len() {
            return if value.is_empty() {
                YamlLookup::Missing
            } else {
                YamlLookup::Scalar(unquote(value).to_string())
            };
        }
        // Descend only into a block mapping: nothing after the colon, and the
        // lines that follow are indented deeper than the key and are not a
        // sequence.
        let body = &scope[index + 1..];
        let body = &body[..body
            .iter()
            .take_while(|line| line.indent > entry_indent)
            .count()];
        if !value.is_empty() || body.first().is_none_or(|line| is_sequence_entry(line.text)) {
            return YamlLookup::Missing;
        }
        scope = body;
    }
    YamlLookup::Missing
}

/// Strip one pair of matching surrounding quotes.
fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// One finding per workflow lane whose `services.postgres.image` is not
/// [`POSTGIS_IMAGE`]. A missing lane, a missing image and an image written
/// more than once all count.
fn workflow_image_findings(workflow: &str) -> Vec<String> {
    DB_JOBS
        .iter()
        .filter_map(|&job| {
            let lookup = yaml_scalar_at(workflow, &["jobs", job, "services", "postgres", "image"]);
            image_finding(&format!("{WORKFLOW}: job `{job}`"), &lookup)
        })
        .collect()
}

/// The compose service must run [`POSTGIS_IMAGE`] too.
fn compose_image_findings(compose: &str) -> Vec<String> {
    let lookup = yaml_scalar_at(compose, &["services", "postgres", "image"]);
    image_finding(COMPOSE, &lookup).into_iter().collect()
}

fn image_finding(label: &str, lookup: &YamlLookup) -> Option<String> {
    match lookup {
        YamlLookup::Scalar(image) if image == POSTGIS_IMAGE => None,
        YamlLookup::Scalar(other) => Some(format!(
            "{label}: services.postgres.image is `{other}`; it must be `{POSTGIS_IMAGE}`"
        )),
        YamlLookup::Missing => Some(format!(
            "{label}: no services.postgres.image; it must be `{POSTGIS_IMAGE}`"
        )),
        YamlLookup::Duplicate(key) => Some(format!(
            "{label}: `{key}` is written more than once on the path to \
             services.postgres.image; it must appear exactly once"
        )),
        YamlLookup::EscapedKey => Some(format!(
            "{label}: a mapping on the path to services.postgres.image has a \
             double-quoted key with an escape sequence, so its name cannot be \
             read; write that key plainly"
        )),
    }
}

fn parse_cargo_tests(path: &Path) -> io::Result<Vec<CargoTest>> {
    let source = fs::read_to_string(path)?;
    let mut tests = Vec::new();
    let mut current: Option<CargoTest> = None;

    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed == "[[test]]" {
            if let Some(mut test) = current.take() {
                finalize_cargo_test(&mut test);
                tests.push(test);
            }
            current = Some(CargoTest::default());
            continue;
        }

        let Some(test) = current.as_mut() else {
            continue;
        };
        test.cargo_block.push_str(trimmed);
        test.cargo_block.push('\n');
        if let Some(value) = string_assignment(trimmed, "name") {
            test.name = Some(value.to_string());
        } else if let Some(value) = string_assignment(trimmed, "path") {
            test.path = Some(value.to_string());
        }
    }

    if let Some(mut test) = current {
        finalize_cargo_test(&mut test);
        tests.push(test);
    }

    Ok(tests)
}

fn finalize_cargo_test(test: &mut CargoTest) {
    let compact = compact(&test.cargo_block);
    test.required_spatial =
        compact.contains("required-features") && compact.contains("\"spatial\"");
}

fn string_assignment<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?.trim_start();
    let value = rest.strip_prefix('=')?.trim_start();
    let value = value.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(&value[..end])
}

fn parse_manifest(path: &Path) -> io::Result<BTreeSet<String>> {
    let source = fs::read_to_string(path)?;
    let mut entries = BTreeSet::new();
    for line in source.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        entries.insert(entry.to_string());
    }
    Ok(entries)
}

fn is_spatial_ci_required(test: &CargoTest) -> Result<bool, String> {
    if test.required_spatial {
        return Ok(true);
    }

    let Some(name) = &test.name else {
        return Ok(false);
    };
    let cargo_dir = Path::new(CARGO_TOML)
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let path = match &test.path {
        Some(path) => cargo_dir.join(path),
        None => cargo_dir.join("tests").join(format!("{name}.rs")),
    };
    let path = path.as_path();
    if !path.exists() {
        return Ok(false);
    }
    let source = read_test_source_with_includes(path)?;
    Ok(source_requires_spatial_ci(&source))
}

fn source_requires_spatial_ci(source: &str) -> bool {
    let compact = compact(source);
    compact.contains("feature=\"spatial\"")
        || (compact.contains("extensions=[") && compact.contains("\"postgis\""))
}

fn compact(source: &str) -> String {
    source.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn active_yaml_lines(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|line| {
            let active = line
                .split_once('#')
                .map_or(line, |(active, _)| active)
                .trim();
            (!active.is_empty()).then(|| active.to_string())
        })
        .collect()
}

fn read_test_source_with_includes(path: &Path) -> Result<String, String> {
    let source = fs::read_to_string(path)
        .map_err(|error| format!("{}: failed to read: {error}", path.display()))?;
    let mut combined = source.clone();

    for include in include_paths(path, &source) {
        let included = fs::read_to_string(&include)
            .map_err(|error| format!("{}: failed to read include: {error}", include.display()))?;
        combined.push('\n');
        combined.push_str(&included);
    }

    Ok(combined)
}

fn include_paths(path: &Path, source: &str) -> Vec<PathBuf> {
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut includes = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim().strip_prefix("include!(") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        includes.push(base.join(&rest[..end]));
    }
    includes
}

#[cfg(test)]
mod tests {
    use super::{
        CargoTest, DB_JOBS, POSTGIS_IMAGE, YamlLookup, active_yaml_lines, compose_image_findings,
        finalize_cargo_test, source_requires_spatial_ci, string_assignment,
        workflow_image_findings, yaml_scalar_at,
    };

    #[test]
    fn string_assignment_reads_quoted_values() {
        assert_eq!(
            string_assignment("name = \"phase6_spatial\"", "name"),
            Some("phase6_spatial")
        );
        assert_eq!(
            string_assignment("path = \"../tests/integration/phase6_spatial.rs\"", "path"),
            Some("../tests/integration/phase6_spatial.rs")
        );
    }

    #[test]
    fn required_spatial_flag_is_plain_data() {
        let test = CargoTest {
            name: Some("phase6_spatial".to_string()),
            path: Some("../tests/integration/phase6_spatial.rs".to_string()),
            required_spatial: true,
            cargo_block: String::new(),
        };
        assert_eq!(test.name.as_deref(), Some("phase6_spatial"));
        assert!(test.required_spatial);
    }

    #[test]
    fn cargo_block_detects_multiline_required_spatial_feature() {
        let mut test = CargoTest {
            name: Some("phase6_spatial".to_string()),
            path: None,
            required_spatial: false,
            cargo_block: "required-features = [\n    \"spatial\",\n]\n".to_string(),
        };
        finalize_cargo_test(&mut test);
        assert!(test.required_spatial);
    }

    #[test]
    fn source_detector_tolerates_whitespace_in_postgis_extensions() {
        assert!(source_requires_spatial_ci(
            "#[djogi::djogi_test(extensions = [ \"postgis\" ])]"
        ));
        assert!(source_requires_spatial_ci(
            "#[cfg( feature = \"spatial\" )]\nfn live_spatial() {}"
        ));
    }

    #[test]
    fn active_yaml_lines_drop_comments_before_workflow_checks() {
        let lines = active_yaml_lines(
            r#"
            # run: cargo xtask check-spatial-ci
            run: cargo xtask check-spatial-ci
            echo "::group::cargo test -p djogi --test ${test_name} --all-features"
            "#,
        );
        assert_eq!(lines[0], "run: cargo xtask check-spatial-ci");
        assert_eq!(lines.len(), 2);
    }

    /// The `ports` entry every fixture service carries, so a lane without an
    /// image is still a realistic block.
    const PORTS: &str = "        ports:\n          - 5432:5432\n";

    /// The service entries for a lane that runs `image`.
    fn running(image: &str) -> String {
        format!("        image: {image}\n{PORTS}")
    }

    /// One workflow job whose `services.postgres` block holds `entries`.
    /// `job` is written verbatim, so it can carry quotes.
    fn lane(job: &str, entries: &str) -> String {
        format!(
            "  {job}:\n    runs-on: ubuntu-latest\n    services:\n      postgres:\n{entries}    steps:\n      - uses: actions/checkout\n"
        )
    }

    /// A workflow with a database lane for every entry of [`DB_JOBS`], each
    /// running `image`.
    fn lanes_running(image: &str) -> Vec<String> {
        DB_JOBS
            .iter()
            .map(|job| lane(job, &running(image)))
            .collect()
    }

    /// Wrap job blocks into a workflow document.
    fn workflow(jobs: &[String]) -> String {
        format!(
            "name: CI\njobs:\n  check:\n    runs-on: ubuntu-latest\n{}",
            jobs.concat()
        )
    }

    #[test]
    fn lanes_on_the_required_image_produce_no_findings() {
        let findings = workflow_image_findings(&workflow(&lanes_running(POSTGIS_IMAGE)));
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn a_lane_on_another_tag_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs[2] = lane(DB_JOBS[2], &running("postgis/postgis:17-3.5"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[2]), "{findings:?}");
        assert!(
            findings[0].contains("postgis/postgis:17-3.5"),
            "{findings:?}"
        );
        assert!(findings[0].contains(POSTGIS_IMAGE), "{findings:?}");
    }

    #[test]
    fn a_lane_on_another_repository_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs[1] = lane(DB_JOBS[1], &running("postgres:17"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[1]), "{findings:?}");
        assert!(findings[0].contains("postgres:17"), "{findings:?}");
    }

    #[test]
    fn a_lane_without_an_image_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs[3] = lane(DB_JOBS[3], PORTS);
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[3]), "{findings:?}");
        assert!(
            findings[0].contains("no services.postgres.image"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_missing_lane_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs.remove(4);
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[4]), "{findings:?}");
    }

    #[test]
    fn matching_images_outside_the_service_block_do_not_count() {
        // Every lane names the required image, but only as a step input, never
        // as the service image: every lane must still be reported.
        let jobs: Vec<String> = DB_JOBS
            .iter()
            .map(|job| {
                format!(
                    "  {job}:\n    services:\n      postgres:\n{PORTS}    steps:\n      - uses: some/action\n        with:\n          image: {POSTGIS_IMAGE}\n"
                )
            })
            .collect();
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), DB_JOBS.len(), "findings: {findings:?}");
    }

    #[test]
    fn a_missing_image_is_not_borrowed_from_a_quoted_sibling_job() {
        // The first lane has no image. A quoted job id follows it directly and
        // carries the required image one level deeper, exactly where an
        // indentation-only scan would look for the first lane's image.
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs[0] = lane(DB_JOBS[0], PORTS);
        jobs.insert(1, lane("\"quoted-sibling\"", &running(POSTGIS_IMAGE)));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[0]), "{findings:?}");
        assert!(
            findings[0].contains("no services.postgres.image"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_lane_that_repeats_its_image_key_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        let repeated =
            format!("        image: {POSTGIS_IMAGE}\n        image: {POSTGIS_IMAGE}\n{PORTS}");
        jobs[2] = lane(DB_JOBS[2], &repeated);
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[2]), "{findings:?}");
        assert!(findings[0].contains("more than once"), "{findings:?}");
    }

    #[test]
    fn the_compose_service_must_run_the_required_image() {
        let compose = |body: &str| format!("services:\n  postgres:\n{body}volumes:\n  data:\n");
        assert!(compose_image_findings(&compose(&running(POSTGIS_IMAGE))).is_empty());

        let wrong_tag = compose_image_findings(&compose(&running("postgis/postgis:17-3.5")));
        assert_eq!(wrong_tag.len(), 1, "{wrong_tag:?}");
        assert!(
            wrong_tag[0].contains("postgis/postgis:17-3.5"),
            "{wrong_tag:?}"
        );

        let no_image = compose_image_findings(&compose(PORTS));
        assert_eq!(no_image.len(), 1, "{no_image:?}");
        assert!(
            no_image[0].contains("no services.postgres.image"),
            "{no_image:?}"
        );

        // The required image on another service does not satisfy `postgres`.
        let elsewhere =
            format!("services:\n  postgres:\n{PORTS}  cache:\n    image: {POSTGIS_IMAGE}\n");
        assert_eq!(compose_image_findings(&elsewhere).len(), 1);
    }

    fn scalar(text: &str) -> YamlLookup {
        YamlLookup::Scalar(text.to_string())
    }

    #[test]
    fn yaml_scalar_at_follows_nesting_and_ignores_comments_and_siblings() {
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
            yaml_scalar_at(source, &["jobs", job, "services", service, "image"])
        };
        assert_eq!(image("test", "postgres"), scalar("wanted/image:2"));
        assert_eq!(image("test", "cache"), scalar("cache/image:1"));
        assert_eq!(image("other", "postgres"), scalar("other/image:1"));
        // A key of the same name nested deeper in a sibling is not a child.
        assert_eq!(
            yaml_scalar_at(
                source,
                &["jobs", "other", "services", "nested", "postgres", "image"]
            ),
            scalar("nested/image:3")
        );
        assert_eq!(image("absent", "postgres"), YamlLookup::Missing);
        assert_eq!(image("test", "absent"), YamlLookup::Missing);
        // A key one level up, a key that is a sequence, and the empty path are
        // not scalars.
        assert_eq!(
            yaml_scalar_at(source, &["jobs", "test", "services", "postgres"]),
            YamlLookup::Missing
        );
        assert_eq!(
            yaml_scalar_at(source, &["jobs", "test", "services", "postgres", "ports"]),
            YamlLookup::Missing
        );
        assert_eq!(yaml_scalar_at(source, &[]), YamlLookup::Missing);
    }

    #[test]
    fn yaml_scalar_at_unquotes_values_and_keeps_tag_colons() {
        for (written, expected) in [
            ("postgis/postgis:19-3.7", "postgis/postgis:19-3.7"),
            ("\"postgis/postgis:19-3.7\"", "postgis/postgis:19-3.7"),
            ("'postgis/postgis:19-3.7'", "postgis/postgis:19-3.7"),
            ("postgis/postgis:19-3.7 # pinned", "postgis/postgis:19-3.7"),
            (
                "\"postgis/postgis:19-3.7\" # pinned",
                "postgis/postgis:19-3.7",
            ),
            ("\"unterminated", "\"unterminated"),
        ] {
            let source = format!("services:\n  postgres:\n    image: {written}\n");
            assert_eq!(
                yaml_scalar_at(&source, &["services", "postgres", "image"]),
                scalar(expected),
                "image written as {written}"
            );
        }
        // A colon that no space follows belongs to a scalar, it opens no entry.
        assert_eq!(
            yaml_scalar_at(
                "services:\n  postgres:\n    image:postgis/postgis:19-3.7\n",
                &["services", "postgres", "image"]
            ),
            YamlLookup::Missing
        );
        // A key with no text after the colon has no scalar value.
        assert_eq!(
            yaml_scalar_at(
                "services:\n  postgres:\n    image:\n",
                &["services", "postgres", "image"]
            ),
            YamlLookup::Missing
        );
    }

    #[test]
    fn yaml_scalar_at_does_not_descend_through_scalars_or_sequences() {
        let source = "\
jobs:
  test:
    services:
      postgres: {image: flow/image:1}
    steps:
    - name: a sequence written at the indentation of its key
      with:
        image: sequence/image:1
    run: |
      services:
        postgres:
          image: block/image:1
  indented:
    steps:
      - name: a sequence indented under its key
        with:
          image: indented/image:1
";
        let path = |segments: &[&str]| yaml_scalar_at(source, segments);
        assert_eq!(
            path(&["jobs", "test", "services", "postgres", "image"]),
            YamlLookup::Missing
        );
        assert_eq!(
            path(&["jobs", "test", "steps", "with", "image"]),
            YamlLookup::Missing
        );
        assert_eq!(
            path(&["jobs", "test", "run", "services", "postgres", "image"]),
            YamlLookup::Missing
        );
        assert_eq!(
            path(&["jobs", "indented", "steps", "with", "image"]),
            YamlLookup::Missing
        );
        // A key that merely starts with a dash is a mapping entry, not a
        // sequence entry.
        let dashed = "jobs:\n  test:\n    -odd-key:\n      image: dashed/image:1\n";
        assert_eq!(
            yaml_scalar_at(dashed, &["jobs", "test", "-odd-key", "image"]),
            scalar("dashed/image:1")
        );
        // A mapping-looking line that shares a sequence entry's indentation
        // does not turn the sequence into a mapping.
        let mixed = "jobs:\n  test:\n    steps:\n      - name: x\n      image: y\n";
        assert_eq!(
            yaml_scalar_at(mixed, &["jobs", "test", "steps", "image"]),
            YamlLookup::Missing
        );
    }

    #[test]
    fn yaml_scalar_at_ends_a_mapping_at_the_next_line_that_is_not_deeper() {
        // Whatever syntax the following line uses, it closes the block before
        // it: the image below belongs to the sibling, never to `test`.
        for sibling in [
            "\"quoted-sibling\":",
            "'single-quoted':",
            "\"quoted sibling with spaces\":",
            "&shared anchored-sibling:",
            "{flow-key: x}: value",
            "? complex-key",
            "<<: *merged",
            "other-job:",
        ] {
            let source = format!(
                "jobs:\n  test:\n    services:\n      postgres:\n        ports:\n          - 5432:5432\n  {sibling}\n    services:\n      postgres:\n        image: wanted/image:1\n"
            );
            assert_eq!(
                yaml_scalar_at(&source, &["jobs", "test", "services", "postgres", "image"]),
                YamlLookup::Missing,
                "sibling written as {sibling}"
            );
        }
    }

    #[test]
    fn yaml_scalar_at_reports_a_key_written_twice_on_the_path() {
        let path = ["services", "postgres", "image"];
        let twice = "services:\n  postgres:\n    image: a\n    image: b\n";
        assert_eq!(
            yaml_scalar_at(twice, &path),
            YamlLookup::Duplicate("image".to_string())
        );
        // The repeated parent is found even when unrelated entries sit between
        // its two occurrences.
        let parent = "services:\n  postgres:\n    image: a\n  cache:\n    image: c\n  postgres:\n    image: a\n";
        assert_eq!(
            yaml_scalar_at(parent, &path),
            YamlLookup::Duplicate("postgres".to_string())
        );
        // The same key name under different parents is not a repeat.
        let apart = "services:\n  postgres:\n    image: a\n  cache:\n    image: a\n";
        assert_eq!(yaml_scalar_at(apart, &path), scalar("a"));
    }

    #[test]
    fn yaml_scalar_at_treats_quoted_and_plain_spellings_of_a_key_as_one_key() {
        let path = ["services", "postgres", "image"];
        // Every spelling below names the same key. Written twice in any
        // combination, the first value must not win.
        let spellings = [
            "image:",
            "\"image\":",
            "'image':",
            "image :",
            "\"image\" :",
            "'image' :",
        ];
        for first in spellings {
            for second in spellings {
                let source = format!("services:\n  postgres:\n    {first} a\n    {second} b\n");
                assert_eq!(
                    yaml_scalar_at(&source, &path),
                    YamlLookup::Duplicate("image".to_string()),
                    "{first} then {second}"
                );
            }
        }
        // Written once, every spelling is the key with its value.
        for spelling in spellings {
            let source = format!("services:\n  postgres:\n    {spelling} a\n");
            assert_eq!(yaml_scalar_at(&source, &path), scalar("a"), "{spelling}");
        }
        // A parent on the path may be the repeated key, with entries between
        // its two spellings.
        let parent = "services:\n  postgres:\n    image: a\n  cache:\n    image: a\n  \"postgres\":\n    image: a\n";
        assert_eq!(
            yaml_scalar_at(parent, &path),
            YamlLookup::Duplicate("postgres".to_string())
        );
        // Other names stay other keys, quoted or not, and so do quoted keys
        // with characters outside a plain name.
        let others = "services:\n  postgres:\n    image: a\n    \"image-tag\": b\n    'image2': c\n    \"image tag\": d\n    'image:': e\n";
        assert_eq!(yaml_scalar_at(others, &path), scalar("a"));
    }

    #[test]
    fn yaml_scalar_at_does_not_guess_the_name_of_an_escaped_key() {
        let path = ["services", "postgres", "image"];
        for spelling in ["\"i\\x6dage\":", "\"\\u0069mage\":", "\"a\\tb\" :"] {
            let source = format!("services:\n  postgres:\n    image: a\n    {spelling} b\n");
            assert_eq!(
                yaml_scalar_at(&source, &path),
                YamlLookup::EscapedKey,
                "{spelling}"
            );
        }
        // The same text in single quotes has no escape sequences: the
        // backslash is part of the name, which is not `image`.
        let single = "services:\n  postgres:\n    image: a\n    'i\\x6dage': b\n";
        assert_eq!(yaml_scalar_at(single, &path), scalar("a"));
    }

    #[test]
    fn a_lane_that_repeats_its_image_key_in_quotes_is_reported() {
        // The first value is the required image and the repeat names another
        // one; neither the first nor the last value may decide the lane.
        for (first, second) in [
            ("image", "\"image\""),
            ("image", "'image'"),
            ("\"image\"", "image"),
        ] {
            let mut jobs = lanes_running(POSTGIS_IMAGE);
            let entries =
                format!("        {first}: {POSTGIS_IMAGE}\n        {second}: postgres:17\n{PORTS}");
            jobs[1] = lane(DB_JOBS[1], &entries);
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "{first} then {second}: {findings:?}");
            assert!(findings[0].contains(DB_JOBS[1]), "{findings:?}");
            assert!(findings[0].contains("more than once"), "{findings:?}");
        }
    }

    #[test]
    fn a_job_written_twice_with_different_quoting_is_reported() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs.push(lane("\"test\"", &running(POSTGIS_IMAGE)));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(DB_JOBS[0]), "{findings:?}");
        assert!(findings[0].contains("more than once"), "{findings:?}");
    }

    #[test]
    fn a_quoted_job_id_is_the_job() {
        let mut jobs = lanes_running(POSTGIS_IMAGE);
        jobs[0] = lane("\"test\"", &running(POSTGIS_IMAGE));
        assert!(workflow_image_findings(&workflow(&jobs)).is_empty());
        jobs[0] = lane("'test'", &running("postgres:17"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains("postgres:17"), "{findings:?}");
    }

    #[test]
    fn a_compose_service_that_repeats_its_image_key_in_quotes_is_reported() {
        for repeated in ["\"image\"", "'image'"] {
            let compose = format!(
                "services:\n  postgres:\n    image: {POSTGIS_IMAGE}\n    {repeated}: postgres:17\n"
            );
            let findings = compose_image_findings(&compose);
            assert_eq!(findings.len(), 1, "{repeated}: {findings:?}");
            assert!(findings[0].contains("more than once"), "{findings:?}");
        }
    }
}
