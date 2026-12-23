use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::block_yaml::{Document, Mapping, Refusal};

const CARGO_TOML: &str = "djogi/Cargo.toml";
const COMPOSE: &str = "docker-compose.yml";
const MANIFEST: &str = "tests/spatial-ci-tests.txt";
const WORKFLOW: &str = ".github/workflows/ci.yml";
/// The directory GitHub reads workflow files from.
const WORKFLOWS_DIR: &str = ".github/workflows";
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
    let other_workflows = other_workflow_paths()
        .map_err(|error| format!("{WORKFLOWS_DIR}: failed to read: {error}"))?;
    for path in other_workflows {
        let file = path.display().to_string();
        let source = fs::read_to_string(&path)
            .map_err(|error| format!("{file}: failed to read: {error}"))?;
        failures.extend(workflow_findings(&file, &source, &[]));
    }
    let compose = fs::read_to_string(COMPOSE)
        .map_err(|error| format!("{COMPOSE}: failed to read: {error}"))?;
    failures.extend(compose_image_findings(&compose));
    let tracked = crate::check_secrets::list_repo_files()?;
    failures.extend(crate::database_images::findings(Path::new("."), &tracked)?);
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

/// The findings of one inspected file.
struct Findings {
    file: String,
    items: Vec<String>,
}

impl Findings {
    fn new(file: &str) -> Self {
        Self {
            file: file.to_string(),
            items: Vec::new(),
        }
    }

    /// Record that the reader refused to read the YAML at `path`.
    fn refuse(&mut self, path: &str, refusal: &Refusal) {
        let place = if path.is_empty() {
            String::new()
        } else {
            format!("{path}: ")
        };
        self.items
            .push(format!("{}:{}: {place}{refusal}", self.file, refusal.line));
    }

    /// Record a finding about the entry written on `line`.
    fn at(&mut self, line: usize, message: String) {
        self.items.push(format!("{}:{line}: {message}", self.file));
    }

    /// Record a finding that is about the file as a whole.
    fn general(&mut self, message: String) {
        self.items.push(format!("{}: {message}", self.file));
    }

    /// The value of `result`. A refusal is recorded against `path` and leaves
    /// `None`.
    fn read<T>(&mut self, path: &str, result: Result<T, Refusal>) -> Option<T> {
        result.map_err(|refusal| self.refuse(path, &refusal)).ok()
    }
}

/// `name` below `parent`, as a dotted path.
fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}.{name}")
    }
}

/// What looking up a mapping by name found.
enum Section<'a> {
    /// No entry of that name.
    Absent,
    /// An entry that cannot be read as a mapping. The refusal is recorded.
    Unreadable,
    /// The mapping that is the value of the entry.
    Found(Mapping<'a>),
}

/// Look up the mapping named `name` in `parent`, which is at `parent_path`.
fn section<'a>(
    findings: &mut Findings,
    document: &Document<'a>,
    parent: &Mapping<'a>,
    parent_path: &str,
    name: &str,
) -> Section<'a> {
    let entry = match findings.read(parent_path, parent.get(name)) {
        Some(Some(entry)) => entry,
        Some(None) => return Section::Absent,
        None => return Section::Unreadable,
    };
    match findings.read(&join(parent_path, name), document.mapping_below(entry)) {
        Some(mapping) => Section::Found(mapping),
        None => Section::Unreadable,
    }
}

/// The `image` of one service.
enum ServiceImage {
    /// The service has no `image`.
    Missing,
    /// The image cannot be read. The refusal is recorded.
    Unreadable,
    /// The image, written on `line`.
    Found { line: usize, image: String },
}

/// Read the `image` of `service`, the mapping of the service at
/// `service_path`.
fn service_image(
    findings: &mut Findings,
    document: &Document<'_>,
    service: &Mapping<'_>,
    service_path: &str,
) -> ServiceImage {
    let entry = match findings.read(service_path, service.get("image")) {
        Some(Some(entry)) => entry,
        Some(None) => return ServiceImage::Missing,
        None => return ServiceImage::Unreadable,
    };
    match findings.read(&join(service_path, "image"), document.scalar_of(entry)) {
        Some(Some(image)) => ServiceImage::Found {
            line: entry.line,
            image,
        },
        Some(None) => ServiceImage::Missing,
        None => ServiceImage::Unreadable,
    }
}

/// Whether a service runs a PostgreSQL server: it is named `postgres`, or its
/// image starts with `postgres` or `postgis/`.
fn is_database_service(name: &str, image: Option<&str>) -> bool {
    name == "postgres"
        || image.is_some_and(|image| image.starts_with("postgres") || image.starts_with("postgis/"))
}

/// Record that the owner at `owner_path` (a job of the workflow, or the empty
/// path for the compose document) runs no `postgres` service with an image.
fn report_missing_postgres_image(findings: &mut Findings, owner_path: &str, line: Option<usize>) {
    let place = if owner_path.is_empty() {
        String::new()
    } else {
        format!("{owner_path}: ")
    };
    let message = format!("{place}no services.postgres.image; it must be `{POSTGIS_IMAGE}`");
    match line {
        Some(line) => findings.at(line, message),
        None => findings.general(message),
    }
}

