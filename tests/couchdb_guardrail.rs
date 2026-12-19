use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, extract::OriginalUri};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

use autodroid::core::logs::{LogHub, Redactor};
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::DbPool;
use autodroid::dal::remote::{CouchDbClient, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::services::schema_guardrail::{
    GuardrailError, OBSERVATION_DOC_TYPE, SchemaRegistry, SchemaStatus,
    store_validated_observation_in_couchdb, store_validated_observation_with_ref_writer,
    validate_document,
};
use autodroid::presentation::api::{AppState, build_router};

#[derive(Default)]
struct MockCouchState {
    put_calls: Vec<(String, Value)>,
    delete_calls: Vec<(String, Option<String>)>,
    docs: HashMap<String, Value>,
}

#[derive(Clone, Default)]
struct MockCouch {
    state: Arc<Mutex<MockCouchState>>,
}

impl MockCouch {
    async fn start(self) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/{db}", get(mock_db_ok).put(mock_db_ok))
            .route(
                "/{db}/{doc_id}",
                get(mock_get_doc).put(mock_put_doc).delete(mock_delete_doc),
            )
            .with_state(self);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock couch");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    fn put_count(&self) -> usize {
        self.state.lock().expect("lock").put_calls.len()
    }

    fn put_calls(&self) -> Vec<(String, Value)> {
        self.state.lock().expect("lock").put_calls.clone()
    }

    fn delete_calls(&self) -> Vec<(String, Option<String>)> {
        self.state.lock().expect("lock").delete_calls.clone()
    }
}

