use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use chrono::DateTime;
use futures_util::future::BoxFuture;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::watch;

use autodroid::core::logs::{LogHub, Redactor};
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::local::adb::{
    AdbAction, AdbActionOutput, AdbAuthState, AdbClient, AdbConnectResult, AdbError, AdbPairResult,
    AdbTransportKind, DeviceIdentityProbe, DiscoveredAdbDevice, ForegroundAppComponent,
    WifiConnectRequest, WifiPairRequest,
};
use autodroid::dal::local::emulator::{
    AvdInfo, EmulatorError, EmulatorManager, EmulatorStartResult, EmulatorStopResult, HostCapacity,
};
use autodroid::dal::local::ios::ExperimentalIosStub;
use autodroid::dal::remote::CloudClient;
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::services::LocalCloudService;
use autodroid::domain::services::devices::DeviceService;
use autodroid::domain::services::queue::QueueService;
use autodroid::domain::tasks::{
    CloudSyncTask, DispatcherConfig, DispatcherTask, EngineRemoteCommandHandler,
    EngineSnapshotProvider, SyncCycleOutcome,
};
use autodroid::presentation::api::{AppState, cloud_routes, engine_routes};

#[derive(Clone, Default)]
struct FakeAdbClient {
    devices: Arc<Mutex<Vec<DiscoveredAdbDevice>>>,
    probes: Arc<Mutex<HashMap<String, DeviceIdentityProbe>>>,
    actions: Arc<Mutex<Vec<(String, String)>>>,
    foreground_app: Arc<Mutex<Option<ForegroundAppComponent>>>,
}

impl FakeAdbClient {
    fn with_two_devices() -> Self {
        let client = Self::default();
        *client.devices.lock().expect("devices lock") = vec![
            DiscoveredAdbDevice {
                endpoint: "192.168.10.21:5555".to_owned(),
                transport_type: AdbTransportKind::Wifi,
                auth_state: AdbAuthState::Authorized,
                model: Some("Pixel 8".to_owned()),
                product: Some("shiba".to_owned()),
                device_name: Some("shiba".to_owned()),
                transport_id: Some("1".to_owned()),
            },
            DiscoveredAdbDevice {
                endpoint: "emulator-5554".to_owned(),
                transport_type: AdbTransportKind::Emulator,
                auth_state: AdbAuthState::Authorized,
                model: Some("sdk_gphone64_x86_64".to_owned()),
                product: Some("sdk_gphone64_x86_64".to_owned()),
                device_name: Some("emu64x".to_owned()),
                transport_id: Some("2".to_owned()),
            },
        ];

        let mut probes = client.probes.lock().expect("probes lock");
        probes.insert(
            "192.168.10.21:5555".to_owned(),
            DeviceIdentityProbe {
                hardware_serial: Some("HW-PIXEL8-001".to_owned()),
                android_id: Some("aid-pixel8-001".to_owned()),
                manufacturer: Some("Google".to_owned()),
                model: Some("Pixel 8".to_owned()),
                android_version: Some("14".to_owned()),
                sdk_int: Some(34),
                is_emulator: false,
                avd_name: None,
            },
        );
        probes.insert(
            "emulator-5554".to_owned(),
            DeviceIdentityProbe {
                hardware_serial: Some("EMULATOR5554".to_owned()),
                android_id: Some("aid-emu-5554".to_owned()),
                manufacturer: Some("Google".to_owned()),
                model: Some("sdk_gphone64_x86_64".to_owned()),
                android_version: Some("14".to_owned()),
                sdk_int: Some(34),
                is_emulator: true,
                avd_name: Some("Pixel_API_34".to_owned()),
            },
        );
        drop(probes);
        client
    }

    fn executed_actions(&self) -> Vec<(String, String)> {
        self.actions.lock().expect("actions lock").clone()
    }
}

