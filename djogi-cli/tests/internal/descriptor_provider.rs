//! Library-level entrypoint unit tests for T-PARSE (issue #370 Task 10).
//!
//! These tests exercise `djogi_cli::run_with_args` and
//! `djogi_cli::run_with_provider` WITHOUT spawning a subprocess or
//! connecting to a database, except the `shell` refusal tests below, which
//! assert on the compiled binary's stdout, stderr and exit status. The
//! observable stub provider counts `models()` calls via `AtomicUsize`,
//! making the "schema with empty provider" test non-vacuous: it proves the
//! dispatch path actually consults the threaded provider.

use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use djogi::apps::{AppDescriptor, AppRegistry};
use djogi::descriptor::{DeferrabilitySpec, EnumDescriptor, ModelDescriptor};
use djogi::migrate::DescriptorProvider;

/// Stub [`DescriptorProvider`] that counts how many times `models()`
/// is invoked. Returns empty vectors for all four descriptor streams
/// so descriptor-dependent commands hit the zero-model diagnostic path.
///
/// The atomic counter is the key innovation: without it, the "schema
/// with empty provider" test could only observe the exit code and
/// would be vacuous (any code path returning a non-success exit would
/// satisfy it). By asserting `counter > 0`, we prove the dispatch
/// actually walked through our provider.
struct ObservableProvider {
    models_called: AtomicUsize,
}

impl ObservableProvider {
    fn new() -> Self {
        Self {
            models_called: AtomicUsize::new(0),
        }
    }

    /// Return the number of times `models()` was called since construction.
    fn models_call_count(&self) -> usize {
        self.models_called.load(Ordering::SeqCst)
    }
}

impl DescriptorProvider for ObservableProvider {
    fn models(&self) -> Vec<&'static ModelDescriptor> {
        self.models_called.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    }

    fn enums(&self) -> Vec<&'static EnumDescriptor> {
        Vec::new()
    }

    fn apps(&self) -> &'static [AppDescriptor] {
        AppRegistry::all()
    }

    fn deferrability_specs(&self) -> Vec<&'static DeferrabilitySpec> {
        Vec::new()
    }
}

/// Unknown subcommands produce a non-success exit via clap error handling.
///
/// This verifies that the parsing layer returns a failure exit code for
/// unrecognized commands, before any descriptor provider is consulted.
#[test]
fn unknown_subcommand_returns_failure() {
    let result = djogi_cli::run_with_args(["djogi", "definitely_not_a_real_subcommand"]);
    assert_eq!(
        result,
        ExitCode::from(2),
        "clap parse error must map to exit 2 (refusal), not exit 1 (runtime error)"
    );
}

/// The `--help` flag produces a success exit and does not consult the
/// provider.
///
/// This verifies that clap handles help before any descriptor provider
/// is threaded through, confirming the help path is purely structural.
#[test]
fn help_flag_returns_success() {
    let result = djogi_cli::run_with_args(["djogi", "--help"]);
    assert_eq!(result, ExitCode::SUCCESS, "--help should succeed");
}

/// `djogi shell` is not available in this release: it must refuse with a
/// non-zero exit code, never succeed while doing nothing.
#[test]
fn shell_subcommand_refuses_with_exit_2() {
    let result = djogi_cli::run_with_args(["djogi", "shell"]);
    assert_eq!(
        result,
        ExitCode::from(2),
        "an unavailable subcommand is a refusal (exit 2), never exit 0"
    );
}

/// The subcommand stays registered (so users get the refusal, not a generic
/// parse error) but is hidden from the top-level help.
#[test]
fn shell_subcommand_is_registered_but_hidden_from_help() {
    use clap::CommandFactory;

    let mut cmd = djogi_cli::Cli::command();
    let shell = cmd
        .find_subcommand("shell")
        .expect("shell stays registered so it can refuse");
    assert!(shell.is_hide_set(), "shell must be hidden from help");
    let help = cmd.render_help().to_string();
    assert!(
        !help.lines().any(|l| l.trim_start().starts_with("shell")),
        "top-level help must not list shell:\n{help}"
    );
}