async fn mock_db_ok() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn mock_get_doc(
    State(mock): State<MockCouch>,
    Path((_db, doc_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let guard = mock.state.lock().expect("lock");
    match guard.docs.get(&doc_id) {
        Some(doc) => (StatusCode::OK, Json(doc.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))),
    }
}

async fn mock_put_doc(
    State(mock): State<MockCouch>,
    Path((_db, doc_id)): Path<(String, String)>,
    _uri: OriginalUri,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let rev = format!(
        "1-rev-{}",
        mock.state.lock().expect("lock").put_calls.len() + 1
    );
    let mut stored = body.clone();
    if let Some(obj) = stored.as_object_mut() {
        obj.insert("_id".to_owned(), Value::String(doc_id.clone()));
        obj.insert("_rev".to_owned(), Value::String(rev.clone()));
    }
    let mut guard = mock.state.lock().expect("lock");
    guard.put_calls.push((doc_id.clone(), body));
    guard.docs.insert(doc_id.clone(), stored);
    (
        StatusCode::CREATED,
        Json(json!({ "ok": true, "id": doc_id, "rev": rev })),
    )
}

async fn mock_delete_doc(
    State(mock): State<MockCouch>,
    Path((_db, doc_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let rev = query.get("rev").cloned();
    let mut guard = mock.state.lock().expect("lock");
    guard.delete_calls.push((doc_id.clone(), rev));
    guard.docs.remove(&doc_id);
    (StatusCode::OK, Json(json!({ "ok": true, "id": doc_id })))
}

async fn setup_db_and_couch(
    service: ServiceKind,
) -> (
    TempDir,
    Settings,
    DbPool,
    MockCouch,
    CouchDbClient,
    tokio::task::JoinHandle<()>,
) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("guardrail_test.db");
    let mock = MockCouch::default();
    let (couch_url, handle) = mock.clone().start().await;

    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    env.insert("COUCHDB_URL".to_owned(), couch_url);
    env.insert("COUCHDB_USER".to_owned(), "admin".to_owned());
    env.insert("COUCHDB_PASSWORD".to_owned(), "MockSecret_123".to_owned());
    env.insert("COUCHDB_DATABASE".to_owned(), "autodroid_obs".to_owned());

    let settings = Settings::from_map(service, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let couch_cfg = settings.couchdb.clone().expect("couchdb config");
    let couch =
        CouchDbClient::new(couch_cfg, Redactor::from_settings(&settings)).expect("couch client");

    (temp, settings, db, mock, couch, handle)
}

fn valid_observation(obs_id: &str) -> Value {
    json!({
        "id": obs_id,
        "user_uuid_id": "user-uuid-1",
        "run_id": null,
        "device_id": "dev-1",
        "package_name": "com.example.shop",
        "app_version": "1.2.0",
        "android_version": "15",
        "from_screen_id": "scr-a",
        "to_screen_id": "scr-b",
        "expected_screen_id": "scr-b",
        "transition_id": "trn-1",
        "from_fingerprint": "fp-a",
        "to_fingerprint": "fp-b",
        "action_type": "tap",
        "selector": { "text": "Continue" },
        "action_payload": { "x": 100, "y": 200 },
        "outcome_kind": "expected_screen",
        "duration_ms": 145,
        "recovery_ms": 0,
        "repeatable": true,
        "is_dangerous": false,
        "context": { "source": "guardrail_test" },
        "observed_at": "2026-12-19T12:00:00Z",
        "created_at": "2026-12-19T12:00:00Z"
    })
}

async fn read_json(resp: axum::response::Response) -> Value {
    let mut stream = resp.into_body().into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.expect("chunk"));
    }
    serde_json::from_slice(&buf).expect("valid json")
}

#[tokio::test]
async fn migration_seeds_published_observation_schema_and_drafts_are_never_active() {
    let (_temp, _settings, db, _mock, _couch, handle) =
        setup_db_and_couch(ServiceKind::Cloud).await;
    let registry = SchemaRegistry::new(db.clone());

    let active = registry
        .get_published_schema(OBSERVATION_DOC_TYPE)
        .await
        .expect("seeded published schema");
    assert_eq!(active.id, "sch_observation_v1_0_0");
    assert_eq!(active.schema_version, "1.0.0");
    assert_eq!(active.status, SchemaStatus::Published);
    assert!(active.published_at.is_some());

    // Create a draft 2.0.0 schema with a new required field.
    let draft = registry
        .create_schema_version(
            OBSERVATION_DOC_TYPE,
            "2.0.0",
            json!({
                "type": "object",
                "additional_properties": false,
                "required": ["id", "must_have_v2"],
                "properties": {
                    "id": { "type": "string", "nullable": false },
                    "must_have_v2": { "type": "string", "nullable": false }
                }
            }),
            Some("Draft v2"),
        )
        .await
        .expect("create draft");
    assert_eq!(draft.status, SchemaStatus::Draft);
    assert!(draft.published_at.is_none());

    // Active schema MUST still be 1.0.0 while 2.0.0 is draft.
    let still_v1 = registry
        .get_published_schema(OBSERVATION_DOC_TYPE)
        .await
        .expect("still v1");
    assert_eq!(still_v1.schema_version, "1.0.0");

    // Duplicate version fails with Conflict.
    let dup = registry
        .create_schema_version(
            OBSERVATION_DOC_TYPE,
            "2.0.0",
            json!({ "type": "object", "properties": {} }),
            None,
        )
        .await;
    assert!(matches!(dup, Err(GuardrailError::Conflict(_))));

    // Missing doc_type fails with NoPublishedSchema.
    let missing = registry.get_published_schema("does_not_exist").await;
    assert!(matches!(
        missing,
        Err(GuardrailError::NoPublishedSchema { .. })
    ));

    // Publishing promotes 2.0.0 atomically and preserves 1.0.0 in history.
    let published = registry
        .publish_schema_version(&draft.id)
        .await
        .expect("publish draft");
    assert_eq!(published.status, SchemaStatus::Published);
    assert!(published.published_at.is_some());

    // Republishing is rejected with Conflict.
    let repub = registry.publish_schema_version(&draft.id).await;
    assert!(matches!(repub, Err(GuardrailError::Conflict(_))));

    let now_active = registry
        .get_published_schema(OBSERVATION_DOC_TYPE)
        .await
        .expect("active v2");
    assert_eq!(now_active.schema_version, "2.0.0");

    let all = registry
        .list_schema_versions(Some(OBSERVATION_DOC_TYPE))
        .await
        .expect("list versions");
    assert_eq!(all.len(), 2);

    handle.abort();
    db.close().await;
}

#[tokio::test]
async fn valid_observation_writes_couchdb_with_schema_version_and_saves_relational_refs() {
    let (_temp, _settings, db, mock, couch, handle) = setup_db_and_couch(ServiceKind::Cloud).await;
    let pool = db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();

    // Seed relational observation row so we verify couchdb_doc_id, couchdb_doc_rev, schema_version update.
    sqlx::query(
        "INSERT INTO action_observations (id, package_name, action_type, selector_json, action_payload_json, outcome_kind, duration_ms, recovery_ms, repeatable, is_dangerous, context_json, observed_at, created_at) \
         VALUES ('obs-valid-1', 'com.example.shop', 'tap', '{}', '{}', 'expected_screen', 145, 0, 1, 0, '{}', ?, ?)",
    )
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .expect("seed observation row");

    let payload = valid_observation("obs-valid-1");
    let stored =
        store_validated_observation_in_couchdb(&db, &couch, "eng-1", "obs-valid-1", &payload)
            .await
            .expect("validated store");

    assert_eq!(stored.doc_id, "observation:eng-1:obs-valid-1:v1.0.0");
    assert_eq!(stored.schema_version, "1.0.0");
    assert!(stored.relational_updated);
    assert_eq!(mock.put_count(), 1);

    let (put_id, put_body) = &mock.put_calls()[0];
    assert_eq!(put_id, "observation:eng-1:obs-valid-1:v1.0.0");
    assert_eq!(put_body["schema_version"], "1.0.0");
    assert_eq!(put_body["doc_type"], "observation");
    assert_eq!(put_body["observation_id"], "obs-valid-1");

    let row: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT couchdb_doc_id, couchdb_doc_rev, schema_version FROM action_observations WHERE id = 'obs-valid-1'",
    )
    .fetch_one(pool)
    .await
    .expect("fetch updated observation");
    assert_eq!(
        row.0.as_deref(),
        Some("observation:eng-1:obs-valid-1:v1.0.0")
    );
    assert_eq!(row.1.as_deref(), Some(stored.doc_rev.as_str()));
    assert_eq!(row.2.as_deref(), Some("1.0.0"));

    handle.abort();
    db.close().await;
}

