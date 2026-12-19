use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::watch;

use autodroid::core::logs::LogHub;
use autodroid::core::response::ApiError;
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::remote::CloudClient;
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::models::{
    CloudCommandView, CloudDecisionReport, CloudDeviceGroupReport, CloudDeviceReport,
    CloudHeartbeatRequest, CloudRunReport, CloudStatsReport, DEFAULT_CLOUD_BASE_URL,
};
use autodroid::domain::services::{LocalCloudService, SystemService};
use autodroid::domain::tasks::{
    BoxFuture, CloudSyncTask, CommandExecutionOutcome, HeartbeatSnapshotProvider,
    RemoteCommandHandler, SyncCycleOutcome,
};
use autodroid::presentation::api::{AppState, build_router};

struct TestServiceHandle {
    addr: SocketAddr,
    base_url: String,
    db: DbPool,
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl TestServiceHandle {
    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.join.await;
    }
}

async fn spawn_service(
    service: ServiceKind,
    db_path: &std::path::Path,
    bind_addr: Option<SocketAddr>,
) -> TestServiceHandle {
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(service, &env).expect("service settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let remote = RemoteClients::default();
    let hub = LogHub::new();
    let system = SystemService::new(settings, db.clone(), remote);
    let state = AppState::new(system, hub);
    let app = build_router(state);

    let listen_addr = bind_addr.unwrap_or_else(|| "127.0.0.1:0".parse().expect("loopback addr"));
    let listener = TcpListener::bind(listen_addr)
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener addr");
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.changed().await;
            })
            .await;
    });

    TestServiceHandle {
        addr,
        base_url: format!("http://{addr}"),
        db,
        shutdown_tx,
        join,
    }
}

#[derive(Debug, Default)]
struct RuntimeState {
    allocation_policy: Value,
    queue_paused: bool,
    executed_commands: Vec<(String, Value)>,
    run_status: String,
    run_progress: i32,
    decision_status: String,
    decision_option: Option<String>,
}

#[derive(Clone)]
struct MockEngineRuntime {
    state: Arc<Mutex<RuntimeState>>,
}

impl MockEngineRuntime {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RuntimeState {
                allocation_policy: json!({"strategy": "round_robin"}),
                queue_paused: false,
                executed_commands: Vec::new(),
                run_status: "running".to_owned(),
                run_progress: 35,
                decision_status: "pending".to_owned(),
                decision_option: None,
            })),
        }
    }
}

impl HeartbeatSnapshotProvider for MockEngineRuntime {
    fn snapshot<'a>(&'a self) -> BoxFuture<'a, CloudHeartbeatRequest> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().expect("runtime state lock");
            CloudHeartbeatRequest {
                hostname: Some("pixel-rack-01".to_owned()),
                engine_version: Some("2.0.0-test".to_owned()),
                capabilities: Some(json!({"adb": true, "emulators": 2})),
                queue_paused: Some(guard.queue_paused),
                allocation_policy: Some(guard.allocation_policy.clone()),
                devices: Some(vec![
                    CloudDeviceReport {
                        device_id: "dev-1".to_owned(),
                        serial: "emulator-5554".to_owned(),
                        display_name: "Pixel 8 Test".to_owned(),
                        state: "online".to_owned(),
                        is_active: true,
                        transport_summary: json!({"type": "adb_tcp", "endpoint": "127.0.0.1:5555"}),
                        last_seen_at: Some("2026-12-19T14:00:00Z".to_owned()),
                    },
                    CloudDeviceReport {
                        device_id: "dev-2".to_owned(),
                        serial: "emulator-5556".to_owned(),
                        display_name: "Pixel 9 Test".to_owned(),
                        state: "offline".to_owned(),
                        is_active: false,
                        transport_summary: json!({"type": "adb_usb"}),
                        last_seen_at: None,
                    },
                ]),
                device_groups: Some(vec![CloudDeviceGroupReport {
                    group_id: "grp-default".to_owned(),
                    name: "Default Pool".to_owned(),
                    description: Some("Primary devices".to_owned()),
                    member_device_ids: vec!["dev-1".to_owned()],
                    is_active: true,
                }]),
                runs: Some(vec![CloudRunReport {
                    run_id: "run-1".to_owned(),
                    flow_id: Some("flow-login".to_owned()),
                    device_id: Some("dev-1".to_owned()),
                    status: guard.run_status.clone(),
                    progress_percent: guard.run_progress,
                    summary: json!({
                        "action": "tap_submit",
                        "current_state": guard.run_status,
                        "observed_outcome": "waiting_for_confirmation",
                    }),
                    started_at: Some("2026-12-19T14:00:00Z".to_owned()),
                    finished_at: None,
                }]),
                decisions: Some(vec![CloudDecisionReport {
                    decision_id: "dec-1".to_owned(),
                    run_id: "run-1".to_owned(),
                    decision_type: "confirm_action".to_owned(),
                    prompt: "Proceed with checkout?".to_owned(),
                    options: vec![json!("approve"), json!("abort")],
                    status: guard.decision_status.clone(),
                    selected_option: guard.decision_option.clone(),
                    resolved_at: None,
                }]),
                stats: Some(CloudStatsReport {
                    cpu_percent: 24.5,
                    memory_used_mb: 2048,
                    memory_total_mb: 16384,
                    active_devices: 1,
                    online_devices: 1,
                    queued_runs: 1,
                    running_runs: 1,
                    metrics: json!({"emulator_count": 2}),
                }),
            }
        })
    }
}

