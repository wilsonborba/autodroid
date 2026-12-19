use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as AxumPath, Query as AxumQuery, State as AxumState};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;

use autodroid::core::logs::{LogHub, Redactor};
use autodroid::core::response::{ApiError, ApiResponse};
use autodroid::core::settings::{CouchDbConfig, ServiceKind, Settings};
use autodroid::dal::remote::CloudClient;
use autodroid::dal::{CouchDbClient, DbPool, RemoteClients};
use autodroid::domain::models::queue::SubmitRunRequest;
use autodroid::domain::models::{
    CloudCommandView, CloudDecisionReport, CloudDeviceGroupReport, CloudDeviceReport,
    CloudHeartbeatRequest, CloudRunReport, CloudStatsReport, DEFAULT_CLOUD_BASE_URL,
    EnrollEngineRequest, LocalCloudEnrollRequest,
};
use autodroid::domain::services::devices::DeviceService;
use autodroid::domain::services::queue::QueueService;
use autodroid::domain::services::{LocalCloudService, SystemService};
use autodroid::domain::tasks::{
    BoxFuture, CloudSyncTask, CommandExecutionOutcome, EngineRemoteCommandHandler,
    EngineSnapshotProvider, HeartbeatSnapshotProvider, RemoteCommandHandler, SyncCycleOutcome,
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
                    ..Default::default()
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
                ..Default::default()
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

#[tokio::test]
async fn csrf_enrollment_sends_and_auto_extracts_csrf_header() {
    type RecordedHeaders = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;
    let seen_headers: RecordedHeaders = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_headers);

    let mock_gw = Router::new().route(
        "/me/engines/enroll",
        post(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen_clone);
            async move {
                let cookie = headers
                    .get("cookie")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let csrf = headers
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                seen.lock().expect("lock").push((cookie, csrf));
                ApiResponse::created(
                    "engine_enrolled",
                    "ok",
                    json!({
                        "engine": {
                            "id": "eng-csrf-1",
                            "user_uuid_id": "owner-csrf",
                            "name": "CSRF Engine",
                            "hostname": null,
                            "engine_version": null,
                            "status": "enrolled",
                            "capabilities": {},
                            "allocation_policy": {},
                            "queue_paused": false,
                            "last_heartbeat_at": null,
                            "enrolled_at": "2026-12-19T16:00:00Z",
                            "disconnected_by": null,
                            "disconnected_at": null,
                            "last_error_code": null,
                            "last_error_text": null,
                            "created_at": "2026-12-19T16:00:00Z",
                            "updated_at": "2026-12-19T16:00:00Z"
                        },
                        "engine_token": "ad_eng_csrf_test_token",
                        "token_type": "Bearer"
                    }),
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind gw");
    let addr = listener.local_addr().expect("addr");
    let (tx, mut rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_gw)
            .with_graceful_shutdown(async move {
                let _ = rx.changed().await;
            })
            .await;
    });

    let client = CloudClient::new().expect("client");
    let base_url = format!("http://{addr}");
    let enroll_req = EnrollEngineRequest {
        engine_id: Some("eng-csrf-1".to_owned()),
        name: "CSRF Engine".to_owned(),
        hostname: None,
        engine_version: None,
        capabilities: None,
    };

    // 1. Auto-extract csrf=<val> from session_cookie when csrf_token is None
    client
        .enroll_engine(
            &base_url,
            None,
            Some("sid=sess-123; csrf=auto-csrf-999; HttpOnly"),
            None,
            &enroll_req,
        )
        .await
        .expect("auto csrf enroll");

    // 2. Explicit csrf_token overrides cookie extraction
    client
        .enroll_engine(
            &base_url,
            None,
            Some("sid=sess-123; csrf=ignored-csrf"),
            Some("explicit-csrf-777"),
            &enroll_req,
        )
        .await
        .expect("explicit csrf enroll");

    // 3. Through LocalCloudService::enroll with csrf_token
    let temp = TempDir::new().expect("temp dir");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        temp.path().join("eng.db").to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("db");
    let local = LocalCloudService::new(db.clone());
    local
        .enroll(
            &client,
            LocalCloudEnrollRequest {
                cloud_base_url: Some(base_url),
                session_cookie: Some("sid=sess-456; csrf=cookie-csrf-321".to_owned()),
                csrf_token: Some("explicit-local-csrf".to_owned()),
                engine_name: Some("CSRF Local".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local enroll with csrf");

    let recorded = seen_headers.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 3);
    assert_eq!(
        recorded[0],
        (
            Some("sid=sess-123; csrf=auto-csrf-999; HttpOnly".to_owned()),
            Some("auto-csrf-999".to_owned())
        )
    );
    assert_eq!(
        recorded[1],
        (
            Some("sid=sess-123; csrf=ignored-csrf".to_owned()),
            Some("explicit-csrf-777".to_owned())
        )
    );
    assert_eq!(
        recorded[2],
        (
            Some("sid=sess-456; csrf=cookie-csrf-321".to_owned()),
            Some("explicit-local-csrf".to_owned())
        )
    );

    db.close().await;
    let _ = tx.send(true);
    let _ = join.await;
}

#[tokio::test]
async fn stale_heartbeat_preserves_pending_cloud_state_and_null_description_clears() {
    let temp = TempDir::new().expect("temp dir");
    let cloud = spawn_service(ServiceKind::Cloud, &temp.path().join("cloud.db"), None).await;
    let http = reqwest::Client::new();
    let owner_uuid = "44444444-4444-4444-8444-444444444444";

    let enroll: Value = http
        .post(format!("{}/me/engines/enroll", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .json(&json!({"engine_id": "eng-stale", "name": "Stale Guard"}))
        .send()
        .await
        .expect("enroll")
        .json()
        .await
        .expect("json");
    let token = enroll["data"]["engine_token"].as_str().expect("token");

    // Initial heartbeat with 1 local group + 1 pending decision + initial policy
    let hb1 = http
        .post(format!("{}/engines/eng-stale/heartbeat", cloud.base_url))
        .bearer_auth(token)
        .json(&json!({
            "queue_paused": false,
            "allocation_policy": {"strategy": "round_robin"},
            "device_groups": [{
                "group_id": "grp-local",
                "name": "Local Group",
                "description": "Original description",
                "member_device_ids": ["dev-1"],
                "is_active": true
            }],
            "decisions": [{
                "decision_id": "dec-stale",
                "run_id": "run-stale",
                "decision_type": "confirm",
                "prompt": "Continue?",
                "options": ["yes", "no"],
                "status": "pending"
            }]
        }))
        .send()
        .await
        .expect("hb1");
    assert_eq!(hb1.status(), StatusCode::OK);

    // Owner creates a new cloud group, clears grp-local description with null, updates policy, stops queue, and answers decision
    let cg = http
        .post(format!(
            "{}/me/engines/eng-stale/device-groups",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"group_id": "grp-cloud-pending", "name": "Cloud Pending"}))
        .send()
        .await
        .expect("create cloud group");
    assert_eq!(cg.status(), StatusCode::CREATED);

    let clear_desc: Value = http
        .patch(format!(
            "{}/me/engines/eng-stale/device-groups/grp-local",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"description": null}))
        .send()
        .await
        .expect("clear desc")
        .json()
        .await
        .expect("json");
    assert!(
        clear_desc["data"]["group"]["description"].is_null(),
        "expected description cleared to null: {clear_desc}"
    );

    http.put(format!(
        "{}/me/engines/eng-stale/allocation-policy",
        cloud.base_url
    ))
    .header("x-uuid", owner_uuid)
    .json(&json!({"strategy": "least_loaded"}))
    .send()
    .await
    .expect("update policy");

    http.post(format!(
        "{}/me/engines/eng-stale/queue/stop",
        cloud.base_url
    ))
    .header("x-uuid", owner_uuid)
    .send()
    .await
    .expect("stop queue");

    http.post(format!(
        "{}/me/engines/eng-stale/runs/run-stale/decisions/dec-stale/answer",
        cloud.base_url
    ))
    .header("x-uuid", owner_uuid)
    .json(&json!({"selected_option": "yes", "answer_note": "approved remotely"}))
    .send()
    .await
    .expect("answer decision");

    // Stale heartbeat arrives with OLD state (missing grp-cloud-pending, old description, dec-stale=pending, old policy, queue_paused=false)
    let hb_stale = http
        .post(format!("{}/engines/eng-stale/heartbeat", cloud.base_url))
        .bearer_auth(token)
        .json(&json!({
            "queue_paused": false,
            "allocation_policy": {"strategy": "round_robin"},
            "device_groups": [{
                "group_id": "grp-local",
                "name": "Local Group",
                "description": "Stale description",
                "member_device_ids": ["dev-1"],
                "is_active": true
            }],
            "decisions": [{
                "decision_id": "dec-stale",
                "run_id": "run-stale",
                "decision_type": "confirm",
                "prompt": "Continue?",
                "options": ["yes", "no"],
                "status": "pending"
            }]
        }))
        .send()
        .await
        .expect("hb_stale");
    assert_eq!(hb_stale.status(), StatusCode::OK);

    // Verify stale heartbeat did NOT delete grp-cloud-pending, revert grp-local null description, revert policy/queue, or revert dec-stale!
    let groups_after: Value = http
        .get(format!(
            "{}/me/engines/eng-stale/device-groups",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("list groups")
        .json()
        .await
        .expect("json");
    let group_list = groups_after["data"].as_array().expect("groups array");
    assert_eq!(group_list.len(), 2);
    assert!(
        group_list
            .iter()
            .any(|g| g["group_id"] == "grp-cloud-pending")
    );
    let grp_local = group_list
        .iter()
        .find(|g| g["group_id"] == "grp-local")
        .expect("grp-local");
    assert!(grp_local["description"].is_null());

    let engine_after: Value = http
        .get(format!("{}/me/engines/eng-stale", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("get engine")
        .json()
        .await
        .expect("json");
    assert_eq!(
        engine_after["data"]["allocation_policy"]["strategy"],
        "least_loaded"
    );
    assert_eq!(engine_after["data"]["queue_paused"], true);

    let decisions_after: Value = http
        .get(format!("{}/me/engines/eng-stale/decisions", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("list decisions")
        .json()
        .await
        .expect("json");
    assert_eq!(decisions_after["data"][0]["status"], "answered");
    assert_eq!(decisions_after["data"][0]["selected_option"], "yes");

    cloud.db.close().await;
    cloud.stop().await;
}

#[tokio::test]
async fn full_cloud_parity_routes_and_real_engine_handler_with_pagination() {
    let temp = TempDir::new().expect("temp dir");
    let cloud = spawn_service(ServiceKind::Cloud, &temp.path().join("cloud.db"), None).await;
    let engine = spawn_service(ServiceKind::Engine, &temp.path().join("engine.db"), None).await;
    let http = reqwest::Client::new();
    let owner_uuid = "55555555-5555-4555-8555-555555555555";

    let enroll_resp: Value = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .json(&json!({
            "cloud_base_url": cloud.base_url,
            "user_uuid_id": owner_uuid,
            "engine_name": "Parity Engine"
        }))
        .send()
        .await
        .expect("enroll")
        .json()
        .await
        .expect("json");
    let engine_id = enroll_resp["data"]["engine_id"]
        .as_str()
        .expect("engine_id")
        .to_owned();

    // Seed 25 runs in local engine DB and test EngineSnapshotProvider pagination with page_size=10
    let devices = DeviceService::new(engine.db.clone());
    let queue = QueueService::new(engine.db.clone());
    for idx in 0..25 {
        queue
            .submit_run(
                SubmitRunRequest {
                    run_id: Some(format!("paginated-run-{idx:02}")),
                    ..Default::default()
                },
                Some(owner_uuid.to_owned()),
            )
            .await
            .expect("submit run");
    }

    let snapshot_provider = Arc::new(
        EngineSnapshotProvider::new(devices.clone(), queue.clone(), "2.0.0").with_page_size(10),
    );
    let command_handler = Arc::new(EngineRemoteCommandHandler::new(devices, queue));
    let sync_task = CloudSyncTask::new(
        LocalCloudService::new(engine.db.clone()),
        CloudClient::new().expect("client"),
        snapshot_provider,
        command_handler,
    );

    assert!(matches!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced { .. }
    ));

    // Verify all 25 runs were synced (no 50-record cap or single-page truncation)
    let runs_json: Value = http
        .get(format!("{}/me/engines/{engine_id}/runs", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("list runs")
        .json()
        .await
        .expect("json");
    assert_eq!(runs_json["data"].as_array().expect("runs").len(), 25);

    // Issue parity commands: create_step, create_flow, update_queue_settings, benchmark_routes, submit_feedback, reprioritize_run
    let create_step: Value = http
        .post(format!("{}/me/engines/{engine_id}/steps", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .json(&json!({
            "slug": "cloud-tap-login",
            "name": "Tap Login",
            "action_type": "tap",
            "selector": {"id": "login_btn"}
        }))
        .send()
        .await
        .expect("create step")
        .json()
        .await
        .expect("json");
    let step_cmd_id = create_step["data"]["command"]["id"]
        .as_str()
        .expect("cmd id")
        .to_owned();

    let create_flow: Value = http
        .post(format!("{}/me/engines/{engine_id}/flows", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .json(&json!({
            "slug": "cloud-login-flow",
            "name": "Cloud Login Flow",
            "package_name": "com.example.app",
            "steps": [{
                "name": "Open App",
                "action_type": "launch_app",
                "selector": {"package": "com.example.app"}
            }]
        }))
        .send()
        .await
        .expect("create flow")
        .json()
        .await
        .expect("json");
    let flow_cmd_id = create_flow["data"]["command"]["id"]
        .as_str()
        .expect("flow cmd id")
        .to_owned();

    let queue_settings: Value = http
        .patch(format!(
            "{}/me/engines/{engine_id}/queue/settings",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"default_decision_wait_seconds": 180}))
        .send()
        .await
        .expect("queue settings")
        .json()
        .await
        .expect("json");
    assert_eq!(
        queue_settings["message"]["code"],
        "queue_settings_update_queued"
    );

    let reprio: Value = http
        .patch(format!(
            "{}/me/engines/{engine_id}/runs/paginated-run-00/priority",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({"priority": 999}))
        .send()
        .await
        .expect("reprioritize")
        .json()
        .await
        .expect("json");
    assert_eq!(reprio["message"]["code"], "run_reprioritize_queued");

    let feedback: Value = http
        .post(format!(
            "{}/me/engines/{engine_id}/feedback",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .json(&json!({
            "run_id": "paginated-run-00",
            "category": "general",
            "rating": 5,
            "comment": "Cloud parity worked"
        }))
        .send()
        .await
        .expect("feedback")
        .json()
        .await
        .expect("json");
    assert_eq!(feedback["message"]["code"], "feedback_submit_queued");

    // Cycle 2 executes all 5 commands via real EngineRemoteCommandHandler
    assert_eq!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced {
            commands_processed: 5,
            commands_failed: 0,
        }
    );

    // Inspect command results via GET /me/engines/{id}/commands/{cmd_id}
    let step_cmd: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/commands/{step_cmd_id}",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("get step cmd")
        .json()
        .await
        .expect("json");
    assert_eq!(step_cmd["data"]["status"], "succeeded");
    assert_eq!(step_cmd["data"]["result"]["slug"], "cloud-tap-login");

    let flow_cmd: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/commands/{flow_cmd_id}",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("get flow cmd")
        .json()
        .await
        .expect("json");
    assert_eq!(flow_cmd["data"]["status"], "succeeded");
    let created_flow_id = flow_cmd["data"]["result"]["id"]
        .as_str()
        .expect("flow id")
        .to_owned();

    // Cycle 3 pushes updated catalog & run projections back to cloud
    assert!(matches!(
        sync_task.sync_once().await,
        SyncCycleOutcome::Synced { .. }
    ));

    let flows_list: Value = http
        .get(format!("{}/me/engines/{engine_id}/flows", cloud.base_url))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("list flows")
        .json()
        .await
        .expect("json");
    assert_eq!(flows_list["data"].as_array().expect("flows").len(), 1);

    let flow_detail: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/flows/{created_flow_id}",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("get flow")
        .json()
        .await
        .expect("json");
    assert_eq!(flow_detail["data"]["slug"], "cloud-login-flow");

    let capacity: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/host/capacity",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("host capacity")
        .json()
        .await
        .expect("json");
    assert!(capacity["data"]["cpu_cores"].is_number());

    let run_progress: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/runs/paginated-run-00/progress",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("run progress")
        .json()
        .await
        .expect("json");
    assert_eq!(run_progress["data"]["run_id"], "paginated-run-00");

    let run_events: Value = http
        .get(format!(
            "{}/me/engines/{engine_id}/runs/paginated-run-00/events",
            cloud.base_url
        ))
        .header("x-uuid", owner_uuid)
        .send()
        .await
        .expect("run events")
        .json()
        .await
        .expect("json");
    assert!(run_events["data"].is_array());

    engine.db.close().await;
    cloud.db.close().await;
    engine.stop().await;
    cloud.stop().await;
}

#[tokio::test]
async fn local_engine_security_guard_blocks_non_loopback_and_checks_local_token() {
    let temp = TempDir::new().expect("temp dir");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        temp.path().join("sec1.db").to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("db");
    let app = build_router(AppState::new(
        SystemService::new(settings, db.clone(), RemoteClients::default()),
        LogHub::new(),
    ));

    // Non-loopback ConnectInfo without local token -> 403 on /cloud/status and /logs/stream, 200 on /health
    let mut req_remote = Request::builder()
        .uri("/cloud/status")
        .body(Body::empty())
        .expect("req");
    req_remote
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 45678))));
    let res_remote = app.clone().oneshot(req_remote).await.expect("res");
    assert_eq!(res_remote.status(), StatusCode::FORBIDDEN);

    let mut req_logs = Request::builder()
        .uri("/logs/stream")
        .body(Body::empty())
        .expect("req");
    req_logs
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 45678))));
    let res_logs = app.clone().oneshot(req_logs).await.expect("res");
    assert_eq!(res_logs.status(), StatusCode::FORBIDDEN);

    let mut req_health = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .expect("req");
    req_health
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 45678))));
    let res_health = app.clone().oneshot(req_health).await.expect("res");
    assert_eq!(res_health.status(), StatusCode::OK);

    // Loopback ConnectInfo -> 200 OK on /cloud/status
    let mut req_loopback = Request::builder()
        .uri("/cloud/status")
        .body(Body::empty())
        .expect("req");
    req_loopback
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45678))));
    let res_loopback = app.clone().oneshot(req_loopback).await.expect("res");
    assert_eq!(res_loopback.status(), StatusCode::OK);
    db.close().await;

    // With AUTODROID_LOCAL_TOKEN set, non-loopback requires matching bearer token
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        temp.path().join("sec2.db").to_string_lossy().into_owned(),
    );
    env.insert(
        "AUTODROID_LOCAL_TOKEN".to_owned(),
        "local-secret-token-42".to_owned(),
    );
    let settings_tok = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db_tok = DbPool::connect(&settings_tok).await.expect("db");
    let app_tok = build_router(AppState::new(
        SystemService::new(settings_tok, db_tok.clone(), RemoteClients::default()),
        LogHub::new(),
    ));

    let mut req_bad_tok = Request::builder()
        .uri("/cloud/status")
        .header("authorization", "Bearer wrong-token")
        .body(Body::empty())
        .expect("req");
    req_bad_tok
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 45678))));
    let res_bad_tok = app_tok.clone().oneshot(req_bad_tok).await.expect("res");
    assert_eq!(res_bad_tok.status(), StatusCode::UNAUTHORIZED);

    let mut req_good_tok = Request::builder()
        .uri("/cloud/status")
        .header("authorization", "Bearer local-secret-token-42")
        .body(Body::empty())
        .expect("req");
    req_good_tok
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 45678))));
    let res_good_tok = app_tok.clone().oneshot(req_good_tok).await.expect("res");
    assert_eq!(res_good_tok.status(), StatusCode::OK);

    db_tok.close().await;
}

