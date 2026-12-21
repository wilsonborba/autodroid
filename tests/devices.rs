#[path = "devices/telemetry.rs"]
mod telemetry;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration, Utc};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use autodroid::core::logs::LogHub;
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::local::adb::{
    AdbAction, AdbActionOutput, AdbAuthState, AdbClient, AdbConnectResult, AdbError, AdbPairResult,
    AdbTransportKind, DeviceIdentityProbe, DiscoveredAdbDevice, WifiConnectRequest,
    WifiPairRequest, base64_encode, build_action_args, escape_adb_text, extract_hierarchy_xml,
    infer_transport_kind, parse_adb_devices_output, parse_package_list,
};
use autodroid::dal::local::emulator::{
    AvdInfo, EmulatorError, EmulatorManager, EmulatorStartResult, EmulatorStopResult, HostCapacity,
    parse_avd_list, parse_proc_loadavg, parse_proc_meminfo, resolve_avd_home_with,
    validate_avd_name,
};
use autodroid::dal::local::ios::ExperimentalIosStub;
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::services::devices::DeviceService;
use autodroid::presentation::api::{AppState, build_router};

#[derive(Default)]
struct MockState {
    devices: Vec<DiscoveredAdbDevice>,
    probes: HashMap<String, DeviceIdentityProbe>,
    pair_result: Option<AdbPairResult>,
    connect_result: Option<AdbConnectResult>,
    pair_error: Option<AdbError>,
    executed_actions: Vec<(String, String)>,
    reject_type_text: bool,
}

#[derive(Clone, Default)]
struct MockAdbClient {
    state: Arc<Mutex<MockState>>,
}

impl MockAdbClient {
    fn new() -> Self {
        Self::default()
    }

    fn set_devices(&self, devices: Vec<DiscoveredAdbDevice>) {
        self.state.lock().expect("lock").devices = devices;
    }

    fn set_probe(&self, endpoint: &str, probe: DeviceIdentityProbe) {
        self.state
            .lock()
            .expect("lock")
            .probes
            .insert(endpoint.to_owned(), probe);
    }

    fn set_pair_result(&self, result: AdbPairResult) {
        self.state.lock().expect("lock").pair_result = Some(result);
    }

    fn set_connect_result(&self, result: AdbConnectResult) {
        self.state.lock().expect("lock").connect_result = Some(result);
    }

    fn set_pair_error(&self, err: AdbError) {
        self.state.lock().expect("lock").pair_error = Some(err);
    }

    fn executed_actions(&self) -> Vec<(String, String)> {
        self.state.lock().expect("lock").executed_actions.clone()
    }
}

impl AdbClient for MockAdbClient {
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
                reason: format!("no probe registered for {endpoint}"),
            })
        })
    }

    fn pair_wifi<'a>(
        &'a self,
        req: &'a WifiPairRequest,
    ) -> BoxFuture<'a, Result<AdbPairResult, AdbError>> {
        let (result, err) = {
            let guard = self.state.lock().expect("lock");
            (guard.pair_result.clone(), guard.pair_error.clone())
        };
        let endpoint = format!("{}:{}", req.host, req.pairing_port);
        Box::pin(async move {
            if let Some(err) = err {
                return Err(err);
            }
            Ok(result.unwrap_or(AdbPairResult {
                success: true,
                endpoint: endpoint.clone(),
                connected_endpoint: None,
                message: format!("Successfully paired to {endpoint}"),
            }))
        })
    }

    fn connect_wifi<'a>(
        &'a self,
        req: &'a WifiConnectRequest,
    ) -> BoxFuture<'a, Result<AdbConnectResult, AdbError>> {
        let result = self.state.lock().expect("lock").connect_result.clone();
        let endpoint = format!("{}:{}", req.host, req.port);
        Box::pin(async move {
            Ok(result.unwrap_or(AdbConnectResult {
                success: true,
                endpoint: endpoint.clone(),
                message: format!("connected to {endpoint}"),
            }))
        })
    }

    fn execute_action<'a>(
        &'a self,
        endpoint: &'a str,
        action: &'a AdbAction,
    ) -> BoxFuture<'a, Result<AdbActionOutput, AdbError>> {
        let name = action.action_name().to_owned();
        let endpoint_owned = endpoint.to_owned();
        if self.state.lock().expect("lock").reject_type_text
            && let AdbAction::TypeText { text } = action
        {
            let reason = format!("fixture rejected input {text}");
            return Box::pin(async move { Err(AdbError::CommandFailed { reason }) });
        }
        let action_cloned = action.clone();
        self.state
            .lock()
            .expect("lock")
            .executed_actions
            .push((endpoint_owned, name.clone()));

        Box::pin(async move {
            let mut out = AdbActionOutput {
                action: name,
                success: true,
                ..Default::default()
            };
            match action_cloned {
                AdbAction::DumpHierarchy => {
                    let xml = "<?xml version='1.0'?><hierarchy rotation=\"0\"><node text=\"OK\" /></hierarchy>".to_owned();
                    out.byte_length = Some(xml.len());
                    out.hierarchy_xml = Some(xml);
                }
                AdbAction::ScreenCapture => {
                    let png = b"\x89PNG\r\n\x1a\nfake".to_vec();
                    out.byte_length = Some(png.len());
                    out.screenshot_mime = Some("image/png".to_owned());
                    out.screenshot_base64 = Some(base64_encode(&png));
                }
                AdbAction::ListApps { .. } => {
                    out.apps = Some(vec![
                        "com.asodya.demo".to_owned(),
                        "com.example.app".to_owned(),
                    ]);
                }
                _ => {
                    out.stdout = Some("ok".to_owned());
                }
            }
            Ok(out)
        })
    }

    fn get_foreground_app<'a>(
        &'a self,
        _endpoint: &'a str,
    ) -> BoxFuture<'a, Result<Option<(String, Option<String>)>, AdbError>> {
        Box::pin(async move {
            Ok(Some((
                "com.asodya.demo".to_owned(),
                Some(".MainActivity".to_owned()),
            )))
        })
    }
}

#[derive(Clone)]
struct MockEmulatorState {
    avds: Vec<AvdInfo>,
    capacity: HostCapacity,
    started: Vec<String>,
    stopped: Vec<String>,
}

#[derive(Clone)]
struct MockEmulatorManager {
    state: Arc<Mutex<MockEmulatorState>>,
}

impl MockEmulatorManager {
    fn new(capacity: HostCapacity, avds: Vec<AvdInfo>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockEmulatorState {
                avds,
                capacity,
                started: Vec::new(),
                stopped: Vec::new(),
            })),
        }
    }

    fn set_capacity(&self, capacity: HostCapacity) {
        self.state.lock().expect("lock").capacity = capacity;
    }

    fn started(&self) -> Vec<String> {
        self.state.lock().expect("lock").started.clone()
    }

    fn stopped(&self) -> Vec<String> {
        self.state.lock().expect("lock").stopped.clone()
    }
}