impl RemoteCommandHandler for MockEngineRuntime {
    fn handle_command<'a>(
        &'a self,
        command: &'a CloudCommandView,
    ) -> BoxFuture<'a, CommandExecutionOutcome> {
        let state = Arc::clone(&self.state);
        let cmd_type = command.command_type.clone();
        let payload = command.payload.clone();
        Box::pin(async move {
            let mut guard = state.lock().expect("runtime state lock");
            guard
                .executed_commands
                .push((cmd_type.clone(), payload.clone()));

            match cmd_type.as_str() {
                "update_allocation_policy" => {
                    guard.allocation_policy = payload.clone();
                }
                "pause_run" => {
                    guard.run_status = "paused".to_owned();
                }
                "resume_run" => {
                    guard.run_status = "running".to_owned();
                    guard.run_progress = 80;
                }
                "stop_queue" => {
                    guard.queue_paused = true;
                }
                "resume_queue" => {
                    guard.queue_paused = false;
                }
                "answer_decision" => {
                    guard.decision_status = "answered".to_owned();
                    guard.decision_option = payload
                        .get("selected_option")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                }
                "force_stop_run" => {
                    if payload.get("run_id").and_then(|v| v.as_str()) == Some("run-fail-cmd") {
                        return CommandExecutionOutcome::failed(
                            "run_not_active",
                            "Simulated failure for run-fail-cmd",
                        );
                    }
                }
                _ => {}
            }

            CommandExecutionOutcome::succeeded(json!({
                "applied": true,
                "command_type": cmd_type,
            }))
        })
    }
}