#[derive(Default)]
struct MockCouchState {
    db_exists: bool,
    docs: HashMap<String, (String, Value)>,
    rev_counter: u64,
}

#[tokio::test]
async fn couchdb_real_document_store_ensure_put_get_delete_roundtrip() {
    let couch_state = Arc::new(Mutex::new(MockCouchState::default()));

    let mock_couch = Router::new()
        .route(
            "/{db}",
            get(
                |AxumState(state): AxumState<Arc<Mutex<MockCouchState>>>| async move {
                    let guard = state.lock().expect("lock");
                    if guard.db_exists {
                        (
                            StatusCode::OK,
                            axum::Json(json!({"db_name": "autodroid_docs"})),
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            axum::Json(json!({"error": "not_found"})),
                        )
                    }
                },
            )
            .put(
                |AxumState(state): AxumState<Arc<Mutex<MockCouchState>>>| async move {
                    let mut guard = state.lock().expect("lock");
                    guard.db_exists = true;
                    (StatusCode::CREATED, axum::Json(json!({"ok": true})))
                },
            ),
        )
        .route(
            "/{db}/{doc_id}",
            get(
                |AxumState(state): AxumState<Arc<Mutex<MockCouchState>>>,
                 AxumPath((_, doc_id)): AxumPath<(String, String)>| async move {
                    let guard = state.lock().expect("lock");
                    if let Some((rev, mut doc)) = guard.docs.get(&doc_id).cloned() {
                        if let Some(obj) = doc.as_object_mut() {
                            obj.insert("_id".to_owned(), json!(doc_id));
                            obj.insert("_rev".to_owned(), json!(rev));
                        }
                        (StatusCode::OK, axum::Json(doc))
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            axum::Json(json!({"error": "not_found"})),
                        )
                    }
                },
            )
            .put(
                |AxumState(state): AxumState<Arc<Mutex<MockCouchState>>>,
                 AxumPath((_, doc_id)): AxumPath<(String, String)>,
                 axum::Json(body): axum::Json<Value>| async move {
                    let mut guard = state.lock().expect("lock");
                    if let Some((existing_rev, _)) = guard.docs.get(&doc_id)
                        && body.get("_rev").and_then(Value::as_str) != Some(existing_rev.as_str())
                    {
                        return (
                            StatusCode::CONFLICT,
                            axum::Json(json!({"error": "conflict"})),
                        );
                    }
                    guard.rev_counter += 1;
                    let new_rev = format!("{}-abc", guard.rev_counter);
                    guard.docs.insert(doc_id.clone(), (new_rev.clone(), body));
                    (
                        StatusCode::CREATED,
                        axum::Json(json!({"ok": true, "id": doc_id, "rev": new_rev})),
                    )
                },
            )
            .delete(
                |AxumState(state): AxumState<Arc<Mutex<MockCouchState>>>,
                 AxumPath((_, doc_id)): AxumPath<(String, String)>,
                 AxumQuery(params): AxumQuery<HashMap<String, String>>| async move {
                    let mut guard = state.lock().expect("lock");
                    if let Some((existing_rev, _)) = guard.docs.get(&doc_id)
                        && params.get("rev").map(String::as_str) == Some(existing_rev.as_str())
                    {
                        guard.docs.remove(&doc_id);
                        (StatusCode::OK, axum::Json(json!({"ok": true})))
                    } else {
                        (
                            StatusCode::CONFLICT,
                            axum::Json(json!({"error": "conflict"})),
                        )
                    }
                },
            ),
        )
        .with_state(Arc::clone(&couch_state));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind couch");
    let addr = listener.local_addr().expect("addr");
    let (tx, mut rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_couch)
            .with_graceful_shutdown(async move {
                let _ = rx.changed().await;
            })
            .await;
    });

    let mut env = HashMap::new();
    env.insert("COUCHDB_URL".to_owned(), format!("http://{addr}"));
    env.insert("COUCHDB_USER".to_owned(), "admin".to_owned());
    env.insert("COUCHDB_PASSWORD".to_owned(), "couch-pass".to_owned());
    env.insert("COUCHDB_DATABASE".to_owned(), "autodroid_docs".to_owned());
    let settings = Settings::from_map(ServiceKind::Cloud, &env).expect("settings");
    let couch_cfg: CouchDbConfig = settings.couchdb.clone().expect("couch cfg");
    let client = CouchDbClient::new(couch_cfg, Redactor::from_settings(&settings)).expect("client");

    client.ensure_database().await.expect("ensure db");
    client.probe().await.expect("probe after ensure");

    let put_res = client
        .put_document("obs/1", &json!({"package": "com.example", "step": 1}))
        .await
        .expect("put doc");
    assert_eq!(put_res["ok"], true);

    // Second put without _rev resolves 409 conflict automatically
    let put_res2 = client
        .put_document("obs/1", &json!({"package": "com.example", "step": 2}))
        .await
        .expect("put update doc");
    let rev2 = put_res2["rev"].as_str().expect("rev2").to_owned();

    let fetched = client
        .get_document("obs/1")
        .await
        .expect("get doc")
        .expect("doc exists");
    assert_eq!(fetched["step"], 2);

    let (mirror_doc_id, mirror_rev) = client
        .mirror_observation_document("eng-1", "obs-99", "1.0.0", &json!({"ok": true}))
        .await
        .expect("mirror obs");
    assert_eq!(mirror_doc_id, "observation:eng-1:obs-99:v1.0.0");
    assert!(!mirror_rev.is_empty());

    client
        .delete_document("obs/1", &rev2)
        .await
        .expect("delete doc");
    assert!(
        client
            .get_document("obs/1")
            .await
            .expect("get deleted")
            .is_none()
    );

    let _ = tx.send(true);
    let _ = join.await;
}

