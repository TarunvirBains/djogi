//! PostgreSQL support-boundary preflight checks.
//! # What
//! Before any database-touching workflow (migration apply, db reset,
//! db seed, status query, live migration, verify), Djogi verifies that
//! the connected PostgreSQL server meets the framework's support
//! boundary. Today that boundary is **PostgreSQL 19+** — see
//! [`docs/spec/decisions.md`] for the design rationale.
//! # Why a separate module
//! The version check is a pool-level concern, not a migration-specific
//! concern. Any code that checks out a connection from `DjogiPool`
//! benefits from knowing the server meets the support floor. Placing
//! the check beside the pool and connection modules keeps it
//! discoverable and reusable without coupling it to the migration
//! engine.
//! # Extension point
//! [`PreflightReport`] carries the parsed version number. Future
//! preflight checks (required extensions, capability probes) can extend
//! this struct without changing the call sites — callers that only care
//! about the version gate ignore the extra fields.

use crate::pg::pool::DjogiPool;
use crate::{DbError, DjogiError};

/// Minimum PostgreSQL major version Djogi supports.
/// This is a framework-level constant, not an operator-tunable knob.
/// Djogi targets PostgreSQL 19+ exclusively; earlier versions are
/// untested and unsupported.
pub const MINIMUM_PG_MAJOR: u32 = 19;

/// Result of a successful preflight check.
/// Carries parsed version fields so callers can log or branch on the
/// exact server version without re-querying. Future preflight checks
/// (required extensions, advisory-lock capability, HeeRanjID function
/// presence) can add fields here without changing existing call sites.
#[derive(Debug, Clone, Copy)]
pub struct PreflightReport {
    /// Raw `server_version_num` value from `SHOW server_version_num`.
    /// For PostgreSQL 10 and later this is `major * 10000 + minor`
    /// (18.6 is `180006`).
    pub server_version_num: u32,
    /// Parsed major version (e.g. 18).
    pub major: u32,
    /// Parsed minor release number (e.g. 6 for 18.6).
    pub minor: u32,
}

/// Parse `server_version_num` into `(major, minor)`.
/// PostgreSQL 10 and later encode the value as `major * 10000 + minor`
/// (18.6 is `180006`, 19.0 is `190000`), so the minor release is everything
/// below the ten-thousands digit. Releases before 10 used three-part numbers
/// encoded as `AABBCC` (9.1.5 is `90105`); for those the tuple is the
/// two-part release series, e.g. `(9, 1)`. Every pre-10 number is below
/// `100_000`, the value for PostgreSQL 10.0, so that boundary tells the two
/// encodings apart.
fn parse_version_num(num: u32) -> (u32, u32) {
    if num >= 100_000 {
        (num / 10_000, num % 10_000)
    } else {
        (num / 10_000, (num % 10_000) / 100)
    }
}

/// Evaluate a parsed version number against the minimum requirement.
/// Returns a [`PreflightReport`] when the version meets the floor, or
/// [`DjogiError::UnsupportedPostgresVersion`] when it does not. This
/// is the testable core of [`check_postgres_version`] — separated so
/// unit tests can exercise the full parse + compare + error-construction
/// path without a live database connection: the complete error shape
/// (`detected_major`, `detected_minor`, `minimum_major` and the `Display`
/// output) is checkable without mocking a Postgres connection.
fn evaluate_version(version_num: u32) -> Result<PreflightReport, DjogiError> {
    let (major, minor) = parse_version_num(version_num);

    if major < MINIMUM_PG_MAJOR {
        return Err(DjogiError::unsupported_postgres_version(
            major,
            minor,
            MINIMUM_PG_MAJOR,
        ));
    }

    Ok(PreflightReport {
        server_version_num: version_num,
        major,
        minor,
    })
}

/// Check that the connected PostgreSQL server meets Djogi's minimum
/// version requirement.
/// Checks out one connection from `pool`, queries
/// `SHOW server_version_num`, and compares the major version against
/// [`MINIMUM_PG_MAJOR`]. Returns a [`PreflightReport`] on success or
/// [`DjogiError::UnsupportedPostgresVersion`] when the server is below
/// the floor.
/// # When to call
/// Call it once at application startup, immediately after building the
/// pool: no pool constructor opens a connection, and none runs this check.
/// The CLI does the same once per command that needs the server. Do NOT
/// call it inside library functions that may be invoked multiple times per
/// operation (e.g. inside `apply_plan` per migration); the entry point of
/// the program is the enforcement boundary.
/// ```ignore
/// let pool = djogi::DjogiPool::connect(&database_url).await?;
/// djogi::pg::preflight::check_postgres_version(&pool).await?;
/// ```
/// # Errors
/// - [`DjogiError::UnsupportedPostgresVersion`] — server major version
///   is below [`MINIMUM_PG_MAJOR`].
/// - [`DjogiError::Db`] — connection checkout or `SHOW` query failed
///   (network, auth, etc.).
pub async fn check_postgres_version(pool: &DjogiPool) -> Result<PreflightReport, DjogiError> {
    let version_num = query_server_version_num(pool).await?;
    evaluate_version(version_num)
}