#[tokio::test]
async fn standalone_engine_defaults_and_validation() {
    let temp = TempDir::new().expect("temp dir");
    let engine = spawn_service(ServiceKind::Engine, &temp.path().join("engine.db"), None).await;
    let client = reqwest::Client::new();

    let status_resp = client
        .get(format!("{}/cloud/status", engine.base_url))
        .send()
        .await
        .expect("get cloud status");
    assert_eq!(status_resp.status(), StatusCode::OK);
    let body: Value = status_resp.json().await.expect("json");
    assert_eq!(body["message"]["code"], "cloud_status_retrieved");
    assert_eq!(body["data"]["mode"], "standalone");
    assert_eq!(body["data"]["is_enrolled"], false);
    assert_eq!(body["data"]["is_connected"], false);
    assert_eq!(body["data"]["cloud_base_url"], DEFAULT_CLOUD_BASE_URL);
    assert_eq!(body["data"]["enrollment_status"], "standalone");
    assert_eq!(body["data"]["communication_status"], "standalone");

    // Validation error returns Option 2 JSON 422
    let bad_enroll = client
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": "ftp://invalid.example.com",
            "user_uuid_id": "owner-1"
        }))
        .send()
        .await
        .expect("bad enroll request");
    assert_eq!(bad_enroll.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err_body: Value = bad_enroll.json().await.expect("err json");
    assert_eq!(err_body["message"]["code"], "invalid_cloud_url");
    assert!(err_body["data"].is_null());

    // Standalone local endpoints remain operational
    let health = client
        .get(format!("{}/health", engine.base_url))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), StatusCode::OK);

    // Pre-issued token enrollment without cloud_base_url defaults to api.asodya.com
    let pre_enroll = client
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "engine_id": "pre-issued-eng",
            "engine_token": "ad_eng_preissued_test_token",
            "engine_name": "Main Server Engine"
        }))
        .send()
        .await
        .expect("pre-issued enroll");
    assert_eq!(pre_enroll.status(), StatusCode::OK);
    let pre_json: Value = pre_enroll.json().await.expect("pre-issued json");
    assert_eq!(pre_json["data"]["cloud_base_url"], DEFAULT_CLOUD_BASE_URL);
    assert_eq!(pre_json["data"]["is_enrolled"], true);
    // Ensure engine_token is never leaked in /cloud/status response
    let status_after: Value = client
        .get(format!("{}/cloud/status", engine.base_url))
        .send()
        .await
        .expect("status after pre-enroll")
        .json()
        .await
        .expect("json");
    assert!(
        !status_after
            .to_string()
            .contains("ad_eng_preissued_test_token")
    );

    engine.db.close().await;
    engine.stop().await;
}

