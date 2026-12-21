use super::*;
use axum::extract::ConnectInfo;
use std::net::SocketAddr;

async fn request(
    app: &TestApp,
    method: Method,
    uri: &str,
    owner: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45678))))
        .header("content-type", "application/json");
    if let Some(owner) = owner {
        req = req.header("x-uuid", owner);
    }
    let req = req
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let response = app.router.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn data(app: &TestApp, method: Method, uri: &str, body: Option<Value>) -> Value {
    let (status, response) = request(app, method, uri, None, body).await;
    assert!(status.is_success(), "{uri} {status}: {response}");
    let doc: Value = serde_json::from_str(&response).unwrap();
    assert!(doc["message"]["code"].is_string());
    doc["data"].clone()
}

const SECRET: &str = "sensitive-form-value-42-never-persist";

async fn lifecycle(
    app: &TestApp,
    device: &str,
    action: Value,
    platform: &str,
    action_type: &str,
    snapshot: &str,
) {
    let run = data(app, Method::POST, "/runs/external", Some(json!({"device_id":device, "trigger_source":"test-driver","input_payload":{"batch":4},"metadata":{"build":"fixture"}}))).await;
    let id = run["run_id"].as_str().expect("explicit run ID");
    assert_eq!(run["status"], "running");
    assert_eq!(run["trigger_source"], "test-driver");
    let list = data(app, Method::GET, "/runs", None).await;
    assert!(list.as_array().unwrap().iter().any(|r| r["id"] == id));
    let mut body = action;
    body["run_id"] = json!(id);
    body["step_name"] = json!("fill field");
    body["metadata"] = json!({"caller_note":SECRET});
    body["redact_input"] = json!(true);
    let path = format!("/devices/{device}/actions");
    let (wrong, _) = request(
        app,
        Method::POST,
        &path,
        Some("another-owner"),
        Some(body.clone()),
    )
    .await;
    assert!(wrong.is_client_error());
    let response = data(app, Method::POST, &path, Some(body.clone())).await;
    let step = response["step_id"].as_str().expect("correlated step");
    assert_eq!(response["run_id"], id);
    let actions_uri = format!("/telemetry/actions?run_id={id}&success=true&platform={platform}");
    let rows = data(app, Method::GET, &actions_uri, None).await;
    let rows = rows["actions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["run_id"], id);
    assert_eq!(row["device_id"], device);
    assert_eq!(row["step_name"], "fill field");
    assert_eq!(row["action_type"], action_type);
    assert_eq!(row["platform"], platform);
    assert_eq!(row["snapshot_mode"], snapshot);
    assert!(row["transport_type"].is_string());
    assert!(row["duration_ms"].as_i64().unwrap() >= 0);
    assert!(row["observation_id"].is_string());
    assert!(row["started_at"].is_string() && row["finished_at"].is_string());
    assert!(!row.to_string().contains(SECRET));
    let event=data(app, Method::POST,&format!("/runs/{id}/events"), Some(json!({"run_step_id":step,"event_type":"milestone","severity":"info","message":"Checkpoint reached","payload":{"checkpoint":2}}))).await;
    assert_eq!(event["run_step_id"], step);
    let complete = data(
        app,
        Method::POST,
        &format!("/runs/{id}/complete"),
        Some(json!({"status":"completed","result":{"visited":1}})),
    )
    .await;
    assert_eq!(complete["status"], "completed");
    assert!(complete["finished_at"].is_string());
    let (closed, _) = request(app, Method::POST, &path, None, Some(body)).await;
    assert!(closed.is_client_error());
    let export = format!("/telemetry/export.ndjson?run_id={id}&platform={platform}");
    let (status, text) = request(app, Method::GET, &export, None, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains(SECRET), "private value in export");
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for kind in ["run", "step", "event", "observation"] {
        assert!(
            records.iter().any(|r| r["type"] == kind),
            "missing {kind}: {text}"
        );
    }
    let (status, other) = request(app, Method::GET, &export, Some("another-owner"), None).await;
    assert!(status.is_client_error() || (status.is_success() && other.is_empty()));
    let summary = data(
        app,
        Method::GET,
        &format!("/telemetry/summary?run_id={id}"),
        None,
    )
    .await;
    let group = &summary["groups"][0];
    assert_eq!(group["platform"], platform);
    assert_eq!(group["action_type"], action_type);
    assert_eq!(group["total_count"], 1);
    assert_eq!(group["success_rate"].as_f64(), Some(1.0));
    let steps = data(app, Method::GET, &format!("/runs/{id}/steps"), None).await;
    assert!(!steps.to_string().contains(SECRET));
    if let Some(db) = app.db.as_sqlite() {
        // Inspect persisted columns, including the screen graph. The export can omit columns.
        for table in [
            "run_steps",
            "action_observations",
            "recorded_transitions",
            "recorded_screens",
        ] {
            let columns: Vec<String> =
                sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
                    .fetch_all(db)
                    .await
                    .unwrap();
            let checks = columns
                .iter()
                .map(|c| format!("instr(CAST({c} AS TEXT), ?1)>0"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let count: i64 =
                sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE {checks}"))
                    .bind(SECRET)
                    .fetch_one(db)
                    .await
                    .unwrap();
            assert_eq!(count, 0, "private data in {table}");
        }
    }
}

async fn android_case(app: &TestApp) {
    let unique = uuid::Uuid::new_v4().to_string();
    let serial = unique.as_str();
    app.adb.set_devices(vec![DiscoveredAdbDevice {
        endpoint: serial.into(),
        transport_type: AdbTransportKind::Usb,
        auth_state: AdbAuthState::Authorized,
        model: Some("Pixel".into()),
        product: None,
        device_name: None,
        transport_id: Some("1".into()),
    }]);
    app.adb.set_probe(
        serial,
        DeviceIdentityProbe {
            hardware_serial: Some(serial.into()),
            android_id: Some(unique.clone()),
            manufacturer: None,
            model: Some("Pixel".into()),
            android_version: None,
            sdk_int: None,
            is_emulator: false,
            avd_name: None,
        },
    );
    let discovery = data(app, Method::POST, "/devices/discover", None).await;
    let rows = discovery["devices"].as_array().unwrap();
    let device = rows
        .iter()
        .find(|d| {
            d["transports"]
                .as_array()
                .is_some_and(|ts| ts.iter().any(|t| t["endpoint"] == serial))
        })
        .expect("discovered fixture device")["id"]
        .as_str()
        .unwrap();
    let screen = json!({"package_name":"example.app","title":SECRET,"metadata":{"field":SECRET},"elements":[]});
    let action = json!({"action":{"type":"type_text","text":SECRET},"package_name":"example.app","selector":{"text":SECRET},"from_screen":screen,"to_screen":screen});
    lifecycle(
        app,
        device,
        action,
        "android",
        "type_text",
        "caller_supplied",
    )
    .await;
    let legacy = data(
        app,
        Method::POST,
        &format!("/devices/{device}/actions"),
        Some(json!({"action":{"type":"back"}})),
    )
    .await;
    assert!(legacy["output"]["success"].as_bool().unwrap());
    assert!(legacy.get("run_id").is_none());
    let rows = data(
        app,
        Method::GET,
        &format!("/telemetry/actions?device_id={device}"),
        None,
    )
    .await;
    assert_eq!(rows["actions"].as_array().unwrap().len(), 1);
    // Metadata can also be a scalar JSON value. Round-trip it without stringifying it twice.
    let safe_run = data(
        app,
        Method::POST,
        "/runs/external",
        Some(json!({"device_id":device})),
    )
    .await;
    let safe_id = safe_run["run_id"].as_str().unwrap();
    data(
        app,
        Method::POST,
        &format!("/devices/{device}/actions"),
        Some(json!({
            "run_id":safe_id,"action":{"type":"back"},"metadata":"manually reviewed"
        })),
    )
    .await;
    let observed = data(
        app,
        Method::GET,
        &format!("/telemetry/actions?run_id={safe_id}"),
        None,
    )
    .await;
    assert_eq!(observed["actions"][0]["metadata"], "manually reviewed");
    data(
        app,
        Method::POST,
        &format!("/runs/{safe_id}/complete"),
        Some(json!({})),
    )
    .await;

    app.adb.state.lock().unwrap().reject_type_text = true;
    let run = data(
        app,
        Method::POST,
        "/runs/external",
        Some(json!({"device_id":device})),
    )
    .await;
    let id = run["run_id"].as_str().unwrap();
    let (status,error)=request(app,Method::POST,&format!("/devices/{device}/actions"),None,
        Some(json!({"run_id":id,"action":{"type":"type_text","text":SECRET},"redact_input":true,"from_screen":screen}))).await;
    assert!(!status.is_success());
    assert!(!error.contains(SECRET));
    let failed = data(
        app,
        Method::GET,
        &format!("/telemetry/actions?run_id={id}&success=false"),
        None,
    )
    .await;
    assert_eq!(failed["actions"].as_array().unwrap().len(), 1);
    assert_eq!(failed["actions"][0]["status"], "failed");
    assert!(failed["actions"][0]["error_code"].is_string());
    assert!(!failed.to_string().contains(SECRET));
    data(
        app,
        Method::POST,
        &format!("/runs/{id}/complete"),
        Some(json!({"status":"failed","error_code":"adapter_error"})),
    )
    .await;
    let (status, export) = request(
        app,
        Method::GET,
        &format!("/telemetry/export.ndjson?run_id={id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!export.contains(SECRET));
}

#[tokio::test]
async fn external_android_trace_redacts_sensitive_input() {
    android_case(&setup_test_app().await).await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL instance on AUTODROID_TEST_PG_PORT"]
async fn external_android_trace_on_postgres() {
    let port = std::env::var("AUTODROID_TEST_PG_PORT")
        .expect("test database port")
        .parse()
        .unwrap();
    android_case(&setup_devices_with_pg(false, Some(port)).await).await;
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_external_trace_redacts_sensitive_input() {
    use axum::{Router, response::Html, routing::get};
    let app = setup_devices(true).await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let site=Router::new().route("/",get(||async { Html("<title>Form</title><input id='value' aria-label='Value' oninput='document.title=this.value'>") }));
    let server = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    let profile = data(
        &app,
        Method::POST,
        "/devices/browser-profiles",
        Some(json!({"display_name":"test-browser"})),
    )
    .await;
    let device = profile["id"].as_str().unwrap();
    data(
        &app,
        Method::POST,
        &format!("/devices/{device}/browser-actions"),
        Some(json!({"action_type":"navigate","params":{"url":origin}})),
    )
    .await;
    lifecycle(
        &app,
        device,
        json!({"action_type":"fill_text","selector":{"css":"#value"},"params":{"text":SECRET}}),
        "browser_cdp",
        "fill_text",
        "full",
    )
    .await;
    data(
        &app,
        Method::POST,
        &format!("/devices/{device}/stop-browser"),
        None,
    )
    .await;
    server.abort();
}
