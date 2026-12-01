# CLAUDE.md

Guidance for Claude Code in this repository. Read `../CLAUDE.md` and `../../CLAUDE.md` first.

## What this repo is

`mairie360_bffs_lib`: the Rust crate (actix-web 4, reqwest, ed25519-dalek, tracing) shared by the BFFs. It is
**not** a service. It replaces the TypeScript package `@mairie360/bffs-lib`; the npm package's last
version (3.1.0) stays published for the Express BFFs, and its TypeScript source is in the git history.

Scope (ported from the TypeScript lib, only what the BFF uses): one error envelope `{ error: { code, message,
details } }`, middlewares that keep the status, upstream calls and error mapping (undeclared 4xx -> 502, 429 relayed
with `Retry-After`), session tokens verified with Core's Ed25519 key, request validation helpers, `check_apis`,
security headers, rate limiting, request logs, Paris date helpers, roles, caches, the global search. When a BFF needs
a variant, extend the lib instead of copying code into the BFF. Not ported: `redis` and `usage` (no BFF used them),
OpenTelemetry export (follow-up).

## Commands

```bash
cargo build
cargo test                      # unit tests, wiremock for the upstream calls
cargo lint_check                # clippy --all-targets --all-features -D warnings (CI `lint`)
cargo fmt --all
cargo audit && cargo deny check advisories licenses   # CI `security_audit`, ignores in .cargo/{audit,deny}.toml
```

## Layout

- `src/error_codes.rs`: `ErrorCode`, `code_for_status`, generic messages
- `src/errors.rs`: `HttpError` (actix `ResponseError`: envelope, `Retry-After`, 5xx logged with the masked cause),
  `not_found_handler`
- `src/describe_error.rs`: `mask_values`, `mask_message`, `describe_error`
- `src/config.rs`: `base_url`, `assert_configured`
- `src/auth.rs`: `bearer_token`, `authorization`, `unverified_subject`, `no_store` middleware, `parse_trust_proxy`
- `src/session.rs`: `verify_session_token`, `parse_session_public_keys`, `session_keys_from_env`, `require_session`
  middleware (answers its 401/503 instead of failing, so the outer middlewares see them), `Session` extractor
- `src/upstream.rs`: `UpstreamError`, `map_upstream_error`, `upstream_error`, `with_retry`, `with_rate_limit_retry`,
  `call_upstream`, `as_caller` / `with_authorization` / `without_session` -> `Upstream` -> `UpstreamCall`
- `src/validation.rs`: `validation_error`, `ValidationIssue`, `TextField`, `json_body`
- `src/security.rs`: `security_headers` (Helmet's defaults + API-only headers outside `/docs`), `error_envelope`
  (framework errors get the envelope, 405 -> JSON 404 like Express), `RateLimiter`, `session_key`
- `src/logger.rs`: `init_logging`, `request_logger`, `current_request_id` (task-local), `url_template`
- `src/check_apis.rs`, `src/global_search.rs`, `src/dates.rs`, `src/roles.rs`, `src/concurrency.rs`, `src/cache.rs`

## Rules

- Never forward upstream messages or bodies to clients, never leak the message of an unexpected error.
- Never log an error as is: log `describe_error(&error)`; `HttpError` keeps only a masked description.
- Logs go through `tracing` with the `init_logging` layer: one line per event, scalar fields only.
- A BFF calls APIs, never another BFF; independent calls go in parallel (`join_all`,
  `map_with_concurrency`). Cached answers are keyed by caller (`caller_key`).
- The only accepted credential is `Authorization: Bearer <token>`; no cookie or custom-header fallback.
- Upstream URLs are `<SERVICE>_URL` (+ `_PORT`), read per call; never a `localhost` default.
- A change to the envelope is a breaking change for the fronts: flag it with `!` in the commit.
- English everywhere (see `../../CLAUDE.md`). CI/CD: `.github/workflows/cicd.yml` calls `mairie360/CICD`
  `back-lib-cicd.yml`; semantic-release tags and `cargo publish` releases on `main`.