#[tokio::test]
async fn full_cloud_enrollment_heartbeat_commands_and_acknowledgement() {
    let temp = TempDir::new().expect("temp dir");
    let cloud = spawn_service(ServiceKind::Cloud, &temp.path().join("cloud.db"), None).await;
    let engine = spawn_service(ServiceKind::Engine, &temp.path().join("engine.db"), None).await;
    let http = reqwest::Client::new();
    let owner_uuid = "11111111-1111-4111-8111-111111111111";

    // Enroll local engine through /cloud/enroll against in-process autodroid-cloud
    let enroll_resp = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": cloud.base_url,
            "user_uuid_id": owner_uuid,
            "engine_name": "Main Rack Engine",
            "hostname": "rack-01",
            "engine_version": "2.0.0"
        }))
        .send()
        .await
        .expect("local enroll");
    assert_eq!(enroll_resp.status(), StatusCode::OK);
    let enroll_json: Value = enroll_resp.json().await.expect("enroll json");
    assert_eq!(enroll_json["message"]["code"], "cloud_enrolled");
    assert_eq!(enroll_json["data"]["mode"], "enrolled");
    assert_eq!(enroll_json["data"]["is_enrolled"], true);
    assert_eq!(enroll_json["data"]["is_connected"], true);
    let engine_id = enroll_json["data"]["engine_id"]
        .as_str()
        .expect("engine_id")
        .to_owned();

    // Verify cloud stored ONLY a SHA-256 hash in cloud_engines.auth_token_hash
    let cloud_sqlite = cloud.db.as_sqlite().expect("cloud sqlite");
    let stored_hash: String =
        sqlx::query_scalar("SELECT auth_token_hash FROM cloud_engines WHERE id = ?")
            .bind(&engine_id)
            .fetch_one(cloud_sqlite)
            .await
            .expect("query auth_token_hash");
    assert_eq!(stored_hash.len(), 64);
    assert!(stored_hash.chars().all(|c| c.is_ascii_hexdigit()));

    // Start CloudSyncTask with mock local runtime
    let runtime = MockEngineRuntime::new();
    let cloud_client = CloudClient::new().expect("cloud client");
    let local_service = LocalCloudService::new(engine.db.clone());
    let sync_task = CloudSyncTask::new(
        local_service.clone(),
        cloud_client.clone(),
        Arc::new(runtime.clone()),
        Arc::new(runtime.clone()),
    );

    // Cycle 1: heartbeat pushes devices, groups, runs, decisions, stats
    let cycle1 = sync_task.sync_once().await;
    assert_eq!(
        cycle1,
        SyncCycleOutcome::Synced {
            commands_processed: 0,
            commands_failed: 0,
        }
    );

    // Owner reads engine, stats, devices, groups, runs, decisions
    let engines_list: Value = http
        .get(format!("{}/me/engines", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("list engines")
        .json()
        .await
        .expect("json");
    assert_eq!(engines_list["data"].as_array().expect("array").len(), 1);
    assert_eq!(engines_list["data"][0]["status"], "online");

    let stats_json: Value = http
        .get(format!("{}/me/engines/{engine_id}/stats", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("stats")
        .json()
        .await
        .expect("json");
    assert_eq!(stats_json["data"]["total_devices"], 2);
    assert_eq!(stats_json["data"]["online_devices"], 1);
    assert_eq!(stats_json["data"]["pending_decisions"], 1);
    assert_eq!(stats_json["data"]["cpu_percent"], 24.5);

    let devices_json: Value = http
        .get(format!("{}/me/engines/{engine_id}/devices", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("devices")
        .json()
        .await
        .expect("json");
    assert_eq!(devices_json["data"].as_array().expect("array").len(), 2);

    let run_detail: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/runs/run-1",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("run detail")
        .json()
        .await
        .expect("json");
    assert_eq!(run_detail["data"]["status"], "running");
    assert_eq!(run_detail["data"]["progress_percent"], 35);

    // Owner sends remote commands over HTTP
    let policy_resp = http
        .put(format!(
            "{}/me/engines/{engine_id}/allocation-policy",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"strategy": "least_loaded", "max_concurrent_runs_per_device": 2}))
        .send()
        .await
        .expect("update policy");
    assert_eq!(policy_resp.status(), StatusCode::OK);

    let create_group_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/device-groups",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"group_id": "grp-vip", "name": "VIP Pool", "member_device_ids": ["dev-1"]}))
        .send()
        .await
        .expect("create group");
    assert_eq!(create_group_resp.status(), StatusCode::CREATED);

    let patch_group_resp = http
        .patch(format!(
            "{}/me/engines/{engine_id}/device-groups/grp-vip",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"name": "VIP Pool Updated"}))
        .send()
        .await
        .expect("patch group");
    assert_eq!(patch_group_resp.status(), StatusCode::OK);

    let add_member_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/device-groups/grp-vip/members/dev-2",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("add member");
    assert_eq!(add_member_resp.status(), StatusCode::OK);

    let remove_member_resp = http
        .delete(format!(
            "{}/me/engines/{engine_id}/device-groups/grp-vip/members/dev-2",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("remove member");
    assert_eq!(remove_member_resp.status(), StatusCode::OK);

    let delete_group_resp = http
        .delete(format!(
            "{}/me/engines/{engine_id}/device-groups/grp-vip",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("delete group");
    assert_eq!(delete_group_resp.status(), StatusCode::OK);

    let create_run_resp = http
        .post(format!("{}/me/engines/{engine_id}/runs", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .json(&json!({"run_id": "run-2", "flow_id": "flow-apply", "device_id": "dev-1"}))
        .send()
        .await
        .expect("create run");
    assert_eq!(create_run_resp.status(), StatusCode::CREATED);

    let cancel_run_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/runs/run-2/cancel",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("cancel run");
    assert_eq!(cancel_run_resp.status(), StatusCode::OK);

    let pause_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/runs/run-1/pause",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("pause run");
    assert_eq!(pause_resp.status(), StatusCode::OK);

    let resume_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/runs/run-1/resume",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("resume run");
    assert_eq!(resume_resp.status(), StatusCode::OK);

    let stop_q_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/queue/stop",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("stop queue");
    assert_eq!(stop_q_resp.status(), StatusCode::OK);

    let resume_q_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/queue/resume",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("resume queue");
    assert_eq!(resume_q_resp.status(), StatusCode::OK);

    let answer_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/runs/run-1/decisions/dec-1/answer",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"selected_option": "approve"}))
        .send()
        .await
        .expect("answer decision");
    assert_eq!(answer_resp.status(), StatusCode::OK);

    // Cycle 2: sync_once receives all 13 queued commands, executes them, and acknowledges results
    let cycle2 = sync_task.sync_once().await;
    assert_eq!(
        cycle2,
        SyncCycleOutcome::Synced {
            commands_processed: 13,
            commands_failed: 0,
        }
    );

    // Verify all 13 commands are recorded as 'succeeded' in cloud DB
    let succeeded_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cloud_commands WHERE engine_id = ? AND status = 'succeeded'",
    )
    .bind(&engine_id)
    .fetch_one(cloud_sqlite)
    .await
    .expect("count succeeded commands");
    assert_eq!(succeeded_count, 13);

    // Also verify failed command result acknowledgement and background spawn loop
    let fail_run_resp = http
        .post(format!("{}/me/engines/{engine_id}/runs", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .json(&json!({"run_id": "run-fail-cmd", "flow_id": "flow-apply"}))
        .send()
        .await
        .expect("create fail run");
    assert_eq!(fail_run_resp.status(), StatusCode::CREATED);

    let force_stop_resp = http
        .post(format!(
            "{}/me/engines/{engine_id}/runs/run-fail-cmd/force-stop",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("force stop run");
    assert_eq!(force_stop_resp.status(), StatusCode::OK);

    let (bg_stop_tx, bg_stop_rx) = watch::channel(false);
    let bg_handle = Arc::new(sync_task.clone()).spawn(Duration::from_millis(25), bg_stop_rx);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let _ = bg_stop_tx.send(true);
    let _ = bg_handle.await;

    let failed_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cloud_commands WHERE engine_id = ? AND status = 'failed' AND error_code = 'run_not_active'",
    )
    .bind(&engine_id)
    .fetch_one(cloud_sqlite)
    .await
    .expect("count failed commands");
    assert_eq!(failed_count, 1);

    // Cycle 3: atomic dequeue means 0 duplicate commands; updated run/decision syncs back
    let cycle3 = sync_task.sync_once().await;
    assert_eq!(
        cycle3,
        SyncCycleOutcome::Synced {
            commands_processed: 0,
            commands_failed: 0,
        }
    );

    let run_after: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/runs/run-1",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("run after")
        .json()
        .await
        .expect("json");
    assert_eq!(run_after["data"]["progress_percent"], 80);

    let decisions_after: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/decisions?status=answered",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("decisions after")
        .json()
        .await
        .expect("json");
    assert_eq!(decisions_after["data"][0]["selected_option"], "approve");

    engine.db.close().await;
    cloud.db.close().await;
    engine.stop().await;
    cloud.stop().await;
}

#[tokio::test]
async fn disconnect_from_either_side_revokes_until_local_reenroll() {
    let temp = TempDir::new().expect("temp dir");
    let cloud = spawn_service(ServiceKind::Cloud, &temp.path().join("cloud.db"), None).await;
    let engine = spawn_service(ServiceKind::Engine, &temp.path().join("engine.db"), None).await;
    let http = reqwest::Client::new();
    let owner_uuid = "22222222-2222-4222-8222-222222222222";

    // Enroll from local engine
    let enroll: Value = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": cloud.base_url,
            "user_uuid_id": owner_uuid,
            "engine_name": "Disconnect Test Engine"
        }))
        .send()
        .await
        .expect("enroll")
        .json()
        .await
        .expect("json");
    let engine_id = enroll["data"]["engine_id"]
        .as_str()
        .expect("engine_id")
        .to_owned();

    let runtime = MockEngineRuntime::new();
    let sync_task = CloudSyncTask::new(
        LocalCloudService::new(engine.db.clone()),
        CloudClient::new().expect("client"),
        Arc::new(runtime.clone()),
        Arc::new(runtime.clone()),
    );
    assert!(matches!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced { .. }
    ));

    // Case A: Cloud-initiated disconnect
    let cloud_disc = http
        .post(format!(
            "{}/me/engines/{engine_id}/disconnect",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("cloud disconnect");
    assert_eq!(cloud_disc.status(), StatusCode::OK);
    let cloud_disc_json: Value = cloud_disc.json().await.expect("json");
    assert_eq!(cloud_disc_json["data"]["status"], "disconnected");
    assert_eq!(cloud_disc_json["data"]["disconnected_by"], "cloud");

    // Cloud rejects remote management while disconnected
    let blocked_policy = http
        .put(format!(
            "{}/me/engines/{engine_id}/allocation-policy",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"strategy": "round_robin"}))
        .send()
        .await
        .expect("blocked policy");
    assert_eq!(blocked_policy.status(), StatusCode::CONFLICT);
    let blocked_json: Value = blocked_policy.json().await.expect("json");
    assert_eq!(blocked_json["message"]["code"], "engine_disconnected");

    // Next local sync observes revocation and disables local sync until local re-enroll
    let revoked = sync_task.sync_once().await;
    assert!(matches!(revoked, SyncCycleOutcome::Revoked { .. }));
    assert_eq!(
        sync_task.sync_once().await,
        SyncCycleOutcome::SkippedNotEnrolled
    );

    let local_status: Value = http
        .get(format!("{}/cloud/status", engine.base_url))
        .send()
        .await
        .expect("local status")
        .json()
        .await
        .expect("json");
    assert_eq!(local_status["data"]["enrollment_status"], "disconnected");
    assert_eq!(local_status["data"]["disconnected_by"], "cloud");

    // Standalone local endpoints continue working
    let local_health = http
        .get(format!("{}/health", engine.base_url))
        .send()
        .await
        .expect("local health");
    assert_eq!(local_health.status(), StatusCode::OK);

    // Re-enroll from local engine host re-enables cloud management
    let reenroll = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": cloud.base_url,
            "user_uuid_id": owner_uuid,
            "engine_id": engine_id,
            "engine_name": "Disconnect Test Engine"
        }))
        .send()
        .await
        .expect("reenroll");
    assert_eq!(reenroll.status(), StatusCode::OK);
    assert!(matches!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced { .. }
    ));

    // Case B: Local-engine-initiated disconnect
    let local_disc = http
        .post(format!("{}/cloud/disconnect", engine.base_url))
        .json(&json!({"reason": "maintenance"}))
        .send()
        .await
        .expect("local disconnect");
    assert_eq!(local_disc.status(), StatusCode::OK);
    let local_disc_json: Value = local_disc.json().await.expect("json");
    assert_eq!(local_disc_json["data"]["enrollment_status"], "disconnected");
    assert_eq!(local_disc_json["data"]["disconnected_by"], "engine");

    let cloud_view: Value = http
        .get(format!("{}/me/engines/{engine_id}", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("cloud view")
        .json()
        .await
        .expect("json");
    assert_eq!(cloud_view["data"]["status"], "disconnected");
    assert_eq!(cloud_view["data"]["disconnected_by"], "engine");

    // Owner delete cleans up engine
    let delete_resp = http
        .delete(format!("{}/me/engines/{engine_id}", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("delete engine");
    assert_eq!(delete_resp.status(), StatusCode::OK);

    let after_del = http
        .get(format!("{}/me/engines/{engine_id}", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("get after delete");
    assert_eq!(after_del.status(), StatusCode::NOT_FOUND);

    engine.db.close().await;
    cloud.db.close().await;
    engine.stop().await;
    cloud.stop().await;
}

#[tokio::test]
async fn temporary_cloud_outage_reports_communication_failed_and_recovers() {
    let temp = TempDir::new().expect("temp dir");
    let cloud_db_path = temp.path().join("cloud.db");
    let cloud = spawn_service(ServiceKind::Cloud, &cloud_db_path, None).await;
    let cloud_addr = cloud.addr;
    let cloud_base_url = cloud.base_url.clone();

    let engine = spawn_service(ServiceKind::Engine, &temp.path().join("engine.db"), None).await;
    let http = reqwest::Client::new();
    let owner_uuid = "33333333-3333-4333-8333-333333333333";

    let enroll_resp = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": cloud_base_url,
            "user_uuid_id": owner_uuid,
            "engine_name": "Outage Recovery Engine"
        }))
        .send()
        .await
        .expect("enroll");
    assert_eq!(enroll_resp.status(), StatusCode::OK);

    let runtime = MockEngineRuntime::new();
    let sync_task = CloudSyncTask::new(
        LocalCloudService::new(engine.db.clone()),
        CloudClient::with_timeout(Duration::from_secs(2)).expect("client"),
        Arc::new(runtime.clone()),
        Arc::new(runtime.clone()),
    );
    assert!(matches!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced { .. }
    ));

    // Simulate network/server outage by stopping cloud listener
    cloud.db.close().await;
    cloud.stop().await;

    let failed = sync_task.sync_once().await;
    assert!(matches!(
        failed,
        SyncCycleOutcome::CommunicationFailed { .. }
    ));

    let status_outage: Value = http
        .get(format!("{}/cloud/status", engine.base_url))
        .send()
        .await
        .expect("status during outage")
        .json()
        .await
        .expect("json");
    assert_eq!(status_outage["data"]["is_enrolled"], true);
    assert_eq!(status_outage["data"]["is_connected"], false);
    assert_eq!(status_outage["data"]["enrollment_status"], "enrolled");
    assert_eq!(
        status_outage["data"]["communication_status"],
        "communication_failed"
    );
    assert_eq!(
        status_outage["data"]["last_error_code"],
        "communication_failed"
    );

    // Also test HTTP 503 outage on same port preserves enrollment
    let app_503 = Router::new().route(
        "/engines/{engine_id}/heartbeat",
        post(|| async {
            ApiError::service_unavailable("gateway_unavailable", "Upstream temporarily unavailable")
        }),
    );
    let listener_503 = TcpListener::bind(cloud_addr)
        .await
        .expect("rebind 503 server");
    let (tx_503, mut rx_503) = watch::channel(false);
    let join_503 = tokio::spawn(async move {
        let _ = axum::serve(listener_503, app_503)
            .with_graceful_shutdown(async move {
                let _ = rx_503.changed().await;
            })
            .await;
    });

    let failed_503 = sync_task.sync_once().await;
    assert!(matches!(
        failed_503,
        SyncCycleOutcome::CommunicationFailed { .. }
    ));
    let _ = tx_503.send(true);
    let _ = join_503.await;

    // Bring real cloud service back on the same port and DB
    let recovered_cloud = spawn_service(ServiceKind::Cloud, &cloud_db_path, Some(cloud_addr)).await;

    let recovered = sync_task.sync_once().await;
    assert!(matches!(recovered, SyncCycleOutcome::Synced { .. }));

    let status_recovered: Value = http
        .get(format!("{}/cloud/status", engine.base_url))
        .send()
        .await
        .expect("status after recovery")
        .json()
        .await
        .expect("json");
    assert_eq!(status_recovered["data"]["is_enrolled"], true);
    assert_eq!(status_recovered["data"]["is_connected"], true);
    assert_eq!(
        status_recovered["data"]["communication_status"],
        "connected"
    );
    assert!(status_recovered["data"]["last_error_code"].is_null());

    engine.db.close().await;
    recovered_cloud.db.close().await;
    engine.stop().await;
    recovered_cloud.stop().await;
}

#[tokio::test]
async fn owner_isolation_and_engine_bearer_auth_enforced() {
    let temp = TempDir::new().expect("temp dir");
    let cloud = spawn_service(ServiceKind::Cloud, &temp.path().join("cloud.db"), None).await;
    let http = reqwest::Client::new();
    let owner_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let owner_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    // Missing x-uuid returns 401 Option 2
    let unauth = http
        .get(format!("{}/me/engines", cloud.base_url))
        .send()
        .await
        .expect("missing x-uuid");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let unauth_json: Value = unauth.json().await.expect("json");
    assert_eq!(unauth_json["message"]["code"], "unauthorized");

    // Owner A enrolls engine
    let enroll_a = http
        .post(format!("{}/me/engines/enroll", cloud.base_url))
        .header("x-uuid", owner_a)
        .json(&json!({"engine_id": "eng-owner-a", "name": "Owner A Engine"}))
        .send()
        .await
        .expect("enroll owner A");
    assert_eq!(enroll_a.status(), StatusCode::CREATED);
    let enroll_a_json: Value = enroll_a.json().await.expect("json");
    let token_a = enroll_a_json["data"]["engine_token"]
        .as_str()
        .expect("token")
        .to_owned();

    // Owner B sees empty list
    let list_b: Value = http
        .get(format!("{}/me/engines", cloud.base_url))
        .header("x-uuid", owner_b)
        .send()
        .await
        .expect("list owner B")
        .json()
        .await
        .expect("json");
    assert_eq!(list_b["data"].as_array().expect("array").len(), 0);

    // Owner B cannot access or mutate Owner A's engine (403 Forbidden)
    for (method, path) in [
        ("GET", "/me/engines/eng-owner-a"),
        ("GET", "/me/engines/eng-owner-a/stats"),
        ("GET", "/me/engines/eng-owner-a/devices"),
        ("GET", "/me/engines/eng-owner-a/runs"),
        ("GET", "/me/engines/eng-owner-a/decisions"),
        ("POST", "/me/engines/eng-owner-a/disconnect"),
        ("DELETE", "/me/engines/eng-owner-a"),
    ] {
        let req = match method {
            "GET" => http.get(format!("{}{path}", cloud.base_url)),
            "POST" => http.post(format!("{}{path}", cloud.base_url)),
            "DELETE" => http.delete(format!("{}{path}", cloud.base_url)),
            _ => unreachable!(),
        };
        let resp = req
            .header("x-uuid", owner_b)
            .send()
            .await
            .expect("cross-owner request");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for {method} {path}"
        );
    }

    // Owner B cannot re-enroll Owner A's engine_id
    let hijack = http
        .post(format!("{}/me/engines/enroll", cloud.base_url))
        .header("x-uuid", owner_b)
        .json(&json!({"engine_id": "eng-owner-a", "name": "Hijack"}))
        .send()
        .await
        .expect("hijack");
    assert_eq!(hijack.status(), StatusCode::FORBIDDEN);

    // Engine transport rejects missing/invalid bearer token with 401
    let no_bearer = http
        .post(format!("{}/engines/eng-owner-a/heartbeat", cloud.base_url))
        .json(&json!({}))
        .send()
        .await
        .expect("no bearer");
    assert_eq!(no_bearer.status(), StatusCode::UNAUTHORIZED);

    let wrong_bearer = http
        .post(format!("{}/engines/eng-owner-a/heartbeat", cloud.base_url))
        .bearer_auth("wrong-token")
        .json(&json!({}))
        .send()
        .await
        .expect("wrong bearer");
    assert_eq!(wrong_bearer.status(), StatusCode::UNAUTHORIZED);

    // Valid bearer token works
    let ok_bearer = http
        .post(format!("{}/engines/eng-owner-a/heartbeat", cloud.base_url))
        .bearer_auth(&token_a)
        .json(&json!({}))
        .send()
        .await
        .expect("valid bearer");
    assert_eq!(ok_bearer.status(), StatusCode::OK);

    // Unknown engine returns 404
    let not_found = http
        .get(format!("{}/me/engines/does-not-exist", cloud.base_url))
        .header("x-uuid", owner_a)
        .send()
        .await
        .expect("unknown engine");
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    cloud.db.close().await;
    cloud.stop().await;
}
