use autodroid::core::{
    logs::Redactor,
    settings::{ServiceKind, Settings},
};
use autodroid::dal::local::db::DbPool;
use autodroid::domain::services::telemetry::{Filters, Telemetry};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;

#[tokio::test]
async fn telemetry_metrics_use_observed_durations_and_isolate_owners() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("metrics.db");
    let settings = Settings::from_map(
        ServiceKind::Engine,
        &HashMap::from([(
            "AUTODROID_SQLITE_PATH".to_string(),
            path.display().to_string(),
        )]),
    )
    .unwrap();
    let db = DbPool::connect(&settings).await.unwrap();
    let pool = db.as_sqlite().unwrap();
    for (run, owner) in [
        ("mine", Some("owner")),
        ("theirs", Some("other")),
        ("anonymous", None),
    ] {
        sqlx::query("INSERT INTO runs(id,user_uuid_id,status,is_external,metadata_json,created_at,updated_at) VALUES(?,?,'running',1,?,'2026-08-01T00:00:00Z','2026-08-01T00:00:00Z')")
            .bind(run).bind(owner).bind(json!({"token":"should-not-export"}).to_string()).execute(pool).await.unwrap();
        for i in 1..=20 {
            let failed = i % 4 == 0;
            sqlx::query("INSERT INTO run_steps(id,run_id,step_order,step_name,status,intent_json,output_json,duration_ms,error_code,created_at,updated_at) VALUES(?,?,?,'click',?,?,?,?,?,'2026-08-01T00:00:00Z','2026-08-01T00:00:00Z')")
                .bind(format!("{run}-{i:02}")).bind(run).bind(i).bind(if failed {"failed"} else {"completed"})
                .bind(json!({"action_type":"click","platform":"browser","package_name":"https://example.test"}).to_string())
                .bind(json!({"from_screen_id":"screen-1"}).to_string()).bind(i*10)
                .bind(if failed {Some("timeout")}else{None}).execute(pool).await.unwrap();
        }
    }
    // Observation ingestion predates the external-run contract. A shared run ID
    // alone cannot authorize export, even if a foreign observation knows the ID.
    for (id, owner) in [
        ("unlinked", None),
        ("foreign", Some("other")),
        ("linked", None),
    ] {
        sqlx::query("INSERT INTO action_observations (id,user_uuid_id,run_id,package_name,action_type,outcome_kind,observed_at,created_at)
             VALUES (?,?,'anonymous','demo','click','success','2026-08-01T00:00:00Z','2026-08-01T00:00:00Z')")
            .bind(id).bind(owner).execute(pool).await.unwrap();
    }
    for (step, observation) in [("anonymous-01", "linked"), ("anonymous-02", "foreign")] {
        sqlx::query("UPDATE run_steps SET output_json=? WHERE id=?")
            .bind(json!({"observation_id":observation}).to_string())
            .bind(step)
            .execute(pool)
            .await
            .unwrap();
    }
    let telemetry = Telemetry::new(db, Redactor::from_settings(&settings));
    let mut f = Filters::default();
    let summary = telemetry.summary(&f, Some("owner")).await.unwrap();
    let g = &summary["groups"][0];
    assert_eq!(g["total_count"], 20);
    assert_eq!(g["success_rate"], 0.75);
    assert_eq!(g["p50_duration_ms"], 100);
    assert_eq!(g["p95_duration_ms"], 190);
    assert_eq!(g["error_breakdown"], json!({"timeout":5}));
    assert_eq!(
        g["top_failing_screen_ids"],
        json!([{"screen_id":"screen-1","count":5}])
    );
    f.success = Some(false);
    f.limit = Some(2);
    f.offset = Some(2);
    let actions = telemetry.actions(&f, Some("owner")).await.unwrap();
    assert_eq!(actions["actions"][0]["step_id"], "mine-12");
    assert_eq!(actions["actions"][1]["step_id"], "mine-16");
    f = Filters::default();
    f.since = Some("2026-08-01T03:00:01+03:00".parse().unwrap());
    assert_eq!(
        telemetry.summary(&f, Some("owner")).await.unwrap()["groups"],
        json!([])
    );
    let equal_bounds = Filters {
        since: Some("2026-08-01T07:00:00+07:00".parse().unwrap()),
        until: Some("2026-08-01T00:00:00Z".parse().unwrap()),
        ..Default::default()
    };
    assert_eq!(
        telemetry
            .summary(&equal_bounds, Some("owner"))
            .await
            .unwrap()["groups"][0]["total_count"],
        20
    );
    let lines = telemetry
        .export(&Filters::default(), None)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(lines.len(), 22);
    for line in lines {
        let row: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(row["data"]["run_id"], "anonymous");
        if row["type"] == "observation" {
            assert_eq!(row["data"]["id"], "linked");
        }
        assert!(!line.contains("should-not-export"));
    }
}

#[tokio::test]
async fn telemetry_owner_header_alone_cannot_authorize_remote_or_browser_requests() {
    use autodroid::{
        core::logs::LogHub,
        dal::RemoteClients,
        domain::SystemService,
        presentation::api::{AppState, build_router},
    };
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;
    let temp = tempfile::tempdir().unwrap();
    let settings = Settings::from_map(
        ServiceKind::Engine,
        &HashMap::from([(
            "AUTODROID_SQLITE_PATH".into(),
            temp.path().join("local.db").display().to_string(),
        )]),
    )
    .unwrap();
    assert!(!settings.browser.enabled);
    let db = DbPool::connect(&settings).await.unwrap();
    let app = build_router(AppState::new(
        SystemService::new(settings, db, RemoteClients::default()),
        LogHub::new(),
    ));
    for (peer, origin) in [
        (None, None),
        (Some("198.51.100.11:3456"), None),
        (Some("127.0.0.1:4321"), Some("https://example.test")),
    ] {
        let mut request = Request::get("/telemetry/actions").header("x-uuid", "a-user");
        if let Some(peer) = peer {
            request = request.extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        }
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let result = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(
            matches!(
                result.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "Unexpected status {} for peer {peer:?} origin {origin:?}",
            result.status()
        );
    }
}