impl EmulatorManager for MockEmulatorManager {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>> {
        let avds = self.state.lock().expect("lock").avds.clone();
        Box::pin(async move { Ok(avds) })
    }

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        let capacity = self.state.lock().expect("lock").capacity.clone();
        Box::pin(async move { Ok(capacity) })
    }

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        let name = avd_name.to_owned();
        {
            let mut guard = self.state.lock().expect("lock");
            guard.started.push(name.clone());
            guard.capacity.running_emulators += 1;
        }
        Box::pin(async move {
            Ok(EmulatorStartResult {
                avd_name: name.clone(),
                serial: Some("emulator-5554".to_owned()),
                status: "starting".to_owned(),
                message: format!("Started {name}"),
            })
        })
    }

    fn stop_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>> {
        let name = avd_name.to_owned();
        {
            let mut guard = self.state.lock().expect("lock");
            guard.stopped.push(name.clone());
            guard.capacity.running_emulators = guard.capacity.running_emulators.saturating_sub(1);
            for avd in &mut guard.avds {
                if avd.name == name {
                    avd.is_running = false;
                    avd.running_serial = None;
                }
            }
        }
        Box::pin(async move {
            Ok(EmulatorStopResult {
                avd_name: name.clone(),
                serial: None,
                stopped: true,
                message: format!("Stopped {name}"),
            })
        })
    }

    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>> {
        let running: Vec<String> = self
            .state
            .lock()
            .expect("lock")
            .avds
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

struct TestApp {
    _temp: TempDir,
    db: DbPool,
    adb: MockAdbClient,
    emu: MockEmulatorManager,
    service: DeviceService,
    router: axum::Router,
}

async fn setup_test_app() -> TestApp {
    setup_devices(false).await
}

async fn setup_devices(browser_enabled: bool) -> TestApp {
    setup_devices_with_pg(browser_enabled, None).await
}

async fn setup_devices_with_pg(browser_enabled: bool, test_port: Option<u16>) -> TestApp {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("devices_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    env.insert(
        "AUTODROID_BROWSER_ENABLED".to_owned(),
        browser_enabled.to_string(),
    );
    if let Some(port) = test_port {
        env.insert("DATABASE_URL".into(), format!("postgresql://postgres:fixture@127.0.0.1:{port}/autodroid_telemetry_test"));
    }
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect to isolated test database");
    let adb = MockAdbClient::new();
    let emu = MockEmulatorManager::new(
        HostCapacity {
            cpu_percent: 25.0,
            cpu_cores: 8,
            total_memory_mb: 16384,
            available_memory_mb: 8192,
            used_memory_mb: 8192,
            running_emulators: 0,
            source: "mock".to_owned(),
        },
        vec![AvdInfo {
            name: "Pixel_8_API_35".to_owned(),
            is_running: false,
            running_serial: None,
        }],
    );
    let ios = Arc::new(ExperimentalIosStub::new());
    let service = DeviceService::with_adapters(
        db.clone(),
        Arc::new(adb.clone()),
        Arc::new(emu.clone()),
        ios,
    );
    let service = if browser_enabled {
        service.with_browser(autodroid::dal::local::browser::BrowserAdapter::new(
            temp.path().join("browser"),
            temp.path().join("uploads"),
            None,
        ))
    } else {
        service
    };
    let system = SystemService::new(settings, db.clone(), RemoteClients::default());
    let state = AppState::new(system, LogHub::new()).with_devices(service.clone());
    let router = build_router(state);

    TestApp {
        _temp: temp,
        db,
        adb,
        emu,
        service,
        router,
    }
}

async fn send_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    payload: Option<Value>,
) -> (StatusCode, Value) {
    let body = match payload {
        Some(val) => Body::from(serde_json::to_vec(&val).expect("serialize body")),
        None => Body::empty(),
    };
    let mut builder = Request::builder().method(method).uri(uri);
    builder = builder.header("content-type", "application/json");
    let req = builder
        .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        ))))
        .body(body)
        .expect("request");
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let mut stream = resp.into_body().into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.expect("chunk"));
    }
    let json_val: Value = serde_json::from_slice(&bytes).expect("valid JSON envelope");
    assert!(
        json_val.get("message").is_some(),
        "missing Rule 28 message envelope on {uri}: {json_val}"
    );
    assert!(
        json_val["message"].get("code").is_some(),
        "missing message.code on {uri}: {json_val}"
    );
    assert!(
        json_val["message"].get("text").is_some(),
        "missing message.text on {uri}: {json_val}"
    );
    assert!(
        json_val.get("data").is_some(),
        "missing Rule 28 data field on {uri}: {json_val}"
    );
    (status, json_val)
}

#[test]
fn adb_and_emulator_pure_parsers_work() {
    let sample = "\
List of devices attached
R5CW10ABCD\tdevice usb:1-2 product:panther model:Pixel_7 device:panther transport_id:1
192.168.1.42:5555\tunauthorized model:Pixel_7 transport_id:2
emulator-5554\toffline product:sdk_gphone64_x86_64 model:sdk_gphone64_x86_64 transport_id:3
* daemon started successfully
";
    let parsed = parse_adb_devices_output(sample);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].endpoint, "R5CW10ABCD");
    assert_eq!(parsed[0].transport_type, AdbTransportKind::Usb);
    assert_eq!(parsed[0].auth_state, AdbAuthState::Authorized);
    assert_eq!(parsed[0].model.as_deref(), Some("Pixel_7"));
    assert_eq!(parsed[1].transport_type, AdbTransportKind::Wifi);
    assert_eq!(parsed[1].auth_state, AdbAuthState::Unauthorized);
    assert_eq!(parsed[2].transport_type, AdbTransportKind::Emulator);
    assert_eq!(parsed[2].auth_state, AdbAuthState::Offline);

    assert_eq!(infer_transport_kind("ABC123"), AdbTransportKind::Usb);
    assert_eq!(
        infer_transport_kind("10.0.0.5:43211"),
        AdbTransportKind::Wifi
    );
    assert_eq!(
        infer_transport_kind("emulator-5556"),
        AdbTransportKind::Emulator
    );

    assert_eq!(escape_adb_text("hello world$1"), "hello%sworld\\$1");
    assert_eq!(
        parse_package_list("package:com.b\npackage:com.a\npackage:com.b\n"),
        vec!["com.a".to_owned(), "com.b".to_owned()]
    );
    assert_eq!(
        extract_hierarchy_xml(
            "UI hierchary dumped to: /dev/tty\n<?xml version='1.0'?><hierarchy></hierarchy>\nextra"
        ),
        Some("<?xml version='1.0'?><hierarchy></hierarchy>".to_owned())
    );
    assert_eq!(base64_encode(b"AutoDroid"), "QXV0b0Ryb2lk");

    let actions = vec![
        AdbAction::Tap { x: 10, y: 20 },
        AdbAction::LongPress {
            x: 10,
            y: 20,
            duration_ms: Some(900),
        },
        AdbAction::DoubleTap {
            x: 10,
            y: 20,
            interval_ms: Some(100),
        },
        AdbAction::Swipe {
            x1: 1,
            y1: 2,
            x2: 3,
            y2: 4,
            duration_ms: Some(250),
        },
        AdbAction::Drag {
            x1: 1,
            y1: 2,
            x2: 3,
            y2: 4,
            duration_ms: Some(500),
        },
        AdbAction::TypeText {
            text: "hi there".to_owned(),
        },
        AdbAction::ClearText,
        AdbAction::Keyevent {
            keycode: "KEYCODE_ENTER".to_owned(),
        },
        AdbAction::Keycombination {
            keycodes: vec!["113".to_owned(), "29".to_owned()],
        },
        AdbAction::Back,
        AdbAction::Home,
        AdbAction::Recents,
        AdbAction::LaunchApp {
            package_name: "com.example.app".to_owned(),
            activity: Some(".MainActivity".to_owned()),
        },
        AdbAction::StopApp {
            package_name: "com.example.app".to_owned(),
        },
        AdbAction::ListApps {
            include_system: Some(false),
        },
        AdbAction::DumpHierarchy,
        AdbAction::ScreenCapture,
    ];
    for action in actions {
        let args = build_action_args(&action).expect("build valid action args");
        assert!(!args.is_empty(), "empty args for {}", action.action_name());
    }
    assert!(
        build_action_args(&AdbAction::StopApp {
            package_name: "com.bad;rm -rf /".to_owned(),
        })
        .is_err()
    );

    assert_eq!(
        parse_avd_list("INFO | ignore\nPixel_8\nTablet_10\n"),
        vec!["Pixel_8".to_owned(), "Tablet_10".to_owned()]
    );
    assert_eq!(
        parse_proc_meminfo("MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n"),
        Some((16000, 8000))
    );
    assert_eq!(
        parse_proc_loadavg("2.00 1.50 1.00 1/200 1234", 8),
        Some(25.0)
    );
    assert!(validate_avd_name("Pixel_8-API.35").is_ok());
    assert!(validate_avd_name("../bad avd").is_err());
}

