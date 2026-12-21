# Changelog


## v2.4.0 - 2026-12-21


### Bug Fixes

- Protect engine operations from browser-originated requests

- Pause before submitting unanswered screening questions (#98)

- Flush managed profiles during graceful engine shutdown

- Respect human reservations and stop flows on verification gates (#98)

- Verify live browser gates before returning control (#98)

- Isolate browser reconfiguration from existing engine settings (#100)

- Suggest system browser when desktop policy limits dedicated Chrome (#100)

- Wait for clean profile shutdown and report forced termination (#100)

- Preserve JSON scalar metadata across storage engines (#102)


### Chores

- Back-merge v2.3.0 from main to development

- Back-merge v2.2.0 from main to feature/main

- Align browser development with published v2.3.0

- Promote feature/main to development for v2.4.0


### Documentation

- Describe profile setup and local action API

- Explain saved-flow origins and navigation replay

- Clarify snapshot scope and observed outcome

- Describe guided and unattended browser setup (#100)

- Clarify desktop access over SSH (#100)

- Show caller-driven tracing and export workflow (#102)


### Features

- Configure managed profiles and upload directory

- Confine browser-enabled engine operations to trusted callers

- Manage isolated Chromium profiles and DOM actions over CDP (#98)

- Integrate browser profiles with device actions, flows and queue (#98)

- Verify browser control with the engine adapter (#100)

- Detect Chromium and stage verified stable Chrome builds (#100)

- Guide optional browser setup and verify control before enabling (#100)

- Query grouped action metrics and stream scoped exports (#102)

- Document external sessions and verify end-to-end traces (#102)

- Guard and correlate direct actions with redacted telemetry (#102)

- Track external runs and serialize action lifecycle updates (#102)


### Tests

- Run headed browser fixtures on Linux and macOS

- Cover persistent targets and queued human handoff

- Exercise profile dispatch on both native hosts

- Verify browser resume executes each click exactly once

- Check browser flow and queue APIs in native CI

- Validate external origin flow and screening choices

- Compare the form echo without repeated allocations

- Verify browser modes and native first control (#100)

- Retain disabled state after unsuccessful checks (#100)

- Verify dedicated Linux browser and diagnose restricted runners (#100)

- Verify persisted cookies on fresh same-site requests (#100)

- Verify ownership, request guards and inclusive time bounds (#102)

- Verify adapter errors and PostgreSQL parity (#102)


## v2.3.0 - 2026-12-21


### Features

- Make type_text reliable on long strings (12-char bounded chunks with 120ms spacing) and non-ASCII text via ADB Keyboard IME (`ADB_INPUT_B64`), returning a clear error instead of corrupting characters when `com.android.adbkeyboard` is absent (#97)

- Add `clear_text` (Ctrl+A + Delete), `keycombination`, and `push_file` (with strict path validation and optional media scan) actions (#97)


## v2.2.1 - 2026-12-20


### Bug Fixes

- Resolve canonical AVD home in order: ANDROID_AVD_HOME, $AUTODROID_HOME/avd, $HOME/.local/share/autodroid/avd, $HOME/.android/avd (#96)

- Stop all running managed emulators cleanly on engine SIGTERM/SIGINT before database close (#96)

- Track true emulator activity from runs, action_observations, and transport connection transitions instead of discovery-refreshed last_seen_at so idle release works (#96)

- Throttle dispatcher maintenance and skip host_capacity() adb probes when the run queue is empty, with 1s idle poll backoff (#96)

- Update install.sh, install-autodroid-engine-service.sh (TimeoutStopSec=45, KillMode=control-group), and .env.example (#96)


## v2.2.0 - 2026-12-19


### Chores

- Back-merge v2.1.0 from main to development

- Back-merge v2.1.0 from main to feature/main

- Promote feature/main to development for v2.2.0


### Features

- Add schema_versions registry and CouchDB guardrail before writes (#92)


### Refactoring

- Remove /me/ prefix from all 52 engine routes (#94)


## v2.1.0 - 2026-12-19


### Bug Fixes

- Implement real EngineStepExecutor, policy-enforced non-blocking dispatcher, takeover/A9.3 restore, and emulator/feedback fixes (#85)

- Full cross-network parity, CSRF enrollment, heartbeat guard, security, installer wiring, and CouchDB store (#86)

- Replace ScriptedDeviceDriver with AdbDeviceDriver, auto screen capture, redaction, and planner fixes (#84)

- Use real AdbDeviceDriver in EngineRemoteCommandHandler (#86)

- Clear group description on null, honor RUST_LOG, and recover null-heartbeat orphans


### Chores

- Back-merge v2.0.0 from main to development

- Back-merge v2.0.0 from main to feature/main

- Promote feature/main to development for v2.1.0

- Prepare v2.1.0

- Merge release/v2.1.0 into main


## v2.0.0 - 2026-12-19


### Bug Fixes

- Stop mapper exploration when a click leaves the target app (issue #27)

- Filter candidates by package and prefer in-app back over system back (issue #27 follow-up)

- Relaunch app and replay path back when a click leaves it (issue #28)

- Alembic migrations honor AUTODROID_DATABASE_URL (issue #29)

- Per-screen scroll budget and skip dead-end replays (issue #33)

- Trust real labels over the app's clickable flag when mapping (#37)

- Drop orphaned index before dropping its columns in migration 000005 (#42)

- Explicit --port fails loudly instead of silently swapping ports (#44 follow-up)

- Commit job claim/completion immediately instead of one giant transaction (#46)

- Verify return-to-screen actually worked, ignore volatile status-bar noise in fingerprints (#47)

- Wait for the screen to settle between replay clicks (#48)

- Reconcile orphaned RUNNING jobs on dispatcher startup (#49)

- Prioritize resource_id over dynamic text in mapper flow click selectors

- Make 'autodroid db' work from any cwd, and cover all alembic operations

- Defer alembic import to db subcommands only

- Discover running emulator serial when ANDROID_SERIAL is unset (#69)

- Preserve cloud enrollment across engine service restarts


### Chores

- Initial repository structure

- Scaffold autodroid foundation

- Promote feature/main to development for v2.0.0

- Prepare v2.0.0 changelog

- Merge release/v2.0.0 into main


### Documentation

- Add sprint 1 setup and operational flow

- Document mapper levels safety and local artifacts

- Add Scalar API docs and describe every route thoroughly


### Features

- Add sqlite job persistence with alembic

- Implement serial dispatcher and job queue services

- Add android dal adapters and ocr fallback

- Add cli commands for job and worker operations

- Add fastapi endpoints for jobs and worker status

- Add linkedin extract profile basic job

- Add home reset flow for android app launches

- Improve linkedin profile navigation

- Scaffold ui mapper module architecture

- Add sqlite persistence for mapper sessions

- Implement mapper exploration engine

- Add mapper screen fingerprinting and loop mitigation

- Add mapper dangerous action guard rails

- Add mapper cli and api operations

- Add local structured export for mapper results

- Add structured colorful logging with cli verbose flag and api tracking

- Avoid duplicate mapper sessions on re-run, add override flag

- Add mapper flows with live graph query, flow crud, and linkedin migration

- Add BFS-checkpoint remap with complement flag and crash resume

- Make mapper flow steps reusable with automatic ancestor-chain resolution

- Add bounded repetition (count/duration/window) for mapper flow steps

- Track mapper flow interaction failures and add opt-in auto-remap via job queue

- Add adaptive route planner for mapper flow navigation (issue #24)

- Structural fingerprint, repetition cutoff and per-action commit for mapper (issue #25)

- Wire mapper flow execution to the route planner for step gaps (issue #26)

- Dedup screens by structural type and scroll-catalog before deepening (issue #30)

- Catalog revealed sub-interfaces without exploring into them (issue #31)

- On-demand device action execution with automatic navigation (issue #32)

- Raw device actions can target a specific mapped screen (issue #32 follow-up)

- Interleave scroll and interaction, new empty-scroll stop signal (issue #34)

- Add type_text action to device actions (#35)

- Deep mode maps until genuinely done, no action budget (#36)

- Narrate mapper decisions at debug level (#38)

- WS /logs/stream tails the log file live (#39)

- Extend decision-level debug logging to API, CLI and Flow execution (#40)

- Add mapper screen remap endpoint (#41)

- Move serve-api to a top-level CLI command (#43)

- Verify port availability and persist resolved API endpoint locally (#44)

- Model mapper local navigation semantics (#50)

- Persist mapper return actions (#51)

- Add mapper completion states (#52)

- Add mapper recovery planner integration (#53)

- Add mapper exploration frontier scheduler (#54)

- Normalize mapper screens by canonical structure (#55)

- Use multi-route graph semantics for mapper restart paths (#56)

- Expose mapper live progress views (#57)

- Finish mapper observability, on-demand learning and churn detection

- Support long_click_bounds and type_text in mapper on-demand actions

- Full gesture taxonomy parity across adapter, Flow, and Mapper on-demand

- Add android-sources route for app file storage on the emulator

- Add Autodroid service orchestration scripts

- Add android worker service and update linkedin/mapper flow adapters

- Scaffold Rust workspace, storage selection, and Asodya API foundation (#71)

- Add guided cross-OS installer, service scripts, migrate runner, and docs (#76)

- Add device discovery, ADB Wi-Fi pairing, identity dedup, allocation policy, and groups (#72)

- Add persistent queue, dispatcher, sign-in takeover, and durable decisions (#74)

- Add action recording, weighted Dijkstra planner, and composable flows (#73)

- Implement Asodya cloud backend and engine enrollment (#75)

- Wire engine runtime dispatcher, cloud sync, action recording, and e2e tests


### Refactoring

- Share scroll+interact loop between new and resumed screens (wip #41)

- Move alembic and the SQLite db location into lib/dal (#45)


### Tests

- Auto-isolate the database pytest runs against


### merge

- Integrate issue #1 foundation scaffold

- Integrate issue #2 sqlite job persistence

- Integrate issue #3 serial dispatcher and scheduling

- Integrate issue #4 android dal adapters

- Integrate issue #5 cli operations

- Integrate issue #6 api jobs and worker status

- Integrate issue #7 linkedin basic extraction

- Integrate issue #8 sprint 1 documentation

- Integrate home reset flow for android launches

- Integrate linkedin profile navigation improvements

- Integrate issue #9 ui mapper scaffold

- Integrate issue #10 mapper sqlite persistence

- Integrate issue #11 mapper exploration engine

- Integrate issue #12 mapper fingerprinting

- Integrate issue #13 mapper safety guard rails

- Integrate issue #14 mapper cli and api

- Integrate issue #15 mapper export

- Integrate issue #16 mapper documentation

- Integrate issue #17 structured logging

- Integrate issue #19 mapper session reuse

- Integrate issue #18 mapper flows

- Integrate issue #20 mapper checkpoint remap

- Integrate issue #23 mapper flow reusable steps

- Integrate issue #22 mapper flow step limits

- Integrate issue #21 mapper failure tracking and auto-remap

- Integrate issue #24 mapper flow route planner

- Integrate issue #25 mapper structural fingerprint and repetition cutoff

- Integrate issue #26 mapper flow route planner wiring

- Integrate issue #27 mapper cross-app leak fix

- Integrate candidate package filtering and in-app back preference

- Integrate issue #28 mapper relaunch-and-replay recovery

- Integrate issue #29 alembic database url fix

- Integrate issue #30 structural dedup and scroll-first exploration

- Integrate issue #31 peek-without-executing

- Integrate issue #32 on-demand device actions

- Integrate target_screen_id for raw device actions

- Integrate Scalar docs and full API route documentation

- Integrate issue #33 scroll budget and replay fixes

- Integrate issue #34 interleaved scroll and interaction

- Integrate issue #35 type_text device action

- Bring feature/main into development

- Integrate issue #36 deep mode unbounded actions

- Integrate issue #37 trust real labels over clickable flag

- Integrate issue #38 mapper decision debug logging

- Integrate issue #39 logs websocket stream

- Integrate issue #40 system-wide debug logging

- Integrate issue #41 mapper screen remap endpoint

- Integrate issue #42 alembic orphaned index fix

- Integrate issue #43 serve-api as top-level command

- Integrate issue #44 API port verification and local state

- Integrate #44 follow-up, explicit port semantics fix

- Integrate issue #45 alembic and db reorganized into dal

- Integrate issue #46 dispatcher commit timing and job progress visibility

- Integrate issue #47 mapper return-to-screen verification and fingerprint fix

- Integrate issue #48 replay click settle delay

- Integrate issue #49 orphaned job reconciliation and run_after timezone fix

- Integrate issue #50 mapper navigation semantics

- Integrate issue #51 mapper return graph

- Integrate issue #52 mapper completion states

- Integrate issue #53 mapper recovery planner

- Integrate issue #54 frontier scheduler

- Integrate issue #55 canonical screen persistence

- Integrate issue #56 multi-route graph semantics

- Integrate mapper graph exploration follow-ups (#53 #54 #55 #56)

- Integrate issue #57 mapper live progress

- Integrate mapper runtime observability, on-demand learning and churn detection

- Add Autodroid service orchestration

- Integrate feature/main into development