impl AdbClient for FakeAdbClient {
    fn list_devices(&self) -> BoxFuture<'_, Result<Vec<DiscoveredAdbDevice>, AdbError>> {
        let list = self.devices.lock().expect("devices lock").clone();
        Box::pin(async move { Ok(list) })
    }

    fn probe_identity<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<DeviceIdentityProbe, AdbError>> {
        let probe = self
            .probes
            .lock()
            .expect("probes lock")
            .get(endpoint)
            .cloned();
        Box::pin(async move {
            probe.ok_or_else(|| AdbError::CommandFailed {
                reason: format!("no probe for {endpoint}"),
            })
        })
    }

    fn pair_wifi<'a>(
        &'a self,
        req: &'a WifiPairRequest,
    ) -> BoxFuture<'a, Result<AdbPairResult, AdbError>> {
        let endpoint = format!("{}:{}", req.host, req.pairing_port);
        Box::pin(async move {
            Ok(AdbPairResult {
                success: true,
                endpoint: endpoint.clone(),
                connected_endpoint: None,
                message: format!("paired {endpoint}"),
            })
        })
    }

    fn connect_wifi<'a>(
        &'a self,
        req: &'a WifiConnectRequest,
    ) -> BoxFuture<'a, Result<AdbConnectResult, AdbError>> {
        let endpoint = format!("{}:{}", req.host, req.port);
        Box::pin(async move {
            Ok(AdbConnectResult {
                success: true,
                endpoint: endpoint.clone(),
                message: format!("connected {endpoint}"),
            })
        })
    }

    fn execute_action<'a>(
        &'a self,
        endpoint: &'a str,
        action: &'a AdbAction,
    ) -> BoxFuture<'a, Result<AdbActionOutput, AdbError>> {
        let action_name = action.action_name().to_owned();
        self.actions
            .lock()
            .expect("actions lock")
            .push((endpoint.to_owned(), action_name.clone()));
        if let AdbAction::LaunchApp {
            package_name,
            activity,
        } = action
        {
            *self.foreground_app.lock().expect("fg lock") =
                Some((package_name.clone(), activity.clone()));
        }
        let is_dump = matches!(action, AdbAction::DumpHierarchy);
        Box::pin(async move {
            Ok(AdbActionOutput {
                action: action_name,
                success: true,
                stdout: Some("ok".to_owned()),
                hierarchy_xml: if is_dump {
                    Some(
                        r#"<hierarchy><node class="android.widget.Button" resource-id="com.asodya.demo:id/btn_ok" text="OK" clickable="true"/></hierarchy>"#
                            .to_owned(),
                    )
                } else {
                    None
                },
                ..Default::default()
            })
        })
    }

    fn get_foreground_app<'a>(
        &'a self,
        _endpoint: &'a str,
    ) -> BoxFuture<'a, Result<Option<ForegroundAppComponent>, AdbError>> {
        let fg = self.foreground_app.lock().expect("fg lock").clone();
        Box::pin(async move { Ok(fg) })
    }
}

#[derive(Clone, Default)]
struct FakeEmulatorManager;

impl EmulatorManager for FakeEmulatorManager {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>> {
        Box::pin(async {
            Ok(vec![AvdInfo {
                name: "Pixel_API_34".to_owned(),
                is_running: true,
                running_serial: Some("emulator-5554".to_owned()),
            }])
        })
    }

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        Box::pin(async {
            Ok(HostCapacity {
                cpu_percent: 22.5,
                cpu_cores: 8,
                total_memory_mb: 16384,
                available_memory_mb: 10240,
                used_memory_mb: 6144,
                running_emulators: 1,
                source: "fake".to_owned(),
            })
        })
    }

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        let avd = avd_name.to_owned();
        Box::pin(async move {
            Ok(EmulatorStartResult {
                avd_name: avd,
                serial: Some("emulator-5554".to_owned()),
                status: "running".to_owned(),
                message: "fake emulator started".to_owned(),
            })
        })
    }

    fn stop_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>> {
        let avd = avd_name.to_owned();
        Box::pin(async move {
            Ok(EmulatorStopResult {
                avd_name: avd,
                serial: Some("emulator-5554".to_owned()),
                stopped: true,
                message: "fake emulator stopped".to_owned(),
            })
        })
    }

    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>> {
        Box::pin(async move {
            vec![EmulatorStopResult {
                avd_name: "Pixel_API_34".to_owned(),
                serial: Some("emulator-5554".to_owned()),
                stopped: true,
                message: "fake emulator stopped".to_owned(),
            }]
        })
    }
}

struct RunningServer {
    _temp: TempDir,
    base_url: String,
    db: DbPool,
    devices: DeviceService,
    settings: Settings,
    handle: tokio::task::JoinHandle<()>,
}

