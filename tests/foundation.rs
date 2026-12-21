use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::DateTime;
use futures_util::StreamExt;
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use autodroid::core::logs::{LogHub, Redactor};
use autodroid::core::settings::{ServiceKind, Settings, SettingsError, StorageConfig};
use autodroid::dal::{DbError, DbPool, RemoteClients, RemoteError};
use autodroid::domain::SystemService;
use autodroid::presentation::api::{AppState, build_router};

const EXPECTED_TABLES: [&str; 25] = [
    "devices",
    "device_transports",
    "device_groups",
    "device_group_members",
    "allocation_policy",
    "recorded_screens",
    "recorded_transitions",
    "saved_flows",
    "shared_steps",
    "flow_steps",
    "flow_inputs",
    "input_sets",
    "runs",
    "run_steps",
    "run_events",
    "pending_decisions",
    "feedback_submissions",
    "cloud_enrollment",
    "cloud_engines",
    "cloud_engine_devices",
    "cloud_engine_groups",
    "cloud_engine_runs",
    "cloud_engine_decisions",
    "cloud_commands",
    "cloud_engine_stats",
];

fn ephemeral_closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("read local addr").port()
}

async fn read_json_body(response: axum::response::Response) -> Value {
    let mut stream = response.into_body().into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.expect("read response body chunk");
        buf.extend_from_slice(&bytes);
    }
    serde_json::from_slice(&buf).expect("valid JSON response body")
}

async fn read_sse_until(response: axum::response::Response, needle: &str) -> String {
    let mut stream = response.into_body().into_data_stream();
    let mut collected = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

    loop {
        let next = tokio::time::timeout_at(deadline, stream.next()).await;
        match next {
            Ok(Some(Ok(bytes))) => {
                collected.push_str(&String::from_utf8_lossy(&bytes));
                if collected.contains(needle) {
                    return collected;
                }
            }
            Ok(Some(Err(err))) => panic!("SSE stream error: {err}"),
            Ok(None) => panic!("SSE stream ended before finding '{needle}'; got: {collected}"),
            Err(_) => panic!("Timed out waiting for '{needle}' in SSE stream; got: {collected}"),
        }
    }
}

#[test]
fn zero_config_defaults_match_engine_and_cloud_contracts() {
    let empty = HashMap::new();

    let engine = Settings::from_map(ServiceKind::Engine, &empty).expect("engine default settings");
    assert_eq!(engine.bind_addr(), "0.0.0.0:7777");
    assert_eq!(
        engine.storage,
        StorageConfig::Sqlite {
            path: "var/autodroid_engine.db".into()
        }
    );
    assert!(engine.couchdb.is_none());

    let cloud = Settings::from_map(ServiceKind::Cloud, &empty).expect("cloud default settings");
    assert_eq!(cloud.bind_addr(), "127.0.0.1:8113");
    assert_eq!(
        cloud.storage,
        StorageConfig::Sqlite {
            path: "var/autodroid_cloud.db".into()
        }
    );
    assert!(cloud.couchdb.is_none());
}

