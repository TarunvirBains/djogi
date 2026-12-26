//! Shared helpers for CLI integration tests under
//! `djogi-cli/tests/internal/`.
//! These functions back the integration tests that spawn the compiled
//! `djogi` binary as a subprocess (`djogi verify`, `djogi analyze`, …)
//! and seed a per-test database via `#[djogi_test]`. Before this module
//! existed, every CLI integration test re-declared its own copy of the
//! same four helpers; centralising them here lets each test file focus
//! on the scenario under test and keeps the binary-locating, workspace
//! provisioning, and `Djogi.toml`-writing logic in one auditable place.
//! # Surface visibility
//! Gated behind `cfg(any(test, feature = "testing"))` (matching the
//! existing convention used by other `testing`-feature surfaces in this
//! crate). Adopter integration test crates that consume these helpers
//! must enable djogi's `testing` feature on their dev dependency on
//! `djogi`.
//! # Raw access
//! [`current_database`] uses [`crate::__bypass::RawAccessExt::raw_scalar`]
//! to issue `SELECT current_database()` against the per-test
//! [`crate::DjogiContext`]. The use is internal to djogi (no `raw_*`
//! method appears at the call site outside this crate), so adopter test
//! files do not need a `#[deliberately_bypass_convention_with_raw_sql]`
//! attribute solely on account of these helpers.

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use crate::__bypass::RawAccessExt as _;
use crate::DjogiContext;

/// Locate the workspace's compiled `djogi` binary for a CLI integration test.
///
/// Cargo supplies `CARGO_BIN_EXE_djogi` when compiling integration tests in
/// `djogi-cli`. This helper is compiled in the `djogi` library, so it also
/// needs to resolve the profile directory from the running test executable.
pub fn djogi_binary_path() -> PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_djogi") {
        return PathBuf::from(path);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let profile = test_profile_dir(&exe)
        .unwrap_or_else(|| panic!("unrecognized Cargo test executable path: {}", exe.display()));
    profile.join(format!("djogi{}", std::env::consts::EXE_SUFFIX))
}

fn test_profile_dir(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    // Cargo 1.100 moved test binaries from deps/ to build/<package>/<unit>/out/.
    if dir.ends_with("deps") {
        return dir.parent();
    }
    if dir.ends_with("out") {
        let build = dir.parent()?.parent()?.parent()?;
        if build.ends_with("build") {
            return build.parent();
        }
    }
    None
}

#[test]
fn resolves_cargo_test_layouts_without_assuming_a_target_or_profile_name() {
    let profile = Path::new("custom-target/triple/custom-profile");
    for path in ["deps/test-abc", "build/djogi-cli/abc/out/test-abc"] {
        assert_eq!(test_profile_dir(&profile.join(path)), Some(profile));
    }
    assert_eq!(test_profile_dir(&profile.join("other/abc/out/test")), None);
}

/// Resolve the connected test context's `current_database()` so callers
/// can splice the per-test database name into a fixture `Djogi.toml`
/// URL.
/// Issues a single `SELECT current_database()::text` against `ctx` via
/// the in-crate raw escape hatch. The cast to `text` is deliberate
/// `current_database()` returns a `name`, and decoding `name` directly
/// into Rust's `String` is fragile across `tokio_postgres` versions.
pub async fn current_database(ctx: &mut DjogiContext) -> String {
    ctx.raw_scalar::<String>("SELECT current_database()::text", &[])
        .await
        .expect("current_database")
}

/// Build a unique temporary workspace directory and return its path.
/// The directory is named `djogi-{tag}-{nanos-since-epoch}-{counter}`
/// under the platform's temp dir, where `counter` is a process-local
/// monotonic value. The combination of nanos + counter keeps every
/// invocation distinct even under heavy parallel test scheduling.
/// Callers should pass a `tag` that incorporates both their test-suite
/// identity (e.g. `t9-7-verify`) and the per-case discriminator
/// (e.g. `clean`, `mismatch`). The full string lands verbatim in the
/// directory name and is the easiest way to attribute a stale temp dir
/// back to the test that left it on disk.
pub fn temp_workspace(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_canonical = std::env::temp_dir()
        .canonicalize()
        .expect("canonicalize temp_dir");
    let p = temp_canonical.join(format!("djogi-{tag}-{stamp}-{n}"));
    assert!(
        p.starts_with(&temp_canonical),
        "refusing to create dir outside temp: {}",
        p.display()
    );
    crate::migrate::create_workspace_dir_all(&temp_canonical, &p)
        .expect("create_dir_all temp workspace");
    p
}

/// Write a minimal `Djogi.toml` in `workspace` whose `database.url`
/// points at the supplied per-test URL.
/// The CLI subcommands these tests drive (`djogi verify`,
/// `djogi analyze`, …) read this file via
/// `DjogiConfig::load_from_workspace`. The `[server]` block is required
/// by the loader; `port = 0` lets the OS pick an ephemeral port if the
/// loaded config later spawns a server.
///
/// The file states the harness's own wait timeout and connection headroom, so
/// that a command run by the test finds them wherever the harness did. Without
/// them only commands that do not connect work.
pub fn write_minimal_djogi_toml(workspace: &Path, db_url: &str) {
    let pool = super::pool_settings().map_or(String::new(), |settings| {
        format!(
            "wait_timeout_ms = {}\nconnection_headroom = {}",
            settings.wait_timeout.as_millis(),
            settings.connection_headroom
        )
    });
    let toml = format!(
        r#"profile = "development"

[database]
url = "{db_url}"
{pool}

[server]
host = "127.0.0.1"
port = 0
"#,
    );
    let workspace_canonical = workspace.canonicalize().expect("canonicalize workspace");
    let config_path = workspace_canonical.join("Djogi.toml");
    assert!(
        config_path.starts_with(&workspace_canonical),
        "refusing to write config outside workspace: {}",
        config_path.display()
    );
    crate::migrate::write_workspace_file(&workspace_canonical, &config_path, toml.as_bytes())
        .expect("write Djogi.toml");
}
