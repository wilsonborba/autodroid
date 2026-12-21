use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::DbPool;
use autodroid::domain::models::queue::{
    CreateExternalRun, ExternalEvent, ExternalStepIntent, ExternalStepOutcome, RunStatus,
};
use autodroid::domain::services::queue::QueueService;
use chrono::Utc;
use serde_json::json;
use std::collections::HashMap;

#[tokio::test]
async fn external_queue_sqlite() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = Settings::from_map(
        ServiceKind::Engine,
        &HashMap::from([(
            "AUTODROID_SQLITE_PATH".to_owned(),
            tmp.path().join("queue.db").display().to_string(),
        )]),
    )
    .unwrap();
    exercise(DbPool::connect(&settings).await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL fixture"]
async fn external_queue_postgres() {
    let url = std::env::var("AUTODROID_TEST_POSTGRES_URL").unwrap();
    assert!(url.ends_with("/external_queue_test"));
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::migrate!("./migrations/postgres")
        .run(&pool)
        .await
        .unwrap();
    exercise(DbPool::Postgres(pool)).await;
}

async fn exercise(db: DbPool) {
    let device = uuid::Uuid::new_v4().to_string();
    let insert = "INSERT INTO devices(id,serial,display_name,created_at,updated_at) VALUES($1,$1,'fixture',$2,$2)";
    match &db {
        DbPool::Sqlite(pool) => sqlx::query(insert)
            .bind(&device)
            .bind(Utc::now())
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        DbPool::Postgres(pool) => sqlx::query(insert)
            .bind(&device)
            .bind(Utc::now())
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
    };
    let service = QueueService::new(db);
    let user = Some("owner");
    let run = service
        .create_external_run(
            user,
            CreateExternalRun {
                trigger_source: Some("custom".into()),
                device_id: Some(device.clone()),
                metadata: Some(json!({"token":"hidden"})),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let id = run.id.as_str();
    assert!(run.is_external);
    assert_eq!(run.metadata.unwrap()["token"], "[redacted]");
    assert!(service.authorize_run(id, None, false).await.is_err());
    assert!(service.authorize_run(id, user, true).await.is_err());
    assert!(
        !service
            .list_runs_for(Default::default(), None)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id)
    );
    let intent = || ExternalStepIntent {
        action_type: "tap",
        device_id: &device,
        transport_type: "usb",
        platform: "android",
        package_name: Some("org.example"),
        snapshot_mode: "skipped",
        metadata: None,
        step_name: None,
        redact_input: false,
    };
    assert!(
        service
            .begin_external_step(id, None, intent())
            .await
            .is_err()
    );
    let (a, b) = tokio::join!(
        service.begin_external_step(id, user, intent()),
        service.begin_external_step(id, user, intent())
    );
    let mut steps = [a.unwrap(), b.unwrap()];
    steps.sort_by_key(|s| s.step_order);
    assert_eq!(steps[0].step_order, 1);
    assert_eq!(steps[1].step_order, 2);
    assert_eq!(steps[1].telemetry["action_type"], "tap");
    assert!(
        service
            .complete_external_run(id, user, Default::default())
            .await
            .is_err()
    );
    assert!(
        !service
            .recover_orphans(Utc::now())
            .await
            .unwrap()
            .iter()
            .any(|r| r == id)
    );
    let local = service
        .create_external_run(None, Default::default())
        .await
        .unwrap();
    let event = || ExternalEvent {
        message: "Bearer hidden".into(),
        severity: None,
        event_type: "observed".into(),
        payload: None,
        run_step_id: Some(steps[0].id.clone()),
    };
    assert!(
        service
            .external_event(&local.id, None, event())
            .await
            .is_err()
    );
    assert!(service.external_event(id, None, event()).await.is_err());
    assert!(
        !service
            .external_event(id, user, event())
            .await
            .unwrap()
            .message
            .contains("hidden")
    );
    assert_eq!(service.get_run_events(id).await.unwrap().len(), 1);
    for step in steps.iter().rev() {
        service
            .finish_external_step(
                id,
                user,
                &step.id,
                ExternalStepOutcome {
                    duration_ms: 27,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let closed = service
        .complete_external_run(id, user, Default::default())
        .await
        .unwrap();
    assert_eq!(closed.status, RunStatus::Completed);
    assert!(
        service
            .begin_external_step(id, user, intent())
            .await
            .is_err()
    );
    assert!(service.external_event(id, user, event()).await.is_err());
    assert_eq!(service.get_run_steps(id).await.unwrap().len(), 2);
    for status in [RunStatus::Failed, RunStatus::Cancelled] {
        let interrupted = service
            .create_external_run(user, Default::default())
            .await
            .unwrap();
        let step = service
            .begin_external_step(&interrupted.id, user, intent())
            .await
            .unwrap();
        let closed = service
            .complete_external_run(
                &interrupted.id,
                user,
                autodroid::domain::models::queue::CompleteExternalRun {
                    status: Some(status),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(closed.status, status);
        assert!(
            service
                .finish_external_step(&closed.id, user, &step.id, Default::default())
                .await
                .is_err()
        );
        let persisted = service.get_run_steps(&closed.id).await.unwrap().remove(0);
        assert_eq!(
            persisted.error_code.as_deref(),
            Some("external_action_interrupted")
        );
        assert_eq!(persisted.outcome_kind.as_deref(), Some("unknown"));
        assert!(persisted.finished_at.is_some());
    }
    let (begin, close) = tokio::join!(
        service.begin_external_step(&local.id, None, intent()),
        service.complete_external_run(&local.id, None, Default::default())
    );
    assert_ne!(begin.is_ok(), close.is_ok());
}

#[tokio::test]
async fn external_runs_are_scoped_on_legacy_endpoints() {
    use autodroid::core::logs::LogHub;
    use autodroid::dal::RemoteClients;
    use autodroid::domain::SystemService;
    use autodroid::presentation::api::{AppState, build_router};
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;
    let tmp = tempfile::tempdir().unwrap();
    let settings = Settings::from_map(
        ServiceKind::Engine,
        &HashMap::from([(
            "AUTODROID_SQLITE_PATH".to_owned(),
            tmp.path().join("access.db").display().to_string(),
        )]),
    )
    .unwrap();
    let db = DbPool::connect(&settings).await.unwrap();
    let queue = QueueService::new(db.clone());
    let router = build_router(AppState::new(
        SystemService::new(settings, db, RemoteClients::default()),
        LogHub::new(),
    ));
    let run = queue
        .create_external_run(Some("owner"), Default::default())
        .await
        .unwrap();
    for (local, owner) in [(true, "owner"), (false, "owner"), (true, "other")] {
        let addr = if local {
            [127, 0, 0, 1]
        } else {
            [192, 0, 2, 1]
        };
        let request = |url: &str| {
            Request::builder()
                .uri(url)
                .header("x-uuid", owner)
                .extension(ConnectInfo(SocketAddr::from((addr, 8888))))
        };
        let list = router
            .clone()
            .oneshot(request("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(list.into_body(), 1_000_000).await.unwrap();
        let allowed = local && owner == "owner";
        assert_eq!(
            std::str::from_utf8(&body).unwrap().contains(&run.id),
            allowed
        );
        for suffix in ["", "/steps", "/events", "/progress"] {
            let response = router
                .clone()
                .oneshot(
                    request(&format!("/runs/{}{suffix}", run.id))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status().is_success(), allowed);
        }
        let delete = router
            .clone()
            .oneshot(
                request(&format!("/runs/{}?force=true", run.id))
                    .method("DELETE")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(
            delete.status(),
            StatusCode::CONFLICT | StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
        ));
    }
    assert_eq!(
        queue.get_run(&run.id).await.unwrap().status,
        RunStatus::Running
    );
}