#[tokio::test]
async fn zero_config_sqlite_initializes_schema_and_wal() {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("nested/state/autodroid_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );

    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("sqlite settings");
    let pool = DbPool::connect(&settings)
        .await
        .expect("connect sqlite and run migrations");

    let sqlite = pool.as_sqlite().expect("sqlite pool");

    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode;")
        .fetch_one(sqlite)
        .await
        .expect("read journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
        .fetch_one(sqlite)
        .await
        .expect("read foreign_keys");
    assert_eq!(foreign_keys, 1);

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%';",
    )
    .fetch_all(sqlite)
    .await
    .expect("list sqlite tables");

    for expected in EXPECTED_TABLES {
        assert!(
            tables.iter().any(|table| table == expected),
            "missing expected table '{expected}' in migrated SQLite database"
        );
    }

    pool.close().await;
}

#[test]
fn incomplete_or_invalid_postgres_fails_without_sqlite_fallback() {
    let mut partial = HashMap::new();
    partial.insert("DB_HOST".to_owned(), "127.0.0.1".to_owned());
    partial.insert("DB_USER".to_owned(), "autodroid".to_owned());

    let err = Settings::from_map(ServiceKind::Engine, &partial)
        .expect_err("partial postgres config must fail");
    match &err {
        SettingsError::IncompletePostgres { missing } => {
            assert_eq!(missing, &vec!["DB_PORT", "DB_PASSWORD", "DB_NAME"]);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }
    assert!(err.to_string().contains("will not fall back to SQLite"));

    let mut bad_url = HashMap::new();
    bad_url.insert(
        "DATABASE_URL".to_owned(),
        "sqlite:///tmp/other.db".to_owned(),
    );
    let err = Settings::from_map(ServiceKind::Cloud, &bad_url)
        .expect_err("non-postgres DATABASE_URL must fail");
    assert!(matches!(err, SettingsError::InvalidPostgresUrl { .. }));
    assert!(err.to_string().contains("will not fall back to SQLite"));

    let mut bad_ssl = HashMap::new();
    bad_ssl.insert("DB_HOST".to_owned(), "127.0.0.1".to_owned());
    bad_ssl.insert("DB_PORT".to_owned(), "5432".to_owned());
    bad_ssl.insert("DB_USER".to_owned(), "autodroid".to_owned());
    bad_ssl.insert("DB_PASSWORD".to_owned(), "PgSecret_0001".to_owned());
    bad_ssl.insert("DB_NAME".to_owned(), "autodroid".to_owned());
    bad_ssl.insert("DB_SSLMODE".to_owned(), "invalid_mode".to_owned());
    let err =
        Settings::from_map(ServiceKind::Cloud, &bad_ssl).expect_err("invalid DB_SSLMODE must fail");
    assert!(matches!(err, SettingsError::InvalidSslMode { .. }));
    assert!(!err.to_string().contains("PgSecret_0001"));
}

#[tokio::test]
async fn unreachable_postgres_fails_fast_and_redacts_password() {
    let closed_port = ephemeral_closed_port();
    let split_secret = "PgSplitSecret_98765!";
    let mut split_env = HashMap::new();
    split_env.insert("DB_HOST".to_owned(), "127.0.0.1".to_owned());
    split_env.insert("DB_PORT".to_owned(), closed_port.to_string());
    split_env.insert("DB_USER".to_owned(), "autodroid".to_owned());
    split_env.insert("DB_PASSWORD".to_owned(), split_secret.to_owned());
    split_env.insert("DB_NAME".to_owned(), "autodroid_test".to_owned());

    let settings = Settings::from_map(ServiceKind::Cloud, &split_env)
        .expect("complete split postgres config parses");
    assert_eq!(settings.storage.backend_name(), "postgresql");

    let err = match DbPool::connect(&settings).await {
        Ok(_) => panic!("unreachable postgres must fail fast without falling back to SQLite"),
        Err(err) => err,
    };
    assert!(matches!(err, DbError::ConnectionFailed { .. }));
    let msg = err.to_string();
    assert!(msg.contains("postgresql"));
    assert!(msg.contains(&format!("127.0.0.1:{closed_port}/autodroid_test")));
    assert!(
        !msg.contains(split_secret),
        "password leaked in postgres error: {msg}"
    );

    let url_secret = "PgUrlSecret_54321!";
    let mut url_env = HashMap::new();
    url_env.insert(
        "DATABASE_URL".to_owned(),
        format!("postgres://autodroid:{url_secret}@127.0.0.1:{closed_port}/autodroid_test"),
    );
    let url_settings =
        Settings::from_map(ServiceKind::Engine, &url_env).expect("DATABASE_URL parses");
    let url_err = match DbPool::connect(&url_settings).await {
        Ok(_) => panic!("unreachable postgres URL must fail fast"),
        Err(err) => err,
    };
    let url_msg = url_err.to_string();
    assert!(
        !url_msg.contains(url_secret),
        "password leaked in DATABASE_URL error: {url_msg}"
    );
}

#[tokio::test]
async fn incomplete_and_unreachable_couchdb_redact_password() {
    let secret = "CouchDbSecret_24680!";
    let mut partial = HashMap::new();
    partial.insert("COUCHDB_URL".to_owned(), "http://127.0.0.1:5984".to_owned());
    partial.insert("COUCHDB_USER".to_owned(), "admin".to_owned());
    partial.insert("COUCHDB_PASSWORD".to_owned(), secret.to_owned());

    let err = Settings::from_map(ServiceKind::Cloud, &partial)
        .expect_err("incomplete couchdb config must fail");
    match &err {
        SettingsError::IncompleteCouchDb { missing } => {
            assert_eq!(missing, &vec!["COUCHDB_DATABASE"]);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }
    assert!(!err.to_string().contains(secret));

    let closed_port = ephemeral_closed_port();
    let mut full = partial;
    full.insert(
        "COUCHDB_URL".to_owned(),
        format!("http://127.0.0.1:{closed_port}"),
    );
    full.insert("COUCHDB_DATABASE".to_owned(), "autodroid_docs".to_owned());

    let settings = Settings::from_map(ServiceKind::Cloud, &full).expect("complete couchdb parses");
    let remote_err = match RemoteClients::connect(&settings).await {
        Ok(_) => panic!("unreachable couchdb must fail"),
        Err(err) => err,
    };
    assert!(matches!(remote_err, RemoteError::Unreachable { .. }));
    let msg = remote_err.to_string();
    assert!(!msg.contains(secret), "couchdb password leaked: {msg}");
    assert!(msg.contains(&format!("127.0.0.1:{closed_port}/autodroid_docs")));
}

async fn assert_service_endpoints(service: ServiceKind) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join(format!("{}.db", service.service_name()));
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );

    let settings = Settings::from_map(service, &env).expect("service settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let remote = RemoteClients::default();
    let redactor = Redactor::from_settings(&settings);
    let hub = LogHub::new();

    let system = SystemService::new(settings.clone(), db.clone(), remote);
    let state = AppState::new(system, hub.clone());
    let app = build_router(state);

    // 1. GET /health
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("health request"),
        )
        .await
        .expect("health response");
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json_body(res).await;
    assert_eq!(body["message"]["code"], "health_ok");
    assert!(body["message"].get("details").is_none());
    assert_eq!(body["data"]["app_id"], "autodroid");
    assert_eq!(body["data"]["service"], service.service_name());
    assert_eq!(body["data"]["status"], "ok");

    // 2. GET /ready (ready)
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .expect("ready request"),
        )
        .await
        .expect("ready response");
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json_body(res).await;
    assert_eq!(body["message"]["code"], "service_ready");
    assert_eq!(body["data"]["app_id"], "autodroid");
    assert_eq!(body["data"]["service"], service.service_name());
    assert_eq!(body["data"]["status"], "ready");
    assert_eq!(body["data"]["storage"]["primary"]["backend"], "sqlite");
    assert_eq!(body["data"]["storage"]["primary"]["status"], "ready");

    // 3. GET /version (Rule 29: ICT +07:00, no DB query)
    db.close().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/version")
                .body(Body::empty())
                .expect("version request"),
        )
        .await
        .expect("version response");
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json_body(res).await;
    assert_eq!(body["message"]["code"], "version_retrieved");
    assert!(
        !body["message"]["text"]
            .as_str()
            .expect("message.text string")
            .is_empty()
    );
    assert_eq!(body["data"]["app_id"], "autodroid");
    assert_eq!(body["data"]["service"], service.service_name());
    assert_eq!(body["data"]["version"], env!("CARGO_PKG_VERSION"));
    let deployed_at = body["data"]["deployed_at"]
        .as_str()
        .expect("deployed_at string");
    assert!(
        deployed_at.ends_with("+07:00"),
        "expected ICT +07:00 offset in deployed_at, got '{deployed_at}'"
    );
    let parsed = DateTime::parse_from_rfc3339(deployed_at).expect("valid RFC 3339 deployed_at");
    assert_eq!(parsed.offset().local_minus_utc(), 7 * 3600);

    // 4. GET /ready after DB closed -> HTTP 503 Option 2 envelope
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .expect("ready unavailable request"),
        )
        .await
        .expect("ready unavailable response");
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = read_json_body(res).await;
    assert_eq!(body["message"]["code"], "service_not_ready");
    assert!(body["message"]["details"].is_object());
    assert!(body["data"].is_null());

    // 5. Fallback 404 uses Option 2 JSON envelope
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/does-not-exist")
                .body(Body::empty())
                .expect("404 request"),
        )
        .await
        .expect("404 response");
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body = read_json_body(res).await;
    assert_eq!(body["message"]["code"], "route_not_found");
    assert!(body["data"].is_null());

    // 6. GET /logs/stream replays structured RFC 3339 log line and streams live events
    let emitted = hub.emit_structured(
        "INFO",
        service.service_name(),
        "foundation.test",
        "replay_event secret=TopSecretValue_111",
        &redactor,
    );
    assert!(!emitted.contains("TopSecretValue_111"));
    assert!(emitted.contains("INFO"));
    assert!(emitted.contains(service.service_name()));
    let ts_token = emitted.split_whitespace().next().expect("timestamp token");
    DateTime::parse_from_rfc3339(ts_token).expect("log line starts with RFC 3339 timestamp");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/logs/stream?limit=10")
                .body(Body::empty())
                .expect("logs stream replay request"),
        )
        .await
        .expect("logs stream replay response");
    assert_eq!(res.status(), StatusCode::OK);
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("text/event-stream"),
        "expected SSE content-type, got '{content_type}'"
    );
    let sse_text = read_sse_until(res, "replay_event").await;
    assert!(sse_text.contains(service.service_name()));
    assert!(!sse_text.contains("TopSecretValue_111"));

    // Live broadcast over bound TCP listener
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test HTTP listener");
    let addr = listener.local_addr().expect("listener addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let mut sse_resp = client
        .get(format!("http://{addr}/logs/stream?limit=0"))
        .send()
        .await
        .expect("connect to live SSE endpoint");
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);

    let live_marker = format!("live_broadcast_{}", service.service_name());
    hub.emit_structured(
        "WARN",
        service.service_name(),
        "foundation.live",
        &live_marker,
        &redactor,
    );

    let mut live_buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(Some(bytes))) =
            tokio::time::timeout(Duration::from_millis(500), sse_resp.chunk()).await
        {
            live_buf.push_str(&String::from_utf8_lossy(&bytes));
            if live_buf.contains(&live_marker) {
                break;
            }
        }
    }
    assert!(
        live_buf.contains(&live_marker),
        "expected live SSE log event '{live_marker}', got '{live_buf}'"
    );
    assert!(live_buf.contains("WARNING"));

    server.abort();
}

