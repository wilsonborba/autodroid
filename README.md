# AutoDroid v2

AutoDroid v2 is a Rust backend for Android device automation and cloud fleet management. It exposes all operations through HTTP APIs and does not ship a user-facing CLI.

## Services

- `autodroid-engine`: Local device automation engine. Default bind address: `0.0.0.0:7777`.
- `autodroid-cloud`: Asodya cloud management backend behind `https://api.asodya.com/apps/autodroid/v1`. Default bind address: `127.0.0.1:8113`.

## Architecture

```text
lib/
  core/            Settings, structured logging, Option 2 JSON envelopes, utilities
  dal/
    local/         Dual-dialect SQLite and PostgreSQL database pool and migrations
    remote/        External adapters (optional CouchDB document store)
  domain/
    models/        Core domain data structures
    services/      Domain services
    tasks/         Scheduled background tasks
  presentation/
    api/           HTTP routes and response schemas
  lib.rs
  engine_main.rs
  cloud_main.rs
```

## Platform Support

| Host OS | Android Automation | iPhone Automation | Notes |
| --- | --- | --- | --- |
| Linux (`x86_64`) | Required, supported | Optional experimental scope | Official Google platform-tools zip and optional udev setup |
| Linux (`arm64`) | Supported with distro ADB | Optional experimental scope | Install distribution `adb` package, then run installer with `--adb-mode reuse` |
| macOS (`x86_64`, `arm64`) | Required, supported | Optional experimental scope | Official Google platform-tools zip supported |
| FreeBSD (`x86_64`, `arm64`) | Required, supported | Not supported | Uses `pkg install android-tools` (managed by `pkg`) |

Android automation is the primary Delivery 1 target. iPhone support is optional and experimental outside the core Android workflow.

## Guided Installation and Removal

Run the guided installer on Linux, macOS, or FreeBSD:

```bash
./scripts/install.sh
```

The installer checks `PATH` and standard Android SDK directories for an existing `adb` binary, prints its path and version, and checks Wi-Fi pairing support (`pair` command).

- If a usable `adb` exists, the installer recommends reusing it and records `adb_managed=false` in `engine.conf`.
- If `adb` is missing or unusable, the installer explains why and installs a managed copy under `<install-dir>/bin/platform-tools/adb` (or uses `pkg install -y android-tools` on FreeBSD), recording ownership accurately.
- On Linux, the installer configures `/etc/udev/rules.d/51-android.rules` when running as root, or prints exact `sudo` commands for non-root users.
- Non-secret paths and settings are stored in `engine.conf`. Secrets and tokens belong strictly in `.env` with mode `0600`.
- Standalone mode is the default. Optional Asodya cloud enrollment targets `https://api.asodya.com/apps/autodroid/v1`.

Common non-interactive options:

```bash
./scripts/install.sh --non-interactive --adb-mode auto --cloud-mode standalone
./scripts/install.sh --dry-run
```

Remove AutoDroid cleanly:

```bash
./scripts/uninstall.sh
./scripts/uninstall.sh --purge-data
```

`uninstall.sh` removes managed ADB binaries only when `adb_managed=true` and the recorded path is inside `<install-dir>/bin/platform-tools/`. It never deletes a reused system ADB. User data (`var/` and `.env`) is preserved unless `--purge-data` is supplied.

## Systemd Services and Database Migrations

Install or remove the Linux systemd services (both use `Environment=` defaults and a single optional `.env` file for secrets):

```bash
sudo ./scripts/install-autodroid-engine-service.sh
sudo ./scripts/install-autodroid-cloud-service.sh
sudo ./scripts/uninstall-autodroid-engine-service.sh
sudo ./scripts/uninstall-autodroid-cloud-service.sh
```

Preview or apply PostgreSQL migrations (`migrations/postgres/*.sql`):

```bash
./scripts/migrate.sh --dry-run
./scripts/migrate.sh --yes
```

Package a release archive and verified SHA-256 checksum file into `.cache/dist/`:

```bash
./scripts/package-release.sh
```

## Storage Selection

AutoDroid selects storage from environment variables with no separate mode flag:

- Embedded SQLite: Used automatically when no external database variables are set. Override the file path with `AUTODROID_SQLITE_PATH`.
- PostgreSQL: Selected when `DATABASE_URL` or all five `DB_HOST`, `DB_PORT`, `DB_USER`, `DB_PASSWORD`, and `DB_NAME` variables are set.
- Optional CouchDB: Selected when all four `COUCHDB_URL`, `COUCHDB_USER`, `COUCHDB_PASSWORD`, and `COUCHDB_DATABASE` variables are set.
- Fail fast: Incomplete or unreachable external database settings stop startup with a clear redacted error and never fall back to SQLite.

## API Overview

Local engine requests use `http://127.0.0.1:7777`. Public cloud gateway requests use `https://api.asodya.com/apps/autodroid/v1`.

Every JSON response uses the standard Option 2 envelope with real HTTP status codes:

```json
{
  "message": {
    "code": "version_retrieved",
    "text": "AutoDroid engine version retrieved."
  },
  "data": {
    "app_id": "autodroid",
    "service": "autodroid-engine",
    "version": "2.0.0",
    "deployed_at": "2026-12-19T21:00:00+07:00"
  }
}
```

Base endpoints served by both `autodroid-engine` and `autodroid-cloud`:

- `GET /health`: Service liveness status.
- `GET /ready`: Storage readiness probe (HTTP 200 when reachable, HTTP 503 otherwise).
- `GET /version`: Package version and ICT (`UTC+07:00`) deployment timestamp without a database query (`message.code="version_retrieved"`).
- `GET /logs/stream`: Server-Sent Events stream of structured RFC 3339 log lines.

## Build and Test

```bash
bash -n scripts/*.sh
cargo fmt --check
nice -n 10 cargo clippy --all-targets --jobs 3 -- -D warnings
nice -n 10 cargo test --jobs 3
```

## Changelog

`git-cliff` configuration is stored in `cliff.toml`.