impl RunningServer {
    async fn stop(self) {
        self.db.close().await;
        self.handle.abort();
    }
}

async fn spawn_service(
    service: ServiceKind,
    fake_adb: Option<FakeAdbClient>,
) -> (RunningServer, Option<FakeAdbClient>) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join(format!("{}.db", service.service_name()));
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    env.insert("AUTODROID_ENV".to_owned(), "test".to_owned());

    let settings = Settings::from_map(service, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let system = SystemService::new(settings.clone(), db.clone(), RemoteClients::default());
    let hub = LogHub::new();

    let (devices, adb_out) = if let Some(adb) = fake_adb {
        let ds = DeviceService::with_adapters(
            db.clone(),
            Arc::new(adb.clone()),
            Arc::new(FakeEmulatorManager),
            Arc::new(ExperimentalIosStub::new()),
        );
        (ds, Some(adb))
    } else {
        (DeviceService::new(db.clone()), None)
    };

    let state = AppState::new(system, hub).with_devices(devices.clone());
    let router: Router = match service {
        ServiceKind::Engine => engine_routes::router(state),
        ServiceKind::Cloud => cloud_routes::router(state),
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral listener");
    let addr = listener.local_addr().expect("listener addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    (
        RunningServer {
            _temp: temp,
            base_url: format!("http://{addr}"),
            db,
            devices,
            settings,
            handle,
        },
        adb_out,
    )
}

#[tokio::test]
async fn routers_construct_without_route_collisions_and_honor_asodya_base_contracts() {
    let fake_adb = FakeAdbClient::with_two_devices();
    let (engine, _) = spawn_service(ServiceKind::Engine, Some(fake_adb)).await;
    let (cloud, _) = spawn_service(ServiceKind::Cloud, None).await;
    let http = Client::new();

    for (base_url, expected_service) in [
        (&engine.base_url, "autodroid-engine"),
        (&cloud.base_url, "autodroid-cloud"),
    ] {
        let health_res = http
            .get(format!("{base_url}/health"))
            .send()
            .await
            .expect("GET /health");
        assert_eq!(health_res.status(), StatusCode::OK);
        let health: Value = health_res.json().await.expect("health json");
        assert_eq!(health["message"]["code"], "health_ok");
        assert_eq!(health["data"]["service"], expected_service);

        let ready_res = http
            .get(format!("{base_url}/ready"))
            .send()
            .await
            .expect("GET /ready");
        assert_eq!(ready_res.status(), StatusCode::OK);
        let ready: Value = ready_res.json().await.expect("ready json");
        assert_eq!(ready["message"]["code"], "service_ready");
        assert_eq!(ready["data"]["status"], "ready");

        let ver_res = http
            .get(format!("{base_url}/version"))
            .send()
            .await
            .expect("GET /version");
        assert_eq!(ver_res.status(), StatusCode::OK);
        let ver: Value = ver_res.json().await.expect("version json");
        assert_eq!(ver["message"]["code"], "version_retrieved");
        assert_eq!(ver["data"]["app_id"], "autodroid");
        assert_eq!(ver["data"]["service"], expected_service);
        assert_eq!(ver["data"]["version"], env!("CARGO_PKG_VERSION"));
        let deployed_at = ver["data"]["deployed_at"].as_str().expect("deployed_at");
        assert!(deployed_at.ends_with("+07:00"));
        DateTime::parse_from_rfc3339(deployed_at).expect("valid RFC3339 deployed_at");
    }

    engine.stop().await;
    cloud.stop().await;
}

#[tokio::test]
async fn engine_delivery1_full_lifecycle_via_real_router() {
    let fake_adb = FakeAdbClient::with_two_devices();
    let (engine, adb_opt) = spawn_service(ServiceKind::Engine, Some(fake_adb)).await;
    let fake_adb = adb_opt.expect("fake adb");
    let http = Client::new();
    let owner = "owner-e2e-001";

    // 1. Device discovery & registration
    let disc_res = http
        .post(format!("{}/devices/discover", engine.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("discover devices");
    assert_eq!(disc_res.status(), StatusCode::OK);
    let disc_json: Value = disc_res.json().await.expect("discover json");
    assert_eq!(disc_json["data"]["discovered_count"], 2);
    let devices = disc_json["data"]["devices"]
        .as_array()
        .expect("devices array");
    assert_eq!(devices.len(), 2);
    let dev_pixel_id = devices[0]["id"].as_str().expect("dev1 id").to_owned();
    let dev_emu_id = devices[1]["id"].as_str().expect("dev2 id").to_owned();

    // 2. Allocation policy update
    let pol_res = http
        .put(format!("{}/allocation-policy", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "mode": "automatic",
            "max_parallel_emulators": 2,
            "max_cpu_percent": 90.0,
            "min_free_memory_mb": 512
        }))
        .send()
        .await
        .expect("update policy");
    assert_eq!(pol_res.status(), StatusCode::OK);
    let pol_json: Value = pol_res.json().await.expect("policy json");
    assert_eq!(pol_json["data"]["mode"], "automatic");
    assert_eq!(pol_json["data"]["max_parallel_emulators"], 2);

    // 3. Overlapping device groups (device 1 in both groups)
    let g1_res = http
        .post(format!("{}/device-groups", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "name": "primary-phones",
            "member_device_ids": [dev_pixel_id, dev_emu_id]
        }))
        .send()
        .await
        .expect("create group 1");
    assert_eq!(g1_res.status(), StatusCode::CREATED);
    let g1: Value = g1_res.json().await.expect("g1 json");
    let g1_id = g1["data"]["id"].as_str().expect("g1 id").to_owned();

    let g2_res = http
        .post(format!("{}/device-groups", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "name": "apply-pool",
            "member_device_ids": [dev_pixel_id]
        }))
        .send()
        .await
        .expect("create group 2");
    assert_eq!(g2_res.status(), StatusCode::CREATED);

    let assoc_res = http
        .get(format!(
            "{}/devices/{dev_pixel_id}/associations",
            engine.base_url
        ))
        .send()
        .await
        .expect("associations");
    assert_eq!(assoc_res.status(), StatusCode::OK);
    let assoc: Value = assoc_res.json().await.expect("assoc json");
    assert_eq!(
        assoc["data"]["group_ids"].as_array().expect("groups").len(),
        2
    );

    // 4. Normal on-demand action automatically records observation
    // 4a. With from_screen / to_screen snapshots -> records observation + screen + transition
    let act_rich_res = http
        .post(format!(
            "{}/devices/{dev_pixel_id}/actions",
            engine.base_url
        ))
        .header("x-uuid", owner)
        .json(&json!({
            "action": { "type": "tap", "x": 120, "y": 240 },
            "package_name": "com.asodya.demo",
            "from_screen": {
                "package_name": "com.asodya.demo",
                "activity_name": ".HomeActivity",
                "title": "Home",
                "elements": [
                    { "resource_id": "btn_open_feed", "text": "Feed", "clickable": true }
                ]
            },
            "to_screen": {
                "package_name": "com.asodya.demo",
                "activity_name": ".FeedActivity",
                "title": "Feed",
                "elements": [
                    { "resource_id": "btn_apply", "text": "Apply", "clickable": true }
                ]
            }
        }))
        .send()
        .await
        .expect("rich device action");
    assert_eq!(act_rich_res.status(), StatusCode::OK);
    let act_rich: Value = act_rich_res.json().await.expect("rich action json");
    assert_eq!(act_rich["data"]["output"]["success"], true);
    assert!(act_rich["data"]["observation_id"].as_str().is_some());

    // 4b. Minimal action payload without snapshots -> gracefully records observation without failing
    let act_min_res = http
        .post(format!(
            "{}/devices/{dev_pixel_id}/actions",
            engine.base_url
        ))
        .header("x-uuid", owner)
        .json(&json!({
            "action": { "type": "back" }
        }))
        .send()
        .await
        .expect("minimal device action");
    assert_eq!(act_min_res.status(), StatusCode::OK);
    let act_min: Value = act_min_res.json().await.expect("minimal action json");
    assert_eq!(act_min["data"]["output"]["success"], true);
    assert!(act_min["data"]["observation_id"].as_str().is_some());

    // Verify observation & transition persisted automatically
    let obs_list: Value = http
        .get(format!(
            "{}/observations?package_name=com.asodya.demo",
            engine.base_url
        ))
        .send()
        .await
        .expect("list observations")
        .json()
        .await
        .expect("obs json");
    assert_eq!(obs_list["data"].as_array().expect("obs array").len(), 1);

    let transitions_res = http
        .get(format!(
            "{}/transitions?package_name=com.asodya.demo",
            engine.base_url
        ))
        .send()
        .await
        .expect("list transitions");
    let transitions_json: Value = transitions_res.json().await.expect("transitions json");
    let transitions = transitions_json["data"].as_array().expect("transitions");
    assert_eq!(transitions.len(), 1);
    let home_screen_id = transitions[0]["from_screen_id"]
        .as_str()
        .expect("from_screen_id")
        .to_owned();
    let feed_screen_id = transitions[0]["to_screen_id"]
        .as_str()
        .expect("to_screen_id")
        .to_owned();

    // Record second hop (Feed -> Applied) so Dijkstra plans a 2-step route
    let rec2_res = http
        .post(format!("{}/observations/record", engine.base_url))
        .json(&json!({
            "package_name": "com.asodya.demo",
            "from_screen_id": feed_screen_id,
            "to_screen": {
                "package_name": "com.asodya.demo",
                "activity_name": ".AppliedActivity",
                "title": "Applied",
                "elements": [
                    { "resource_id": "lbl_done", "text": "Applied", "clickable": false }
                ]
            },
            "action_type": "tap",
            "selector": { "resource_id": "btn_apply" },
            "outcome_kind": "confirmed_arrival",
            "duration_ms": 350
        }))
        .send()
        .await
        .expect("record hop 2");
    assert_eq!(rec2_res.status(), StatusCode::CREATED);
    let rec2_json: Value = rec2_res.json().await.expect("rec2 json");
    let applied_screen_id = rec2_json["data"]["to_screen"]["id"]
        .as_str()
        .expect("applied_screen_id")
        .to_owned();

    // 5. Dijkstra weighted route plan
    let plan_res = http
        .post(format!("{}/routes/plan", engine.base_url))
        .json(&json!({
            "package_name": "com.asodya.demo",
            "current_screen_id": home_screen_id,
            "destination_screen_id": applied_screen_id
        }))
        .send()
        .await
        .expect("plan route");
    assert_eq!(plan_res.status(), StatusCode::OK);
    let plan_json: Value = plan_res.json().await.expect("plan json");
    assert_eq!(
        plan_json["data"]["selected_steps"]
            .as_array()
            .expect("selected_steps")
            .len(),
        2
    );

    // 6. Composable flow creation and execution
    let step_res = http
        .post(format!("{}/steps", engine.base_url))
        .json(&json!({
            "name": "Tap Submit",
            "package_name": "com.asodya.demo",
            "action_type": "tap",
            "selector": { "resource_id": "btn_apply" },
            "params": { "x": 200, "y": 400 }
        }))
        .send()
        .await
        .expect("create shared step");
    assert_eq!(step_res.status(), StatusCode::CREATED);
    let step_json: Value = step_res.json().await.expect("step json");
    let shared_step_id = step_json["data"]["id"].as_str().expect("step id");

    let flow_a_res = http
        .post(format!("{}/flows", engine.base_url))
        .json(&json!({
            "name": "Open Demo",
            "package_name": "com.asodya.demo",
            "steps": [
                {
                    "name": "Launch Demo",
                    "action_type": "launch_app",
                    "params": { "package_name": "com.asodya.demo" }
                }
            ]
        }))
        .send()
        .await
        .expect("create flow A");
    assert_eq!(flow_a_res.status(), StatusCode::CREATED);
    let flow_a_id = flow_a_res.json::<Value>().await.expect("flow A json")["data"]["id"]
        .as_str()
        .expect("flow A id")
        .to_owned();

    let flow_b_res = http
        .post(format!("{}/flows", engine.base_url))
        .json(&json!({
            "name": "Apply Demo",
            "package_name": "com.asodya.demo",
            "steps": [
                {
                    "name": "Submit Application",
                    "shared_step_id": shared_step_id,
                    "action_type": "tap",
                    "params": { "x": 200, "y": 400 }
                }
            ]
        }))
        .send()
        .await
        .expect("create flow B");
    assert_eq!(flow_b_res.status(), StatusCode::CREATED);
    let flow_b_id = flow_b_res.json::<Value>().await.expect("flow B json")["data"]["id"]
        .as_str()
        .expect("flow B id")
        .to_owned();

    let exec_res = http
        .post(format!("{}/flows/execute", engine.base_url))
        .json(&json!({
            "device_id": dev_pixel_id,
            "flows": [
                { "flow_id": flow_a_id },
                { "flow_id": flow_b_id }
            ],
            "step_simulations": [
                { "action_type": "launch_app", "package_name": "com.asodya.demo" },
                { "action_type": "tap", "package_name": "com.asodya.demo" }
            ]
        }))
        .send()
        .await
        .expect("execute composed flows");
    assert_eq!(exec_res.status(), StatusCode::OK);
    let exec_json: Value = exec_res.json().await.expect("exec json");
    assert_eq!(exec_json["data"]["status"], "completed");
    assert_eq!(
        exec_json["data"]["completed_steps"]
            .as_array()
            .expect("completed_steps")
            .len(),
        2
    );

    // 7. Queued run executed by wired DispatcherTask -> verifies background dispatch + FakeAdb
    let queue_run_res = http
        .post(format!("{}/runs", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "flow_id": flow_b_id,
            "device_id": dev_pixel_id,
            "priority": 100
        }))
        .send()
        .await
        .expect("submit run 1");
    assert_eq!(queue_run_res.status(), StatusCode::CREATED);
    let dispatched_run_id = queue_run_res.json::<Value>().await.expect("run1")["data"]["id"]
        .as_str()
        .expect("run1 id")
        .to_owned();

    let redactor = Redactor::from_settings(&engine.settings);
    let queue_svc = QueueService::with_redactor(engine.db.clone(), redactor);
    let dispatcher = Arc::new(DispatcherTask::new(
        engine.devices.clone(),
        queue_svc.clone(),
        DispatcherConfig {
            poll_interval: Duration::from_millis(20),
            heartbeat_timeout: Duration::from_secs(60),
            max_steps_per_tick: 16,
            ..Default::default()
        },
    ));
    let (disp_stop_tx, disp_stop_rx) = watch::channel(false);
    let disp_handle = dispatcher.spawn(disp_stop_rx);

    let mut completed = false;
    for _ in 0..40 {
        let run_view: Value = http
            .get(format!("{}/runs/{dispatched_run_id}", engine.base_url))
            .send()
            .await
            .expect("get run 1")
            .json()
            .await
            .expect("run1 json");
        if run_view["data"]["status"] == "completed" {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = disp_stop_tx.send(true);
    let _ = disp_handle.await;
    assert!(completed, "DispatcherTask must complete queued flow run");
    assert!(
        fake_adb.executed_actions().len() >= 3,
        "FakeAdbClient should record on-demand + dispatched step actions"
    );

    // 8. Decision pause -> answer -> resume -> queue stop-all
    let run2_res = http
        .post(format!("{}/runs", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "device_group_id": g1_id,
            "priority": 150
        }))
        .send()
        .await
        .expect("submit run 2");
    assert_eq!(run2_res.status(), StatusCode::CREATED);
    let run2_id = run2_res.json::<Value>().await.expect("run2")["data"]["id"]
        .as_str()
        .expect("run2 id")
        .to_owned();

    let claimed = queue_svc
        .claim_next_run(&dev_emu_id, "e2e-worker", std::slice::from_ref(&g1_id))
        .await
        .expect("claim run2")
        .expect("run2 claimed");
    assert_eq!(claimed.id, run2_id);

    let dec_res = http
        .post(format!("{}/runs/{run2_id}/decisions", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "decision_type": "unexpected_dialog",
            "question": "Allow notification prompt?",
            "options": [
                { "id": "allow", "label": "Allow" },
                { "id": "deny", "label": "Deny" }
            ],
            "wait_seconds": 900
        }))
        .send()
        .await
        .expect("create decision");
    assert_eq!(dec_res.status(), StatusCode::CREATED);
    let dec_json: Value = dec_res.json().await.expect("decision json");
    assert_eq!(dec_json["data"]["run"]["status"], "waiting_for_decision");
    let decision_id = dec_json["data"]["decision"]["id"]
        .as_str()
        .expect("decision id")
        .to_owned();

    let ans_res = http
        .post(format!(
            "{}/runs/{run2_id}/decisions/{decision_id}/answer",
            engine.base_url
        ))
        .header("x-uuid", owner)
        .json(&json!({
            "selected_option": "allow"
        }))
        .send()
        .await
        .expect("answer decision");
    assert_eq!(ans_res.status(), StatusCode::OK);
    let ans_json: Value = ans_res.json().await.expect("ans json");
    assert_eq!(ans_json["data"]["decision"]["status"], "applied");
    assert_eq!(ans_json["data"]["run"]["status"], "queued");

    let stop_res = http
        .post(format!("{}/queue/stop", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({ "reason": "e2e_stop_all" }))
        .send()
        .await
        .expect("stop queue");
    assert_eq!(stop_res.status(), StatusCode::OK);
    let stop_json: Value = stop_res.json().await.expect("stop json");
    assert_eq!(stop_json["data"]["is_stopped"], true);

    // Claiming while stopped yields None
    let blocked = queue_svc
        .claim_next_run(&dev_emu_id, "e2e-worker", &[g1_id])
        .await
        .expect("claim while stopped");
    assert!(blocked.is_none());

    engine.stop().await;
}