/// Wire-level query: check out one connection, run
/// `SHOW server_version_num`, parse the text result to `u32`.
/// Separated from [`evaluate_version`] so the comparison and
/// error-construction logic can be unit-tested without a live database.
#[allow(clippy::disallowed_methods)]
async fn query_server_version_num(pool: &DjogiPool) -> Result<u32, DjogiError> {
    pool.with_client(|client| {
        Box::pin(async move {
            let row = client
                .query_one("SHOW server_version_num", &[])
                .await
                .map_err(|e| DjogiError::Db(DbError::from(e)))?;
            let version_str: &str = row.get(0);
            let num: u32 = version_str.parse().map_err(|_| {
                DjogiError::Db(DbError::other(format!(
                    "preflight: server_version_num returned \
                     non-integer value: {version_str:?}"
                )))
            })?;
            Ok(num)
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------------------------------------------------------
    // parse_version_num — arithmetic correctness
    // ---------------------------------------------------------------
    // PostgreSQL 10 and later encode `server_version_num` as
    // `major * 10000 + minor`, exactly as `SHOW server_version_num`
    // reports it: PG 18.0 → 180000, PG 18.3 → 180003, PG 17.4 → 170004.

    #[test]
    fn parse_version_num_pg18_0() {
        let (major, minor) = parse_version_num(180000);
        assert_eq!(major, 18);
        assert_eq!(minor, 0);
    }

    #[test]
    fn parse_version_num_pg18_3() {
        // PG 18.3 = 180003 (major * 10000 + minor)
        let (major, minor) = parse_version_num(180003);
        assert_eq!(major, 18);
        assert_eq!(minor, 3);
    }

    #[test]
    fn parse_version_num_pg17_4() {
        let (major, minor) = parse_version_num(170004);
        assert_eq!(major, 17);
        assert_eq!(minor, 4);
    }

    #[test]
    fn parse_version_num_pg16_1() {
        let (major, minor) = parse_version_num(160001);
        assert_eq!(major, 16);
        assert_eq!(minor, 1);
    }

    #[test]
    fn parse_version_num_pg16_0() {
        let (major, minor) = parse_version_num(160000);
        assert_eq!(major, 16);
        assert_eq!(minor, 0);
    }

    #[test]
    fn parse_version_num_pg15_8() {
        let (major, minor) = parse_version_num(150008);
        assert_eq!(major, 15);
        assert_eq!(minor, 8);
    }

    #[test]
    fn parse_version_num_pg19_1() {
        let (major, minor) = parse_version_num(190001);
        assert_eq!(major, 19);
        assert_eq!(minor, 1);
    }

    #[test]
    fn parse_version_num_reads_minor_from_the_last_four_digits() {
        // PostgreSQL 10 and later: `major * 10000 + minor`. 10.1 and 11.0
        // are the examples libpq documents for `PQserverVersion`; 180006
        // is what a live 18.6 server reports for `SHOW server_version_num`;
        // 190000 is the 19.0 release; 17.12 covers a two-digit minor.
        for &(num, major, minor) in &[
            (100_000u32, 10u32, 0u32),
            (100_001, 10, 1),
            (110_000, 11, 0),
            (170_012, 17, 12),
            (180_000, 18, 0),
            (180_006, 18, 6),
            (180_007, 18, 7),
            (190_000, 19, 0),
            (190_001, 19, 1),
        ] {
            assert_eq!(
                parse_version_num(num),
                (major, minor),
                "server_version_num {num} should parse as {major}.{minor}"
            );
        }
    }

    #[test]
    fn parse_version_num_before_10_reports_the_two_part_series() {
        // Releases before 10 use three-part numbers encoded as `AABBCC`
        // (libpq documents 9.1.5 as 90105 and 9.2.0 as 90200); the reported
        // pair is the release series, not the patch level.
        assert_eq!(parse_version_num(90_105), (9, 1));
        assert_eq!(parse_version_num(90_200), (9, 2));
    }

    // ---------------------------------------------------------------
    // evaluate_version — full parse + compare + error-construction
    // ---------------------------------------------------------------

    #[test]
    fn evaluate_version_below_minimum_returns_unsupported_error() {
        // Real `server_version_num` encodings (`major * 10000 + minor`) of
        // releases below the minimum.
        for &(num, expected_major, expected_minor) in &[
            (180_007u32, 18, 7),
            (180_000, 18, 0),
            (170004, 17, 4),
            (160001, 16, 1),
            (150008, 15, 8),
            (140000, 14, 0),
            (100000, 10, 0),
        ] {
            let err =
                evaluate_version(num).expect_err(&format!("version_num {num} should be rejected"));
            let msg = err.to_string();
            match err {
                DjogiError::UnsupportedPostgresVersion {
                    detected_major,
                    detected_minor,
                    minimum_major,
                    ..
                } => {
                    assert_eq!(detected_major, expected_major, "detected_major for {num}");
                    assert_eq!(detected_minor, expected_minor, "detected_minor for {num}");
                    assert_eq!(minimum_major, MINIMUM_PG_MAJOR, "minimum_major for {num}");
                    assert!(
                        msg.contains(&expected_major.to_string()),
                        "display must name detected major for {num}, got: {msg}"
                    );
                    assert!(
                        msg.contains(&MINIMUM_PG_MAJOR.to_string()),
                        "display must name minimum for {num}, got: {msg}"
                    );
                    assert!(
                        msg.contains("Upgrade"),
                        "display must suggest upgrade for {num}, got: {msg}"
                    );
                }
                other => panic!("expected UnsupportedPostgresVersion for {num}, got: {other:?}"),
            }
        }
    }

    #[test]
    fn evaluate_version_rejection_reports_the_actual_minor_release() {
        let err = evaluate_version(170_012).expect_err("17.12 is below the minimum");
        assert_eq!(
            err.to_string(),
            format!(
                "PostgreSQL 17.12 is below the minimum supported version \
                 {MINIMUM_PG_MAJOR}. Upgrade to PostgreSQL {MINIMUM_PG_MAJOR} or later"
            ),
        );
        assert!(
            matches!(
                err,
                DjogiError::UnsupportedPostgresVersion {
                    detected_major: 17,
                    detected_minor: 12,
                    ..
                }
            ),
            "expected UnsupportedPostgresVersion for 17.12, got: {err:?}"
        );
    }

    #[test]
    fn evaluate_version_rejects_the_previous_major_with_actionable_message() {
        let err = evaluate_version(180_007).expect_err("18.7 is below the minimum");
        assert_eq!(
            err.to_string(),
            "PostgreSQL 18.7 is below the minimum supported version 19. \
             Upgrade to PostgreSQL 19 or later"
        );
    }

    #[test]
    fn evaluate_version_report_carries_the_minor_release() {
        let num = MINIMUM_PG_MAJOR * 10_000 + 6;
        let report = evaluate_version(num).expect("a release at the minimum should be accepted");
        assert_eq!(report.major, MINIMUM_PG_MAJOR);
        assert_eq!(report.minor, 6);
        assert_eq!(report.server_version_num, num);
    }

    #[test]
    fn evaluate_version_at_minimum_returns_report() {
        let report = evaluate_version(190_000).expect("PG 19.0 should be accepted");
        assert_eq!(report.major, 19);
        assert_eq!(report.minor, 0);
        assert_eq!(report.server_version_num, 190_000);
    }

    #[test]
    fn evaluate_version_above_minimum_returns_report() {
        for &num in &[190_001u32, 190_012, 200_000] {
            let report = evaluate_version(num)
                .unwrap_or_else(|_| panic!("version_num {num} should be accepted"));
            assert!(
                report.major >= MINIMUM_PG_MAJOR,
                "major for {num} should be >= {MINIMUM_PG_MAJOR}"
            );
            assert_eq!(
                report.server_version_num, num,
                "server_version_num should round-trip for {num}"
            );
        }
    }

    // ---------------------------------------------------------------
    // Threshold comparison (simpler assertions, kept for coverage)
    // ---------------------------------------------------------------

    #[test]
    fn version_below_minimum_is_rejected() {
        for &num in &[180_007u32, 170004, 160001, 150008, 140000, 100000] {
            let (major, _minor) = parse_version_num(num);
            assert!(
                major < MINIMUM_PG_MAJOR,
                "version_num {num} (major {major}) should be below minimum {MINIMUM_PG_MAJOR}"
            );
        }
    }

    #[test]
    fn version_at_minimum_is_accepted() {
        let (major, _) = parse_version_num(190_000);
        assert!(major >= MINIMUM_PG_MAJOR, "PG 19.0 should be accepted");
    }

    #[test]
    fn version_above_minimum_is_accepted() {
        for &num in &[190_001u32, 190_012, 200_000] {
            let (major, _) = parse_version_num(num);
            assert!(
                major >= MINIMUM_PG_MAJOR,
                "version_num {num} (major {major}) should be accepted"
            );
        }
    }
}
