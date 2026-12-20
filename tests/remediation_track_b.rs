use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

use autodroid::core::logs::{LogHub, Redactor};
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::local::adb::{
    AdbAction, AdbActionOutput, AdbAuthState, AdbClient, AdbConnectResult, AdbError, AdbPairResult,
    AdbTransportKind, DeviceIdentityProbe, DiscoveredAdbDevice, ForegroundAppComponent,
    WifiConnectRequest, WifiPairRequest, normalize_mac_address, parse_mdns_connect_port,
};
use autodroid::dal::local::emulator::{
    AvdInfo, EmulatorError, EmulatorManager, EmulatorStartResult, EmulatorStopResult, HostCapacity,
    parse_running_emulator_serials, parse_sysctl_loadavg, parse_vm_stat_free_mb,
};
use autodroid::dal::local::ios::ExperimentalIosStub;
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::models::device::{
    AllocationMode as DeviceAllocMode, UpdateAllocationPolicyRequest, UpdateDeviceRequest,
};
use autodroid::domain::models::flow::{CreateFlowRequest, CreateFlowStepRequest};
use autodroid::domain::models::queue::{
    AccountCheckSpec, AllocationMode as QueueAllocMode, AnswerDecisionRequest,
    RecordStepIntentRequest, ResumeRunRequest, SubmitFeedbackRequest, SubmitRunRequest,
};
use autodroid::domain::services::devices::DeviceService;
use autodroid::domain::services::flows::FlowService;
use autodroid::domain::services::queue::QueueService;
use autodroid::domain::tasks::dispatcher::{
    StepExecutionOutcome, StepExecutionRequest, StepExecutor,
};
use autodroid::domain::tasks::{DispatcherConfig, DispatcherTask, EngineStepExecutor};
use autodroid::presentation::api::{AppState, engine_routes};

#[derive(Default)]
struct MockAdbState {
    devices: Vec<DiscoveredAdbDevice>,
    probes: HashMap<String, DeviceIdentityProbe>,
    hierarchy_xml: Option<String>,
    action_error: Option<AdbError>,
    executed: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct MockAdb {
    state: Arc<Mutex<MockAdbState>>,
}

impl MockAdb {
    fn set_hierarchy(&self, xml: impl Into<String>) {
        self.state.lock().expect("lock").hierarchy_xml = Some(xml.into());
    }

    fn set_action_error(&self, err: Option<AdbError>) {
        self.state.lock().expect("lock").action_error = err;
    }
}

impl AdbClient for MockAdb {
    fn list_devices(&self) -> BoxFuture<'_, Result<Vec<DiscoveredAdbDevice>, AdbError>> {
        let devices = self.state.lock().expect("lock").devices.clone();
        Box::pin(async move { Ok(devices) })
    }

    fn probe_identity<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<DeviceIdentityProbe, AdbError>> {
        let probe = self
            .state
            .lock()
            .expect("lock")
            .probes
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
        let ep = format!("{}:{}", req.host, req.pairing_port);
        Box::pin(async move {
            Ok(AdbPairResult {
                success: true,
                endpoint: ep,
                connected_endpoint: None,
                message: "ok".to_owned(),
            })
        })
    }