#[tokio::test]
async fn waiting_by_default_and_cross_transport_deduplication() {
    let app = setup_test_app().await;

    // 1. Discover USB phone (authorized) + one unauthorized + one offline
    app.adb.set_devices(vec![
        DiscoveredAdbDevice {
            endpoint: "USB-PIX-01".to_owned(),
            transport_type: AdbTransportKind::Usb,
            auth_state: AdbAuthState::Authorized,
            model: Some("Pixel_7".to_owned()),
            product: Some("panther".to_owned()),
            device_name: Some("panther".to_owned()),
            transport_id: Some("1".to_owned()),
        },
        DiscoveredAdbDevice {
            endpoint: "USB-UNAUTH".to_owned(),
            transport_type: AdbTransportKind::Usb,
            auth_state: AdbAuthState::Unauthorized,
            model: Some("Galaxy_S24".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("2".to_owned()),
        },
        DiscoveredAdbDevice {
            endpoint: "emulator-5554".to_owned(),
            transport_type: AdbTransportKind::Emulator,
            auth_state: AdbAuthState::Offline,
            model: Some("sdk_gphone64".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("3".to_owned()),
        },
    ]);
    app.adb.set_probe(
        "USB-PIX-01",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-SERIAL-001".to_owned()),
            android_id: Some("android-id-001".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_7".to_owned()),
            android_version: Some("14".to_owned()),
            sdk_int: Some(34),
            is_emulator: false,
            avd_name: None,
        },
    );

    let (status, body) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"]["code"], "devices_discovered");
    let devices = body["data"]["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 3);

    let usb = devices
        .iter()
        .find(|d| d["hardware_serial"] == "HW-SERIAL-001")
        .expect("usb device");
    let usb_id = usb["id"].as_str().expect("usb id").to_owned();
    assert_eq!(usb["state"], "authorized");
    assert_eq!(usb["manual_selected"], false);
    assert_eq!(usb["automatic_allocation"], false);
    assert_eq!(usb["identity_status"], "verified");
    assert_eq!(usb["capacity"], 1);
    assert_eq!(usb["transports"].as_array().expect("transports").len(), 1);

    let unauth = devices
        .iter()
        .find(|d| d["serial"] == "USB-UNAUTH")
        .expect("unauth");
    assert_eq!(unauth["state"], "unauthorized");

    let offline = devices
        .iter()
        .find(|d| d["serial"] == "emulator-5554")
        .expect("offline emu");
    assert_eq!(offline["state"], "offline");
    assert_eq!(offline["is_emulator"], true);

    // Enable manual selection and attach to a group before Wi-Fi connects
    let (status, _) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/devices/{usb_id}"),
        Some(json!({ "display_name": "Ops Phone", "manual_selected": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, grp_body) = send_json(
        &app.router,
        Method::POST,
        "/device-groups",
        Some(json!({ "name": "Primary", "member_device_ids": [usb_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let grp_id = grp_body["data"]["id"]
        .as_str()
        .expect("group id")
        .to_owned();

    // 2. Connect the SAME physical device over Wi-Fi (matching hardware_serial & android_id)
    let mut updated_list = app.adb.state.lock().expect("lock").devices.clone();
    updated_list.push(DiscoveredAdbDevice {
        endpoint: "192.168.1.50:5555".to_owned(),
        transport_type: AdbTransportKind::Wifi,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel_7".to_owned()),
        product: Some("panther".to_owned()),
        device_name: Some("panther".to_owned()),
        transport_id: Some("4".to_owned()),
    });
    app.adb.set_devices(updated_list);
    app.adb.set_probe(
        "192.168.1.50:5555",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-SERIAL-001".to_owned()),
            android_id: Some("android-id-001".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_7".to_owned()),
            android_version: Some("14".to_owned()),
            sdk_int: Some(34),
            is_emulator: false,
            avd_name: None,
        },
    );

    let (status, body) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["merged_count"], 1);
    let devices = body["data"]["devices"].as_array().expect("devices array");
    assert_eq!(
        devices.len(),
        3,
        "USB + Wi-Fi must deduplicate into one device"
    );

    let merged = devices
        .iter()
        .find(|d| d["id"] == usb_id)
        .expect("merged device keeps original id");
    assert_eq!(merged["capacity"], 1);
    assert_eq!(merged["display_name"], "Ops Phone");
    assert_eq!(merged["manual_selected"], true);
    assert_eq!(merged["automatic_allocation"], false);
    assert_eq!(merged["group_ids"], json!([grp_id]));
    assert_eq!(
        merged["transports"].as_array().expect("transports").len(),
        2
    );
}

#[tokio::test]
async fn uncertain_identity_confirmation_link_and_separate() {
    let app = setup_test_app().await;

    // Seed verified USB device
    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "USB-01".to_owned(),
        transport_type: AdbTransportKind::Usb,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel_8".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "USB-01",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-P8-001".to_owned()),
            android_id: Some("aid-p8-001".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_8".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: false,
            avd_name: None,
        },
    );
    let (_, body) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    let usb_id = body["data"]["devices"][0]["id"]
        .as_str()
        .expect("usb id")
        .to_owned();

    // Wi-Fi device with same model and missing hardware_serial/android_id -> waiting_identity_confirmation
    app.adb.set_devices(vec![
        DiscoveredAdbDevice {
            endpoint: "USB-01".to_owned(),
            transport_type: AdbTransportKind::Usb,
            auth_state: AdbAuthState::Authorized,
            model: Some("Pixel_8".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("1".to_owned()),
        },
        DiscoveredAdbDevice {
            endpoint: "192.168.1.99:5555".to_owned(),
            transport_type: AdbTransportKind::Wifi,
            auth_state: AdbAuthState::Authorized,
            model: Some("Pixel_8".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("2".to_owned()),
        },
    ]);
    app.adb.set_probe(
        "192.168.1.99:5555",
        DeviceIdentityProbe {
            hardware_serial: None,
            android_id: None,
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_8".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: false,
            avd_name: None,
        },
    );

    let (_, body) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    assert_eq!(body["data"]["pending_confirmation_count"], 1);
    let devices = body["data"]["devices"].as_array().expect("devices");
    assert_eq!(devices.len(), 2);
    let pending = devices
        .iter()
        .find(|d| d["identity_status"] == "waiting_identity_confirmation")
        .expect("pending device");
    let pending_id = pending["id"].as_str().expect("pending id").to_owned();
    assert_eq!(pending["pending_identity_of"], usb_id);

    // Actions must be blocked while identity is waiting confirmation
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{pending_id}/actions"),
        Some(json!({ "action": { "type": "home" } })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Link pending Wi-Fi device to existing USB device
    let (status, linked_body) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{pending_id}/confirm-identity"),
        Some(json!({ "action": "link", "target_device_id": usb_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(linked_body["data"]["id"], usb_id);
    assert_eq!(linked_body["data"]["capacity"], 1);
    assert_eq!(
        linked_body["data"]["transports"]
            .as_array()
            .expect("transports")
            .len(),
        2
    );

    // Now test "separate" confirmation path
    let mut devs = app.adb.state.lock().expect("lock").devices.clone();
    devs.push(DiscoveredAdbDevice {
        endpoint: "192.168.1.100:5555".to_owned(),
        transport_type: AdbTransportKind::Wifi,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel_8".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("3".to_owned()),
    });
    app.adb.set_devices(devs);
    app.adb.set_probe(
        "192.168.1.100:5555",
        DeviceIdentityProbe {
            hardware_serial: None,
            android_id: None,
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_8".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: false,
            avd_name: None,
        },
    );
    let (_, body) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    let sep_pending_id = body["data"]["devices"]
        .as_array()
        .expect("devices")
        .iter()
        .find(|d| d["identity_status"] == "waiting_identity_confirmation")
        .expect("second pending")["id"]
        .as_str()
        .expect("id")
        .to_owned();

    let (status, sep_body) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{sep_pending_id}/confirm-identity"),
        Some(json!({ "action": "separate" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sep_body["data"]["id"], sep_pending_id);
    assert_eq!(sep_body["data"]["identity_status"], "confirmed_separate");
    assert!(sep_body["data"]["pending_identity_of"].is_null());

    // Confirming again returns 409 Conflict
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{sep_pending_id}/confirm-identity"),
        Some(json!({ "action": "separate" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn allocation_policy_manual_vs_automatic_and_emulator_limits() {
    let app = setup_test_app().await;

    // Seed one physical phone and one emulator (both waiting by default)
    app.adb.set_devices(vec![
        DiscoveredAdbDevice {
            endpoint: "USB-A".to_owned(),
            transport_type: AdbTransportKind::Usb,
            auth_state: AdbAuthState::Authorized,
            model: Some("Pixel_6".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("1".to_owned()),
        },
        DiscoveredAdbDevice {
            endpoint: "emulator-5554".to_owned(),
            transport_type: AdbTransportKind::Emulator,
            auth_state: AdbAuthState::Authorized,
            model: Some("sdk_gphone64".to_owned()),
            product: None,
            device_name: None,
            transport_id: Some("2".to_owned()),
        },
    ]);
    app.adb.set_probe(
        "USB-A",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-A".to_owned()),
            android_id: Some("aid-a".to_owned()),
            is_emulator: false,
            ..Default::default()
        },
    );
    app.adb.set_probe(
        "emulator-5554",
        DeviceIdentityProbe {
            hardware_serial: Some("EMU-5554".to_owned()),
            android_id: None,
            is_emulator: true,
            avd_name: Some("Pixel_8_API_35".to_owned()),
            ..Default::default()
        },
    );
    let (_, disc) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    let devs = disc["data"]["devices"].as_array().expect("devices");
    let phone_id = devs
        .iter()
        .find(|d| d["hardware_serial"] == "HW-A")
        .expect("phone")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let emu_id = devs
        .iter()
        .find(|d| d["hardware_serial"] == "EMU-5554")
        .expect("emu")["id"]
        .as_str()
        .expect("id")
        .to_owned();

    // Default policy is manual
    let (status, pol) = send_json(&app.router, Method::GET, "/allocation-policy", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pol["data"]["mode"], "manual");

    // In manual mode, unselected devices stay unused
    let sel = app
        .service
        .select_eligible_device(&[], &[])
        .await
        .expect("select");
    assert!(sel.device.is_none());

    // Starting emulator is blocked in manual mode
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        "/emulators/Pixel_8_API_35/start",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Selecting only the phone in manual mode selects the phone and ignores emulator
    send_json(
        &app.router,
        Method::PUT,
        "/allocation-policy",
        Some(json!({
            "mode": "manual",
            "selected_device_ids": [phone_id],
        })),
    )
    .await;
    let sel = app
        .service
        .select_eligible_device(std::slice::from_ref(&emu_id), &[])
        .await
        .expect("select emu in manual");
    assert!(sel.device.is_none());
    let sel = app
        .service
        .select_eligible_device(&[], &[])
        .await
        .expect("select phone in manual");
    assert_eq!(sel.device.expect("phone").id, phone_id);

    // Switch to automatic mode with strict host limits
    send_json(
        &app.router,
        Method::PUT,
        "/allocation-policy",
        Some(json!({
            "mode": "automatic",
            "max_parallel_emulators": 1,
            "max_cpu_percent": 75.0,
            "min_free_memory_mb": 4096,
            "idle_emulator_release_seconds": 60,
            "selected_device_ids": [],
        })),
    )
    .await;
    send_json(
        &app.router,
        Method::PATCH,
        &format!("/devices/{emu_id}"),
        Some(json!({ "automatic_allocation": true })),
    )
    .await;

    // Exceed CPU limit -> blocked
    app.emu.set_capacity(HostCapacity {
        cpu_percent: 91.0,
        cpu_cores: 8,
        total_memory_mb: 16384,
        available_memory_mb: 8192,
        used_memory_mb: 8192,
        running_emulators: 0,
        source: "mock".to_owned(),
    });
    let sel = app
        .service
        .select_eligible_device(std::slice::from_ref(&emu_id), &[])
        .await
        .expect("select under high cpu");
    assert!(sel.device.is_none());
    assert!(sel.reason.contains("host_cpu_limit_exceeded"));
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        "/emulators/Pixel_8_API_35/start",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Exceed RAM limit -> blocked
    app.emu.set_capacity(HostCapacity {
        cpu_percent: 30.0,
        cpu_cores: 8,
        total_memory_mb: 16384,
        available_memory_mb: 1024,
        used_memory_mb: 15360,
        running_emulators: 0,
        source: "mock".to_owned(),
    });
    let sel = app
        .service
        .select_eligible_device(std::slice::from_ref(&emu_id), &[])
        .await
        .expect("select under low ram");
    assert!(sel.device.is_none());
    assert!(sel.reason.contains("host_memory_limit_exceeded"));

    // Within limits -> allowed!
    app.emu.set_capacity(HostCapacity {
        cpu_percent: 30.0,
        cpu_cores: 8,
        total_memory_mb: 16384,
        available_memory_mb: 8192,
        used_memory_mb: 8192,
        running_emulators: 0,
        source: "mock".to_owned(),
    });
    let sel = app
        .service
        .select_eligible_device(std::slice::from_ref(&emu_id), &[])
        .await
        .expect("select healthy");
    assert_eq!(sel.device.expect("emu").id, emu_id);

    let (status, start_body) = send_json(
        &app.router,
        Method::POST,
        "/emulators/Pixel_8_API_35/start",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(start_body["data"]["status"], "starting");
    assert_eq!(app.emu.started(), vec!["Pixel_8_API_35".to_owned()]);

    // Running emulator limit reached (1/1) -> second start blocked
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        "/emulators/Pixel_8_API_35/start",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Idle emulator release stops emulator when older than idle window and no active run
    let future = Utc::now() + Duration::seconds(120);
    let stopped = app
        .service
        .release_idle_emulators(future)
        .await
        .expect("release idle");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].avd_name, "Pixel_8_API_35");
    assert_eq!(app.emu.stopped(), vec!["Pixel_8_API_35".to_owned()]);

    // Stop endpoint works directly
    let (status, stop_body) = send_json(
        &app.router,
        Method::POST,
        "/emulators/Pixel_8_API_35/stop",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stop_body["data"]["stopped"], true);

    // List emulators & host capacity endpoints
    let (status, list_body) = send_json(&app.router, Method::GET, "/emulators", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_body["data"]["avds"].as_array().expect("avds").len(), 1);
    let (status, cap_body) = send_json(&app.router, Method::GET, "/host/capacity", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cap_body["data"]["source"], "mock");
}

#[tokio::test]
async fn overlapping_groups_crud_associations_wifi_actions_and_ios_stub() {
    let app = setup_test_app().await;

    // Seed authorized USB device
    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "USB-G1".to_owned(),
        transport_type: AdbTransportKind::Usb,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel_7".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "USB-G1",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-G1".to_owned()),
            android_id: Some("aid-g1".to_owned()),
            is_emulator: false,
            ..Default::default()
        },
    );
    let (_, disc) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    let dev_id = disc["data"]["devices"][0]["id"]
        .as_str()
        .expect("dev id")
        .to_owned();

    // Create two overlapping groups containing the SAME device
    let (status, g1) = send_json(
        &app.router,
        Method::POST,
        "/device-groups",
        Some(
            json!({ "name": "Smoke", "description": "Smoke suite", "member_device_ids": [dev_id] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let g1_id = g1["data"]["id"].as_str().expect("g1 id").to_owned();

    // Duplicate name returns 409
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        "/device-groups",
        Some(json!({ "name": "Smoke" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, g2) = send_json(
        &app.router,
        Method::POST,
        "/device-groups",
        Some(json!({ "name": "Nightly" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let g2_id = g2["data"]["id"].as_str().expect("g2 id").to_owned();

    let (status, g2_added) = send_json(
        &app.router,
        Method::POST,
        &format!("/device-groups/{g2_id}/members/{dev_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(g2_added["data"]["member_count"], 1);

    // Physical device capacity remains 1 even in 2 groups
    let (status, dev_body) = send_json(
        &app.router,
        Method::GET,
        &format!("/devices/{dev_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dev_body["data"]["capacity"], 1);
    assert_eq!(
        dev_body["data"]["group_ids"]
            .as_array()
            .expect("groups")
            .len(),
        2
    );

    // Insert run rows linked directly and via group to verify associations
    let sqlite = app.db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO runs (id, device_id, device_group_id, status, priority, trigger_source, input_payload_json, created_at, updated_at) VALUES (?, ?, NULL, 'queued', 100, 'api', '{}', ?, ?)",
    )
    .bind("run_direct_1")
    .bind(&dev_id)
    .bind(&now)
    .bind(&now)
    .execute(sqlite)
    .await
    .expect("insert direct run");
    sqlx::query(
        "INSERT INTO runs (id, device_id, device_group_id, status, priority, trigger_source, input_payload_json, created_at, updated_at) VALUES (?, NULL, ?, 'queued', 100, 'api', '{}', ?, ?)",
    )
    .bind("run_group_1")
    .bind(&g1_id)
    .bind(&now)
    .bind(&now)
    .execute(sqlite)
    .await
    .expect("insert group run");

    let (status, assoc_body) = send_json(
        &app.router,
        Method::GET,
        &format!("/devices/{dev_id}/associations"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        assoc_body["data"]["group_ids"]
            .as_array()
            .expect("group_ids")
            .len(),
        2
    );
    let task_ids: Vec<&str> = assoc_body["data"]["task_ids"]
        .as_array()
        .expect("task_ids")
        .iter()
        .map(|v| v.as_str().expect("str"))
        .collect();
    assert!(task_ids.contains(&"run_direct_1"));
    assert!(task_ids.contains(&"run_group_1"));

    let (status, g1_detail) = send_json(
        &app.router,
        Method::GET,
        &format!("/device-groups/{g1_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        g1_detail["data"]["associations"]["task_ids"],
        json!(["run_group_1"])
    );
    assert_eq!(
        g1_detail["data"]["members"]
            .as_array()
            .expect("members")
            .len(),
        1
    );

    // Patch, remove member, and delete group (physical device remains intact)
    let (status, patched) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/device-groups/{g2_id}"),
        Some(json!({ "name": "Nightly_V2", "is_active": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["data"]["name"], "Nightly_V2");
    assert_eq!(patched["data"]["is_active"], false);

    let (status, removed) = send_json(
        &app.router,
        Method::DELETE,
        &format!("/device-groups/{g2_id}/members/{dev_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["data"]["member_count"], 0);

    let (status, deleted) = send_json(
        &app.router,
        Method::DELETE,
        &format!("/device-groups/{g2_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["data"]["deleted"], true);

    let (status, _) = send_json(&app.router, Method::GET, "/device-groups", None).await;
    assert_eq!(status, StatusCode::OK);

    // Wi-Fi pair (with separate connect port) + connect + redaction check
    let secret_code = "987654";
    app.adb.set_pair_result(AdbPairResult {
        success: true,
        endpoint: "192.168.1.77:37001".to_owned(),
        connected_endpoint: None,
        message: "Successfully paired".to_owned(),
    });
    app.adb.set_connect_result(AdbConnectResult {
        success: true,
        endpoint: "192.168.1.77:5555".to_owned(),
        message: "connected to 192.168.1.77:5555".to_owned(),
    });
    let (status, pair_body) = send_json(
        &app.router,
        Method::POST,
        "/devices/pair-wifi",
        Some(json!({
            "host": "192.168.1.77",
            "pairing_port": 37001,
            "pairing_code": secret_code,
            "connect_port": 5555,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!pair_body.to_string().contains(secret_code));
    assert_eq!(
        pair_body["data"]["pair"]["connected_endpoint"],
        "192.168.1.77:5555"
    );
    assert_eq!(
        pair_body["data"]["connect"]["endpoint"],
        "192.168.1.77:5555"
    );

    let (status, conn_body) = send_json(
        &app.router,
        Method::POST,
        "/devices/connect-wifi",
        Some(json!({ "host": "192.168.1.77", "port": 5555 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(conn_body["data"]["success"], true);

    app.adb.set_pair_error(AdbError::CommandFailed {
        reason: "failed to pair".to_owned(),
    });
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        "/devices/pair-wifi",
        Some(json!({
            "host": "192.168.1.77",
            "pairing_port": 37001,
            "pairing_code": "111222",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);

    // Execute representative action taxonomy over HTTP
    for payload in [
        json!({ "action": { "type": "tap", "x": 100, "y": 200 } }),
        json!({ "action": { "type": "long_press", "x": 100, "y": 200, "duration_ms": 900 } }),
        json!({ "action": { "type": "double_tap", "x": 100, "y": 200 } }),
        json!({ "action": { "type": "swipe", "x1": 10, "y1": 20, "x2": 300, "y2": 400 } }),
        json!({ "action": { "type": "drag", "x1": 10, "y1": 20, "x2": 300, "y2": 400 } }),
        json!({ "action": { "type": "type_text", "text": "hello" } }),
        json!({ "action": { "type": "keyevent", "keycode": "KEYCODE_ENTER" } }),
        json!({ "action": { "type": "back" } }),
        json!({ "action": { "type": "home" } }),
        json!({ "action": { "type": "recents" } }),
        json!({ "action": { "type": "launch_app", "package_name": "com.asodya.demo" } }),
        json!({ "action": { "type": "stop_app", "package_name": "com.asodya.demo" } }),
        json!({ "action": { "type": "list_apps" } }),
        json!({ "action": { "type": "dump_hierarchy" } }),
        json!({ "action": { "type": "screen_capture" } }),
    ] {
        let (status, act_body) = send_json(
            &app.router,
            Method::POST,
            &format!("/devices/{dev_id}/actions"),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(act_body["data"]["output"]["success"], true);
    }
    let actions = app.adb.executed_actions();
    assert_eq!(
        actions
            .iter()
            .filter(|(_, name)| name != "dump_hierarchy")
            .count(),
        14
    );
    assert!(
        actions
            .iter()
            .filter(|(_, name)| name == "dump_hierarchy")
            .count()
            >= 1,
        "explicit and automatic dump_hierarchy calls recorded"
    );

    // Experimental iOS adapter status reports honest boundary
    let (status, ios_body) = send_json(&app.router, Method::GET, "/ios/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ios_body["data"]["enabled"], false);
    assert_eq!(ios_body["data"]["experimental"], true);
    assert_eq!(ios_body["data"]["required_for_android"], false);
    assert_eq!(ios_body["data"]["automation_verified"], false);
    assert_eq!(ios_body["data"]["status"], "disabled_experimental");
}

#[tokio::test]
async fn patch_device_group_description_omit_update_and_clear_to_null() {
    let app = setup_test_app().await;

    let (status, created) = send_json(
        &app.router,
        Method::POST,
        "/device-groups",
        Some(json!({ "name": "DescGroup", "description": "initial description" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let group_id = created["data"]["id"].as_str().expect("group id").to_owned();
    assert_eq!(created["data"]["description"], "initial description");

    // 1. Omitting description leaves it unchanged
    let (status, renamed) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/device-groups/{group_id}"),
        Some(json!({ "name": "DescGroup_Renamed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["data"]["name"], "DescGroup_Renamed");
    assert_eq!(renamed["data"]["description"], "initial description");

    // 2. Providing a string updates description
    let (status, updated) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/device-groups/{group_id}"),
        Some(json!({ "description": "updated description" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["description"], "updated description");

    // 3. Providing explicit null clears description to null in DB and response
    let (status, cleared) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/device-groups/{group_id}"),
        Some(json!({ "description": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        cleared["data"]["description"].is_null(),
        "expected cleared description to be null, got {}",
        cleared["data"]["description"]
    );

    let (status, fetched) = send_json(
        &app.router,
        Method::GET,
        &format!("/device-groups/{group_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(fetched["data"]["group"]["description"].is_null());
}

#[test]
fn resolve_avd_home_with_follows_precedence_order() {
    let all_env = |key: &str| -> Option<String> {
        match key {
            "ANDROID_AVD_HOME" => Some(" /custom/avd ".to_owned()),
            "AUTODROID_HOME" => Some("/opt/autodroid".to_owned()),
            "HOME" => Some("/home/tester".to_owned()),
            _ => None,
        }
    };
    assert_eq!(
        resolve_avd_home_with(all_env, |_| true),
        Some(std::path::PathBuf::from("/custom/avd"))
    );

    let without_android_avd_home = |key: &str| -> Option<String> {
        match key {
            "ANDROID_AVD_HOME" => Some("   ".to_owned()),
            "AUTODROID_HOME" => Some("/opt/autodroid".to_owned()),
            "HOME" => Some("/home/tester".to_owned()),
            _ => None,
        }
    };
    assert_eq!(
        resolve_avd_home_with(without_android_avd_home, |p: &Path| {
            p == Path::new("/opt/autodroid/avd")
                || p == Path::new("/home/tester/.local/share/autodroid/avd")
                || p == Path::new("/home/tester/.android/avd")
        }),
        Some(std::path::PathBuf::from("/opt/autodroid/avd"))
    );

    assert_eq!(
        resolve_avd_home_with(without_android_avd_home, |p: &Path| {
            p == Path::new("/home/tester/.local/share/autodroid/avd")
                || p == Path::new("/home/tester/.android/avd")
        }),
        Some(std::path::PathBuf::from(
            "/home/tester/.local/share/autodroid/avd"
        ))
    );

    assert_eq!(
        resolve_avd_home_with(without_android_avd_home, |p: &Path| {
            p == Path::new("/home/tester/.android/avd")
        }),
        Some(std::path::PathBuf::from("/home/tester/.android/avd"))
    );

    assert_eq!(resolve_avd_home_with(without_android_avd_home, |_| false), None);
}

#[tokio::test]
async fn release_idle_emulators_uses_true_activity_ignoring_recent_last_seen_at() {
    let app = setup_test_app().await;
    let now = Utc::now();

    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "emulator-5554".to_owned(),
        transport_type: AdbTransportKind::Emulator,
        auth_state: AdbAuthState::Authorized,
        model: Some("sdk_gphone64_x86_64".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "emulator-5554",
        DeviceIdentityProbe {
            hardware_serial: Some("EMULATOR5554".to_owned()),
            android_id: Some("1122334455667788".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("sdk_gphone64_x86_64".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: true,
            avd_name: Some("Pixel_8_API_35".to_owned()),
        },
    );

    let disc = app.service.discover_devices(None).await.expect("discover");
    let emu_id = disc.devices[0].id.clone();

    send_json(
        &app.router,
        Method::PUT,
        "/allocation-policy",
        Some(json!({ "idle_emulator_release_seconds": 60 })),
    )
    .await;

    let DbPool::Sqlite(pool) = &app.db else {
        panic!("expected sqlite");
    };
    let fresh_seen = (now - Duration::seconds(1)).to_rfc3339();
    let stale_activity = (now - Duration::seconds(120)).to_rfc3339();

    sqlx::query("UPDATE devices SET last_seen_at = ?, created_at = ? WHERE id = ?")
        .bind(&fresh_seen)
        .bind(&stale_activity)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("update device timestamps");
    sqlx::query("UPDATE device_transports SET last_connected_at = ? WHERE device_id = ?")
        .bind(&stale_activity)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("update transport timestamp");

    let stopped = app
        .service
        .release_idle_emulators(now)
        .await
        .expect("release idle");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].avd_name, "Pixel_8_API_35");
    assert_eq!(app.emu.stopped(), vec!["Pixel_8_API_35".to_owned()]);
}

#[tokio::test]
async fn release_idle_emulators_keeps_emulator_with_recent_run_observation_or_active_run() {
    let app = setup_test_app().await;
    let now = Utc::now();

    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "emulator-5554".to_owned(),
        transport_type: AdbTransportKind::Emulator,
        auth_state: AdbAuthState::Authorized,
        model: Some("sdk_gphone64_x86_64".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "emulator-5554",
        DeviceIdentityProbe {
            hardware_serial: Some("EMULATOR5554".to_owned()),
            android_id: Some("1122334455667788".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("sdk_gphone64_x86_64".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: true,
            avd_name: Some("Pixel_8_API_35".to_owned()),
        },
    );

    let disc = app.service.discover_devices(None).await.expect("discover");
    let emu_id = disc.devices[0].id.clone();

    send_json(
        &app.router,
        Method::PUT,
        "/allocation-policy",
        Some(json!({ "idle_emulator_release_seconds": 60 })),
    )
    .await;

    let DbPool::Sqlite(pool) = &app.db else {
        panic!("expected sqlite");
    };
    let stale_ts = (now - Duration::seconds(300)).to_rfc3339();
    let recent_ts = (now - Duration::seconds(10)).to_rfc3339();

    sqlx::query("UPDATE devices SET created_at = ? WHERE id = ?")
        .bind(&stale_ts)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("update device");
    sqlx::query("UPDATE device_transports SET last_connected_at = ? WHERE device_id = ?")
        .bind(&stale_ts)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("update transport");

    // 1. Recent completed run prevents release
    sqlx::query(
        "INSERT INTO runs (id, device_id, status, finished_at, created_at, updated_at) VALUES (?, ?, 'completed', ?, ?, ?)",
    )
    .bind("run-recent-1")
    .bind(&emu_id)
    .bind(&recent_ts)
    .bind(&stale_ts)
    .bind(&recent_ts)
    .execute(pool)
    .await
    .expect("insert recent run");

    let stopped = app
        .service
        .release_idle_emulators(now)
        .await
        .expect("release check 1");
    assert!(stopped.is_empty());
    assert!(app.emu.stopped().is_empty());

    // 2. Make the run stale, insert a recent action_observations row -> still kept
    sqlx::query("UPDATE runs SET finished_at = ?, updated_at = ? WHERE id = 'run-recent-1'")
        .bind(&stale_ts)
        .bind(&stale_ts)
        .execute(pool)
        .await
        .expect("age run");
    sqlx::query(
        "INSERT INTO action_observations (id, device_id, package_name, action_type, outcome_kind, observed_at, created_at) VALUES (?, ?, 'com.asodya.test', 'tap', 'expected', ?, ?)",
    )
    .bind("obs-recent-1")
    .bind(&emu_id)
    .bind(&recent_ts)
    .bind(&recent_ts)
    .execute(pool)
    .await
    .expect("insert recent observation");

    let stopped = app
        .service
        .release_idle_emulators(now)
        .await
        .expect("release check 2");
    assert!(stopped.is_empty());
    assert!(app.emu.stopped().is_empty());

    // 3. Age the observation and add an active run -> still kept
    sqlx::query("UPDATE action_observations SET observed_at = ? WHERE id = 'obs-recent-1'")
        .bind(&stale_ts)
        .execute(pool)
        .await
        .expect("age observation");
    sqlx::query(
        "INSERT INTO runs (id, device_id, status, created_at, updated_at) VALUES (?, ?, 'running', ?, ?)",
    )
    .bind("run-active-1")
    .bind(&emu_id)
    .bind(&stale_ts)
    .bind(&stale_ts)
    .execute(pool)
    .await
    .expect("insert active run");

    let stopped = app
        .service
        .release_idle_emulators(now)
        .await
        .expect("release check 3");
    assert!(stopped.is_empty());
    assert!(app.emu.stopped().is_empty());
}

#[tokio::test]
async fn shutdown_managed_emulators_stops_all_running_avds() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("shutdown_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let adb = MockAdbClient::new();
    let emu = MockEmulatorManager::new(
        HostCapacity {
            cpu_percent: 25.0,
            cpu_cores: 8,
            total_memory_mb: 16384,
            available_memory_mb: 8192,
            used_memory_mb: 8192,
            running_emulators: 2,
            source: "mock".to_owned(),
        },
        vec![
            AvdInfo {
                name: "Pixel_8_API_35".to_owned(),
                is_running: true,
                running_serial: Some("emulator-5554".to_owned()),
            },
            AvdInfo {
                name: "Pixel_7_API_34".to_owned(),
                is_running: true,
                running_serial: Some("emulator-5556".to_owned()),
            },
            AvdInfo {
                name: "Pixel_Idle_Offline".to_owned(),
                is_running: false,
                running_serial: None,
            },
        ],
    );
    let service = DeviceService::with_adapters(
        db.clone(),
        Arc::new(adb),
        Arc::new(emu.clone()),
        Arc::new(ExperimentalIosStub::new()),
    );

    let results = service.shutdown_managed_emulators().await;
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.stopped));
    assert_eq!(
        emu.stopped(),
        vec!["Pixel_8_API_35".to_owned(), "Pixel_7_API_34".to_owned()]
    );
    db.close().await;
}

#[tokio::test]
async fn discover_devices_preserves_last_connected_at_when_already_authorized() {
    let app = setup_test_app().await;

    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "emulator-5554".to_owned(),
        transport_type: AdbTransportKind::Emulator,
        auth_state: AdbAuthState::Authorized,
        model: Some("sdk_gphone64_x86_64".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "emulator-5554",
        DeviceIdentityProbe {
            hardware_serial: Some("EMULATOR5554".to_owned()),
            android_id: Some("1122334455667788".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("sdk_gphone64_x86_64".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: true,
            avd_name: Some("Pixel_8_API_35".to_owned()),
        },
    );

    let first = app.service.discover_devices(None).await.expect("discover 1");
    let emu_id = first.devices[0].id.clone();

    send_json(
        &app.router,
        Method::PUT,
        "/allocation-policy",
        Some(json!({ "idle_emulator_release_seconds": 60 })),
    )
    .await;

    let stale_ts =
        (Utc::now() - Duration::seconds(120)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let DbPool::Sqlite(pool) = &app.db else {
        panic!("expected sqlite");
    };
    sqlx::query("UPDATE devices SET created_at = ? WHERE id = ?")
        .bind(&stale_ts)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("backdate created_at");
    sqlx::query("UPDATE device_transports SET last_connected_at = ? WHERE device_id = ?")
        .bind(&stale_ts)
        .bind(&emu_id)
        .execute(pool)
        .await
        .expect("backdate last_connected_at");

    // Second discovery poll on already-authorized transport must not refresh last_connected_at.
    let second = app.service.discover_devices(None).await.expect("discover 2");
    assert_eq!(
        second.devices[0].transports[0].last_connected_at.as_deref(),
        Some(stale_ts.as_str())
    );

    // release_idle_emulators must now stop the emulator despite the fresh discovery poll.
    let stopped = app
        .service
        .release_idle_emulators(Utc::now())
        .await
        .expect("release idle");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].avd_name, "Pixel_8_API_35");
    assert_eq!(app.emu.stopped(), vec!["Pixel_8_API_35".to_owned()]);
}

#[tokio::test]
async fn clear_text_keycombination_and_push_file_action_classification() {
    let app = setup_test_app().await;

    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: "USB-ACT-01".to_owned(),
        transport_type: AdbTransportKind::Usb,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel_8".to_owned()),
        product: None,
        device_name: None,
        transport_id: Some("1".to_owned()),
    }]);
    app.adb.set_probe(
        "USB-ACT-01",
        DeviceIdentityProbe {
            hardware_serial: Some("HW-ACT-01".to_owned()),
            android_id: Some("aid-act-01".to_owned()),
            manufacturer: Some("Google".to_owned()),
            model: Some("Pixel_8".to_owned()),
            android_version: Some("15".to_owned()),
            sdk_int: Some(35),
            is_emulator: false,
            avd_name: None,
        },
    );

    let (_, disc) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    let dev_id = disc["data"]["devices"][0]["id"]
        .as_str()
        .expect("device id")
        .to_owned();

    // 1. push_file is non-interactive: must NOT trigger dump_hierarchy before or after.
    let (status, push_res) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{dev_id}/actions"),
        Some(json!({
            "action": {
                "type": "push_file",
                "local_path": "/tmp/sample.jpg",
                "remote_path": "/sdcard/Download/sample.jpg",
                "scan_media": true
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(push_res["data"]["output"]["action"], "push_file");
    assert_eq!(
        app.adb.executed_actions(),
        vec![("USB-ACT-01".to_owned(), "push_file".to_owned())]
    );

    // 2. clear_text is interactive: triggers dump_hierarchy before and after.
    let (status, clear_res) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{dev_id}/actions"),
        Some(json!({ "action": { "type": "clear_text" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(clear_res["data"]["output"]["action"], "clear_text");
    let actions = app.adb.executed_actions();
    assert_eq!(
        &actions[1..],
        &[
            ("USB-ACT-01".to_owned(), "dump_hierarchy".to_owned()),
            ("USB-ACT-01".to_owned(), "clear_text".to_owned()),
            ("USB-ACT-01".to_owned(), "dump_hierarchy".to_owned()),
        ]
    );

    // 3. keycombination is interactive: triggers dump_hierarchy before and after.
    let (status, combo_res) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{dev_id}/actions"),
        Some(json!({
            "action": {
                "type": "keycombination",
                "keycodes": ["113", "29"]
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(combo_res["data"]["output"]["action"], "keycombination");
    let actions = app.adb.executed_actions();
    assert_eq!(
        &actions[4..],
        &[
            ("USB-ACT-01".to_owned(), "dump_hierarchy".to_owned()),
            ("USB-ACT-01".to_owned(), "keycombination".to_owned()),
            ("USB-ACT-01".to_owned(), "dump_hierarchy".to_owned()),
        ]
    );
}

#[tokio::test]
async fn registered_browser_profile_is_one_unselected_cdp_target_after_discovery() {
    let app = setup_devices(true).await;
    let (status, body) = send_json(
        &app.router,
        Method::POST,
        "/devices/browser-profiles",
        Some(json!({"display_name":"Fixture Chromium"})),
    )
    .await;
    assert!(status.is_success(), "registration failed: {body}");
    let profile = &body["data"];
    let id = profile["id"].as_str().expect("profile id");
    assert_eq!(profile["platform"], "browser");
    assert_eq!(profile["manual_selected"], false);
    assert_eq!(profile["automatic_allocation"], false);
    assert_eq!(profile["transports"][0]["transport_type"], "cdp");

    let (status, _) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/devices/{id}"),
        Some(json!({"manual_selected":true})),
    )
    .await;
    assert!(status.is_success());
    let (status, _) = send_json(&app.router, Method::POST, "/devices/discover", None).await;
    assert!(status.is_success());
    let (_, list) = send_json(&app.router, Method::GET, "/devices", None).await;
    let matches: Vec<_> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["id"] == id)
        .collect();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["manual_selected"], true);
    assert_eq!(matches[0]["state"], "authorized");
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_queue_resumes_a_previously_blocked_click() {
    assert_browser_queue_gate(BrowserGateScenario::BeforeClick).await;
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_queue_preserves_a_click_sent_before_sign_in() {
    assert_browser_queue_gate(BrowserGateScenario::AfterClick).await;
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_queue_stops_for_an_unfamiliar_dialog() {
    assert_browser_queue_gate(BrowserGateScenario::Decision).await;
}

#[derive(Clone, Copy, PartialEq)]
enum BrowserGateScenario {
    BeforeClick,
    AfterClick,
    Decision,
}

async fn assert_browser_queue_gate(scenario: BrowserGateScenario) {
    use autodroid::domain::services::queue::QueueService;
    use autodroid::domain::tasks::{DispatcherConfig, DispatcherTask};
    use axum::{response::Html, routing::get};
    use std::sync::atomic::{AtomicBool, Ordering};

    let app = setup_devices(true).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let completed_by_user = Arc::new(AtomicBool::new(false));
    let flag = completed_by_user.clone();
    let site = axum::Router::new()
        .route(
            "/",
            get(move || async move {
                let gate = match scenario {
                    BrowserGateScenario::Decision => {
                        "<dialog open>Choose your contact preference</dialog>"
                    }
                    BrowserGateScenario::BeforeClick => "<input type='password'>",
                    BrowserGateScenario::AfterClick => "",
                };
                Html(format!(
                    "{gate}{}",
                    include_str!("fixtures/browser_queue_gate.html")
                ))
            }),
        )
        .route(
            "/operator-completed",
            get(move || {
                let ok = flag.load(Ordering::SeqCst);
                async move { axum::Json(ok) }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let (_, profile) = send_json(
        &app.router,
        Method::POST,
        "/devices/browser-profiles",
        Some(json!({"display_name":"Queue fixture"})),
    )
    .await;
    let id = profile["data"]["id"].as_str().expect("registered profile");
    let (status, _) = send_json(
        &app.router,
        Method::PATCH,
        &format!("/devices/{id}"),
        Some(json!({"manual_selected":true})),
    )
    .await;
    assert!(status.is_success());
    let (_, landing) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{id}/browser-actions"),
        Some(json!({"action_type":"navigate","params":{"url":origin}})),
    )
    .await;
    assert_eq!(
        landing["data"]["screen"]["package_name"], origin,
        "{landing}"
    );
    let (status, flow) = send_json(
        &app.router,
        Method::POST,
        "/flows",
        Some(json!({"name":"Submit fixture","package_name":origin,
            "steps":[{"name":"Submit","action_type":"click_selector","selector":{"css":"#submit"}}]})),
    )
    .await;
    assert!(status.is_success(), "{flow}");
    let (status, run) = send_json(
        &app.router,
        Method::POST,
        "/runs",
        Some(json!({"flow_id":flow["data"]["id"],"device_id":id})),
    )
    .await;
    assert!(status.is_success(), "{run}");
    let run_id = run["data"]["id"].as_str().expect("run id");
    let dispatcher = DispatcherTask::new(
        app.service.clone(),
        QueueService::new(app.db.clone()).with_devices(app.service.clone()),
        DispatcherConfig {
            auto_discover: false,
            ..Default::default()
        },
    );
    dispatcher.run_once().await;
    dispatcher.wait_active_workers().await;
    let (_, detail) = send_json(&app.router, Method::GET, &format!("/runs/{run_id}"), None).await;
    let expected = if scenario == BrowserGateScenario::Decision {
        "waiting_for_decision"
    } else {
        "waiting_for_sign_in"
    };
    assert_eq!(detail["data"]["status"], expected, "{detail}");
    if scenario != BrowserGateScenario::Decision {
        let path = format!("/runs/{run_id}/resume");
        let (status, _) = send_json(&app.router, Method::POST, &path, Some(json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = send_json(
            &app.router,
            Method::POST,
            &path,
            Some(json!({"sign_in_detected":false,"observed_screen":{}})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "live verification wins over stale input"
        );
        // The fixture stands in for a person finishing the mock page's sign-in.
        completed_by_user.store(true, Ordering::SeqCst);
        let actions = format!("/devices/{id}/browser-actions");
        let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let (_, result) = send_json(
                    &app.router,
                    Method::POST,
                    &actions,
                    Some(json!({"action_type":"dump_dom"})),
                )
                .await;
                if result["data"]["screen"]["metadata"]["gate"].is_null() {
                    break result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap();
        // Clearing the DOM prompt does not release the human reservation.
        let (status, _) = send_json(
            &app.router,
            Method::POST,
            &actions,
            Some(json!({"action_type":"click_selector","selector":{"css":"#submit"}})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let clicks_before = if scenario == BrowserGateScenario::BeforeClick {
            "Submissions: 0"
        } else {
            "Submissions: 1"
        };
        assert!(
            observed["data"]["screen"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["text"] == clicks_before),
            "{observed}"
        );
        let (status, result) = send_json(&app.router, Method::POST, &path, Some(json!({}))).await;
        assert!(status.is_success(), "{result}");
        dispatcher.run_once().await;
        dispatcher.wait_active_workers().await;
        let (_, detail) =
            send_json(&app.router, Method::GET, &format!("/runs/{run_id}"), None).await;
        assert_eq!(detail["data"]["status"], "completed", "{detail}");
        let (_, result) = send_json(
            &app.router,
            Method::POST,
            &actions,
            Some(json!({"action_type":"dump_dom"})),
        )
        .await;
        assert!(
            result["data"]["screen"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["text"] == "Submissions: 1"),
            "{result}"
        );
    }
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{id}/stop-browser"),
        None,
    )
    .await;
    assert!(status.is_success());
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_flow_continues_on_the_declared_origin_after_redirect() {
    use axum::{
        response::{Html, Redirect},
        routing::get,
    };
    let app = setup_devices(true).await;
    let landing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let entry = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let landing_origin = format!("http://{}", landing.local_addr().unwrap());
    let entry_origin = format!("http://{}", entry.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/form",
        get(|| async { Html(include_str!("fixtures/browser_external_flow.html")) }),
    );
    tokio::spawn(async move { axum::serve(landing, router).await.unwrap() });
    let target_url = format!("{landing_origin}/form");
    let router = axum::Router::new()
        .route("/", get(|| async { Html("<title>Board</title>") }))
        .route(
            "/vacancy",
            get(move || async move { Redirect::temporary(&target_url) }),
        );
    tokio::spawn(async move { axum::serve(entry, router).await.unwrap() });
    let (_, profile) = send_json(
        &app.router,
        Method::POST,
        "/devices/browser-profiles",
        Some(json!({"display_name":"Fixture flow"})),
    )
    .await;
    let id = profile["data"]["id"].as_str().unwrap();
    let exact = "  São Paulo ภาษาไทย 𠀋  ";
    let (status,flow) = send_json(&app.router,Method::POST,"/flows",Some(json!({
        "name":"Open external form","package_name":entry_origin,
        "steps":[
            {"name":"Open listing","action_type":"navigate","params":{"url":format!("{entry_origin}/vacancy")}},
            {"name":"Fill external application","action_type":"fill_text","selector":{"css":"#name"},
             "params":{"expected_origin":landing_origin,"text":exact}},
            {"name":"Continue on external site","action_type":"click_selector","selector":{"css":"#done"},
             "params":{"expected_origin":landing_origin}}
        ]
    }))).await;
    assert!(status.is_success(), "{flow}");
    let flow_id = flow["data"]["id"].as_str().unwrap();
    let (_, result) = send_json(
        &app.router,
        Method::POST,
        &format!("/flows/{flow_id}/execute"),
        Some(json!({"device_id":id})),
    )
    .await;
    assert_eq!(result["data"]["status"], "completed", "{result}");
    let (_, snapshot) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{id}/browser-actions"),
        Some(json!({"action_type":"dump_dom"})),
    )
    .await;
    assert_eq!(snapshot["data"]["screen"]["package_name"], landing_origin);
    let expected_echo = json!(exact).to_string();
    assert!(
        snapshot["data"]["screen"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["text"].as_str() == Some(expected_echo.as_str()))
    );
    let (status,decision) = send_json(&app.router,Method::POST,&format!("/devices/{id}/browser-actions"),Some(json!({"action_type":"click_selector","selector":{"css":"#submit-screening"},"params":{"expected_origin":landing_origin}}))).await;
    assert!(status.is_success(), "{decision}");
    assert_eq!(decision["message"]["code"], "waiting_for_decision");
    let metadata = &decision["data"]["screen"]["metadata"];
    assert_eq!(metadata["question"], "Work permit?");
    assert_eq!(metadata["options"], json!(["Yes", "No"]));
    let (status, _) = send_json(
        &app.router,
        Method::POST,
        &format!("/devices/{id}/stop-browser"),
        None,
    )
    .await;
    assert!(status.is_success());
}