#[tokio::test]
async fn invalid_observations_rejected_before_any_couchdb_http_call() {
    let (_temp, _settings, db, mock, couch, handle) = setup_db_and_couch(ServiceKind::Cloud).await;

    // 1. Missing required field (package_name)
    let mut missing_req = valid_observation("obs-bad-1");
    missing_req
        .as_object_mut()
        .expect("obj")
        .remove("package_name");
    let err =
        store_validated_observation_in_couchdb(&db, &couch, "eng-1", "obs-bad-1", &missing_req)
            .await
            .expect_err("missing required field must fail");
    match err {
        GuardrailError::ValidationFailed { issues, .. } => {
            assert!(
                issues
                    .iter()
                    .any(|i| i.field == "package_name" && i.rule == "required")
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // 2. Wrong type (duration_ms string instead of integer)
    let mut wrong_type = valid_observation("obs-bad-2");
    wrong_type["duration_ms"] = json!("fast");
    let err =
        store_validated_observation_in_couchdb(&db, &couch, "eng-1", "obs-bad-2", &wrong_type)
            .await
            .expect_err("wrong type must fail");
    match err {
        GuardrailError::ValidationFailed { issues, .. } => {
            assert!(issues.iter().any(|i| i.field == "duration_ms"
                && i.expected == "integer"
                && i.actual == "string"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // 3. Unknown field rejected (additional_properties: false)
    let mut unknown_field = valid_observation("obs-bad-3");
    unknown_field["unexpected_extra"] = json!("nope");
    let err =
        store_validated_observation_in_couchdb(&db, &couch, "eng-1", "obs-bad-3", &unknown_field)
            .await
            .expect_err("unknown field must fail");
    match err {
        GuardrailError::ValidationFailed { issues, .. } => {
            assert!(
                issues
                    .iter()
                    .any(|i| i.field == "unexpected_extra" && i.rule == "additional_properties")
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // 4. Direct validator rejects non-object root
    let root_err = validate_document(
        "observation",
        "1.0.0",
        &json!({ "type": "object", "properties": {} }),
        &json!(["not", "an", "object"]),
    )
    .expect_err("array root must fail");
    assert!(matches!(root_err, GuardrailError::ValidationFailed { .. }));

    // Zero PUT calls must have reached CouchDB.
    assert_eq!(mock.put_count(), 0);

    handle.abort();
    db.close().await;
}

#[tokio::test]
async fn relational_update_failure_triggers_orphan_couchdb_delete() {
    let (_temp, _settings, db, mock, couch, handle) = setup_db_and_couch(ServiceKind::Cloud).await;
    let payload = valid_observation("obs-orphan-1");

    let err = store_validated_observation_with_ref_writer(
        &db,
        &couch,
        "eng-1",
        "obs-orphan-1",
        &payload,
        |_obs_id, _doc_id, _doc_rev, _ver| async {
            Err(GuardrailError::Database(
                "simulated relational failure".to_owned(),
            ))
        },
    )
    .await
    .expect_err("relational failure must propagate");
    assert!(matches!(err, GuardrailError::Database(_)));

    assert_eq!(mock.put_count(), 1);
    let deletes = mock.delete_calls();
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].0, "observation:eng-1:obs-orphan-1:v1.0.0");
    assert_eq!(deletes[0].1.as_deref(), Some("1-rev-1"));

    handle.abort();
    db.close().await;
}

#[tokio::test]
async fn cloud_heartbeat_enforces_guardrail_and_rejects_invalid_observations() {
    let (_temp, settings, db, mock, couch, handle) = setup_db_and_couch(ServiceKind::Cloud).await;
    let remote = RemoteClients {
        couchdb: Some(couch),
    };
    let system = SystemService::new(settings, db.clone(), remote);
    let app = build_router(AppState::new(system, LogHub::new()));

    // Enroll an engine first.
    let enroll_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/me/engines/enroll")
                .header("content-type", "application/json")
                .header("x-uuid", "owner-guard-1")
                .body(Body::from(
                    json!({ "name": "guard-engine", "hostname": "host-1" }).to_string(),
                ))
                .expect("enroll req"),
        )
        .await
        .expect("enroll resp");
    assert_eq!(enroll_resp.status(), StatusCode::CREATED);
    let enroll_json = read_json(enroll_resp).await;
    let engine_id = enroll_json["data"]["engine"]["id"]
        .as_str()
        .expect("engine id")
        .to_owned();
    let token = enroll_json["data"]["engine_token"]
        .as_str()
        .expect("engine token")
        .to_owned();

    // 1. Heartbeat with INVALID observation -> HTTP 422, 0 CouchDB PUTs.
    let bad_hb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/engines/{engine_id}/heartbeat"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    json!({
                        "catalog": {
                            "observations": [
                                { "id": "bad-hb-obs", "unknown_field": true }
                            ]
                        }
                    })
                    .to_string(),
                ))
                .expect("bad hb req"),
        )
        .await
        .expect("bad hb resp");
    assert_eq!(bad_hb.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bad_json = read_json(bad_hb).await;
    assert_eq!(
        bad_json["message"]["code"],
        "document_schema_validation_failed"
    );
    assert!(bad_json["message"]["details"]["issues"].is_array());
    assert_eq!(mock.put_count(), 0);

    // 2. Heartbeat with VALID observation -> HTTP 200, 1 CouchDB PUT with schema_version 1.0.0.
    let good_obs = valid_observation("good-hb-obs");
    let good_hb = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/engines/{engine_id}/heartbeat"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    json!({
                        "catalog": {
                            "observations": [good_obs]
                        }
                    })
                    .to_string(),
                ))
                .expect("good hb req"),
        )
        .await
        .expect("good hb resp");
    assert_eq!(good_hb.status(), StatusCode::OK);
    assert_eq!(mock.put_count(), 1);
    let (doc_id, body) = &mock.put_calls()[0];
    assert_eq!(
        doc_id,
        &format!("observation:{engine_id}:good-hb-obs:v1.0.0")
    );
    assert_eq!(body["schema_version"], "1.0.0");

    handle.abort();
    db.close().await;
}