#[tokio::test]
async fn engine_http_endpoints_satisfy_asodya_contracts() {
    assert_service_endpoints(ServiceKind::Engine).await;
}

#[tokio::test]
async fn cloud_http_endpoints_satisfy_asodya_contracts() {
    assert_service_endpoints(ServiceKind::Cloud).await;
}

#[test]
fn env_filter_honors_rust_log_and_falls_back_by_environment() {
    let custom = autodroid::core::logs::build_env_filter_from(Some("info,sqlx=warn"), true);
    let custom_str = custom.to_string();
    assert!(
        custom_str.contains("sqlx=warn") && custom_str.contains("info"),
        "expected both info and sqlx=warn directives, got '{custom_str}'"
    );
    assert_eq!(custom_str, "sqlx=warn,info");

    let dev_fallback = autodroid::core::logs::build_env_filter_from(None, true);
    assert_eq!(dev_fallback.to_string(), "debug");

    let prod_fallback = autodroid::core::logs::build_env_filter_from(None, false);
    assert_eq!(prod_fallback.to_string(), "info");

    let blank_fallback = autodroid::core::logs::build_env_filter_from(Some("   "), false);
    assert_eq!(blank_fallback.to_string(), "info");

    let invalid_fallback =
        autodroid::core::logs::build_env_filter_from(Some("not=valid=filter!!!"), false);
    assert_eq!(invalid_fallback.to_string(), "info");
}