/// Run the compiled `djogi` binary and return (exit code, stdout, stderr).
fn run_djogi(args: &[&str]) -> (Option<i32>, String, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_djogi"))
        .args(args)
        .output()
        .expect("spawn djogi");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The refusal is observable by an operator: exit 2, nothing on stdout, and
/// the exact message on stderr.
#[test]
fn shell_subcommand_refusal_is_observable_on_stderr() {
    let (code, stdout, stderr) = run_djogi(&["shell"]);
    assert_eq!(code, Some(2));
    assert!(
        stdout.is_empty(),
        "the refusal must not write to stdout: {stdout:?}"
    );
    assert_eq!(
        stderr.trim_end(),
        "djogi shell: not available in this release"
    );
}

/// Neither the short nor the long top-level help lists the hidden subcommand.
#[test]
fn top_level_help_does_not_list_shell_in_short_or_long_form() {
    for flag in ["-h", "--help"] {
        let (code, stdout, _) = run_djogi(&[flag]);
        assert_eq!(code, Some(0), "{flag} must succeed");
        assert!(
            !stdout.lines().any(|l| l.trim_start().starts_with("shell")),
            "{flag} must not list shell:\n{stdout}"
        );
    }
}

/// The `schema` command consults the threaded [`DescriptorProvider`]
/// and returns a non-success exit when no models are registered.
///
/// The observable stub proves the dispatch path calls `provider.models()`:
/// the counter must be greater than zero. Combined with a non-success exit,
/// this confirms the schema path hits the zero-model diagnostic rather than
/// silently succeeding or failing for another reason.
#[test]
fn schema_with_empty_provider_returns_failure_and_consults_provider() {
    let provider = ObservableProvider::new();
    let result = djogi_cli::run_with_provider(["djogi", "schema", "--format", "json"], &provider);

    // Non-success signals the zero-model diagnostic path.
    assert_eq!(
        result,
        ExitCode::from(2),
        "empty provider must trigger zero-descriptor refusal (exit 2), not runtime error (exit 1)"
    );

    // Provider.models() must have been called at least once. Without this
    // assertion, the test is vacuous — any code path returning non-success
    // would pass, including one that never consulted the provider.
    assert!(
        provider.models_call_count() > 0,
        "provider.models() should be called during schema dispatch; \
         got {} calls",
        provider.models_call_count()
    );
}

/// Create a fresh, empty temp directory (no `migrations/` tree) and return
/// its path. Used to exercise the `verify` zero+zero refusal in-process:
/// the gate runs before any config load or DB connection, so an empty
/// workspace with an empty provider is enough to drive the refusal without
/// Postgres.
fn fresh_empty_workspace(stub: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_canonical = std::env::temp_dir()
        .canonicalize()
        .expect("canonicalize temp_dir");
    let dir = temp_canonical.join(format!("djogi-370-{stub}-{stamp}"));
    assert!(
        dir.starts_with(&temp_canonical),
        "refusing to create dir outside temp: {}",
        dir.display()
    );
    djogi::migrate::create_workspace_dir_all(&temp_canonical, &dir).expect("create temp workspace");
    dir.canonicalize().expect("canonicalize temp workspace")
}

/// `migrations verify` refuses with exit 2 when there are NEITHER
/// descriptors NOR on-disk snapshots (§5.6 / REQ-370-8).
///
/// This is the dual-cause refusal that mirrors the compose/schema/docs
/// gates: a standalone binary with an empty inventory and no snapshot tree
/// has nothing to verify against, so it refuses rather than reporting
/// vacuous success. The gate runs before config load, so an empty provider
/// against an empty workspace drives it without a database. The observable
/// counter proves the dispatch consulted the provider.
#[test]
fn verify_with_empty_provider_and_no_snapshots_refuses_exit_2() {
    let provider = ObservableProvider::new();
    let workspace = fresh_empty_workspace("verify-zero-zero");
    let result = djogi_cli::run_with_provider(
        [
            "djogi",
            "migrations",
            "verify",
            "--workspace",
            workspace.to_str().expect("utf8 temp path"),
        ],
        &provider,
    );

    assert_eq!(
        result,
        ExitCode::from(2),
        "verify with no descriptors AND no snapshots must refuse (exit 2)"
    );
    assert!(
        provider.models_call_count() > 0,
        "verify dispatch must consult provider.models(); got {} calls",
        provider.models_call_count()
    );

    let temp_canonical = std::env::temp_dir()
        .canonicalize()
        .expect("canonicalize temp_dir");
    assert!(
        workspace.starts_with(&temp_canonical),
        "refusing to remove dir outside temp: {}",
        workspace.display()
    );
    let workspace = workspace
        .canonicalize()
        .expect("canonicalize temp workspace for cleanup");
    let _ = djogi::migrate::remove_workspace_dir_all(&temp_canonical, &workspace);
}
