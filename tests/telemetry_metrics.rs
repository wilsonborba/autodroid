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
    let lines = telemetry
        .export(&Filters::default(), None)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(lines.len(), 21);
    for line in lines {
        let row: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(row["data"]["run_id"], "anonymous");
        assert!(!line.contains("should-not-export"));
    }
}
