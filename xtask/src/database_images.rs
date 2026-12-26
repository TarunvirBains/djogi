//! Database image pins for the CI workflows and the local compose file.
//!
//! `cargo xtask check-spatial-ci` calls [`findings`] to check that every
//! database the repository's CI jobs and its compose file start runs
//! [`PINNED_IMAGE`], so a test result means the same thing on every CI lane
//! and on a developer's machine.
//!
//! # Purpose
//!
//! The check catches accidental drift: a lane left on an older tag, a job
//! copied from an old example, a compose file edited by hand, a second compose
//! file that Docker Compose would load instead. It is not a security boundary.
//! Someone who writes a file to mislead it can also edit the check, and the
//! check does not try to stop that.
//!
//! # How the files are read
//!
//! Each file is parsed with a YAML 1.2 parser ([`saphyr`]) and checked on the
//! parsed tree. The parser refuses a key written twice in one mapping, and it
//! resolves anchors and aliases as GitHub Actions and Docker Compose resolve
//! them. What the check cannot resolve on its own is reported instead of
//! guessed: a merge key, or a key that is not a plain string, in a mapping the
//! check reads; a GitHub expression in any key; an image that contains `$` (an
//! expression or a Compose variable); a Compose service that builds or
//! inherits its image; a Compose `include`; a job that calls a workflow of
//! another repository; a NEL, LS or PS character, which YAML 1.1 loaders such
//! as Docker Compose's read as a line break; and any other tracked file that
//! Docker Compose loads by default.
//!
//! # What is checked
//!
//! - Every `.yml` and `.yaml` file directly in `.github/workflows`, which are
//!   the files GitHub Actions reads. In every job, a service named `postgres`,
//!   and every service or job container whose image is a database image (see
//!   [`is_database_image`]), must run exactly [`PINNED_IMAGE`].
//! - `ci.yml` must hold every job of [`REQUIRED_JOBS`], and each of them must
//!   declare a `postgres` service.
//! - `docker-compose.yml` follows the same rule for its services and must
//!   declare a `postgres` service.
//!
//! # Not checked
//!
//! - A database started by a step (a script that runs `docker`, a `docker://`
//!   step), by a workflow of another repository, or from a compose file passed
//!   with `-f` or `COMPOSE_FILE`, or kept as an ignored local override.
//! - A PostgreSQL image from another registry or publisher (for example
//!   `ghcr.io/...` or `bitnami/postgresql`) on a service not named `postgres`.
//! - Whether a service starts: Compose profiles and job conditions are not
//!   evaluated, so every declared service is checked.
//! - Text that another YAML loader reads differently from a YAML 1.2 parser,
//!   for example text that is not valid YAML but that a lenient loader
//!   accepts. The parser refuses most such text, which fails the check.
//!
//! Findings name the file and the line. At most [`MAX_FINDINGS_PER_FILE`] are
//! listed per file, and names and images longer than [`MAX_SHOWN_CHARS`]
//! characters are shortened.

use std::{
    fmt::Display,
    path::{Path, PathBuf},
};

use saphyr::{LoadableYamlNode as _, MarkedYamlOwned, ScalarOwned, YamlDataOwned};

/// The image every database container in CI and in the compose file runs.
const PINNED_IMAGE: &str = "postgis/postgis:19-3.7";

/// The jobs of `ci.yml` that each run a `postgres` service on
/// [`PINNED_IMAGE`].
const REQUIRED_JOBS: [&str; 5] = [
    "test",
    "feature-tests",
    "adopter-cli-tests-1",
    "adopter-cli-tests-2",
    "spatial",
];

/// The directory GitHub Actions reads workflow files from. It does not read
/// the files of its subdirectories.
const WORKFLOWS_DIR: &str = ".github/workflows";

/// The workflow file, in [`WORKFLOWS_DIR`], that holds [`REQUIRED_JOBS`].
const CI_WORKFLOW: &str = "ci.yml";

/// The repository's compose file.
const COMPOSE_FILE: &str = "docker-compose.yml";

/// The file names Docker Compose loads when it is not given `-f`: a project
/// file, and an override loaded on top of it. Compose looks for them in the
/// directory it runs in and then in each parent directory.
const COMPOSE_FILE_NAMES: [&str; 8] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
    "compose.override.yaml",
    "compose.override.yml",
    "docker-compose.override.yaml",
    "docker-compose.override.yml",
];

/// Findings listed per file; the rest are counted.
const MAX_FINDINGS_PER_FILE: usize = 50;

/// Characters of a name or an image that a finding shows.
const MAX_SHOWN_CHARS: usize = 64;

/// Characters that YAML 1.2 reads as text and YAML 1.1 loaders, Docker
/// Compose's among them, read as line breaks: NEL, LS and PS.
const DISPUTED_LINE_BREAKS: [char; 3] = ['\u{85}', '\u{2028}', '\u{2029}'];

/// Every finding about the database images of the repository at `root`.
///
/// `tracked` lists the repository's tracked files relative to `root` (see
/// `check_secrets::list_repo_files`). Under act that list is every file on
/// disk, so a compose file that is untracked but present in act's copy of the
/// workspace is reported as a competing file there, although CI, which lists
/// tracked files, does not report it. An `Err` means a file could not be
/// read, which fails the check as a finding does.
pub(crate) fn findings(root: &Path, tracked: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut all = Vec::new();
    let workflows = workflow_files(root)?;
    if !workflows.iter().any(|name| name == CI_WORKFLOW) {
        all.push(format!(
            "{WORKFLOWS_DIR}/{CI_WORKFLOW}: missing; it must hold the jobs {}",
            REQUIRED_JOBS.join(", ")
        ));
    }
    for name in &workflows {
        let source = read(root, &format!("{WORKFLOWS_DIR}/{name}"))?;
        all.extend(check_workflow_file(name, &source));
    }
    let compose = read(root, COMPOSE_FILE)?;
    all.extend(check_compose(&compose));
    all.extend(competing_compose_files(tracked));
    Ok(all)
}

/// The names of the workflow files: the `.yml` and `.yaml` files directly in
/// [`WORKFLOWS_DIR`], sorted.
fn workflow_files(root: &Path) -> Result<Vec<String>, String> {
    let failed = |error: std::io::Error| format!("{WORKFLOWS_DIR}: failed to read: {error}");
    let mut names = Vec::new();
    for entry in djogi::migrate::read_workspace_dir(root, WORKFLOWS_DIR).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(format!(
                "{WORKFLOWS_DIR}: a file name is not UTF-8: {file_name:?}"
            ));
        };
        // Only a directory is passed over. A link is read like a file, so one
        // that leads nowhere fails the check.
        if has_workflow_extension(name) && !entry.file_type().map_err(failed)?.is_dir() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// GitHub Actions reads the `.yml` and `.yaml` files of the workflow
/// directory. The extension is compared without regard to ASCII case, which
/// can only make the check read more files.
fn has_workflow_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
}

/// The text of the file at `relative`, below `root`.
fn read(root: &Path, relative: &str) -> Result<String, String> {
    djogi::migrate::read_workspace_file_to_string(root, relative)
        .map_err(|error| format!("{relative}: failed to read: {error}"))
}

/// The findings for the workflow file `name` of [`WORKFLOWS_DIR`], whose text
/// is `source`. The jobs of [`REQUIRED_JOBS`] are required of `ci.yml` only.
fn check_workflow_file(name: &str, source: &str) -> Vec<String> {
    let required: &[&str] = if name == CI_WORKFLOW {
        &REQUIRED_JOBS
    } else {
        &[]
    };
    let mut findings = Findings::new(&format!("{WORKFLOWS_DIR}/{name}"));
    if let Some(root) = parse_mapping_document(&mut findings, source) {
        refuse_expression_keys(&mut findings, &root);
        check_jobs(&mut findings, &root, required);
    }
    findings.finish()
}

