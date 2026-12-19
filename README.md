# AutoDroid v2

AutoDroid v2 is a Rust backend for Android device automation and cloud fleet management. It exposes all operations through HTTP APIs and does not ship a user-facing CLI.

## Services

- `autodroid-engine`: Local device automation engine. Default bind address: `0.0.0.0:7777`.
- `autodroid-cloud`: Asodya cloud management backend. Default bind address: `127.0.0.1:8113`.

## Architecture

```text
lib/
├── core/            # Settings, structured logging, Option 2 JSON envelopes, utilities
├── dal/
│   ├── local/       # Dual-dialect SQLite and PostgreSQL database pool and migrations
│   └── remote/      # External adapters (optional CouchDB document store)
├── domain/
│   ├── models/      # Core domain data structures
│   ├── services/    # Domain services
│   └── tasks/       # Scheduled background tasks
├── presentation/
│   └── api/         # HTTP routes and response schemas
├── lib.rs
├── engine_main.rs
└── cloud_main.rs
```

## Storage Selection

AutoDroid selects storage from environment variables with no separate mode flag:

- Embedded SQLite: Used automatically when no external database variables are set. Override the file path with `AUTODROID_SQLITE_PATH`.
- PostgreSQL: Selected when `DATABASE_URL` or all five `DB_HOST`, `DB_PORT`, `DB_USER`, `DB_PASSWORD`, and `DB_NAME` variables are set.
- Optional CouchDB: Selected when all four `COUCHDB_URL`, `COUCHDB_USER`, `COUCHDB_PASSWORD`, and `COUCHDB_DATABASE` variables are set.
- Fail fast: Incomplete or unreachable external database settings stop startup with a clear redacted error and never fall back to SQLite.

## Base Endpoints

Both `autodroid-engine` and `autodroid-cloud` serve:

- `GET /health`: Service liveness status.
- `GET /ready`: Storage readiness probe (HTTP 200 when reachable, HTTP 503 otherwise).
- `GET /version`: Package version and ICT (`UTC+07:00`) deployment timestamp without a database query.
- `GET /logs/stream`: Server-Sent Events stream of structured RFC 3339 log lines.

## Build and Test

```bash
cargo fmt --check
nice -n 10 cargo clippy --all-targets --jobs 3 -- -D warnings
nice -n 10 cargo test --jobs 3
```

## Changelog

`git-cliff` configuration is stored in `cliff.toml`.