#[tokio::test]
async fn engine_conf_loading_and_enrollment_token_redaction() {
    let temp = TempDir::new().expect("temp dir");
    let conf_path = temp.path().join("engine.conf");
    std::fs::write(
        &conf_path,
        "# Test engine.conf\n\
         host=127.0.0.1\n\
         port=7788\n\
         adb_path=/opt/custom/adb\n\
         cloud_base_url=https://cloud.example.com/apps/autodroid/v1\n\
         AUTODROID_CLOUD_ENROLLMENT_TOKEN=ignored-in-conf\n",
    )
    .expect("write engine.conf");

    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        temp.path().join("conf.db").to_string_lossy().into_owned(),
    );
    env.insert(
        "AUTODROID_CLOUD_ENROLLMENT_TOKEN".to_owned(),
        "ad_eng_startup_secret_987".to_owned(),
    );
    env.insert(
        "AUTODROID_LOCAL_TOKEN".to_owned(),
        "local_tok_654".to_owned(),
    );

    let settings = Settings::from_env_with_config(ServiceKind::Engine, &env, Some(&conf_path))
        .expect("load settings with engine.conf");
    assert_eq!(settings.host, "127.0.0.1");
    assert_eq!(settings.port, 7788);
    assert_eq!(settings.adb_path.as_deref(), Some("/opt/custom/adb"));
    assert_eq!(
        settings.cloud_base_url,
        "https://cloud.example.com/apps/autodroid/v1"
    );
    assert_eq!(
        settings.cloud_enrollment_token(),
        Some("ad_eng_startup_secret_987")
    );
    assert_eq!(settings.local_token(), Some("local_tok_654"));

    // Debug output and Redactor must never expose tokens
    let debug_str = format!("{settings:?}");
    assert!(!debug_str.contains("ad_eng_startup_secret_987"));
    assert!(!debug_str.contains("local_tok_654"));
    let redactor = Redactor::from_settings(&settings);
    assert!(
        !redactor
            .clean("token=ad_eng_startup_secret_987")
            .contains("ad_eng_startup_secret_987")
    );

    // Explicit env vars override engine.conf values
    env.insert("AUTODROID_ADB_PATH".to_owned(), "/usr/bin/adb".to_owned());
    let overridden = Settings::from_env_with_config(ServiceKind::Engine, &env, Some(&conf_path))
        .expect("override settings");
    assert_eq!(overridden.adb_path.as_deref(), Some("/usr/bin/adb"));

    // Startup enrollment runs once when enrollment token is present and skips on repeat
    let db = DbPool::connect(&settings).await.expect("db");
    let local = LocalCloudService::new(db.clone());
    let client = CloudClient::new().expect("client");
    assert!(
        local
            .try_startup_enroll(&client, &settings)
            .await
            .expect("startup enroll")
    );
    assert!(
        !local
            .try_startup_enroll(&client, &settings)
            .await
            .expect("second startup enroll skipped")
    );
    let status = local.status().await.expect("status");
    assert_eq!(status.enrollment_status, "enrolled");
    assert_eq!(
        status.cloud_base_url,
        "https://cloud.example.com/apps/autodroid/v1"
    );

    db.close().await;
}