/// The findings for [`COMPOSE_FILE`], whose text is `source`.
fn check_compose(source: &str) -> Vec<String> {
    let mut findings = Findings::new(COMPOSE_FILE);
    if let Some(root) = parse_mapping_document(&mut findings, source)
        && let Some(top) = entries(&mut findings, &root, "the compose file")
    {
        if let Some(include) = top.iter().find(|entry| entry.name == "include") {
            findings.at(
                include.key,
                "`include` adds services from other files, which the guard does not read; write the services in this file",
            );
        }
        let postgres = match top.iter().find(|entry| entry.name == "services") {
            Some(services) => {
                check_services(&mut findings, services.value, "services", Loader::Compose)
            }
            None => PostgresService::Missing,
        };
        if matches!(postgres, PostgresService::Missing) {
            findings.whole(format!(
                "services.postgres is missing; it must run `{PINNED_IMAGE}`"
            ));
        }
    }
    findings.finish()
}

/// Refuse every tracked file, other than [`COMPOSE_FILE`] at the root, that
/// Docker Compose loads by default: in place of the root file, on top of it as
/// an override, or as the project file of the directory it runs in. File names
/// are compared without regard to ASCII case.
fn competing_compose_files(tracked: &[PathBuf]) -> Vec<String> {
    tracked
        .iter()
        .filter(|path| path.as_path() != Path::new(COMPOSE_FILE))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    COMPOSE_FILE_NAMES
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(name))
                })
        })
        .map(|path| {
            format!(
                "{}: Docker Compose can load this file instead of, or on top of, `{COMPOSE_FILE}`; keep the database service in `{COMPOSE_FILE}` alone",
                path.display()
            )
        })
        .collect()
}

/// The findings about one file. At most [`MAX_FINDINGS_PER_FILE`] are kept;
/// the rest are counted.
struct Findings {
    file: String,
    items: Vec<String>,
    omitted: usize,
}

impl Findings {
    fn new(file: &str) -> Self {
        Self {
            file: file.to_string(),
            items: Vec::new(),
            omitted: 0,
        }
    }

    /// Record `message` about the text that starts at `node`.
    fn at(&mut self, node: &MarkedYamlOwned, message: impl Display) {
        self.at_line(node.span.start.line(), message);
    }

    /// Record `message` about line `line`, counted from 1.
    fn at_line(&mut self, line: usize, message: impl Display) {
        let finding = format!("{}:{line}: {message}", self.file);
        self.record(finding);
    }

    /// Record `message` about the file as a whole.
    fn whole(&mut self, message: impl Display) {
        let finding = format!("{}: {message}", self.file);
        self.record(finding);
    }

    fn record(&mut self, finding: String) {
        if self.items.len() < MAX_FINDINGS_PER_FILE {
            self.items.push(finding);
        } else {
            self.omitted += 1;
        }
    }

    /// The findings, followed by a count of those not listed.
    fn finish(mut self) -> Vec<String> {
        if self.omitted > 0 {
            let omitted = self.omitted;
            self.items
                .push(format!("{}: {omitted} more findings not shown", self.file));
        }
        self.items
    }
}

/// The one document of `source`, when it is a mapping; otherwise `None`, with
/// a finding. A key written twice is a parse error, and so, here, is a
/// character of [`DISPUTED_LINE_BREAKS`]: the loaders would not agree on where
/// the lines of the file are.
fn parse_mapping_document(findings: &mut Findings, source: &str) -> Option<MarkedYamlOwned> {
    if let Some(index) = source
        .lines()
        .position(|line| line.contains(DISPUTED_LINE_BREAKS))
    {
        findings.at_line(
            index + 1,
            "holds a NEL, LS or PS character, which some YAML loaders read as a line break and YAML 1.2 does not; remove it",
        );
        return None;
    }
    let documents = match MarkedYamlOwned::load_from_str(source) {
        Ok(documents) => documents,
        Err(error) => {
            let marker = error.marker();
            let column = marker.col() + 1;
            findings.at_line(
                marker.line(),
                format!("cannot be read as YAML (column {column}): {}", error.info()),
            );
            return None;
        }
    };
    if documents.len() != 1 {
        findings.whole(format!(
            "must hold exactly one YAML document, found {}",
            documents.len()
        ));
        return None;
    }
    let root = documents.into_iter().next()?;
    if !matches!(root.data, YamlDataOwned::Mapping(_)) {
        findings.at(&root, "the document must be a mapping");
        return None;
    }
    Some(root)
}

/// One entry of a mapping the check reads.
struct Entry<'a> {
    /// The key, a plain string.
    name: &'a str,
    key: &'a MarkedYamlOwned,
    value: &'a MarkedYamlOwned,
}

/// The entries of `node`, the value at `path`. `None`, with a finding, when
/// `node` is not a mapping, or when one of its keys is a merge key or is not a
/// plain string: what such a mapping holds cannot be known without guessing.
fn entries<'a>(
    findings: &mut Findings,
    node: &'a MarkedYamlOwned,
    path: &str,
) -> Option<Vec<Entry<'a>>> {
    let YamlDataOwned::Mapping(mapping) = &node.data else {
        findings.at(node, format!("{path} must be a mapping"));
        return None;
    };
    let mut list = Vec::with_capacity(mapping.len());
    let mut readable = true;
    for (key, value) in mapping.iter() {
        match &key.data {
            YamlDataOwned::Value(ScalarOwned::String(name)) if name == "<<" => {
                findings.at(
                    key,
                    format!(
                        "{path} has a merge key (`<<`), which the guard does not expand; write the entries out"
                    ),
                );
                readable = false;
            }
            YamlDataOwned::Value(ScalarOwned::String(name)) => list.push(Entry {
                name: name.as_str(),
                key,
                value,
            }),
            _ => {
                findings.at(key, format!("{path} has a key that is not a plain string"));
                readable = false;
            }
        }
    }
    readable.then_some(list)
}

/// Refuse every key of the workflow document, at any depth, that holds a
/// GitHub expression. GitHub Actions evaluates expressions in keys, so the key
/// it acts on is not the key that is written.
fn refuse_expression_keys(findings: &mut Findings, root: &MarkedYamlOwned) {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let first_child = pending.len();
        match &node.data {
            YamlDataOwned::Mapping(mapping) => {
                for (key, value) in mapping.iter() {
                    if let YamlDataOwned::Value(ScalarOwned::String(name)) = &key.data
                        && name.contains("${{")
                    {
                        findings.at(
                            key,
                            format!(
                                "the key `{}` holds a GitHub expression; write keys literally",
                                shown(name)
                            ),
                        );
                    }
                    pending.push(key);
                    pending.push(value);
                }
            }
            YamlDataOwned::Sequence(items) => pending.extend(items.iter()),
            YamlDataOwned::Tagged(_, inner) => pending.push(inner),
            _ => {}
        }
        // Visit the children in document order.
        pending[first_child..].reverse();
    }
}

/// Check every job of the workflow `root`, and that each job named in
/// `required` exists.
fn check_jobs(findings: &mut Findings, root: &MarkedYamlOwned, required: &[&str]) {
    let Some(top) = entries(findings, root, "the workflow") else {
        return;
    };
    let jobs = match top.iter().find(|entry| entry.name == "jobs") {
        Some(entry) => match entries(findings, entry.value, "jobs") {
            Some(jobs) => jobs,
            None => return,
        },
        None => Vec::new(),
    };
    for job in &jobs {
        check_job(findings, job, required.contains(&job.name));
    }
    for &name in required {
        if !jobs.iter().any(|job| job.name == name) {
            findings.whole(format!(
                "jobs.{name} is missing; it must run a `postgres` service on `{PINNED_IMAGE}`"
            ));
        }
    }
}

/// What a `services` mapping says about the `postgres` service.
enum PostgresService {
    Declared,
    Missing,
    /// The services could not be read; a finding already says why.
    Unreadable,
}