#[tokio::test]
async fn browser_mode_guards_operational_apis_and_keeps_health_public() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("engine.conf");
    std::fs::write(
        &config,
        "browser_enabled=true\nbrowser_upload_root=fixture-uploads\n",
    )
    .unwrap();
    let env = HashMap::from([
        (
            "AUTODROID_SQLITE_PATH".into(),
            temp.path().join("test.db").display().to_string(),
        ),
        ("AUTODROID_LOCAL_TOKEN".into(), "test-browser-token".into()),
    ]);
    let settings =
        Settings::from_env_with_config(ServiceKind::Engine, &env, Some(&config)).unwrap();
    assert!(settings.browser.enabled);
    assert_eq!(
        settings.browser.upload_root,
        std::path::Path::new("fixture-uploads")
    );
    let db = DbPool::connect(&settings).await.unwrap();
    let app = build_router(AppState::new(
        SystemService::new(settings, db, RemoteClients::default()),
        LogHub::new(),
    ));
    let remote = "192.0.2.10:3000";
    let local = "127.0.0.1:3000";
    for (path, peer, token, web_origin, expected) in [
        ("/health", remote, false, false, StatusCode::OK),
        ("/flows", remote, false, false, StatusCode::UNAUTHORIZED),
        ("/flows", remote, true, false, StatusCode::OK),
        ("/flows", local, false, false, StatusCode::OK),
        ("/flows", local, false, true, StatusCode::UNAUTHORIZED),
    ] {
        let mut request =
            Request::get(path).extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        if token {
            request = request.header("authorization", "Bearer test-browser-token");
        }
        if web_origin {
            request = request.header("origin", "https://example.org");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "{path} from {peer} with web origin {web_origin}"
        );
    }
}