/// Check the services of `owner`, a job of the workflow or the compose
/// document itself (`owner_path` empty), which is written on `owner_line`.
///
/// Every service is read, and every database service must run
/// [`POSTGIS_IMAGE`]. With `require_postgres` the owner must also declare a
/// `postgres` service.
fn check_services(
    findings: &mut Findings,
    document: &Document<'_>,
    owner: &Mapping<'_>,
    owner_path: &str,
    owner_line: Option<usize>,
    require_postgres: bool,
) {
    let services_path = join(owner_path, "services");
    let services = match section(findings, document, owner, owner_path, "services") {
        Section::Found(mapping) => mapping,
        Section::Absent => {
            if require_postgres {
                report_missing_postgres_image(findings, owner_path, owner_line);
            }
            return;
        }
        Section::Unreadable => return,
    };
    for service in services.entries() {
        let service_path = join(&services_path, service.name);
        let Some(mapping) = findings.read(&service_path, document.mapping_below(service)) else {
            continue;
        };
        match service_image(findings, document, &mapping, &service_path) {
            ServiceImage::Unreadable => {}
            ServiceImage::Missing => {
                if service.name == "postgres" {
                    report_missing_postgres_image(findings, owner_path, Some(service.line));
                }
            }
            ServiceImage::Found { line, image } => {
                if is_database_service(service.name, Some(&image)) && image != POSTGIS_IMAGE {
                    findings.at(
                        line,
                        format!(
                            "{} is `{image}`; it must be `{POSTGIS_IMAGE}`",
                            join(&service_path, "image")
                        ),
                    );
                }
            }
        }
    }
    if require_postgres && let Some(None) = findings.read(&services_path, services.get("postgres"))
    {
        report_missing_postgres_image(findings, owner_path, owner_line);
    }
}

/// The findings for the workflow file `file`: one per database service that
/// does not run [`POSTGIS_IMAGE`], and one per job of `required_jobs` that is
/// missing or does not declare a `postgres` service. Every job and every
/// service is read, so YAML the reader does not support anywhere on the way
/// counts too.
fn workflow_findings(file: &str, workflow: &str, required_jobs: &[&str]) -> Vec<String> {
    let mut findings = Findings::new(file);
    check_workflow(workflow, required_jobs, &mut findings);
    findings.items
}

/// The findings for [`WORKFLOW`], which must hold the jobs of [`DB_JOBS`].
fn workflow_image_findings(workflow: &str) -> Vec<String> {
    workflow_findings(WORKFLOW, workflow, &DB_JOBS)
}

/// The workflow files other than [`WORKFLOW`] in [`WORKFLOWS_DIR`], sorted by
/// path. A database service in one of them has to run [`POSTGIS_IMAGE`] too.
fn other_workflow_paths() -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(WORKFLOWS_DIR)? {
        let path = entry?.path();
        if path != Path::new(WORKFLOW) && path.is_file() && has_workflow_extension(&path) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// GitHub runs the `.yml` and `.yaml` files in the workflow directory. The
/// extension is compared without regard to ASCII case, which can only make the
/// guard read more files.
fn has_workflow_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
}

fn check_workflow(workflow: &str, required_jobs: &[&str], findings: &mut Findings) {
    let Some(document) = findings.read("", Document::parse(workflow)) else {
        return;
    };
    let Some(root) = findings.read("", document.root()) else {
        return;
    };
    let jobs = match section(findings, &document, &root, "", "jobs") {
        Section::Found(mapping) => mapping,
        Section::Absent => {
            // A file that has to hold jobs and has none is a finding; any other
            // file without jobs starts no database.
            if !required_jobs.is_empty() {
                findings.general("no `jobs` mapping".to_string());
            }
            return;
        }
        Section::Unreadable => return,
    };
    for job in jobs.entries() {
        let job_path = join("jobs", job.name);
        let Some(mapping) = findings.read(&job_path, document.mapping_below(job)) else {
            continue;
        };
        let required = required_jobs.contains(&job.name);
        check_services(
            findings,
            &document,
            &mapping,
            &job_path,
            Some(job.line),
            required,
        );
    }
    for job in required_jobs {
        if let Some(None) = findings.read("jobs", jobs.get(job)) {
            findings.general(format!(
                "{} is missing; it must run `{POSTGIS_IMAGE}` as services.postgres",
                join("jobs", job)
            ));
        }
    }
}