/// Check the services, the container and the called workflow of `job`. With
/// `required`, the job must also declare a `postgres` service.
fn check_job(findings: &mut Findings, job: &Entry<'_>, required: bool) {
    let path = format!("jobs.{}", shown(job.name));
    let Some(keys) = entries(findings, job.value, &path) else {
        return;
    };
    let mut postgres = PostgresService::Missing;
    for entry in &keys {
        match entry.name {
            "services" => {
                postgres = check_services(
                    findings,
                    entry.value,
                    &format!("{path}.services"),
                    Loader::GitHubActions,
                );
            }
            "container" => check_container(findings, entry.value, &format!("{path}.container")),
            "uses" => check_called_workflow(findings, entry.value, &path),
            _ => {}
        }
    }
    if required && matches!(postgres, PostgresService::Missing) {
        findings.at(
            job.key,
            format!("{path} has no `postgres` service; it must run one on `{PINNED_IMAGE}`"),
        );
    }
}

/// Check a job container. The job's steps run in it, so a database image
/// there must be [`PINNED_IMAGE`] too. It is written either as an image or as
/// a mapping with an `image`.
fn check_container(findings: &mut Findings, container: &MarkedYamlOwned, path: &str) {
    if !matches!(container.data, YamlDataOwned::Mapping(_)) {
        check_image(findings, container, path, false);
        return;
    }
    let Some(keys) = entries(findings, container, path) else {
        return;
    };
    if let Some(image) = keys.iter().find(|entry| entry.name == "image") {
        check_image(findings, image.value, &format!("{path}.image"), false);
    }
}

/// A job that calls a workflow of another repository starts services this
/// check cannot see. A workflow of this repository (`./...`) is a file of
/// [`WORKFLOWS_DIR`] and is checked on its own.
fn check_called_workflow(findings: &mut Findings, target: &MarkedYamlOwned, job_path: &str) {
    match scalar_string(target) {
        Some(called) if called.starts_with("./") => {}
        Some(called) => findings.at(
            target,
            format!(
                "{job_path} calls `{}`, a workflow outside this repository; the guard cannot check the services it starts; copy the workflow into `{WORKFLOWS_DIR}` and call it with a `./` path",
                shown(called)
            ),
        ),
        None => findings.at(target, format!("{job_path}.uses must be a string")),
    }
}

/// The program that reads a file, for the rules only one of them has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Loader {
    GitHubActions,
    Compose,
}

/// Check every service of `node`, the `services` mapping at `path`, and say
/// whether it declares a `postgres` service.
fn check_services(
    findings: &mut Findings,
    node: &MarkedYamlOwned,
    path: &str,
    loader: Loader,
) -> PostgresService {
    let Some(services) = entries(findings, node, path) else {
        return PostgresService::Unreadable;
    };
    for service in &services {
        let service_path = format!("{path}.{}", shown(service.name));
        let named_postgres = service.name == "postgres";
        let Some(keys) = entries(findings, service.value, &service_path) else {
            continue;
        };
        if loader == Loader::Compose {
            refuse_compose_builds(findings, &keys, &service_path);
        }
        match keys.iter().find(|entry| entry.name == "image") {
            Some(image) => check_image(
                findings,
                image.value,
                &format!("{service_path}.image"),
                named_postgres,
            ),
            None if named_postgres => findings.at(
                service.key,
                format!("{service_path} has no image; it must be `{PINNED_IMAGE}`"),
            ),
            None => {}
        }
    }
    if services.iter().any(|service| service.name == "postgres") {
        PostgresService::Declared
    } else {
        PostgresService::Missing
    }
}

