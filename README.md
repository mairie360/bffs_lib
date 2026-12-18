# bffs_lib

`mairie360_bffs_lib`: the Rust crate shared by the Mairie 360 BFFs (actix-web). It replaces the TypeScript package
`@mairie360/bffs-lib`, whose last version (3.1.0) stays published on GitHub Packages for the Express BFFs.
A BFF uses these building blocks instead of keeping its own copy.

## Error envelope

Every BFF answers errors with one shape, declared in its OpenAPI contract:

```json
{ "error": { "code": "CONFLICT", "message": "Already exists", "details": [{ "path": "body.name", "message": "taken" }] } }
```

`details` is always present. `code` comes from the HTTP status (`code_for_status`). A handler returns
`HttpResult<T>` and fails with an `HttpError`:

```rust
use mairie360_bffs_lib::{HttpError, HttpResult};

async fn handler() -> HttpResult<HttpResponse> {
    Err(HttpError::not_found("Project not found"))
}
```

Mount the shared middlewares, outermost last:

```rust
use actix_web::{middleware::from_fn, web, App};
use mairie360_bffs_lib::{errors::not_found_handler, logger::request_logger, security::{error_envelope, security_headers}};

App::new()
    .wrap(from_fn(error_envelope))      // framework errors (413, bad path, 405 -> 404) get the envelope
    .wrap(from_fn(security_headers))    // Helmet's headers + `default-src 'none'` outside /docs
    .wrap(from_fn(request_logger))      // X-Request-Id and one log line per request
    .default_service(web::to(not_found_handler));
```

## Session

A BFF accepts one credential only: `Authorization: Bearer <token>` (the fronts' proxy turns the `accessToken`
cookie into it). Core signs the session JWTs with an Ed25519 key (`alg` `EdDSA`, `kid` = RFC 7638 thumbprint, `iss`
`mairie360-core`, `aud` `mairie360`); the BFF holds only the public key(s), in `JWT_PUBLIC_KEY` (PEM, several blocks
during a rotation). Any other algorithm is refused.

```rust
use mairie360_bffs_lib::session::{require_session, Session};

web::scope("/projects").wrap(from_fn(require_session))   // 401 / 503 before any route of the scope
async fn me(session: Session) -> HttpResult<HttpResponse> { /* session.user_id, session.role */ }
```

## Upstream calls

Addresses come from `<SERVICE>_URL` (+ `<SERVICE>_PORT`), read on every call, without a `localhost` default (503
when missing). `call_upstream` maps a failure to the answer: no answer or an unreadable body -> 502 naming the
service, a 429 -> 429 with `Retry-After`, a declared 4xx -> the same status with a generic message, anything else ->
502. The upstream body is never forwarded.

```rust
use mairie360_bffs_lib::upstream::{as_caller, call_upstream, CallOptions};

let core = as_caller("CORE_API", req.headers())?;
let me: Me = call_upstream("CORE_API", CallOptions::declared(&[404]).with_retry(), || core.get("/api/v1/user/me/").send_json()).await?;
```

## Feature flags

`FEATURE_FLAGS` (read once at startup) lists the features enabled on the instance: comma-separated lowercase
kebab-case names named after the feature (never a ticket number), or `*` for every feature. Unset or empty, every
feature is disabled; an invalid entry is ignored with a warning. Deploiment sets `*` in dev and staging and the
validated list in prod; the local and test stacks set `*`. Same contract as `mairie360_api_lib`'s `features`.

```rust
use mairie360_bffs_lib::features::{FeatureFlags, RequireFeature};

let flags = FeatureFlags::from_env();                    // once, in main
App::new()
    .app_data(web::Data::new(flags.clone()))
    .service(
        web::scope("/reactions")
            .wrap(from_fn(require_session))
            .wrap(RequireFeature::new("message-reactions")), // last wrap = runs first: 404 `Route not found` while off
    );

// In a handler: drop the fields of a disabled feature (they must be optional in the contract).
async fn message(flags: FeatureFlags) -> HttpResult<HttpResponse> {
    let mut body = serde_json::json!({ "id": 1, "reactions": [] });
    flags.strip_fields(&mut body, "message-reactions", &["/reactions", "/replies/*/reactions"]);
    Ok(HttpResponse::Ok().json(body))
}
```

## Other modules

- `validation`: `validation_error` (400 naming `body.<field>`...), `TextField` (the APIs' text rules),
  `json_body` (Express' `express.json()`: 100 kB, strict, `None` for another content type)
- `security`: headers, `error_envelope`, `RateLimiter`, `session_key`
- `logger`: JSON lines (`LOG_FORMAT`, `LOG_LEVEL`), `request_logger`, `current_request_id`
- `check_apis`: `GET /check_apis` (200 / 502, `Connected` / `Unreachable`)
- `global_search`: the header's search over the five business APIs
- `dates`: Europe/Paris days and wall clock <-> UTC (DST included)
- `roles`: `canonical_role`, `has_role`, `is_admin_role` (exact system role `Admin` only), `profile_is_admin` (Core's `is_admin` flag, the administrator decision), `is_manager_role`
- `concurrency`: `map_with_concurrency`, `read_offset_pages`
- `cache`: `MemoryCache`, `caller_key`
- `describe_error`: masked descriptions of errors for the logs

## Commands

```bash
cargo build
cargo test
cargo lint_check     # clippy -D warnings (CI gate)
cargo fmt --all
cargo audit && cargo deny check advisories licenses
```

CI: `.github/workflows/cicd.yml` calls `mairie360/CICD` `back-lib-cicd.yml` (the workflow of `mairie360_api_lib`);
a push to `main` publishes the crate to crates.io.