/// The compose file must run [`POSTGIS_IMAGE`] as `postgres`, and so must any
/// other database service in it.
fn compose_image_findings(compose: &str) -> Vec<String> {
    let mut findings = Findings::new(COMPOSE);
    if let Some(document) = findings.read("", Document::parse(compose))
        && let Some(root) = findings.read("", document.root())
    {
        check_services(&mut findings, &document, &root, "", None, true);
    }
    findings.items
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
        COMPOSE, CargoTest, WORKFLOW, active_yaml_lines, compose_image_findings,
        finalize_cargo_test, has_workflow_extension, source_requires_spatial_ci, string_assignment,
        workflow_findings, workflow_image_findings,
    };
    use std::path::Path;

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

    // The fixtures below write the required image and the five job names out
    // in full on purpose. They are not derived from the production constants,
    // so a mistaken change to a constant fails these tests instead of moving
    // with them.

    /// The image every database lane must run.
    const IMAGE: &str = "postgis/postgis:19-3.7";
    /// The workflow jobs that start a database service container.
    const JOBS: [&str; 5] = [
        "test",
        "feature-tests",
        "adopter-cli-tests-1",
        "adopter-cli-tests-2",
        "spatial",
    ];

    /// The entries of a `postgres` service that runs `image`, written at the
    /// indentation of a workflow service.
    fn running(image: &str) -> String {
        format!("        image: {image}\n        ports:\n          - 5432:5432\n")
    }

    /// The entries of a workflow `postgres` service that has no image.
    const WITHOUT_IMAGE: &str = "        ports:\n          - 5432:5432\n";

    /// One workflow job whose `services` mapping is `services`, written at six
    /// spaces of indentation. `job` is written verbatim, so it can carry
    /// quotes.
    fn job_with_services(job: &str, services: &str) -> String {
        format!(
            "  {job}:\n    runs-on: ubuntu-latest\n    services:\n{services}    steps:\n      - uses: actions/checkout\n"
        )
    }

    /// One workflow job whose `services.postgres` mapping is `body`, written
    /// at eight spaces of indentation.
    fn lane(job: &str, body: &str) -> String {
        job_with_services(job, &format!("      postgres:\n{body}"))
    }

    /// A workflow document around `jobs`.
    fn workflow(jobs: &[String]) -> String {
        format!(
            "name: CI\njobs:\n  check:\n    runs-on: ubuntu-latest\n{}",
            jobs.concat()
        )
    }

    /// The five database lanes, each running the pinned image.
    fn pinned_lanes() -> Vec<String> {
        JOBS.iter().map(|job| lane(job, &running(IMAGE))).collect()
    }

    /// A workflow whose five database lanes run the pinned image, except that
    /// the `postgres` mapping of `test` is `body`.
    fn workflow_where_test_has(body: &str) -> String {
        let mut jobs = pinned_lanes();
        jobs[0] = lane("test", body);
        workflow(&jobs)
    }

    /// The 1-based number of the first line of `source` that contains
    /// `needle`.
    fn line_of(source: &str, needle: &str) -> usize {
        source
            .lines()
            .position(|line| line.contains(needle))
            .map(|index| index + 1)
            .unwrap_or_else(|| panic!("no line contains {needle:?}"))
    }

    /// Assert that `findings` is exactly one finding that names `file`, the
    /// line of `source` that contains `needle`, and `keyword`.
    fn assert_refused_at(
        findings: &[String],
        file: &str,
        source: &str,
        needle: &str,
        keyword: &str,
    ) {
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        let prefix = format!("{file}:{}:", line_of(source, needle));
        assert!(
            findings[0].starts_with(&prefix),
            "expected {prefix} at the start of {findings:?}"
        );
        assert!(
            findings[0].contains(keyword),
            "expected {keyword:?} in {findings:?}"
        );
    }

    /// Findings for a workflow whose `test` lane has the `postgres` mapping
    /// `body`, asserted to be one refusal at the line holding `needle`.
    fn assert_test_lane_refused(body: &str, needle: &str, keyword: &str) {
        let source = workflow_where_test_has(body);
        let findings = workflow_image_findings(&source);
        assert_refused_at(&findings, WORKFLOW, &source, needle, keyword);
    }

    /// One database lane written the way the repository workflow writes it:
    /// comments, a nested mapping, a sequence of ports, a folded block scalar
    /// of options, and block-scalar text that looks like a service.
    const REALISTIC_LANE: &str = r#"  @JOB@:
    name: Lane @JOB@
    runs-on: ubuntu-latest
    services:
      postgres:
        # One image everywhere @DASH@ comments may hold any text.
        image: postgis/postgis:19-3.7 # trailing comment
        env:
          POSTGRES_USER: djogi
          # djogi-allow-secret: workflow fixture, not a credential
          POSTGRES_PASSWORD: djogi
        ports:
          - 5432:5432
        options: >-
          --health-cmd "pg_isready -U djogi"
          image: block-scalar-text-is-not-an-entry
    steps:
      - uses: actions/checkout
        if: ${{ !env.ACT }}
      - run: |
          services:
            postgres:
              image: a-script-is-not-a-service:1