/// Refuse a compose service whose image the check cannot see: one that builds
/// its image, or that inherits another service. A build can produce any
/// server under any name, so this applies to every service.
fn refuse_compose_builds(findings: &mut Findings, keys: &[Entry<'_>], service_path: &str) {
    for entry in keys {
        match entry.name {
            "build" => findings.at(
                entry.key,
                format!(
                    "{service_path} builds its image (`build`); the guard cannot check what it builds; use a published image, or move the service to a file passed with `-f`"
                ),
            ),
            "extends" => findings.at(
                entry.key,
                format!(
                    "{service_path} extends another service (`extends`); the guard does not read inherited services; write the service out in full"
                ),
            ),
            "pull_policy" if scalar_string(entry.value) == Some("build") => findings.at(
                entry.value,
                format!(
                    "{service_path} builds its image when it is pulled (`pull_policy: build`); remove `pull_policy: build` and use a published image"
                ),
            ),
            _ => {}
        }
    }
}

/// Check the image `node`, the value at `path`. A database image, and any
/// image of a service named `postgres` (`named_postgres`), must be exactly
/// [`PINNED_IMAGE`]. An image that contains `$` is refused whatever the
/// service: GitHub Actions evaluates `${{ ... }}` and Docker Compose
/// interpolates `$NAME` and `${NAME}` in it, so the written text is not the
/// image that runs.
fn check_image(findings: &mut Findings, node: &MarkedYamlOwned, path: &str, named_postgres: bool) {
    let Some(image) = scalar_string(node) else {
        findings.at(node, format!("{path} must be a string"));
        return;
    };
    if image.contains('$') {
        findings.at(
            node,
            format!(
                "{path} is `{}`, chosen by an expression or a variable; write the image literally",
                shown(image)
            ),
        );
    } else if (named_postgres || is_database_image(image)) && image != PINNED_IMAGE {
        findings.at(
            node,
            format!("{path} is `{}`; it must be `{PINNED_IMAGE}`", shown(image)),
        );
    }
}

/// The text of `node` when it is a string scalar.
fn scalar_string(node: &MarkedYamlOwned) -> Option<&str> {
    match &node.data {
        YamlDataOwned::Value(ScalarOwned::String(text)) => Some(text.as_str()),
        _ => None,
    }
}

/// Whether `image` is a PostgreSQL server image: its repository is `postgres`
/// or `postgis/postgis`, compared without regard to ASCII case, after removing
/// surrounding whitespace, a `docker://` prefix, a Docker Hub registry name
/// (`docker.io/` or `index.docker.io/`) and the `library/` namespace of Docker
/// Hub's official images, and without the tag or the digest.
/// `postgrest/postgrest`, `bitnami/postgresql` and images of other registries
/// are not database images by this rule.
fn is_database_image(image: &str) -> bool {
    let reference = image.trim().to_ascii_lowercase();
    let name = reference
        .strip_prefix("docker://")
        .unwrap_or(reference.as_str());
    let name = name
        .strip_prefix("docker.io/")
        .or_else(|| name.strip_prefix("index.docker.io/"))
        .unwrap_or(name);
    let name = name.strip_prefix("library/").unwrap_or(name);
    matches!(repository(name), "postgres" | "postgis/postgis")
}

/// `reference` without its digest (from `@`) and its tag (from a `:` after the
/// last `/`).
fn repository(reference: &str) -> &str {
    let name = reference
        .split_once('@')
        .map_or(reference, |(name, _)| name);
    let last_component = name.rfind('/').map_or(0, |slash| slash + 1);
    match name[last_component..].find(':') {
        Some(colon) => &name[..last_component + colon],
        None => name,
    }
}

/// `text` as a finding shows it: at most [`MAX_SHOWN_CHARS`] characters,
/// control characters replaced, and `...` when it was cut.
fn shown(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(MAX_SHOWN_CHARS)
        .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
        .collect();
    if text.chars().nth(MAX_SHOWN_CHARS).is_some() {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use saphyr::{LoadableYamlNode as _, MarkedYamlOwned, YamlDataOwned};

    use super::{
        check_compose, check_workflow_file, competing_compose_files, findings,
        has_workflow_extension, is_database_image, workflow_files,
    };

    // The fixtures write the pinned image and the database job names out in
    // full. They are not taken from the constants under test, so a mistaken
    // change to a constant fails these tests instead of moving with them.

    /// The image every database container must run.
    const IMAGE: &str = "postgis/postgis:19-3.7";
    /// The jobs `ci.yml` must hold.
    const JOBS: [&str; 5] = [
        "test",
        "feature-tests",
        "adopter-cli-tests-1",
        "adopter-cli-tests-2",
        "spatial",
    ];
    /// The workflow file that holds the jobs, as findings name it.
    const CI: &str = ".github/workflows/ci.yml";
    /// Another workflow file, as findings name it.
    const OTHER: &str = ".github/workflows/other.yml";
    /// The compose file, as findings name it.
    const COMPOSE: &str = "docker-compose.yml";

    // ---- parser contract -------------------------------------------------
    // The guard relies on these behaviours of the YAML parser. They are
    // checked on their own so that a parser upgrade that changes one of them
    // fails here, with a clear name.

    /// The documents of `source`, which must load.
    fn load(source: &str) -> Vec<MarkedYamlOwned> {
        MarkedYamlOwned::load_from_str(source).expect("valid YAML")
    }

    #[test]
    fn parser_refuses_a_key_written_twice_at_the_repeat() {
        for source in [
            "a:\n  image: x\n  image: y\n",
            "a:\n  image: x\n  \"image\": y\n",
            "a:\n  image: x\n  'image': y\n",
            "a:\n  image: x\n  !!str image: y\n",
            "a:\n  image: x\n  ? image\n  : y\n",
        ] {
            let error = MarkedYamlOwned::load_from_str(source).expect_err(source);
            assert_eq!(error.marker().line(), 3, "{source:?}: {error}");
            assert!(error.info().contains("duplicate"), "{source:?}: {error}");
        }
    }

    #[test]
    fn parser_resolves_aliases_as_copies() {
        let documents = load("base: &base\n  image: postgres:17\nservice: *base\n");
        let service = documents[0]
            .data
            .as_mapping_get("service")
            .expect("service");
        let image = service.data.as_mapping_get("image").expect("image");
        assert_eq!(image.data.as_str(), Some("postgres:17"));
    }

    #[test]
    fn parser_keeps_a_merge_key_as_an_ordinary_key() {
        // The guard refuses `<<` because this parser does not merge.
        let documents = load("base: &base\n  image: postgres:17\nservice:\n  <<: *base\n");
        let service = documents[0]
            .data
            .as_mapping_get("service")
            .expect("service");
        assert!(service.data.as_mapping_get("<<").is_some(), "{service:?}");
        assert!(
            service.data.as_mapping_get("image").is_none(),
            "{service:?}"
        );
    }

    #[test]
    fn parser_wraps_custom_tags_and_resolves_core_tags() {
        let documents = load("a: !custom x\nb: !!str 17\n");
        let a = documents[0].data.as_mapping_get("a").expect("a");
        assert!(matches!(a.data, YamlDataOwned::Tagged(..)), "{a:?}");
        let b = documents[0].data.as_mapping_get("b").expect("b");
        assert_eq!(b.data.as_str(), Some("17"), "{b:?}");
    }

    #[test]
    fn parser_reads_plain_words_as_strings() {
        // YAML 1.2: `on` (the workflow trigger key), `yes` and `off` are
        // strings, not booleans.
        let documents = load("on: push\nyes: 1\noff: 2\n");
        for key in ["on", "yes", "off"] {
            assert!(documents[0].data.as_mapping_get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn parser_accepts_a_byte_order_mark_and_counts_documents() {
        assert_eq!(load("\u{feff}services: {}\n").len(), 1);
        assert_eq!(load("").len(), 0);
        assert_eq!(load("a: 1\n---\nb: 2\n").len(), 2);
    }

    #[test]
    fn parser_numbers_lines_from_one() {
        let documents = load("a: 1\nb: 2\n");
        let YamlDataOwned::Mapping(mapping) = &documents[0].data else {
            panic!("a mapping: {:?}", documents[0]);
        };
        let lines: Vec<usize> = mapping
            .iter()
            .map(|(key, _)| key.span.start.line())
            .collect();
        assert_eq!(lines, [1, 2]);
    }

    // ---- fixtures ----------------------------------------------------------

    /// A workflow job `name` whose `services` mapping is `services` (written
    /// at six spaces), as `ci.yml` writes its jobs.
    fn job(name: &str, services: &str) -> String {
        format!(
            "  {name}:\n    runs-on: ubuntu-latest\n    services:\n{services}    steps:\n      - uses: actions/checkout@v4\n"
        )
    }

    /// A service `name` on `image`, written at six spaces.
    fn service(name: &str, image: &str) -> String {
        format!("      {name}:\n        image: {image}\n        ports:\n          - 5432:5432\n")
    }

    /// `ci.yml`: a `check` job, the five database lanes on the pinned image,
    /// then `extra`. With `replace`, the lane it names is written as the given
    /// text instead; an empty text drops the lane.
    fn ci(replace: Option<(&str, &str)>, extra: &str) -> String {
        let mut text = String::from(
            "name: CI\non:\n  push:\n    branches: [main]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo xtask check-spatial-ci\n",
        );
        for name in JOBS {
            match replace {
                Some((replaced, replacement)) if replaced == name => text.push_str(replacement),
                _ => text.push_str(&job(name, &service("postgres", IMAGE))),
            }
        }
        text.push_str(extra);
        text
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

    /// Assert that `found` is one finding about `file`, at the line of
    /// `source` that contains `needle`, and that it contains `words`.
    fn assert_one_at(found: &[String], file: &str, source: &str, needle: &str, words: &str) {
        assert_eq!(found.len(), 1, "{found:?}");
        let prefix = format!("{file}:{}: ", line_of(source, needle));
        assert!(
            found[0].starts_with(&prefix),
            "expected {prefix:?} at the start of {found:?}"
        );
        assert!(found[0].contains(words), "expected {words:?} in {found:?}");
    }

    /// A fresh directory for one test, as (the temporary directory, the
    /// root). The helpers check that every path stays below the root.
    fn temp_root(label: &str) -> (PathBuf, PathBuf) {
        let temp = std::env::temp_dir()
            .canonicalize()
            .expect("temporary directory");
        let name = format!("djogi-database-images-{label}-{}", std::process::id());
        let root =
            djogi::migrate::resolve_write_workspace_path(&temp, &name).expect("resolve the root");
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        djogi::migrate::create_workspace_dir_all(&temp, &root).expect("create the root");
        let root = root.canonicalize().expect("canonical root");
        (temp, root)
    }

    /// Write `text` to `relative`, below `root`.
    fn write(root: &Path, relative: &str, text: &str) {
        djogi::migrate::write_workspace_file(root, relative, text.as_bytes())
            .expect("write a fixture");
    }

    /// One database lane as `ci.yml` writes it: comments, a nested mapping, a
    /// sequence of ports, a folded block scalar of options holding
    /// `image:`-shaped text, expressions in values, and a script that looks
    /// like a service. `@JOB@` stands for the job name.
    const REALISTIC_LANE: &str = r#"  @JOB@:
    name: Lane @JOB@
    runs-on: ubuntu-latest

    services:
      postgres:
        # One image everywhere — comments may hold any text.
        image: postgis/postgis:19-3.7 # trailing comment
        env:
          POSTGRES_USER: djogi
          POSTGRES_DB: djogi_test
        ports:
          - 5432:5432
        options: >-
          --health-cmd "pg_isready -U djogi"
          --health-interval 2s
          image: folded-text-is-not-an-entry

    steps:
      - uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7
      - name: Free disk space on GHA runner
        if: ${{ !env.ACT }}
        run: |
          sudo rm -rf /usr/share/dotnet
          services:
            postgres:
              image: a-script-is-not-a-service:1
      - name: Cache cargo target
        uses: actions/cache@27d5ce7f107fe9357f9df03efb73ab90386fccae # v5
        with:
          path: target
          key: ${{ runner.os }}-cargo-target-test
"#;

    /// A workflow shaped like the repository's `ci.yml` around the five lanes:
    /// top-level keys, flow sequences, blank lines and jobs without services.
    fn realistic_workflow() -> String {
        let lanes: String = JOBS
            .iter()
            .map(|name| REALISTIC_LANE.replace("@JOB@", name))
            .collect();
        format!(
            "# Workflow comment\nname: CI\n\non:\n  push:\n    branches: [main]\n  pull_request:\n    branches: [main]\n\nenv:\n  CARGO_TERM_COLOR: always\n\npermissions:\n  contents: read\n  pull-requests: read\n\njobs:\n  check:\n    name: Check\n    runs-on: ubuntu-latest\n\n    steps:\n      - uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7\n      - name: Spatial CI manifest policy\n        run: cargo xtask check-spatial-ci\n\n{lanes}  msrv:\n    name: MSRV (Rust 1.95)\n    runs-on: ubuntu-latest\n    needs: [check]\n    env:\n      RUSTFLAGS: \"\"\n    steps:\n      - uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7\n"
        )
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

    /// A workflow of the shape of the repository's public-text workflow: jobs
    /// with `needs`, `if`, `outputs` and `permissions`, expressions in values,
    /// and a script that looks like a service.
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

    /// A workflow of the shape of the repository's label workflow: a script in
    /// a block scalar that uses `${...}` template literals.
    const SCRIPT_WORKFLOW: &str = r#"name: Auto-classify bug labels

on:
  issues:
    types: [opened, edited, labeled, unlabeled]

permissions:
  contents: read
  issues: write

jobs:
  sync:
    name: Auto-tag bug subcategories and parents
    runs-on: ubuntu-latest

    steps:
      - name: Auto-tag from title/body keywords
        uses: actions/github-script@d746ffe35508b1917358783b479e04febd2b8f71 # v9.0.0
        with:
          script: |
            const issue = context.payload.issue;
            if (!issue) {
              return;
            }
            const text = `${issue.title ?? ""} ${issue.body ?? ""}`.toLowerCase();
"#;

    /// The compose file as the repository has it, without its credentials.
    const REPOSITORY_COMPOSE: &str = r#"# Local development database.
services:
  postgres:
    image: postgis/postgis:19-3.7
    ports:
      # Bind to loopback explicitly.
      - "127.0.0.1:5432:5432"
    environment:
      POSTGRES_USER: djogi
      POSTGRES_DB: djogi_test
    volumes:
      # A volume that holds a cluster of an older major version is not reused.
      # `docker compose down -v` deletes this volume and everything in it.
      - djogi_pgdata:/var/lib/postgresql
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U djogi"]
      interval: 2s
      timeout: 5s
      retries: 10

volumes:
  djogi_pgdata:
"#;

    // ---- workflow files -----------------------------------------------------

    #[test]
    fn pinned_lanes_produce_no_findings() {
        let found = check_workflow_file("ci.yml", &ci(None, ""));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_workflow_shaped_like_the_repository_workflow_produces_no_findings() {
        let text = realistic_workflow();
        for (variant, source) in [
            ("LF", text.clone()),
            ("CRLF", text.replace('\n', "\r\n")),
            ("byte order mark", format!("\u{feff}{text}")),
        ] {
            let found = check_workflow_file("ci.yml", &source);
            assert!(found.is_empty(), "{variant}: {found:?}");
        }
    }

    #[test]
    fn the_other_repository_workflows_produce_no_findings() {
        for (name, source) in [
            ("devskim.yml", DEVSKIM_WORKFLOW),
            ("public-text-secrets.yml", JOB_CHAIN_WORKFLOW),
            ("issue-label-root-sync.yml", SCRIPT_WORKFLOW),
        ] {
            let found = check_workflow_file(name, source);
            assert!(found.is_empty(), "{name}: {found:?}");
        }
    }

    #[test]
    fn each_required_job_must_exist() {
        for name in JOBS {
            let found = check_workflow_file("ci.yml", &ci(Some((name, "")), ""));
            assert_eq!(
                found,
                [format!(
                    "{CI}: jobs.{name} is missing; it must run a `postgres` service on `{IMAGE}`"
                )],
                "without {name}"
            );
        }
    }

    #[test]
    fn each_required_job_must_declare_a_postgres_service() {
        for name in JOBS {
            for replacement in [
                job(name, &service("cache", "redis:7")),
                format!(
                    "  {name}:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ready\n"
                ),
            ] {
                let source = ci(Some((name, replacement.as_str())), "");
                let found = check_workflow_file("ci.yml", &source);
                assert_one_at(
                    &found,
                    CI,
                    &source,
                    &format!("  {name}:"),
                    &format!("jobs.{name} has no `postgres` service; it must run one on `{IMAGE}`"),
                );
            }
        }
    }

    #[test]
    fn a_lane_on_another_image_is_reported() {
        // `redis:7` is not a database image, but the service is named
        // `postgres`.
        for image in ["postgis/postgis:17-3.5", "postgres:17", "redis:7"] {
            let lane = job("feature-tests", &service("postgres", image));
            let source = ci(Some(("feature-tests", lane.as_str())), "");
            let found = check_workflow_file("ci.yml", &source);
            assert_one_at(
                &found,
                CI,
                &source,
                &format!("image: {image}"),
                &format!(
                    "jobs.feature-tests.services.postgres.image is `{image}`; it must be `{IMAGE}`"
                ),
            );
        }
    }

    #[test]
    fn a_postgres_service_without_an_image_is_reported() {
        let lane = job(
            "adopter-cli-tests-2",
            "      postgres:\n        ports:\n          - 5432:5432\n",
        );
        let source = ci(Some(("adopter-cli-tests-2", lane.as_str())), "");
        let found = check_workflow_file("ci.yml", &source);
        // The job line, `runs-on`, `services:`, then the service.
        let service_line = line_of(&source, "  adopter-cli-tests-2:") + 3;
        assert_eq!(
            found,
            [format!(
                "{CI}:{service_line}: jobs.adopter-cli-tests-2.services.postgres has no image; it must be `{IMAGE}`"
            )]
        );
    }

    #[test]
    fn a_database_service_in_any_job_or_file_must_run_the_pinned_image() {
        let source = ci(
            None,
            &job("integration-db", &service("postgres", "postgres:17")),
        );
        let found = check_workflow_file("ci.yml", &source);
        assert_one_at(
            &found,
            CI,
            &source,
            "image: postgres:17",
            "jobs.integration-db.services.postgres.image is `postgres:17`",
        );

        let pinned = ci(None, &job("integration-db", &service("postgres", IMAGE)));
        assert!(check_workflow_file("ci.yml", &pinned).is_empty());

        let other = format!(
            "name: Other\njobs:\n{}",
            job("build", &service("db", "postgis/postgis:17-3.5"))
        );
        let found = check_workflow_file("other.yml", &other);
        assert_one_at(
            &found,
            OTHER,
            &other,
            "image: postgis/postgis:17-3.5",
            "jobs.build.services.db.image is `postgis/postgis:17-3.5`",
        );
    }

    #[test]
    fn alternative_spellings_of_a_database_image_are_reported() {
        for image in [
            "docker.io/library/postgres:17",
            "docker.io/postgis/postgis:17-3.5",
            "docker://postgres:17",
            "library/postgres:17",
        ] {
            let source = ci(None, &job("extra", &service("db", image)));
            let found = check_workflow_file("ci.yml", &source);
            assert_one_at(
                &found,
                CI,
                &source,
                &format!("image: {image}"),
                &format!("jobs.extra.services.db.image is `{image}`; it must be `{IMAGE}`"),
            );
        }
    }

    #[test]
    fn a_job_container_on_a_database_image_must_run_the_pinned_image() {
        let short = "  extra:\n    runs-on: ubuntu-latest\n    container: postgres:17\n    steps:\n      - run: psql --version\n";
        let source = ci(None, short);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "container: postgres:17",
            "jobs.extra.container is `postgres:17`; it must be",
        );

        let long = "  extra:\n    runs-on: ubuntu-latest\n    container:\n      image: postgis/postgis:17-3.5\n    steps:\n      - run: psql --version\n";
        let source = ci(None, long);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "image: postgis/postgis:17-3.5",
            "jobs.extra.container.image is `postgis/postgis:17-3.5`",
        );

        for fine in [
            "  extra:\n    runs-on: ubuntu-latest\n    container: rust:1.95\n    steps:\n      - run: cargo --version\n",
            "  extra:\n    runs-on: ubuntu-latest\n    container:\n      image: postgis/postgis:19-3.7\n    steps:\n      - run: psql --version\n",
        ] {
            let found = check_workflow_file("ci.yml", &ci(None, fine));
            assert!(found.is_empty(), "{fine:?}: {found:?}");
        }
    }

    #[test]
    fn a_reusable_workflow_from_another_repository_is_refused() {
        let remote = "  shared:\n    uses: octo-org/ci/.github/workflows/database.yml@v1\n";
        let source = ci(None, remote);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "uses: octo-org",
            "jobs.shared calls `octo-org/ci/.github/workflows/database.yml@v1`, a workflow outside this repository; the guard cannot check the services it starts; copy the workflow into `.github/workflows` and call it with a `./` path",
        );

        let local = "  shared:\n    uses: ./.github/workflows/database.yml\n";
        assert!(check_workflow_file("ci.yml", &ci(None, local)).is_empty());
    }

    #[test]
    fn an_expression_in_a_key_is_refused() {
        // GitHub Actions evaluates the key, so this job declares
        // `services.postgres` on `postgres:17`.
        let hidden = "  extra:\n    runs-on: ubuntu-latest\n    \"${{ 'services' }}\":\n      postgres:\n        image: postgres:17\n        env:\n          POSTGRES_USER: djogi\n    steps:\n      - run: echo ready\n";
        let source = ci(None, hidden);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "${{ 'services' }}",
            "the key `${{ 'services' }}` holds a GitHub expression",
        );

        let root = "\"${{ 'jobs' }}\":\n  build:\n    runs-on: ubuntu-latest\n";
        assert_one_at(
            &check_workflow_file("other.yml", root),
            OTHER,
            root,
            "${{ 'jobs' }}",
            "holds a GitHub expression",
        );

        let lane = job(
            "test",
            "      postgres:\n        image: postgis/postgis:19-3.7\n        \"${{ 'image' }}\": postgres:17\n",
        );
        let source = ci(Some(("test", lane.as_str())), "");
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "${{ 'image' }}",
            "holds a GitHub expression",
        );

        let job_id =
            "  \"${{ 'db' }}\":\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ready\n";
        let source = ci(None, job_id);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "${{ 'db' }}",
            "holds a GitHub expression",
        );

        let named = job(
            "extra",
            "      \"${{ 'postgres' }}\":\n        image: postgis/postgis:19-3.7\n",
        );
        let source = ci(None, &named);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "${{ 'postgres' }}",
            "holds a GitHub expression",
        );
    }

    #[test]
    fn an_image_chosen_by_an_expression_or_a_variable_is_refused() {
        // Refused whatever the service and whatever a matrix would hold.
        for (name, image) in [
            ("db", "${{ matrix.db_image }}"),
            ("cache", "${{ matrix.cache }}"),
        ] {
            let source = ci(None, &job("extra", &service(name, image)));
            assert_one_at(
                &check_workflow_file("ci.yml", &source),
                CI,
                &source,
                &format!("image: {image}"),
                &format!(
                    "jobs.extra.services.{name}.image is `{image}`, chosen by an expression or a variable; write the image literally"
                ),
            );
        }

        let lane = job("spatial", &service("postgres", "${{ matrix.image }}"));
        let source = ci(Some(("spatial", lane.as_str())), "");
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "matrix.image",
            "chosen by an expression or a variable",
        );

        for image in ["${DB_IMAGE:-postgres:17}", "$DB_IMAGE"] {
            let compose = format!("services:\n  postgres:\n    image: {image}\n");
            assert_one_at(
                &check_compose(&compose),
                COMPOSE,
                &compose,
                "image:",
                &format!(
                    "services.postgres.image is `{image}`, chosen by an expression or a variable"
                ),
            );
        }
    }

    #[test]
    fn expressions_in_other_values_are_accepted() {
        let extra = "  matrix-job:\n    runs-on: ${{ matrix.os }}\n    if: ${{ !env.ACT }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n    env:\n      ACTOR: ${{ github.actor }}\n    steps:\n      - run: echo ${{ github.sha }}\n";
        let found = check_workflow_file("ci.yml", &ci(None, extra));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_key_written_twice_is_refused_in_any_job_or_file() {
        // A service written twice in a job outside the five named ones.
        let twice = "  extra:\n    runs-on: ubuntu-latest\n    services:\n      postgres:\n        image: postgis/postgis:19-3.7\n      \"postgres\":\n        image: postgis/postgis:19-3.7\n    steps:\n      - run: echo ready\n";
        let source = ci(None, twice);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "\"postgres\":",
            "cannot be read as YAML",
        );

        // A job written twice.
        let jobs_twice = format!(
            "{}{}",
            job("extra", &service("cache", "redis:7")),
            job("'extra'", &service("cache", "redis:7"))
        );
        let source = ci(None, &jobs_twice);
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "'extra':",
            "duplicate",
        );

        // An image written twice with different quoting.
        let lane = job(
            "test",
            "      postgres:\n        image: postgis/postgis:19-3.7\n        'image': postgres:17\n",
        );
        let source = ci(Some(("test", lane.as_str())), "");
        assert_one_at(
            &check_workflow_file("ci.yml", &source),
            CI,
            &source,
            "'image': postgres:17",
            "duplicate",
        );

        let compose = "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n    !!str image: postgres:17\n";
        assert_one_at(
            &check_compose(compose),
            COMPOSE,
            compose,
            "!!str image",
            "duplicate",
        );
    }

    #[test]
    fn a_merge_key_in_a_checked_mapping_is_refused() {
        // Docker Compose would merge the anchored mapping and run
        // `postgres:17`; the guard does not merge, so it refuses.
        let compose = "x-database: &database\n  image: postgres:17\nservices:\n  postgres:\n    <<: *database\n";
        assert_one_at(
            &check_compose(compose),
            COMPOSE,
            compose,
            "<<: *database",
            "services.postgres has a merge key (`<<`)",
        );

        let workflow = "x-job: &job\n  runs-on: ubuntu-latest\njobs:\n  build:\n    <<: *job\n    steps:\n      - run: echo ready\n";
        assert_one_at(
            &check_workflow_file("other.yml", workflow),
            OTHER,
            workflow,
            "<<: *job",
            "jobs.build has a merge key (`<<`)",
        );
    }

    #[test]
    fn a_key_that_is_not_a_plain_string_is_refused_in_a_checked_mapping() {
        let number = "services:\n  5432:\n    image: postgres:17\n";
        assert_one_at(
            &check_compose(number),
            COMPOSE,
            number,
            "5432:",
            "services has a key that is not a plain string",
        );

        let boolean = "jobs:\n  true:\n    runs-on: ubuntu-latest\n";
        assert_one_at(
            &check_workflow_file("other.yml", boolean),
            OTHER,
            boolean,
            "true:",
            "jobs has a key that is not a plain string",
        );

        let tagged = "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n    !custom image: postgres:17\n";
        assert_one_at(
            &check_compose(tagged),
            COMPOSE,
            tagged,
            "!custom image",
            "services.postgres has a key that is not a plain string",
        );
    }

    #[test]
    fn a_value_of_the_wrong_kind_is_refused() {
        for (lane, needle, words) in [
            (
                job("test", "      postgres: postgis/postgis:19-3.7\n"),
                "postgres: postgis",
                "jobs.test.services.postgres must be a mapping",
            ),
            (
                "  test:\n    runs-on: ubuntu-latest\n    services: none\n    steps:\n      - run: echo ready\n".to_string(),
                "services: none",
                "jobs.test.services must be a mapping",
            ),
            (
                job("test", "      postgres:\n        image: [postgis/postgis:19-3.7]\n"),
                "image: [",
                "jobs.test.services.postgres.image must be a string",
            ),
            (
                job("test", "      postgres:\n        image: !custom postgis/postgis:19-3.7\n"),
                "image: !custom",
                "jobs.test.services.postgres.image must be a string",
            ),
        ] {
            let source = ci(Some(("test", lane.as_str())), "");
            assert_one_at(&check_workflow_file("ci.yml", &source), CI, &source, needle, words);
        }
    }

    #[test]
    fn a_decoy_image_inside_a_multi_line_scalar_does_not_pass() {
        // Docker Compose reads `postgres:17` as the image of both files: the
        // pinned image is text inside a quoted value that runs over several
        // lines. A YAML 1.2 parser refuses the continuation lines, which are
        // not indented below the key, so the file cannot be read: the check
        // reports that once, at the line where the quoted value starts.
        for (source, quoted_value) in [
            (
                "services:\n  postgres:\n    environment:\n      POSTGRES_USER: djogi\n      NOTE: \"example\n    image: postgis/postgis:19-3.7\nx-note: end\"\n    image: postgres:17\n",
                "NOTE: \"example",
            ),
            (
                "services:\n  postgres:\n    environment: {POSTGRES_USER: djogi, A: don't, NOTE: '}\n    image: postgis/postgis:19-3.7\nx-note: end'}\n    image: postgres:17\n",
                "NOTE: '}",
            ),
        ] {
            let found = check_compose(source);
            assert_eq!(found.len(), 1, "{source:?}: {found:?}");
            let expected = format!(
                "{COMPOSE}:{}: cannot be read as YAML (column ",
                line_of(source, quoted_value)
            );
            assert!(
                found[0].starts_with(&expected),
                "expected {expected:?} at the start of {found:?}"
            );
        }
    }

    #[test]
    fn text_that_is_not_yaml_is_reported() {
        let found = check_compose("services: {postgres: {image: x}\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("docker-compose.yml:"), "{found:?}");
        assert!(found[0].contains("cannot be read as YAML"), "{found:?}");
    }

    #[test]
    fn a_file_must_hold_one_mapping_document() {
        assert_eq!(
            check_compose(""),
            ["docker-compose.yml: must hold exactly one YAML document, found 0"]
        );
        let two = format!("services:\n  postgres:\n    image: {IMAGE}\n---\nservices: {{}}\n");
        assert_eq!(
            check_compose(&two),
            ["docker-compose.yml: must hold exactly one YAML document, found 2"]
        );
        assert_eq!(
            check_compose("hello\n"),
            ["docker-compose.yml:1: the document must be a mapping"]
        );
    }

    #[test]
    fn a_line_break_that_yaml_loaders_disagree_on_is_refused() {
        // Docker Compose's loader ends the comment at each LS and reads a
        // `replica` service on `postgres:17`; a YAML 1.2 parser reads one
        // comment line.
        let compose = "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n  # note\u{2028}  replica:\u{2028}    image: postgres:17\n";
        assert_one_at(
            &check_compose(compose),
            COMPOSE,
            compose,
            "# note",
            "holds a NEL, LS or PS character",
        );

        let paragraph = "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n  # note\u{2029}  replica:\n";
        assert_one_at(
            &check_compose(paragraph),
            COMPOSE,
            paragraph,
            "# note",
            "holds a NEL, LS or PS character",
        );

        let workflow = format!("{}# end\u{85}\n", ci(None, ""));
        let found = check_workflow_file("ci.yml", &workflow);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("holds a NEL, LS or PS character"),
            "{found:?}"
        );
    }

    // ---- compose file -----------------------------------------------------

    #[test]
    fn a_compose_file_shaped_like_the_repository_compose_file_produces_no_findings() {
        let found = check_compose(REPOSITORY_COMPOSE);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn valid_yaml_in_other_styles_is_accepted() {
        for (case, source) in [
            (
                "byte order mark",
                "\u{feff}services:\n  postgres:\n    image: postgis/postgis:19-3.7\n",
            ),
            (
                "apostrophe in a flow sequence",
                "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n    environment: [NOTE=don't]\n",
            ),
            (
                "flow mapping service",
                "services:\n  postgres: {image: 'postgis/postgis:19-3.7'}\n",
            ),
            (
                "document start marker",
                "---\nservices:\n  postgres:\n    image: postgis/postgis:19-3.7\n",
            ),
            (
                "indentless sequence",
                "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n    ports:\n    - \"5432:5432\"\n",
            ),
            (
                "an API server beside the database",
                "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n  api:\n    image: postgrest/postgrest:v12.2.3\n",
            ),
            (
                "a final bare carriage return",
                "services:\n  postgres:\n    image: postgis/postgis:19-3.7\r",
            ),
        ] {
            let found = check_compose(source);
            assert!(found.is_empty(), "{case}: {found:?}");
        }
    }

    #[test]
    fn the_compose_postgres_service_must_run_the_pinned_image() {
        let wrong = "services:\n  postgres:\n    image: postgis/postgis:17-3.5\n";
        assert_one_at(
            &check_compose(wrong),
            COMPOSE,
            wrong,
            "image:",
            "services.postgres.image is `postgis/postgis:17-3.5`; it must be `postgis/postgis:19-3.7`",
        );

        let missing = "services:\n  postgres:\n    ports:\n      - 5432:5432\n";
        assert_one_at(
            &check_compose(missing),
            COMPOSE,
            missing,
            "  postgres:",
            "services.postgres has no image",
        );

        // The pinned image on another service does not stand in for it.
        let elsewhere = "services:\n  postgres:\n    ports:\n      - 5432:5432\n  cache:\n    image: postgis/postgis:19-3.7\n";
        assert_one_at(
            &check_compose(elsewhere),
            COMPOSE,
            elsewhere,
            "  postgres:",
            "services.postgres has no image",
        );
    }

    #[test]
    fn a_compose_file_without_a_postgres_service_is_reported() {
        for source in [
            "services:\n  cache:\n    image: redis:7\n",
            "volumes:\n  data:\n",
        ] {
            assert_eq!(
                check_compose(source),
                [
                    "docker-compose.yml: services.postgres is missing; it must run `postgis/postgis:19-3.7`"
                ],
                "{source:?}"
            );
        }
    }

    #[test]
    fn another_compose_database_service_must_run_the_pinned_image() {
        // Profiles are not evaluated: a service that starts only with a
        // profile is checked like any other.
        for replica in [
            "  replica:\n    image: postgres:17\n",
            "  replica:\n    profiles: [legacy]\n    image: postgres:17\n",
        ] {
            let source = format!("services:\n  postgres:\n    image: {IMAGE}\n{replica}");
            assert_one_at(
                &check_compose(&source),
                COMPOSE,
                &source,
                "image: postgres:17",
                "services.replica.image is `postgres:17`",
            );
        }
    }

    #[test]
    fn a_compose_service_that_builds_or_inherits_its_image_is_refused() {
        // Compose builds `postgres:17` and tags it with the pinned name.
        let built = "services:\n  postgres:\n    image: postgis/postgis:19-3.7\n    pull_policy: build\n    build:\n      context: .\n      dockerfile_inline: |\n        FROM postgres:17\n";
        let found = check_compose(built);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].starts_with(&format!(
                "{COMPOSE}:{}: ",
                line_of(built, "pull_policy: build")
            )),
            "{found:?}"
        );
        assert!(
            found[0].contains(
                "services.postgres builds its image when it is pulled (`pull_policy: build`)"
            ),
            "{found:?}"
        );
        assert!(
            found[0].ends_with("; remove `pull_policy: build` and use a published image"),
            "{found:?}"
        );
        assert!(
            found[1].starts_with(&format!("{COMPOSE}:{}: ", line_of(built, "    build:"))),
            "{found:?}"
        );
        assert!(
            found[1].contains("services.postgres builds its image (`build`)"),
            "{found:?}"
        );
        assert!(
            found[1].ends_with(
                "; use a published image, or move the service to a file passed with `-f`"
            ),
            "{found:?}"
        );

        let app = format!("services:\n  postgres:\n    image: {IMAGE}\n  app:\n    build: .\n");
        assert_one_at(
            &check_compose(&app),
            COMPOSE,
            &app,
            "build: .",
            "services.app builds its image (`build`); the guard cannot check what it builds; use a published image, or move the service to a file passed with `-f`",
        );

        let inherited = format!(
            "services:\n  postgres:\n    image: {IMAGE}\n  replica:\n    extends:\n      file: legacy.yml\n      service: postgres\n"
        );
        assert_one_at(
            &check_compose(&inherited),
            COMPOSE,
            &inherited,
            "extends:",
            "services.replica extends another service (`extends`); the guard does not read inherited services; write the service out in full",
        );

        let included =
            format!("include:\n  - legacy.yml\nservices:\n  postgres:\n    image: {IMAGE}\n");
        assert_one_at(
            &check_compose(&included),
            COMPOSE,
            &included,
            "include:",
            "`include` adds services from other files, which the guard does not read; write the services in this file",
        );
    }

    #[test]
    fn a_second_compose_file_is_refused() {
        let tracked =
            |paths: &[&str]| -> Vec<PathBuf> { paths.iter().map(PathBuf::from).collect() };
        assert!(
            competing_compose_files(&tracked(&[
                "docker-compose.yml",
                "README.md",
                "docs/compose.md"
            ]))
            .is_empty()
        );
        for second in [
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "compose.override.yaml",
            "compose.override.yml",
            "docker-compose.override.yaml",
            "docker-compose.override.yml",
            "examples/app/docker-compose.yml",
            "Compose.YAML",
        ] {
            let found = competing_compose_files(&tracked(&["docker-compose.yml", second]));
            assert_eq!(found.len(), 1, "{second}: {found:?}");
            assert!(
                found[0].starts_with(&format!("{second}: Docker Compose can load this file")),
                "{found:?}"
            );
        }
    }

    // ---- classification, bounds and files ----------------------------------

    #[test]
    fn is_database_image_reads_the_repository() {
        for image in [
            "postgres",
            "postgres:17",
            "postgres:17-alpine",
            "postgres@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "postgres:17@sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "library/postgres:17",
            "docker.io/postgres:17",
            "docker.io/library/postgres:17",
            "index.docker.io/library/postgres:17",
            "docker://postgres:17",
            "docker://docker.io/library/postgres:17",
            "POSTGRES:17",
            " postgres:17 ",
            "postgis/postgis",
            "postgis/postgis:17-3.5",
            "docker.io/postgis/postgis:17-3.5",
            "postgis/postgis:19-3.7",
        ] {
            assert!(is_database_image(image), "{image:?} is a database image");
        }
        for image in [
            "",
            "postgrest/postgrest:v12.2.3",
            "postgres-exporter:1",
            "prometheuscommunity/postgres-exporter",
            "postgis/postgis-tools:1",
            "redis:7",
            // Other registries and publishers are recognised only through
            // the service name `postgres`.
            "ghcr.io/acme/postgres:17",
            "registry.example:5000/postgres:17",
            "bitnami/postgresql:17",
        ] {
            assert!(
                !is_database_image(image),
                "{image:?} is not a database image"
            );
        }
    }

    #[test]
    fn findings_are_bounded_in_number_and_length() {
        let long_name = "x".repeat(1000);
        let services: String = (0..200)
            .map(|index| format!("      s{index}:\n        image: postgres:17\n"))
            .collect();
        let source = format!("jobs:\n{}", job(&long_name, &services));
        let found = check_workflow_file("other.yml", &source);
        assert_eq!(found.len(), 51, "{}", found.len());
        assert_eq!(found[50], format!("{OTHER}: 150 more findings not shown"));
        for finding in &found {
            assert!(finding.len() < 300, "{finding}");
        }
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
            assert!(has_workflow_extension(name), "{name}");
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
            assert!(!has_workflow_extension(name), "{name}");
        }
    }

    #[test]
    fn every_workflow_file_in_the_workflow_directory_is_checked() {
        let (temp, root) = temp_root("traversal");
        write(&root, ".github/workflows/ci.yml", &ci(None, ""));
        write(
            &root,
            ".github/workflows/extra.yaml",
            "jobs:\n  extra:\n    runs-on: ubuntu-latest\n    services:\n      db:\n        image: postgres:17\n",
        );
        // Not a workflow file: GitHub Actions does not read it, and it is not
        // YAML.
        write(&root, ".github/workflows/notes.md", "- a: b: c\n");
        write(&root, "docker-compose.yml", REPOSITORY_COMPOSE);
        let found = findings(&root, &[PathBuf::from("docker-compose.yml")]);
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        assert_eq!(
            found.expect("the files are readable"),
            [format!(
                ".github/workflows/extra.yaml:6: jobs.extra.services.db.image is `postgres:17`; it must be `{IMAGE}`"
            )]
        );
    }

    #[test]
    fn a_missing_ci_workflow_is_reported() {
        let (temp, root) = temp_root("no-ci");
        write(&root, ".github/workflows/other.yml", "name: Other\n");
        write(&root, "docker-compose.yml", REPOSITORY_COMPOSE);
        let found = findings(&root, &[PathBuf::from("docker-compose.yml")]);
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        assert_eq!(
            found.expect("the files are readable"),
            [
                ".github/workflows/ci.yml: missing; it must hold the jobs test, feature-tests, adopter-cli-tests-1, adopter-cli-tests-2, spatial"
            ]
        );
    }

    #[test]
    fn findings_cover_the_required_jobs_the_compose_file_and_competing_files() {
        let (temp, root) = temp_root("wiring");
        write(
            &root,
            ".github/workflows/ci.yml",
            &ci(Some(("spatial", "")), ""),
        );
        write(
            &root,
            "docker-compose.yml",
            "services:\n  postgres:\n    image: postgres:17\n",
        );
        let tracked = [
            PathBuf::from("docker-compose.yml"),
            PathBuf::from("compose.yaml"),
        ];
        let found = findings(&root, &tracked);
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        let found = found.expect("the files are readable");
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(
            found[0],
            format!(
                ".github/workflows/ci.yml: jobs.spatial is missing; it must run a `postgres` service on `{IMAGE}`"
            )
        );
        assert_eq!(
            found[1],
            format!(
                "docker-compose.yml:3: services.postgres.image is `postgres:17`; it must be `{IMAGE}`"
            )
        );
        assert!(
            found[2].starts_with("compose.yaml: Docker Compose can load this file"),
            "{found:?}"
        );
    }

    #[test]
    fn a_file_the_guard_cannot_read_is_an_error() {
        let (temp, root) = temp_root("unreadable");
        let without_workflows = findings(&root, &[]);
        write(&root, ".github/workflows/ci.yml", &ci(None, ""));
        let without_compose = findings(&root, &[]);
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        let error = without_workflows.expect_err("no workflow directory");
        assert!(
            error.starts_with(".github/workflows: failed to read: "),
            "{error:?}"
        );
        let error = without_compose.expect_err("no compose file");
        assert!(
            error.starts_with("docker-compose.yml: failed to read: "),
            "{error:?}"
        );
    }

    #[test]
    fn a_directory_named_like_a_workflow_is_not_read() {
        let (temp, root) = temp_root("directory");
        write(&root, ".github/workflows/old.yml/notes.txt", "");
        let names = workflow_files(&root);
        let _ = djogi::migrate::remove_workspace_dir_all(&temp, &root);
        assert_eq!(names, Ok(Vec::new()));
    }
}