    fn connect_wifi<'a>(
        &'a self,
        req: &'a WifiConnectRequest,
    ) -> BoxFuture<'a, Result<AdbConnectResult, AdbError>> {
        let ep = format!("{}:{}", req.host, req.port);
        Box::pin(async move {
            Ok(AdbConnectResult {
                success: true,
                endpoint: ep,
                message: "ok".to_owned(),
            })
        })
    }

    fn execute_action<'a>(
        &'a self,
        endpoint: &'a str,
        action: &'a AdbAction,
    ) -> BoxFuture<'a, Result<AdbActionOutput, AdbError>> {
        let mut guard = self.state.lock().expect("lock");
        let name = action.action_name().to_owned();
        guard.executed.push((endpoint.to_owned(), name.clone()));
        let xml = guard.hierarchy_xml.clone();
        let err = if matches!(action, AdbAction::DumpHierarchy) {
            None
        } else {
            guard.action_error.clone()
        };
        drop(guard);

        Box::pin(async move {
            if let Some(err) = err {
                return Err(err);
            }
            Ok(AdbActionOutput {
                action: name,
                success: true,
                stdout: Some("ok".to_owned()),
                hierarchy_xml: if matches!(action, AdbAction::DumpHierarchy) {
                    xml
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
        Box::pin(async move { Ok(None) })
    }
}

#[derive(Clone, Default)]
struct MockEmulator {
    avds: Arc<Mutex<Vec<AvdInfo>>>,
    started: Arc<Mutex<Vec<String>>>,
    stopped: Arc<Mutex<Vec<String>>>,
    host_capacity_calls: Arc<Mutex<usize>>,
}

impl EmulatorManager for MockEmulator {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>> {
        let avds = self.avds.lock().expect("lock").clone();
        Box::pin(async move { Ok(avds) })
    }

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        *self.host_capacity_calls.lock().expect("lock") += 1;
        Box::pin(async {
            Ok(HostCapacity {
                cpu_percent: 18.0,
                cpu_cores: 8,
                total_memory_mb: 16384,
                available_memory_mb: 8192,
                used_memory_mb: 8192,
                running_emulators: 0,
                source: "mock".to_owned(),
            })
        })
    }

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        self.started.lock().expect("lock").push(avd_name.to_owned());
        let name = avd_name.to_owned();
        Box::pin(async move {
            Ok(EmulatorStartResult {
                avd_name: name,
                serial: Some("emulator-5554".to_owned()),
                status: "running".to_owned(),
                message: "started".to_owned(),
            })
        })
    }

    fn stop_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>> {
        self.stopped.lock().expect("lock").push(avd_name.to_owned());
        let name = avd_name.to_owned();
        Box::pin(async move {
            Ok(EmulatorStopResult {
                avd_name: name,
                serial: Some("emulator-5554".to_owned()),
                stopped: true,
                message: "stopped".to_owned(),
            })
        })
    }

    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>> {
        let running: Vec<String> = self
            .avds
            .lock()
            .expect("lock")
            .iter()
            .filter(|a| a.is_running)
            .map(|a| a.name.clone())
            .collect();
        Box::pin(async move {
            let mut results = Vec::new();
            for name in running {
                if let Ok(res) = self.stop_avd(&name).await {
                    results.push(res);
                }
            }
            results
        })
    }
}

async fn setup_env() -> (
    TempDir,
    DbPool,
    MockAdb,
    MockEmulator,
    DeviceService,
    QueueService,
    AppState,
) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("track_b.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let adb = MockAdb::default();
    let emu = MockEmulator::default();
    let devices = DeviceService::with_adapters(
        db.clone(),
        Arc::new(adb.clone()),
        Arc::new(emu.clone()),
        Arc::new(ExperimentalIosStub::new()),
    );
    let system = SystemService::new(settings, db.clone(), RemoteClients::default());
    let state = AppState::new(system, LogHub::new()).with_devices(devices.clone());
    let queue = QueueService::with_redactor(
        db.clone(),
        Redactor::from_secrets(vec!["SettingsSecret_999".to_owned()]),
    )
    .with_devices(devices.clone())
    .with_events(state.queue_events.clone());
    (temp, db, adb, emu, devices, queue, state)
}

fn register_discovered_device(adb: &MockAdb, endpoint: &str, serial: &str, is_emu: bool) {
    let mut guard = adb.state.lock().expect("lock");
    guard.devices.push(DiscoveredAdbDevice {
        endpoint: endpoint.to_owned(),
        transport_type: if is_emu {
            AdbTransportKind::Emulator
        } else {
            AdbTransportKind::Usb
        },
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel".to_owned()),
        product: Some("pixel".to_owned()),
        device_name: Some("pixel".to_owned()),
        transport_id: None,
    });
    guard.probes.insert(
        endpoint.to_owned(),
        DeviceIdentityProbe {
            hardware_serial: Some(serial.to_owned()),
            android_id: Some(format!("aid-{serial}")),
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel".to_owned()),
            android_version: Some("14".to_owned()),
            sdk_int: Some(34),
            is_emulator: is_emu,
            avd_name: if is_emu {
                Some("Pixel_API_34".to_owned())
            } else {
                None
            },
        },
    );
}

#[test]
fn pure_adb_and_emulator_parsers_cover_mdns_mac_macos_and_freebsd() {
    let mdns = "adb-12345\t_adb-tls-pairing._tcp\t192.168.1.50:37001\n\
                adb-12345\t_adb-tls-connect._tcp\t192.168.1.50:42199\n";
    assert_eq!(parse_mdns_connect_port(mdns, "192.168.1.50"), Some(42199));
    assert_eq!(parse_mdns_connect_port(mdns, "192.168.1.99"), None);

    assert_eq!(
        normalize_mac_address("AA:BB:CC:DD:EE:FF"),
        Some("aa:bb:cc:dd:ee:ff".to_owned())
    );
    assert_eq!(normalize_mac_address("02:00:00:00:00:00"), None);
    assert_eq!(normalize_mac_address("invalid"), None);

    let vm_stat = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                   Pages free:                               10000.\n\
                   Pages inactive:                           20000.\n";
    // 30000 * 16384 / 1048576 = 468 MB
    assert_eq!(parse_vm_stat_free_mb(vm_stat), Some(468));
    assert_eq!(parse_sysctl_loadavg("{ 2.00 1.50 1.25 }", 4), Some(50.0));
    assert_eq!(
        parse_running_emulator_serials(
            "List of devices attached\nemulator-5554\tdevice\nemulator-5556\toffline\nUSB123\tdevice\n"
        ),
        vec!["emulator-5554".to_owned()]
    );
}

#[tokio::test]
async fn manual_mode_unselected_phone_stays_idle() {
    let (_temp, db, adb, _emu, devices, queue, _state) = setup_env().await;
    register_discovered_device(&adb, "USB-UNSELECTED", "SER-UNSEL", false);
    register_discovered_device(&adb, "USB-SELECTED", "SER-SEL", false);
    let disc = devices.discover_devices(None).await.expect("discover");
    let dev_unsel = disc
        .devices
        .iter()
        .find(|d| d.serial == "SER-UNSEL")
        .expect("unsel")
        .id
        .clone();
    let dev_sel = disc
        .devices
        .iter()
        .find(|d| d.serial == "SER-SEL")
        .expect("sel")
        .id
        .clone();

    // Policy: manual mode, only dev_sel is manual_selected
    devices
        .update_allocation_policy(
            &UpdateAllocationPolicyRequest {
                mode: Some(DeviceAllocMode::Manual),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("manual policy");

    let run = queue
        .submit_run(
            SubmitRunRequest {
                allocation_mode: Some(QueueAllocMode::Auto),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("submit unpinned run");

    struct DoneExecutor;
    impl StepExecutor for DoneExecutor {
        fn execute_step(&self, _: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome> {
            Box::pin(async {
                StepExecutionOutcome::Completed {
                    output: None,
                    observed_screen: None,
                    screen_id: None,
                    has_more_steps: false,
                    next_step_name: None,
                    next_intent: None,
                    next_repeatable: false,
                    duration_ms: 5,
                }
            })
        }
    }

    let dispatcher = DispatcherTask::with_executor(
        devices.clone(),
        queue.clone(),
        Arc::new(DoneExecutor),
        DispatcherConfig {
            auto_discover: false,
            ..Default::default()
        },
    );

    // Neither selected yet -> run stays queued!
    dispatcher.run_once().await;
    dispatcher.wait_active_workers().await;
    let still_queued = queue.get_run(&run.id).await.expect("get run");
    assert_eq!(still_queued.status.as_str(), "queued");

    // Select dev_sel -> dev_sel claims and completes it, dev_unsel stays idle!
    devices
        .update_device(
            &dev_sel,
            &UpdateDeviceRequest {
                manual_selected: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("select dev_sel");

    dispatcher.run_once().await;
    dispatcher.wait_active_workers().await;
    let done = queue.get_run(&run.id).await.expect("get completed run");
    assert_eq!(done.status.as_str(), "completed");
    assert_eq!(done.device_id.as_deref(), Some(dev_sel.as_str()));
    assert_ne!(done.device_id.as_deref(), Some(dev_unsel.as_str()));
    db.close().await;
}

#[tokio::test]
async fn auto_mode_parallel_dispatch_and_emulator_auto_start() {
    let (_temp, db, _adb, emu, devices, queue, _state) = setup_env().await;
    *emu.avds.lock().expect("lock") = vec![AvdInfo {
        name: "Pixel_API_34".to_owned(),
        is_running: false,
        running_serial: None,
    }];

    devices
        .update_allocation_policy(
            &UpdateAllocationPolicyRequest {
                mode: Some(DeviceAllocMode::Automatic),
                max_parallel_emulators: Some(1),
                max_cpu_percent: Some(95.0),
                min_free_memory_mb: Some(512),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("auto policy");

    let _run = queue
        .submit_run(SubmitRunRequest::default(), None)
        .await
        .expect("submit queued run");

    let dispatcher = DispatcherTask::new(
        devices.clone(),
        queue.clone(),
        DispatcherConfig {
            auto_discover: false,
            ..Default::default()
        },
    );
    dispatcher.run_once().await;
    dispatcher.wait_active_workers().await;

    let started = emu.started.lock().expect("lock").clone();
    assert_eq!(started, vec!["Pixel_API_34".to_owned()]);
    db.close().await;
}

#[tokio::test]
async fn engine_step_executor_child_flow_substitutions_signin_unknown_and_errors() {
    let (_temp, db, adb, _emu, devices, queue, _state) = setup_env().await;
    register_discovered_device(&adb, "USB-EXEC", "SER-EXEC", false);
    let disc = devices.discover_devices(None).await.expect("discover");
    let dev_id = disc.devices[0].id.clone();

    let flows = FlowService::new(db.clone());
    let child = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: Some("child-search".to_owned()),
            name: "Child Search".to_owned(),
            description: None,
            package_name: "com.asodya.jobs".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "Type Keyword".to_owned(),
                shared_step_id: None,
                child_flow_id: None,
                action_type: "type_text".to_owned(),
                selector: json!({}),
                params: json!({ "text": "{{keyword}}" }),
                expected_screen_id: None,
                timeout_ms: 5000,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![],
        })
        .await
        .expect("child flow");

    let parent = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: Some("parent-apply".to_owned()),
            name: "Parent Apply".to_owned(),
            description: None,
            package_name: "com.asodya.jobs".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![
                CreateFlowStepRequest {
                    step_order: Some(1),
                    name: "Run Child".to_owned(),
                    shared_step_id: None,
                    child_flow_id: Some(child.id.clone()),
                    action_type: "child_flow".to_owned(),
                    selector: json!({}),
                    params: json!({}),
                    expected_screen_id: None,
                    timeout_ms: 5000,
                    max_retries: 0,
                    is_dangerous: false,
                    repeatable: true,
                },
                CreateFlowStepRequest {
                    step_order: Some(2),
                    name: "Unsupported Step".to_owned(),
                    shared_step_id: None,
                    child_flow_id: None,
                    action_type: "unknown_magic_action".to_owned(),
                    selector: json!({}),
                    params: json!({}),
                    expected_screen_id: None,
                    timeout_ms: 5000,
                    max_retries: 0,
                    is_dangerous: false,
                    repeatable: false,
                },
            ],
            inputs: vec![],
        })
        .await
        .expect("parent flow");

    let run = queue
        .submit_run(
            SubmitRunRequest {
                flow_id: Some(parent.id.clone()),
                device_id: Some(dev_id.clone()),
                input_payload: Some(json!({ "keyword": "rust engineer" })),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("submit run");

    let exec = EngineStepExecutor::new(devices.clone());

    // Step 1 expands child flow and substitutes {{keyword}}
    let desc = exec
        .describe_step(&run, 1)
        .await
        .expect("descriptor for step 1");
    assert_eq!(desc.step_name, "Type Keyword");
    assert_eq!(desc.intent["params"]["text"], "rust engineer");
    assert_eq!(
        desc.current_child_flow_id.as_deref(),
        Some(child.id.as_str())
    );

    // Normal hierarchy completes step 1 cleanly
    adb.set_hierarchy(r#"<hierarchy><node package="com.asodya.jobs" text="Results"/></hierarchy>"#);
    let out1 = exec
        .execute_step(StepExecutionRequest {
            run: run.clone(),
            step_order: 1,
            step_name: desc.step_name,
            flow_step_id: desc.flow_step_id,
            intent: desc.intent,
            repeatable: desc.repeatable,
            device_id: dev_id.clone(),
        })
        .await;
    assert!(matches!(
        out1,
        StepExecutionOutcome::Completed {
            has_more_steps: true,
            ..
        }
    ));

    // Sign-in / 2FA hierarchy emits SignInRequired
    adb.set_hierarchy(
        r#"<hierarchy><node package="com.asodya.jobs" text="Enter Two-Factor OTP Code"/></hierarchy>"#,
    );
    let out_signin = exec
        .execute_step(StepExecutionRequest {
            run: run.clone(),
            step_order: 1,
            step_name: "Type Keyword".to_owned(),
            flow_step_id: None,
            intent: json!({}),
            repeatable: true,
            device_id: dev_id.clone(),
        })
        .await;
    assert!(matches!(
        out_signin,
        StepExecutionOutcome::SignInRequired { .. }
    ));

    // Ordinary ADB error emits Failed (NOT Disconnected)
    adb.set_hierarchy(r#"<hierarchy><node package="com.asodya.jobs" text="Home"/></hierarchy>"#);
    adb.set_action_error(Some(AdbError::CommandFailed {
        reason: "input syntax invalid".to_owned(),
    }));
    let out_adb_fail = exec
        .execute_step(StepExecutionRequest {
            run: run.clone(),
            step_order: 1,
            step_name: "Type Keyword".to_owned(),
            flow_step_id: None,
            intent: json!({}),
            repeatable: true,
            device_id: dev_id.clone(),
        })
        .await;
    assert!(matches!(
        out_adb_fail,
        StepExecutionOutcome::Failed { ref error_code, .. } if error_code == "adb_command_failed"
    ));

    // Transport disconnect ADB error emits Disconnected
    adb.set_action_error(Some(AdbError::CommandFailed {
        reason: "device 'USB-EXEC' not found".to_owned(),
    }));
    let out_disc = exec
        .execute_step(StepExecutionRequest {
            run: run.clone(),
            step_order: 1,
            step_name: "Type Keyword".to_owned(),
            flow_step_id: None,
            intent: json!({}),
            repeatable: true,
            device_id: dev_id.clone(),
        })
        .await;
    assert!(matches!(
        out_disc,
        StepExecutionOutcome::Disconnected { .. }
    ));
    adb.set_action_error(None);

    // Unsupported step type emits Failed (NEVER silent Completed)
    let out_unsup = exec
        .execute_step(StepExecutionRequest {
            run: run.clone(),
            step_order: 2,
            step_name: "Unsupported Step".to_owned(),
            flow_step_id: None,
            intent: json!({}),
            repeatable: false,
            device_id: dev_id.clone(),
        })
        .await;
    assert!(matches!(
        out_unsup,
        StepExecutionOutcome::Failed { ref error_code, .. } if error_code == "unsupported_step_action"
    ));

    // Missing flow_id emits Failed (NEVER silent Completed)
    let mut no_flow_run = run;
    no_flow_run.flow_id = None;
    let out_noflow = exec
        .execute_step(StepExecutionRequest {
            run: no_flow_run,
            step_order: 1,
            step_name: "step_1".to_owned(),
            flow_step_id: None,
            intent: json!({}),
            repeatable: false,
            device_id: dev_id,
        })
        .await;
    assert!(matches!(
        out_noflow,
        StepExecutionOutcome::Failed { ref error_code, .. } if error_code == "missing_flow_id"
    ));
    db.close().await;
}

#[tokio::test]
async fn sign_in_route_sse_stream_and_real_device_resume_observation() {
    let (_temp, db, adb, _emu, devices, queue, state) = setup_env().await;
    register_discovered_device(&adb, "USB-TAKEOVER", "SER-TAKEOVER", false);
    let disc = devices.discover_devices(None).await.expect("discover");
    let dev_id = disc.devices[0].id.clone();

    let run = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some(dev_id.clone()),
                account_check: Some(AccountCheckSpec {
                    expected_account_id: None,
                    expected_handle: Some("@wilson".to_owned()),
                    expected_email_hash: None,
                    expected_screen_id: None,
                    required: true,
                    description: None,
                }),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("submit");
    let _ = queue
        .claim_next_run(&dev_id, "w-1", &[])
        .await
        .expect("claim")
        .expect("claimed");

    let app = engine_routes::router(state);

    // Connect SSE stream BEFORE triggering sign-in pause
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/events/stream")
                .body(Body::empty())
                .expect("sse req"),
        )
        .await
        .expect("sse res");
    assert_eq!(sse_resp.status(), StatusCode::OK);

    // POST /runs/{id}/sign-in
    let sign_in_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/runs/{}/sign-in", run.id))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "reason": "otp_prompt" }).to_string()))
                .expect("sign-in req"),
        )
        .await
        .expect("sign-in res");
    assert_eq!(sign_in_resp.status(), StatusCode::OK);

    let mut sse_stream = sse_resp.into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(2), sse_stream.next())
        .await
        .expect("sse timeout")
        .expect("sse chunk")
        .expect("sse bytes");
    let sse_text = String::from_utf8_lossy(&chunk);
    assert!(sse_text.contains("sign_in_takeover_requested"));

    // Live device still shows login screen -> resume without caller flags rejects automatically!
    adb.set_hierarchy(r#"<hierarchy><node package="com.asodya.app" text="Sign In"/></hierarchy>"#);
    let err = queue
        .resume_run(&run.id, ResumeRunRequest::default())
        .await
        .expect_err("live sign-in still visible");
    assert_eq!(err.code(), "sign_in_still_required");

    // Live device shows logged-in @wilson account -> resume without caller flags passes!
    adb.set_hierarchy(
        r#"<hierarchy><node package="com.asodya.app" text="Welcome @wilson"/></hierarchy>"#,
    );
    let resumed = queue
        .resume_run(&run.id, ResumeRunRequest::default())
        .await
        .expect("resume passes against live UI text");
    assert_eq!(resumed.run.status.as_str(), "queued");

    // Test answer_decision preserves answer on run
    let _ = queue
        .claim_next_run(&dev_id, "w-1", &[])
        .await
        .expect("claim")
        .expect("claimed");
    let (_r, dec, _n) = queue
        .pause_for_decision(
            &run.id,
            autodroid::domain::models::queue::CreateDecisionRequest {
                decision_type: "choice".to_owned(),
                question: "Pick branch".to_owned(),
                options: vec![],
                run_step_id: None,
                reason: None,
                wait_seconds: Some(60),
                target_context: None,
                observed_screen: None,
            },
            None,
        )
        .await
        .expect("pause decision");
    let ans = queue
        .answer_decision(
            &run.id,
            &dec.id,
            AnswerDecisionRequest {
                selected_option: "opt_fast".to_owned(),
                resolution_payload: Some(json!({ "branch_choice": "fast" })),
                answer_note: None,
                observed_screen: None,
                target_gone: None,
            },
            None,
        )
        .await
        .expect("answer decision");
    assert_eq!(ans.run.input_payload["selected_option"], "opt_fast");
    assert_eq!(ans.run.input_payload["branch_choice"], "fast");
    db.close().await;
}

#[tokio::test]
async fn feedback_multiple_per_run_and_redaction_of_settings_secrets_and_events() {
    let (_temp, db, _adb, _emu, _devices, queue, _state) = setup_env().await;

    let run = queue
        .submit_run(
            SubmitRunRequest {
                input_payload: Some(json!({ "password": "RunPassword_777" })),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("submit");

    // Multiple feedback submissions for the same run_id succeed with distinct UUIDs
    let fb1 = queue
        .submit_feedback(
            SubmitFeedbackRequest {
                run_id: Some(run.id.clone()),
                flow_id: None,
                category: "ux".to_owned(),
                rating: Some(5),
                comment: "Saw SettingsSecret_999 and RunPassword_777".to_owned(),
                labels: vec![],
                context: Some(json!({ "note": "SettingsSecret_999" })),
            },
            None,
        )
        .await
        .expect("fb1");
    let fb2 = queue
        .submit_feedback(
            SubmitFeedbackRequest {
                run_id: Some(run.id.clone()),
                flow_id: None,
                category: "bug".to_owned(),
                rating: Some(4),
                comment: "Second feedback on same run".to_owned(),
                labels: vec![],
                context: None,
            },
            None,
        )
        .await
        .expect("fb2");

    assert_ne!(fb1.id, fb2.id);
    assert!(!fb1.comment.contains("SettingsSecret_999"));
    assert!(!fb1.comment.contains("RunPassword_777"));
    assert!(!fb1.context.to_string().contains("SettingsSecret_999"));

    // run_events and record_step_intent redact secrets
    let step = queue
        .record_step_intent(
            &run.id,
            RecordStepIntentRequest {
                step_order: 1,
                step_name: "auth".to_owned(),
                flow_step_id: None,
                attempt: 1,
                intent: json!({ "token": "tok_secret_123", "msg": "SettingsSecret_999" }),
                repeatable: false,
                device_id: None,
            },
        )
        .await
        .expect("record step intent");
    assert!(
        !step
            .intent
            .unwrap()
            .to_string()
            .contains("SettingsSecret_999")
    );

    let ev = queue
        .append_event(
            &run.id,
            None,
            "test_ev",
            "info",
            "Leaky SettingsSecret_999 Bearer tok_999",
            json!({ "password": "pw", "detail": "SettingsSecret_999" }),
        )
        .await
        .expect("append event");
    assert!(!ev.message.contains("SettingsSecret_999"));
    assert!(!ev.message.contains("tok_999"));
    assert!(!ev.payload.to_string().contains("SettingsSecret_999"));
    db.close().await;
}

#[tokio::test]
async fn discover_devices_marks_vanished_offline_and_idle_emulator_protected_during_pauses() {
    let (_temp, db, adb, emu, devices, queue, _state) = setup_env().await;
    register_discovered_device(&adb, "emulator-5554", "SER-EMU", true);
    register_discovered_device(&adb, "USB-VANISH", "SER-VAN", false);

    let first = devices.discover_devices(None).await.expect("discover 1");
    let emu_id = first
        .devices
        .iter()
        .find(|d| d.serial == "SER-EMU")
        .expect("emu")
        .id
        .clone();
    let van_id = first
        .devices
        .iter()
        .find(|d| d.serial == "SER-VAN")
        .expect("van")
        .id
        .clone();

    // Remove USB-VANISH from adb devices list -> next discover_devices marks it offline
    adb.state
        .lock()
        .expect("lock")
        .devices
        .retain(|d| d.endpoint != "USB-VANISH");
    let second = devices.discover_devices(None).await.expect("discover 2");
    let vanished = second
        .devices
        .iter()
        .find(|d| d.id == van_id)
        .expect("vanished");
    assert_eq!(vanished.state, "offline");
    assert_eq!(vanished.transports[0].state, "offline");

    // Set idle_emulator_release_seconds = 60 and make emulator last_seen_at old
    devices
        .update_allocation_policy(
            &UpdateAllocationPolicyRequest {
                idle_emulator_release_seconds: Some(60),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("policy");

    let run = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some(emu_id.clone()),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("submit");
    let _ = queue
        .claim_next_run(&emu_id, "w-emu", &[])
        .await
        .expect("claim")
        .expect("claimed");
    let _ = queue
        .pause_for_sign_in(&run.id, "2fa", None)
        .await
        .expect("sign_in pause");

    let future = Utc::now() + ChronoDuration::seconds(300);
    let stopped_during_signin = devices
        .release_idle_emulators(future)
        .await
        .expect("release check");
    assert!(
        stopped_during_signin.is_empty(),
        "emulator must NOT be stopped during waiting_for_sign_in"
    );
    assert!(emu.stopped.lock().expect("lock").is_empty());

    // Also test waiting_for_decision protection
    let _ = queue
        .resume_run(&run.id, ResumeRunRequest::default())
        .await
        .expect("resume");
    let _ = queue
        .claim_next_run(&emu_id, "w-emu", &[])
        .await
        .expect("claim 2")
        .expect("claimed 2");
    let _ = queue
        .pause_for_decision(
            &run.id,
            autodroid::domain::models::queue::CreateDecisionRequest {
                decision_type: "confirm".to_owned(),
                question: "Confirm?".to_owned(),
                options: vec![],
                run_step_id: None,
                reason: None,
                wait_seconds: Some(60),
                target_context: None,
                observed_screen: None,
            },
            None,
        )
        .await
        .expect("decision pause");

    let stopped_during_decision = devices
        .release_idle_emulators(future)
        .await
        .expect("release check 2");
    assert!(
        stopped_during_decision.is_empty(),
        "emulator must NOT be stopped during waiting_for_decision"
    );
    assert!(emu.stopped.lock().expect("lock").is_empty());
    db.close().await;
}

#[tokio::test]
async fn dispatcher_run_once_skips_host_capacity_when_queue_is_empty() {
    let (_temp, db, _adb, emu, devices, queue, _state) = setup_env().await;

    let dispatcher = DispatcherTask::new(
        devices,
        queue.clone(),
        DispatcherConfig {
            auto_discover: false,
            ..Default::default()
        },
    );

    dispatcher.run_once().await;
    assert_eq!(
        *emu.host_capacity_calls.lock().expect("lock"),
        0,
        "host_capacity must not be called when queue is empty"
    );

    let _run = queue
        .submit_run(SubmitRunRequest::default(), None)
        .await
        .expect("submit queued run");

    dispatcher.run_once().await;
    dispatcher.wait_active_workers().await;
    assert_eq!(
        *emu.host_capacity_calls.lock().expect("lock"),
        1,
        "host_capacity should be called when queued runs exist"
    );
    db.close().await;
}