"#;

    /// A workflow shaped like the repository workflow around the five
    /// database lanes: top-level keys, flow sequences, comments with
    /// non-ASCII text, jobs without services.
    fn realistic_workflow() -> String {
        let lanes: String = JOBS
            .iter()
            .map(|job| {
                REALISTIC_LANE
                    .replace("@JOB@", job)
                    .replace("@DASH@", "\u{2014}")
            })
            .collect();
        format!(
            "# Workflow comment\nname: CI\n\non:\n  push:\n    branches: [main]\n\nenv:\n  CARGO_TERM_COLOR: always\n\njobs:\n  check:\n    name: Check\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout\n{lanes}  msrv:\n    runs-on: ubuntu-latest\n    needs: [check]\n    steps:\n      - uses: actions/checkout\n"
        )
    }

    #[test]
    fn pinned_lanes_produce_no_findings() {
        let findings = workflow_image_findings(&workflow(&pinned_lanes()));
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn a_workflow_shaped_like_the_repository_workflow_produces_no_findings() {
        let findings = workflow_image_findings(&realistic_workflow());
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
        // The same document with CRLF line endings reads the same.
        let crlf = realistic_workflow().replace('\n', "\r\n");
        let findings = workflow_image_findings(&crlf);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn a_lane_on_another_tag_is_reported() {
        let mut jobs = pinned_lanes();
        jobs[2] = lane(JOBS[2], &running("postgis/postgis:17-3.5"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(JOBS[2]), "{findings:?}");
        assert!(
            findings[0].contains("postgis/postgis:17-3.5"),
            "{findings:?}"
        );
        assert!(findings[0].contains(IMAGE), "{findings:?}");
    }

    #[test]
    fn a_lane_on_another_repository_is_reported() {
        let mut jobs = pinned_lanes();
        jobs[1] = lane(JOBS[1], &running("postgres:17"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(JOBS[1]), "{findings:?}");
        assert!(findings[0].contains("postgres:17"), "{findings:?}");
    }

    #[test]
    fn a_postgres_service_on_an_unrelated_image_is_reported() {
        // The service name alone makes it a database service.
        let mut jobs = pinned_lanes();
        jobs[1] = lane(JOBS[1], &running("redis:7"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(JOBS[1]), "{findings:?}");
        assert!(findings[0].contains("redis:7"), "{findings:?}");
    }

    #[test]
    fn a_lane_without_an_image_is_reported() {
        let mut jobs = pinned_lanes();
        jobs[3] = lane(JOBS[3], WITHOUT_IMAGE);
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        // The finding points at the `postgres:` line of the job that lacks the
        // image: the job line, `runs-on`, `services:` and then the service.
        let service_line = line_of(&source, &format!("  {}:", JOBS[3])) + 3;
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(
            findings[0].starts_with(&format!("{WORKFLOW}:{service_line}:")),
            "{findings:?}"
        );
        assert!(findings[0].contains(JOBS[3]), "{findings:?}");
        assert!(
            findings[0].contains("no services.postgres.image"),
            "{findings:?}"
        );
    }

    #[test]
    fn each_missing_lane_is_reported() {
        for (missing, job) in JOBS.iter().enumerate() {
            let mut jobs = pinned_lanes();
            jobs.remove(missing);
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "without {job}: {findings:?}");
            assert!(findings[0].contains(job), "{findings:?}");
        }
    }

    #[test]
    fn matching_images_outside_the_service_block_do_not_count() {
        // Every lane names the required image, but only as a step input, never
        // as the service image: every lane must still be reported.
        let jobs: Vec<String> = JOBS
            .iter()
            .map(|job| {
                format!(
                    "  {job}:\n    services:\n      postgres:\n{WITHOUT_IMAGE}    steps:\n      - uses: some/action\n        with:\n          image: {IMAGE}\n"
                )
            })
            .collect();
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), JOBS.len(), "findings: {findings:?}");
    }

    #[test]
    fn a_missing_image_is_not_borrowed_from_a_quoted_sibling_job() {
        // The first lane has no image. A quoted job id follows it directly and
        // carries the required image one level deeper, exactly where an
        // indentation-only scan would look for the first lane's image.
        let mut jobs = pinned_lanes();
        jobs[0] = lane(JOBS[0], WITHOUT_IMAGE);
        jobs.insert(1, lane("\"quoted-sibling\"", &running(IMAGE)));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(JOBS[0]), "{findings:?}");
        assert!(
            findings[0].contains("no services.postgres.image"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_lane_that_repeats_its_image_key_is_reported() {
        let mut jobs = pinned_lanes();
        let repeated = format!(
            "        image: {IMAGE}\n        image: {IMAGE}\n        ports:\n          - 5432:5432\n"
        );
        jobs[2] = lane(JOBS[2], &repeated);
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains(JOBS[2]), "{findings:?}");
        assert!(findings[0].contains("more than once"), "{findings:?}");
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
            let body = format!(
                "        {first}: {IMAGE}\n        {second}: postgres:17\n        ports:\n          - 5432:5432\n"
            );
            let mut jobs = pinned_lanes();
            jobs[1] = lane(JOBS[1], &body);
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "{first} then {second}: {findings:?}");
            assert!(findings[0].contains(JOBS[1]), "{findings:?}");
            assert!(findings[0].contains("more than once"), "{findings:?}");
        }
    }

    #[test]
    fn a_job_written_twice_with_different_quoting_is_reported() {
        for job in JOBS {
            let mut jobs = pinned_lanes();
            jobs.push(lane(&format!("\"{job}\""), &running(IMAGE)));
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "{job}: {findings:?}");
            assert!(findings[0].contains(job), "{findings:?}");
            assert!(findings[0].contains("more than once"), "{findings:?}");
        }
    }

    #[test]
    fn a_quoted_job_id_is_the_job() {
        let mut jobs = pinned_lanes();
        jobs[0] = lane("\"test\"", &running(IMAGE));
        assert!(workflow_image_findings(&workflow(&jobs)).is_empty());
        jobs[0] = lane("'test'", &running("postgres:17"));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains("postgres:17"), "{findings:?}");
    }

    #[test]
    fn a_flow_mapping_opened_below_the_service_is_refused() {
        // The service really runs `postgres:17`; the required image sits in an
        // inner mapping that starts on the line below the service key.
        assert_test_lane_refused(
            "        { image: 'postgres:17', environment: {\n        image: 'postgis/postgis:19-3.7'\n        } }\n",
            "{ image: 'postgres:17'",
            "flow collection",
        );
    }

    #[test]
    fn a_block_scalar_header_below_the_service_is_refused() {
        // The text after the header is a string, not a mapping with an image.
        for header in ["|", ">", "|-", ">+", "|2", ">-1"] {
            let body = format!("        {header}\n        image: {IMAGE}\n");
            assert_test_lane_refused(&body, &format!("        {header}"), "block scalar");
        }
    }

    #[test]
    fn a_tagged_key_cannot_repeat_the_image() {
        let body = format!(
            "        image: {IMAGE}\n        !!str image: postgres:17\n        ports:\n          - 5432:5432\n"
        );
        assert_test_lane_refused(&body, "!!str image", "on a key");
    }

    #[test]
    fn an_anchored_key_cannot_repeat_the_image() {
        let body = format!(
            "        image: {IMAGE}\n        &second image: postgres:17\n        ports:\n          - 5432:5432\n"
        );
        assert_test_lane_refused(&body, "&second image", "on a key");
    }

    #[test]
    fn an_aliased_key_is_refused() {
        let body = format!("        image: {IMAGE}\n        *shared: x\n");
        assert_test_lane_refused(&body, "*shared", "on a key");
    }

    #[test]
    fn an_explicit_key_cannot_repeat_the_image() {
        let body = format!("        image: {IMAGE}\n        ? image\n        : postgres:17\n");
        assert_test_lane_refused(&body, "? image", "explicit key");
    }

    #[test]
    fn a_merge_key_is_refused() {
        let body = format!("        image: {IMAGE}\n        <<: *shared\n");
        assert_test_lane_refused(&body, "<<: *shared", "merge key");
    }

    #[test]
    fn a_line_that_is_not_an_entry_is_refused() {
        // A flow collection starting a line, a stray scalar and a sequence
        // written at the indentation of the keys are not entries.
        let image = format!("        image: {IMAGE}\n");
        for (line, keyword) in [
            ("        [a, b]\n", "flow collection"),
            ("        stray text\n", "not a `name: value` entry"),
            ("        - 5432:5432\n", "sequence entry"),
        ] {
            let body = format!("{image}{line}");
            assert_test_lane_refused(&body, line.trim(), keyword);
        }
    }

    #[test]
    fn a_continuation_under_the_image_is_refused() {
        // YAML folds the continuation into the scalar: the service would run
        // an image other than the one on the key line.
        for continuation in [
            "          unexpected\n",
            "          # a comment does not end the value\n          unexpected\n",
            "\n          unexpected\n",
        ] {
            let body = format!(
                "        image: {IMAGE}\n{continuation}        ports:\n          - 5432:5432\n"
            );
            assert_test_lane_refused(&body, "unexpected", "continues");
        }
    }

    #[test]
    fn an_image_on_the_line_below_its_key_is_refused() {
        let body = format!("        image:\n          {IMAGE}\n");
        assert_test_lane_refused(&body, &format!("          {IMAGE}"), "continues");
    }

    #[test]
    fn a_tab_after_the_colon_cannot_hide_a_second_image() {
        let body = format!(
            "        image: {IMAGE}\n        image:\tpostgres:17\n        ports:\n          - 5432:5432\n"
        );
        assert_test_lane_refused(&body, "image:\tpostgres:17", "more than once");
    }

    #[test]
    fn tabs_around_an_otherwise_correct_pin_are_accepted() {
        // YAML separates a value from its comment, and a key from its value,
        // with spaces or tabs.
        for entry in [
            format!("        image: {IMAGE}\t# pinned\n"),
            format!("        image:\t{IMAGE}\n"),
            format!("        image: {IMAGE}\t\n"),
            format!("        image\t: {IMAGE}\n"),
            format!("        image: \"{IMAGE}\"\t# pinned\n"),
        ] {
            let body = format!("{entry}        ports:\n          - 5432:5432\n");
            let source = workflow_where_test_has(&body);
            let findings = workflow_image_findings(&source);
            assert!(findings.is_empty(), "{entry:?}: {findings:?}");
        }
    }

    #[test]
    fn a_non_breaking_space_is_not_indentation() {
        // Eight non-breaking spaces are text, not indentation: the line is not
        // a continuation of the service, and it is not an entry.
        let nbsp = "\u{a0}".repeat(8);
        let body = format!("        image: {IMAGE}\n{nbsp}image: postgres:17\n");
        assert_test_lane_refused(&body, &format!("{nbsp}image"), "not a `name: value` entry");
        // Neither is one in front of a value, after the colon.
        let body = format!("        image: {IMAGE}\n        image:\u{a0}postgres:17\n");
        assert_test_lane_refused(&body, "image:\u{a0}postgres", "not a `name: value` entry");
    }

    #[test]
    fn a_tab_in_the_indentation_is_refused() {
        let body = format!("        image: {IMAGE}\n        \timage: postgres:17\n");
        assert_test_lane_refused(&body, "\timage: postgres:17", "tab in the indentation");
    }

    #[test]
    fn a_quoted_scalar_that_runs_onto_the_next_line_is_refused() {
        // A parser that does not check the indentation of the continuation
        // reads the image line below as part of the string.
        let body = "        ports:\n          - 5432:5432\n        env: \"x\n        image: postgis/postgis:19-3.7\"\n";
        assert_test_lane_refused(body, "env: \"x", "does not end on its line");
    }

    #[test]
    fn a_value_that_is_not_a_single_line_scalar_is_refused() {
        for (written, keyword) in [
            ("!!str postgis/postgis:19-3.7", "on a value"),
            ("&pinned postgis/postgis:19-3.7", "on a value"),
            ("*pinned", "on a value"),
            ("{name: postgis/postgis:19-3.7}", "flow collection"),
            ("[postgis/postgis:19-3.7]", "flow collection"),
            ("|", "block scalar"),
            (">-", "block scalar"),
            ("\"postgis/postgis:19-3.\\x37\"", "escape sequence"),
            ("'postgis/postgis:19-3.7' extra", "after a quoted scalar"),
        ] {
            let body = format!("        image: {written}\n        ports:\n          - 5432:5432\n");
            assert_test_lane_refused(&body, &format!("image: {written}"), keyword);
        }
    }

    #[test]
    fn a_service_that_is_not_a_block_mapping_is_refused() {
        for (service, keyword) in [
            (
                "      postgres: {image: 'postgis/postgis:19-3.7'}\n",
                "flow collection",
            ),
            (
                "      postgres: [postgis/postgis:19-3.7]\n",
                "flow collection",
            ),
            ("      postgres: *shared\n", "on a value"),
            (
                "      postgres: &shared\n        image: postgis/postgis:19-3.7\n",
                "on a value",
            ),
            (
                "      postgres: !!map\n        image: postgis/postgis:19-3.7\n",
                "on a value",
            ),
            (
                "      postgres: postgis/postgis:19-3.7\n",
                "scalar where a block mapping",
            ),
            (
                "      postgres: |\n        image: postgis/postgis:19-3.7\n",
                "block scalar",
            ),
        ] {
            let mut jobs = pinned_lanes();
            jobs[0] = job_with_services("test", service);
            let source = workflow(&jobs);
            let findings = workflow_image_findings(&source);
            assert_refused_at(
                &findings,
                WORKFLOW,
                &source,
                service.lines().next().unwrap_or(""),
                keyword,
            );
        }
    }

    #[test]
    fn a_services_value_that_is_not_a_block_mapping_is_refused() {
        let mut jobs = pinned_lanes();
        jobs[0] = "  test:\n    runs-on: ubuntu-latest\n    services: {postgres: {image: 'postgis/postgis:19-3.7'}}\n    steps:\n      - uses: actions/checkout\n".to_string();
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_refused_at(
            &findings,
            WORKFLOW,
            &source,
            "services: {postgres",
            "flow collection",
        );
    }

    #[test]
    fn a_document_marker_is_refused() {
        let source = format!("---\n{}", workflow(&pinned_lanes()));
        let findings = workflow_image_findings(&source);
        assert_refused_at(&findings, WORKFLOW, &source, "---", "document marker");
    }

    #[test]
    fn a_bare_carriage_return_is_refused() {
        // A bare CR is a line break in YAML, so the text after it is a line of
        // its own that a reader splitting on LF would not see.
        let body = format!("        image: {IMAGE}\r        image: postgres:17\n");
        assert_test_lane_refused(&body, "image: postgis", "line break");
    }

    #[test]
    fn the_compose_service_must_run_the_required_image() {
        let compose = |body: &str| format!("services:\n  postgres:\n{body}volumes:\n  data:\n");
        let running = |image: &str| format!("    image: {image}\n    ports:\n      - 5432:5432\n");
        assert!(compose_image_findings(&compose(&running(IMAGE))).is_empty());

        let wrong_tag = compose_image_findings(&compose(&running("postgis/postgis:17-3.5")));
        assert_eq!(wrong_tag.len(), 1, "{wrong_tag:?}");
        assert!(
            wrong_tag[0].contains("postgis/postgis:17-3.5"),
            "{wrong_tag:?}"
        );

        let no_image = compose_image_findings(&compose("    ports:\n      - 5432:5432\n"));
        assert_eq!(no_image.len(), 1, "{no_image:?}");
        assert!(
            no_image[0].contains("no services.postgres.image"),
            "{no_image:?}"
        );

        // The required image on another service does not satisfy `postgres`.
        let elsewhere = format!(
            "services:\n  postgres:\n    ports:\n      - 5432:5432\n  cache:\n    image: {IMAGE}\n"
        );
        assert_eq!(compose_image_findings(&elsewhere).len(), 1);
    }

    #[test]
    fn a_compose_file_shaped_like_the_repository_compose_file_produces_no_findings() {
        let compose = "# comment\nservices:\n  postgres:\n    image: postgis/postgis:19-3.7\n    ports:\n      # a comment\n      - \"127.0.0.1:5432:5432\"\n    environment:\n      POSTGRES_USER: djogi\n    volumes:\n      - djogi_pgdata:/var/lib/postgresql\n    healthcheck:\n      test: [\"CMD-SHELL\", \"pg_isready -U djogi\"]\n      interval: 2s\n\nvolumes:\n  djogi_pgdata:\n";
        let findings = compose_image_findings(compose);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn a_compose_service_that_repeats_its_image_key_in_quotes_is_reported() {
        for repeated in ["\"image\"", "'image'"] {
            let compose = format!(
                "services:\n  postgres:\n    image: {IMAGE}\n    {repeated}: postgres:17\n"
            );
            let findings = compose_image_findings(&compose);
            assert_eq!(findings.len(), 1, "{repeated}: {findings:?}");
            assert!(findings[0].contains("more than once"), "{findings:?}");
        }
    }

    #[test]
    fn the_compose_file_is_read_with_the_same_rules() {
        let flow = "services:\n  postgres:\n    { image: 'postgres:17', environment: {\n    image: 'postgis/postgis:19-3.7'\n    } }\n";
        let findings = compose_image_findings(flow);
        assert_refused_at(
            &findings,
            COMPOSE,
            flow,
            "{ image: 'postgres:17'",
            "flow collection",
        );

        let tagged =
            format!("services:\n  postgres:\n    image: {IMAGE}\n    !!str image: postgres:17\n");
        let findings = compose_image_findings(&tagged);
        assert_refused_at(&findings, COMPOSE, &tagged, "!!str image", "on a key");

        let tab = format!("services:\n  postgres:\n    image: {IMAGE}\n    image:\tpostgres:17\n");
        let findings = compose_image_findings(&tab);
        assert_refused_at(
            &findings,
            COMPOSE,
            &tab,
            "image:\tpostgres:17",
            "more than once",
        );

        let folded = format!("services:\n  postgres:\n    image: {IMAGE}\n      unexpected\n");
        let findings = compose_image_findings(&folded);
        assert_refused_at(&findings, COMPOSE, &folded, "unexpected", "continues");
    }

    #[test]
    fn a_sixth_database_job_on_another_image_is_reported() {
        let mut jobs = pinned_lanes();
        jobs.push(lane("integration-db", &running("postgres:17")));
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_refused_at(
            &findings,
            WORKFLOW,
            &source,
            "image: postgres:17",
            "jobs.integration-db.services.postgres.image is `postgres:17`",
        );
    }

    #[test]
    fn a_sixth_database_job_on_the_pinned_image_is_accepted() {
        let mut jobs = pinned_lanes();
        jobs.push(lane("integration-db", &running(IMAGE)));
        let findings = workflow_image_findings(&workflow(&jobs));
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn a_service_with_another_name_on_a_postgres_image_is_reported() {
        let services = format!(
            "      db:\n        image: postgres:17\n      geo:\n        image: postgis/postgis:17-3.5\n      cache:\n        image: redis:7\n      worker:\n        ports:\n          - 8080:8080\n      pinned:\n        image: {IMAGE}\n"
        );
        let mut jobs = pinned_lanes();
        jobs.push(job_with_services("other", &services));
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_eq!(findings.len(), 2, "findings: {findings:?}");
        let db_line = line_of(&source, "image: postgres:17");
        assert!(
            findings[0].starts_with(&format!("{WORKFLOW}:{db_line}:")),
            "{findings:?}"
        );
        assert!(
            findings[0].contains("jobs.other.services.db.image is `postgres:17`"),
            "{findings:?}"
        );
        assert!(
            findings[1].contains("jobs.other.services.geo.image is `postgis/postgis:17-3.5`"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_postgres_service_without_an_image_is_reported_in_any_job() {
        let mut jobs = pinned_lanes();
        jobs.push(lane("integration-db", WITHOUT_IMAGE));
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].contains("jobs.integration-db"), "{findings:?}");
        assert!(
            findings[0].contains("no services.postgres.image"),
            "{findings:?}"
        );
    }

    #[test]
    fn a_named_job_without_a_postgres_service_is_reported() {
        for (index, job) in JOBS.iter().enumerate() {
            let mut jobs = pinned_lanes();
            jobs[index] = job_with_services(job, "      cache:\n        image: redis:7\n");
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "{job}: {findings:?}");
            assert!(findings[0].contains(&format!("jobs.{job}")), "{findings:?}");
            assert!(
                findings[0].contains("no services.postgres.image"),
                "{findings:?}"
            );
            // Without any services at all, too.
            jobs[index] = format!(
                "  {job}:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout\n"
            );
            let findings = workflow_image_findings(&workflow(&jobs));
            assert_eq!(findings.len(), 1, "{job}: {findings:?}");
            assert!(findings[0].contains(&format!("jobs.{job}")), "{findings:?}");
        }
    }

    #[test]
    fn every_job_is_read_not_only_the_database_jobs() {
        // A job that starts no database is refused too when it holds YAML the
        // reader does not support: what it declares cannot be known.
        let mut jobs = pinned_lanes();
        jobs.push(
            "  lint:\n    runs-on: ubuntu-latest\n    !!str name: Lint\n    steps:\n      - uses: actions/checkout\n"
                .to_string(),
        );
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_refused_at(&findings, WORKFLOW, &source, "!!str name", "on a key");
        assert!(findings[0].contains("jobs.lint"), "{findings:?}");
    }

    #[test]
    fn a_job_whose_services_cannot_be_read_is_refused() {
        for (services, keyword) in [
            ("    services: *shared\n", "on a value"),
            (
                "    services: {db: {image: 'postgres:17'}}\n",
                "flow collection",
            ),
            ("    services: |\n      db: x\n", "block scalar"),
            ("    services: none\n", "scalar where a block mapping"),
        ] {
            let mut jobs = pinned_lanes();
            jobs.push(format!(
                "  lint:\n    runs-on: ubuntu-latest\n{services}    steps:\n      - uses: actions/checkout\n"
            ));
            let source = workflow(&jobs);
            let findings = workflow_image_findings(&source);
            assert_refused_at(
                &findings,
                WORKFLOW,
                &source,
                services.lines().next().unwrap_or(""),
                keyword,
            );
        }
    }

    #[test]
    fn a_service_that_cannot_be_read_is_refused_even_when_it_is_not_a_database() {
        let mut jobs = pinned_lanes();
        jobs.push(job_with_services(
            "other",
            "      cache: {image: 'redis:7'}\n",
        ));
        let source = workflow(&jobs);
        let findings = workflow_image_findings(&source);
        assert_refused_at(
            &findings,
            WORKFLOW,
            &source,
            "cache: {image",
            "flow collection",
        );
        assert!(
            findings[0].contains("jobs.other.services.cache"),
            "{findings:?}"
        );
    }

    #[test]
    fn another_compose_service_on_a_postgres_image_is_reported() {
        let compose = format!(
            "services:\n  postgres:\n    image: {IMAGE}\n  replica:\n    image: postgres:17\n  cache:\n    image: redis:7\n"
        );
        let findings = compose_image_findings(&compose);
        assert_refused_at(
            &findings,
            COMPOSE,
            &compose,
            "image: postgres:17",
            "services.replica.image is `postgres:17`",
        );
    }

    #[test]
    fn a_compose_file_without_a_postgres_service_is_reported() {
        for compose in [
            "services:\n  cache:\n    image: redis:7\n",
            "volumes:\n  data:\n",
            "services:\n",
            "",
        ] {
            let findings = compose_image_findings(compose);
            assert_eq!(findings.len(), 1, "{compose:?}: {findings:?}");
            assert!(
                findings[0].contains("no services.postgres.image"),
                "{findings:?}"
            );
        }
    }

    /// The DevSkim workflow as the repository has it: a workflow of its own
    /// without any service container.
    const DEVSKIM_WORKFLOW: &str = r#"# Static security linting with Microsoft DevSkim. Findings are uploaded to the
# repository's Security tab.

name: DevSkim

on:
  push:
    branches: [ "main" ]
  pull_request:
    branches: [ "main" ]
  schedule:
    - cron: '40 23 * * 0'

jobs:
  lint:
    name: DevSkim
    runs-on: ubuntu-latest
    permissions:
      actions: read
      contents: read
      security-events: write
    steps:
      - name: Checkout code
        uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7

      - name: Run DevSkim scanner
        uses: microsoft/DevSkim-Action@734c6ed89671b1c7a5211ed334c79db261e3f221 # v1

      - name: Upload DevSkim scan results to GitHub Security tab
        uses: github/codeql-action/upload-sarif@536ab0cf61cdc964bbc218ac93b5274e7c297b2c # v4
        with:
          sarif_file: devskim-results.sarif
"#;

    /// A workflow of the shape of the repository's other workflows: several
    /// jobs with `needs`, `if`, `outputs` and `permissions` entries and flow
    /// sequences, none of them with a service container.
    const JOB_CHAIN_WORKFLOW: &str = r#"name: Scan public text
on:
  issues:
    types: [opened, edited]
permissions:
  contents: read
jobs:
  scan:
    name: Scan public text for credential-shaped strings
    runs-on: ubuntu-latest
    permissions:
      contents: read
    outputs:
      has_findings: ${{ steps.scan.outputs.has_findings }}
    steps:
      - id: scan
        run: |
          services:
            postgres:
              image: a-script-is-not-a-service:1
  comment_and_fail:
    name: Post a comment and fail on findings
    needs: scan
    if: needs.scan.outputs.has_findings == 'true'
    runs-on: ubuntu-latest
    steps:
      - run: exit 1
"#;

    /// A workflow file other than `ci.yml`, as the guard labels its findings.
    const OTHER_FILE: &str = ".github/workflows/other.yml";

    /// A job named `build` whose `postgres` service is `body`.
    fn other_workflow(body: &str) -> String {
        format!(
            "name: Other\njobs:\n  build:\n    runs-on: ubuntu-latest\n    services:\n      postgres:\n{body}    steps:\n      - uses: actions/checkout\n"
        )
    }

    #[test]
    fn the_repository_workflows_without_services_produce_no_findings() {
        for (file, source) in [
            (".github/workflows/devskim.yml", DEVSKIM_WORKFLOW),
            (".github/workflows/job-chain.yml", JOB_CHAIN_WORKFLOW),
        ] {
            let findings = workflow_findings(file, source, &[]);
            assert!(findings.is_empty(), "{file}: {findings:?}");
        }
    }

    #[test]
    fn a_database_service_in_another_workflow_file_must_run_the_pinned_image() {
        // The finding names that file and the line, like any other.
        let pinned = other_workflow(&running(IMAGE));
        assert!(workflow_findings(OTHER_FILE, &pinned, &[]).is_empty());

        let wrong = other_workflow(&running("postgres:17"));
        let findings = workflow_findings(OTHER_FILE, &wrong, &[]);
        assert_refused_at(
            &findings,
            OTHER_FILE,
            &wrong,
            "image: postgres:17",
            "jobs.build.services.postgres.image is `postgres:17`",
        );

        // A service with another name on a postgres image, too.
        let other_name = "name: Other\njobs:\n  build:\n    runs-on: ubuntu-latest\n    services:\n      db:\n        image: postgis/postgis:17-3.5\n    steps:\n      - uses: actions/checkout\n".to_string();
        let findings = workflow_findings(OTHER_FILE, &other_name, &[]);
        assert_refused_at(
            &findings,
            OTHER_FILE,
            &other_name,
            "image: postgis/postgis:17-3.5",
            "jobs.build.services.db.image",
        );
    }

    #[test]
    fn another_workflow_file_is_read_with_the_same_rules() {
        let tagged =
            "name: Other\njobs:\n  build:\n    runs-on: ubuntu-latest\n    !!str name: Build\n";
        let findings = workflow_findings(OTHER_FILE, tagged, &[]);
        assert_refused_at(&findings, OTHER_FILE, tagged, "!!str name", "on a key");
        assert!(findings[0].contains("jobs.build"), "{findings:?}");

        let flow = "name: Other\njobs:\n  build:\n    runs-on: ubuntu-latest\n    services: {postgres: {image: 'postgres:17'}}\n";
        let findings = workflow_findings(OTHER_FILE, flow, &[]);
        assert_refused_at(
            &findings,
            OTHER_FILE,
            flow,
            "services: {postgres",
            "flow collection",
        );
    }

    #[test]
    fn the_named_jobs_are_required_of_ci_yml_only() {
        // Another file needs none of them, and may have no jobs at all.
        assert!(workflow_findings(OTHER_FILE, "name: Empty\n", &[]).is_empty());
        assert!(workflow_findings(OTHER_FILE, &other_workflow(&running(IMAGE)), &[]).is_empty());
        // ci.yml without them is a finding for each.
        assert_eq!(workflow_image_findings("name: Empty\n").len(), 1);
        let one_job = other_workflow(&running(IMAGE));
        assert_eq!(workflow_image_findings(&one_job).len(), JOBS.len());
    }

    #[test]
    fn workflow_files_are_recognised_by_their_extension() {
        for name in [
            "ci.yml",
            "a.yaml",
            "a.YML",
            "a.Yaml",
            ".hidden.yml",
            "a.b.yml",
        ] {
            assert!(has_workflow_extension(Path::new(name)), "{name}");
        }
        for name in [
            "README.md",
            "a",
            "yml",
            "a.yml.bak",
            "a.yml~",
            "a.json",
            "a.yaml.txt",
        ] {
            assert!(!has_workflow_extension(Path::new(name)), "{name}");
        }
    }
}
