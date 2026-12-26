# Contributing to Djogi

Thanks for your interest in djogi. This document covers the
practical bits — how to set up, run tests, and propose changes.

## Setup

Djogi targets **Postgres 19 and later, exclusively** (see
`docs/spec/decisions.md` for the rationale). You will need:

- Rust 1.95 or later (edition 2024)
- A local Postgres 19+ instance, with the `postgis` extension
  installed if you intend to run spatial tests
- `cargo` and the standard toolchain

Clone the repo, run the setup, run the tests:

```bash
git clone https://github.com/TarunvirBains/djogi
cd djogi
cargo build
DATABASE_URL=postgres://djogi:djogi@localhost:5432/djogi_test \
DJOGI_DATABASE_WAIT_TIMEOUT_MS=30000 \
DJOGI_DATABASE_CONNECTION_HEADROOM=5 \
  cargo test --workspace --exclude elephant-tracker -- --skip adopter_linked_cli
```

Integration tests assume a running Postgres at `DATABASE_URL` with
permission to `CREATE EXTENSION` and `CREATE ROLE`. They also need a wait
timeout and a connection headroom, either in the two variables above (also set
by `.envrc.example`) or under `[database]` in a `Djogi.toml` in the test's
directory or above it. For most
day-to-day development, lib tests are sufficient and don't need a
database:

```bash
cargo test --lib --workspace
```

### Local `act` CI lanes

GitHub CI intentionally keeps its Postgres service bound to host port
5432. For local `act` runs, use the wrapper to bind a distinct host port
without editing `.github/workflows/ci.yml`:

```bash
scripts/act-ci -j check
```

The default local path still uses 5432. To use a non-default port, assign
a unique host port and a matching `DATABASE_URL`:

```bash
export DJOGI_POSTGRES_HOST_PORT=55432
export DATABASE_URL="postgres://djogi:djogi@localhost:${DJOGI_POSTGRES_HOST_PORT}/djogi_test"
scripts/act-ci -j check
```

A different port, such as 55433, targets a separate act lane. The
wrapper generates a temporary workflow copy for `act`; the committed
GitHub workflow stays on `5432:5432`. The port-override mechanism is
verified for single-lane use; end-to-end concurrent act lanes have not
yet been exercised — please file an issue if you hit lane interference.

## Code style

- Follow stdlib conventions; idiomatic Rust over clever
- `cargo fmt --all` before commit
- `cargo clippy --all-targets --all-features -- -D warnings` must
  pass
- No `regex` engine, no regex notation in comments or messages —
  the project uses byte-level checks and explicit rules instead
  (see `docs/spec/decisions.md`)
- Atomic commits: each commit one logical unit, passes tests in
  isolation

## Secrets hygiene

Before every commit, and before pasting issue / PR text into public
GitHub, run the secret-pattern scanner:

```bash
cargo xtask check-secrets --staged          # pre-commit
cargo xtask check-secrets --stdin < draft.md # pre-issue / pre-PR-body
cargo xtask check-secrets                    # full repo sweep
```

Do not post real local credentials or raw connection URLs in public text.
If you need to reference a database example, use placeholders such as:

```bash
postgres://<user>:<password>@<host>:<port>/<database>
```

Public GitHub bodies and comments also go through
`.github/workflows/public-text-secrets.yml` so repository guards cover
`issues`, `issue_comment`, `pull_request_target`, `pull_request_review`,
and `pull_request_review_comment` text without exposing raw secrets in CI logs.

The scanner reports any URL with embedded `user:password`, any known
secret env-var assignment, and any PEM private-key block header. Output
is redacted (the raw value is never echoed). Intentional fixtures and
anti-pattern examples can be allowlisted with a
`// djogi-allow-secret: <reason>` marker — see
[`docs/guide/secrets-hygiene.md`](docs/guide/secrets-hygiene.md) for
the full allowlist mechanism and a list of recognised placeholder
forms.

## Proposing changes

1. **Open an issue first** for non-trivial changes. The
   [implementation plan](docs/spec/implementation-plan.md)
   sequences the framework's build; please align with it where
   relevant.
2. **Fork and branch.** Branch off `main`, name it descriptively
   (`feature/foo`, `fix/bar`).
3. **Tests are required** for new behavior. Add at least one
   integration test that hits a live Postgres if the change
   touches the data layer.
4. **Document public surface.** Public functions, types, and
   traits get rustdoc with what / why / how / where, in line
   with the existing style. Adopters read these via docs.rs.
5. **Open the PR.** Reference the issue, describe the change in
   2–4 bullets, list a test plan. The PR template prompts for
   these.

## What's in scope

Djogi is a **Model-first data engine** — it owns the data layer
derivation chain (ORM, migrations, descriptors, opt-in lifecycle hooks,
and creator attribution; automatic CRUD history is planned). It
explicitly does not wrap or compete with HTTP frameworks; it works
alongside Axum / Warp / Actix / etc., and first-party adapters for them
are planned but not available yet. See `README.md` and
`docs/spec/scope.md` for the boundaries.

## Pre-publish framing

Until v0.1.0 is published to crates.io, djogi has no external
users — internal APIs are reshaped freely without deprecation
paths or compat shims. After v0.1.0, breaking changes follow
semver discipline.