#[tokio::test]
async fn cloud_delivery1_full_lifecycle_via_real_routers() {
    let fake_adb = FakeAdbClient::with_two_devices();
    let (engine, _) = spawn_service(ServiceKind::Engine, Some(fake_adb)).await;
    let (cloud, _) = spawn_service(ServiceKind::Cloud, None).await;
    let http = Client::new();
    let owner = "owner-cloud-e2e";

    // Discover devices on local engine so heartbeat reports them
    let disc_res = http
        .post(format!("{}/devices/discover", engine.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("discover");
    assert_eq!(disc_res.status(), StatusCode::OK);

    // 1. Cloud enrollment from local engine -> cloud backend
    let enroll_res = http
        .post(format!("{}/cloud/enroll", engine.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "cloud_base_url": cloud.base_url,
            "name": "e2e-local-engine",
            "hostname": "main-server",
            "engine_version": "2.0.0"
        }))
        .send()
        .await
        .expect("enroll engine");
    assert_eq!(enroll_res.status(), StatusCode::OK);
    let enroll_json: Value = enroll_res.json().await.expect("enroll json");
    assert_eq!(enroll_json["data"]["is_enrolled"], true);
    let engine_id = enroll_json["data"]["engine_id"]
        .as_str()
        .expect("engine_id")
        .to_owned();

    // Wire the exact production CloudSyncTask components used in lib.rs
    let redactor = Redactor::from_settings(&engine.settings);
    let queue_svc = QueueService::with_redactor(engine.db.clone(), redactor);
    let cloud_client = CloudClient::new().expect("cloud client");
    let sync_task = CloudSyncTask::new(
        LocalCloudService::new(engine.db.clone()),
        cloud_client,
        Arc::new(EngineSnapshotProvider::new(
            engine.devices.clone(),
            queue_svc.clone(),
            "2.0.0",
        )),
        Arc::new(EngineRemoteCommandHandler::new(
            engine.devices.clone(),
            queue_svc.clone(),
        )),
    );

    // 2. Heartbeat sync pushes devices + stats to cloud
    let cycle1 = sync_task.sync_once().await;
    assert_eq!(
        cycle1,
        SyncCycleOutcome::Synced {
            commands_processed: 0,
            commands_failed: 0,
        }
    );

    let cloud_devices: Value = http
        .get(format!("{}/engines/{engine_id}/devices", cloud.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("cloud devices")
        .json()
        .await
        .expect("cloud devices json");
    assert_eq!(
        cloud_devices["data"]
            .as_array()
            .expect("devices array")
            .len(),
        2
    );

    let cloud_stats: Value = http
        .get(format!("{}/engines/{engine_id}/stats", cloud.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("cloud stats")
        .json()
        .await
        .expect("cloud stats json");
    assert_eq!(cloud_stats["data"]["online_devices"], 2);

    // 3. Owner dispatches remote cloud commands: create group, submit run, stop queue
    let grp_res = http
        .post(format!(
            "{}/engines/{engine_id}/device-groups",
            cloud.base_url
        ))
        .header("x-uuid", owner)
        .json(&json!({
            "name": "cloud-group-1",
            "description": "Created from cloud"
        }))
        .send()
        .await
        .expect("cloud create group");
    assert_eq!(grp_res.status(), StatusCode::CREATED);

    let run_res = http
        .post(format!("{}/engines/{engine_id}/runs", cloud.base_url))
        .header("x-uuid", owner)
        .json(&json!({
            "run_id": "cloud-run-001",
            "priority": 200,
            "input_payload": { "job": "apply" }
        }))
        .send()
        .await
        .expect("cloud create run");
    assert_eq!(run_res.status(), StatusCode::CREATED);

    let stop_q_res = http
        .post(format!("{}/engines/{engine_id}/queue/stop", cloud.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("cloud stop queue");
    assert_eq!(stop_q_res.status(), StatusCode::OK);

    // 4. Engine sync cycle polls commands, executes locally, and reports results back to cloud
    let cycle2 = sync_task.sync_once().await;
    assert_eq!(
        cycle2,
        SyncCycleOutcome::Synced {
            commands_processed: 3,
            commands_failed: 0,
        }
    );

    // Verify local engine applied all 3 commands
    let local_run: Value = http
        .get(format!("{}/runs/cloud-run-001", engine.base_url))
        .send()
        .await
        .expect("get local cloud-dispatched run")
        .json()
        .await
        .expect("local run json");
    assert_eq!(local_run["data"]["id"], "cloud-run-001");
    assert_eq!(local_run["data"]["trigger_source"], "cloud");

    let local_queue: Value = http
        .get(format!("{}/queue", engine.base_url))
        .send()
        .await
        .expect("get local queue")
        .json()
        .await
        .expect("local queue json");
    assert_eq!(local_queue["data"]["control"]["is_stopped"], true);

    let local_groups: Value = http
        .get(format!("{}/device-groups", engine.base_url))
        .send()
        .await
        .expect("get local groups")
        .json()
        .await
        .expect("local groups json");
    assert!(
        local_groups["data"]
            .as_array()
            .expect("groups")
            .iter()
            .any(|g| g["name"] == "cloud-group-1")
    );

    // 5. Heartbeat cycle 3 syncs updated state + owner reads cloud status
    let cycle3 = sync_task.sync_once().await;
    assert_eq!(
        cycle3,
        SyncCycleOutcome::Synced {
            commands_processed: 0,
            commands_failed: 0,
        }
    );

    let cloud_run: Value = http
        .get(format!(
            "{}/engines/{engine_id}/runs/cloud-run-001",
            cloud.base_url
        ))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("owner read cloud run")
        .json()
        .await
        .expect("cloud run json");
    assert_eq!(cloud_run["data"]["run_id"], "cloud-run-001");
    assert_eq!(cloud_run["data"]["status"], "queued");

    let cloud_engine: Value = http
        .get(format!("{}/engines/{engine_id}", cloud.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("owner read engine")
        .json()
        .await
        .expect("engine json");
    assert_eq!(cloud_engine["data"]["status"], "online");
    assert_eq!(cloud_engine["data"]["queue_paused"], true);

    // 6. Explicit disconnect revokes until re-enroll
    let disc_cloud_res = http
        .post(format!("{}/cloud/disconnect", engine.base_url))
        .json(&json!({ "reason": "e2e_done" }))
        .send()
        .await
        .expect("local disconnect");
    assert_eq!(disc_cloud_res.status(), StatusCode::OK);
    let disc_cloud: Value = disc_cloud_res.json().await.expect("disconnect json");
    assert_eq!(disc_cloud["data"]["enrollment_status"], "disconnected");

    let after_disc: Value = http
        .get(format!("{}/engines/{engine_id}", cloud.base_url))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("owner read engine after disconnect")
        .json()
        .await
        .expect("after disconnect json");
    assert_eq!(after_disc["data"]["status"], "disconnected");
    assert_eq!(after_disc["data"]["disconnected_by"], "engine");

    let blocked_res = http
        .post(format!(
            "{}/engines/{engine_id}/queue/resume",
            cloud.base_url
        ))
        .header("x-uuid", owner)
        .send()
        .await
        .expect("blocked command after disconnect");
    assert_eq!(blocked_res.status(), StatusCode::CONFLICT);
    let blocked_json: Value = blocked_res.json().await.expect("blocked json");
    assert_eq!(blocked_json["message"]["code"], "engine_disconnected");

    engine.stop().await;
    cloud.stop().await;
}
