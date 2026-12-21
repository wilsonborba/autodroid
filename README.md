# AutoDroid v2

AutoDroid v2 is a Rust backend for Android device automation, optional Chromium targets and cloud fleet management. It exposes all operations through HTTP APIs and does not ship a user-facing CLI.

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

## Chromium targets (Linux and macOS)

Run `./scripts/install.sh` as the desktop user who will run the engine. At the browser
prompt, choose your existing Chrome/Chromium or a dedicated copy of Chrome for Testing.
The installer opens a temporary local page and uses the engine to click a button. A successful
check enables browser automation. The test window closes and its temporary profile is removed.
The first API action opens the selected managed profile in a visible window.

In browser mode, operational API requests use the local engine access policy. Native clients
on loopback can connect directly. Remote clients must supply the configured
`AUTODROID_LOCAL_TOKEN` bearer token. Health, readiness and version remain public.

1. Register a profile with `POST /devices/browser-profiles` and `{"display_name":"Work browser"}`.
   The returned device ID also appears in `GET /devices`. Each profile has its own storage and
   session. Different profiles can work concurrently using the same browser installation.
   Select a profile’s device ID for queued work using the existing allocation and run APIs.
2. Send actions to `POST /devices/{device_id}/browser-actions`. For example, first send
   `{"action_type":"navigate","params":{"url":"https://example.org/form"}}`, then
   `{"action_type":"fill_text","selector":{"css":"#name"},"params":{"text":"A. García"}}`.
   Browser flows use the website origin, including the scheme and any nondefault port, as
   `package_name`. If a form redirects or opens a new tab on another site, inspect the returned
   origin. Declare that origin in `params.expected_origin` on subsequent saved steps that act
   there. For a click that only navigates, set `selector.replay_safe=true` if the route planner
   may replay it. Leave that flag unset for submissions and other side effects.
3. Complete login and verification yourself in the visible window. When a queued run pauses,
   use the existing explicit resume operation after completing the requested step.
4. Stop the managed browser with `POST /devices/{device_id}/stop-browser`. The profile stays
   on disk for the next run. The site controls session expiry.

| Action | Arguments |
| --- | --- |
| `navigate` | `params.url` (HTTP or HTTPS) |
| `click_selector`, `click_text` | `selector.css` or exact `selector.text`, respectively |
| `fill_text`, `select_option` | `selector.css` and `params.text` or `params.value`, respectively |
| `upload_file` | File input `selector.css` and a relative `params.path` inside the upload directory |
| `wait_for_selector` | `selector.css`, optional `params.timeout_ms` |
| `dump_dom` | Returns the structured screen snapshot |
| `screen_capture` | Returns a screen snapshot and a base64-encoded PNG |

Snapshots describe the top-level document. Controls inside embedded frames and closed shadow
trees may require manual interaction. Visible login and verification signals, dialogs and unanswered
required form controls can trigger a handoff. Do not rely on a snapshot to confirm a successful
submission. Configure the expected confirmation screen when the result matters.

The engine discovers common browser installation paths. Use `browser_executable` in
`engine.conf` to select a different executable. Dedicated profile directories default to
`var/browser-profiles`. Stage files intended for upload under `var/browser-uploads`.
Set `browser_profile_root` or `browser_upload_root` to change these directories. Relative
paths resolve from the engine working directory. Keep the upload root separate from the
profile root. Each host runs the native build of the same Rust engine.

## Track a caller-driven session

Create a session with `POST /runs/external` and a JSON object. The response contains
`data.run_id`. Supply that ID on each Android or browser action to group the steps.
For example, the following request to `POST /devices/{device_id}/actions` records an
Android step using the two snapshots provided by the caller.

```json
{
  "run_id": "RUN_ID_FROM_CREATE",
  "step_name": "enter search term",
  "action": {"type": "type_text", "text": "example"},
  "package_name": "org.example",
  "from_screen": {"package_name": "org.example", "elements": []},
  "to_screen": {"package_name": "org.example", "elements": []},
  "redact_input": true
}
```

For a CDP target, use the same tracking fields with its usual `action_type`, `selector`
and `params`. The action response includes `step_id` when correlated. To add a milestone,
post an `event_type`, a `message` and optional JSON `payload` to `/runs/{run_id}/events`.
Use `run_step_id` to attach it to a step. Finish with `POST /runs/{run_id}/complete`
and `{"status":"completed"}`. Explicit cancellation or failure can close an interrupted
session. The recorded outcome of a still-running command is then unknown.

Use `GET /telemetry/actions?run_id=...` for step details, `GET /telemetry/summary`
for grouped metrics, and `GET /telemetry/export.ndjson?run_id=...` for one JSON record
per line. Each line contains `type` and `data`. Caller applications can join their
own results on `run_id`. An action without a run ID retains its existing behavior.
Input redaction applies to the marked action. Run inputs, caller-written events and
completion results are separate payloads. Keep credentials out of those fields.
See [the interactive execution OpenAPI contract](openapi.json) for fields and filters.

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
./scripts/install.sh --non-interactive --browser-mode reuse
./scripts/install.sh --non-interactive --browser-mode managed
./scripts/install.sh --dry-run
```

On a new unattended install, browser automation is off by default. On a repeat unattended
install, omitting the browser option preserves the current browser settings. Use
`--browser-path "/absolute/path/to/chrome"` to select a specific executable.
Managed mode downloads the official stable Chrome for Testing for Linux or macOS.
It stores the binary separately from system Chrome and user profiles. Run the installer
again with managed mode to select the current stable version.

For a host without desktop access during installation, add `--defer-browser-check` to an
explicit reuse or managed selection. This stages the browser with automation disabled.
Run the same selection again from the engine user's graphical session to verify and enable it.
On Linux, SSH works when that account can access the server's logged-in desktop. For X11,
`xdpyinfo` from the SSH shell checks the current display without opening a window. For work
that continues after SSH disconnects, run the engine independently in that desktop session.

Remove AutoDroid cleanly:

```bash
./scripts/uninstall.sh
./scripts/uninstall.sh --purge-data
```

`uninstall.sh` removes managed ADB binaries only when `adb_managed=true` and the recorded path is inside `<install-dir>/bin/platform-tools/`. It never deletes a reused system ADB. Uninstall also removes the dedicated browser installation when its ownership marker is present. It preserves a reused Chrome/Chromium. User data (`var/` and `.env`) is preserved unless `--purge-data` is supplied.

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
