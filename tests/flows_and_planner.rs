use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::Row;
use tempfile::TempDir;
use tower::ServiceExt;

use autodroid::core::logs::LogHub;
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::local::adb::{
    AdbAction, AdbActionOutput, AdbAuthState, AdbClient, AdbConnectResult, AdbError, AdbPairResult,
    AdbTransportKind, DeviceIdentityProbe, DiscoveredAdbDevice, ForegroundAppComponent,
    WifiConnectRequest, WifiPairRequest, parse_foreground_app, resolve_adb_path_with,
};
use autodroid::dal::local::emulator::{
    AvdInfo, EmulatorError, EmulatorManager, EmulatorStartResult, EmulatorStopResult, HostCapacity,
};
use autodroid::dal::local::ios::ExperimentalIosStub;
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::models::{
    ActionObservation, ActionOutcomeKind, BenchmarkTaskSpec, ComposeFlowItem, ComposeRunRequest,
    CreateFlowRequest, CreateFlowStepRequest, ExecuteFlowRequest, FlowInputSpec,
    RecordedTransition, RoutePlanRequest, ScreenElement, ScreenObservation, ScreenSnapshot,
    WaitScreenOutcome,
};
use autodroid::domain::services::devices::DeviceService;
use autodroid::domain::services::{
    AdbDeviceDriver, BoxFuture, DeviceDriver, DriverActionAck, DriverError, FewestStepsPlanner,
    FlowError, FlowService, RecordingService, RoutePlanner, WeightedDijkstraPlanner,
    compute_screen_fingerprint, match_screen, run_planner_benchmark, wait_for_expected_screen,
};
use autodroid::presentation::api::{AppState, build_router};

async fn setup_test_db() -> (TempDir, DbPool, Settings) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("autodroid_flow_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    (temp, db, settings)
}

async fn read_json(res: axum::response::Response) -> Value {
    let mut stream = res.into_body().into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.expect("body chunk"));
    }
    serde_json::from_slice(&buf).expect("valid json")
}

fn search_results_snapshot(query_text: &str, items: Vec<&str>) -> ScreenSnapshot {
    let mut elements = vec![
        ScreenElement {
            resource_id: Some("com.example.shop:id/search_box".to_owned()),
            class_name: Some("android.widget.EditText".to_owned()),
            text: Some(query_text.to_owned()),
            content_desc: Some("Search input".to_owned()),
            clickable: true,
            editable: true,
            scrollable: false,
            is_dynamic_content: false,
            container_role: None,
        },
        ScreenElement {
            resource_id: Some("com.example.shop:id/search_btn".to_owned()),
            class_name: Some("android.widget.Button".to_owned()),
            text: Some("Search".to_owned()),
            content_desc: Some("Submit search".to_owned()),
            clickable: true,
            editable: false,
            scrollable: false,
            is_dynamic_content: false,
            container_role: None,
        },
        ScreenElement {
            resource_id: Some("com.example.shop:id/results_list".to_owned()),
            class_name: Some("androidx.recyclerview.widget.RecyclerView".to_owned()),
            text: None,
            content_desc: None,
            clickable: false,
            editable: false,
            scrollable: true,
            is_dynamic_content: false,
            container_role: Some("results_list".to_owned()),
        },
    ];

    if items.is_empty() {
        elements.push(ScreenElement {
            resource_id: Some("com.example.shop:id/empty_results".to_owned()),
            class_name: Some("android.widget.TextView".to_owned()),
            text: Some("No results found".to_owned()),
            content_desc: None,
            clickable: false,
            editable: false,
            scrollable: false,
            is_dynamic_content: true,
            container_role: Some("empty_state".to_owned()),
        });
    } else {
        for (i, title) in items.iter().enumerate() {
            elements.push(ScreenElement {
                resource_id: Some(format!("com.example.shop:id/result_item_{i}")),
                class_name: Some("android.widget.TextView".to_owned()),
                text: Some((*title).to_owned()),
                content_desc: None,
                clickable: true,
                editable: false,
                scrollable: false,
                is_dynamic_content: true,
                container_role: Some("list_item".to_owned()),
            });
        }
    }

    ScreenSnapshot {
        package_name: "com.example.shop".to_owned(),
        activity_name: Some("SearchResultsActivity".to_owned()),
        title: Some("Search".to_owned()),
        hierarchy_xml: None,
        elements,
        app_version: Some("1.0.0".to_owned()),
        android_version: Some("14".to_owned()),
        device_id: Some("dev-1".to_owned()),
        metadata: json!({}),
    }
}

fn home_snapshot() -> ScreenSnapshot {
    ScreenSnapshot {
        package_name: "com.example.shop".to_owned(),
        activity_name: Some("HomeActivity".to_owned()),
        title: Some("Home".to_owned()),
        hierarchy_xml: None,
        elements: vec![
            ScreenElement {
                resource_id: Some("com.example.shop:id/nav_home".to_owned()),
                class_name: Some("android.widget.Button".to_owned()),
                text: Some("Home".to_owned()),
                content_desc: None,
                clickable: true,
                editable: false,
                scrollable: false,
                is_dynamic_content: false,
                container_role: None,
            },
            ScreenElement {
                resource_id: Some("com.example.shop:id/nav_cart".to_owned()),
                class_name: Some("android.widget.Button".to_owned()),
                text: Some("Cart".to_owned()),
                content_desc: None,
                clickable: true,
                editable: false,
                scrollable: false,
                is_dynamic_content: false,
                container_role: None,
            },
        ],
        app_version: Some("1.0.0".to_owned()),
        android_version: Some("14".to_owned()),
        device_id: Some("dev-1".to_owned()),
        metadata: json!({}),
    }
}

#[test]
fn structural_screen_recognition_tolerates_dynamic_and_empty_search_results() {
    let rust_results = search_results_snapshot("Rust", vec!["Rust Programming", "Rust Async"]);
    let go_results = search_results_snapshot("Go", vec!["Go Concurrency"]);
    let empty_results = search_results_snapshot("Zig", vec![]);
    let home = home_snapshot();

    let (fp_rust, _) = compute_screen_fingerprint(&rust_results);
    let (fp_go, _) = compute_screen_fingerprint(&go_results);
    let (fp_empty, _) = compute_screen_fingerprint(&empty_results);
    let (fp_home, _) = compute_screen_fingerprint(&home);

    assert_eq!(fp_rust, fp_go);
    assert_eq!(fp_rust, fp_empty);
    assert_ne!(fp_rust, fp_home);

    let xml_populated = r#"
    <hierarchy rotation="0">
      <node class="android.widget.FrameLayout">
        <node resource-id="com.example.shop:id/search_box" class="android.widget.EditText" text="Rust" clickable="true"/>
        <node resource-id="com.example.shop:id/results_list" class="androidx.recyclerview.widget.RecyclerView" scrollable="true">
          <node resource-id="com.example.shop:id/row_0" class="android.widget.TextView" text="Rust Book"/>
          <node resource-id="com.example.shop:id/row_1" class="android.widget.TextView" text="Cargo Guide"/>
        </node>
      </node>
    </hierarchy>"#;
    let xml_empty = r#"
    <hierarchy rotation="0">
      <node class="android.widget.FrameLayout">
        <node resource-id="com.example.shop:id/search_box" class="android.widget.EditText" text="Go" clickable="true"/>
        <node resource-id="com.example.shop:id/results_list" class="androidx.recyclerview.widget.RecyclerView" scrollable="true">
          <node resource-id="com.example.shop:id/empty_state" class="android.widget.TextView" text="No results found"/>
        </node>
      </node>
    </hierarchy>"#;

    let snap_xml_pop = ScreenSnapshot {
        package_name: "com.example.shop".to_owned(),
        activity_name: Some("SearchResultsActivity".to_owned()),
        title: None,
        hierarchy_xml: Some(xml_populated.to_owned()),
        elements: vec![],
        app_version: None,
        android_version: None,
        device_id: None,
        metadata: json!({}),
    };
    let snap_xml_empty = ScreenSnapshot {
        hierarchy_xml: Some(xml_empty.to_owned()),
        ..snap_xml_pop.clone()
    };

    assert_eq!(
        compute_screen_fingerprint(&snap_xml_pop).0,
        compute_screen_fingerprint(&snap_xml_empty).0
    );
}

#[tokio::test]
async fn recording_persists_all_four_outcomes_versions_and_ewma_metrics() {
    let (_tmp, db, _settings) = setup_test_db().await;
    let recording = RecordingService::new(db.clone());
    let home = home_snapshot();
    let search = search_results_snapshot("Rust", vec!["Book"]);

    let res_sent = recording
        .record_observation(&ScreenObservation {
            id: None,
            user_uuid_id: Some("user-1".to_owned()),
            run_id: Some("run-a".to_owned()),
            device_id: Some("dev-1".to_owned()),
            package_name: "com.example.shop".to_owned(),
            app_version: Some("1.2.0".to_owned()),
            android_version: Some("14".to_owned()),
            from_screen: Some(home.clone()),
            from_screen_id: None,
            to_screen: None,
            to_screen_id: None,
            expected_screen_id: None,
            transition_id: None,
            action_type: "tap".to_owned(),
            selector: json!({ "id": "search_tab" }),
            action_payload: json!({ "x": 100, "y": 200 }),
            outcome_kind: ActionOutcomeKind::CommandSent,
            duration_ms: 120,
            recovery_ms: 0,
            repeatable: true,
            is_dangerous: false,
            is_relaunch: false,
            context: json!({ "source": "api" }),
            observed_at: None,
        })
        .await
        .expect("record command_sent");
    assert_eq!(
        res_sent.observation.outcome_kind,
        ActionOutcomeKind::CommandSent
    );
    assert!(res_sent.transition.is_none());

    let res_ok = recording
        .record_observation(&ScreenObservation {
            id: None,
            user_uuid_id: Some("user-1".to_owned()),
            run_id: Some("run-a".to_owned()),
            device_id: Some("dev-1".to_owned()),
            package_name: "com.example.shop".to_owned(),
            app_version: Some("1.2.0".to_owned()),
            android_version: Some("14".to_owned()),
            from_screen: Some(home.clone()),
            from_screen_id: None,
            to_screen: Some(search.clone()),
            to_screen_id: None,
            expected_screen_id: None,
            transition_id: None,
            action_type: "tap".to_owned(),
            selector: json!({ "id": "search_tab" }),
            action_payload: json!({}),
            outcome_kind: ActionOutcomeKind::ConfirmedArrival,
            duration_ms: 500,
            recovery_ms: 0,
            repeatable: true,
            is_dangerous: false,
            is_relaunch: false,
            context: json!({}),
            observed_at: None,
        })
        .await
        .expect("record confirmed_arrival");
    let t1 = res_ok.transition.expect("transition created");
    assert_eq!(t1.success_count, 1);
    assert_eq!(t1.failure_count, 0);
    assert_eq!(t1.last_app_version.as_deref(), Some("1.2.0"));
    assert_eq!(t1.last_android_version.as_deref(), Some("14"));
    assert!((t1.ewma_duration_ms - 500.0).abs() < 1e-6);

    let search_id = res_ok.to_screen.as_ref().expect("to_screen").id.clone();

    let res_wrong = recording
        .record_observation(&ScreenObservation {
            id: None,
            user_uuid_id: None,
            run_id: None,
            device_id: Some("dev-1".to_owned()),
            package_name: "com.example.shop".to_owned(),
            app_version: Some("1.2.0".to_owned()),
            android_version: Some("14".to_owned()),
            from_screen: Some(home.clone()),
            from_screen_id: None,
            to_screen: None,
            to_screen_id: None,
            expected_screen_id: Some(search_id.clone()),
            transition_id: Some(t1.id.clone()),
            action_type: "tap".to_owned(),
            selector: json!({ "id": "search_tab" }),
            action_payload: json!({}),
            outcome_kind: ActionOutcomeKind::WrongScreen,
            duration_ms: 700,
            recovery_ms: 1500,
            repeatable: true,
            is_dangerous: false,
            is_relaunch: false,
            context: json!({}),
            observed_at: None,
        })
        .await
        .expect("record wrong_screen");
    let t2 = res_wrong.transition.expect("transition updated");
    assert_eq!(t2.success_count, 1);
    assert_eq!(t2.failure_count, 1);
    assert_eq!(t2.wrong_screen_count, 1);
    assert_eq!(t2.unknown_count, 0);
    assert!((t2.recovery_ms_avg - 1500.0).abs() < 1e-6);
    assert!((t2.ewma_duration_ms - 560.0).abs() < 1e-6);

    let res_unk = recording
        .record_observation(&ScreenObservation {
            id: None,
            user_uuid_id: None,
            run_id: None,
            device_id: Some("dev-1".to_owned()),
            package_name: "com.example.shop".to_owned(),
            app_version: Some("1.2.0".to_owned()),
            android_version: Some("14".to_owned()),
            from_screen: Some(home),
            from_screen_id: None,
            to_screen: None,
            to_screen_id: None,
            expected_screen_id: Some(search_id),
            transition_id: Some(t1.id.clone()),
            action_type: "tap".to_owned(),
            selector: json!({ "id": "search_tab" }),
            action_payload: json!({}),
            outcome_kind: ActionOutcomeKind::Unknown,
            duration_ms: 600,
            recovery_ms: 2500,
            repeatable: true,
            is_dangerous: false,
            is_relaunch: false,
            context: json!({}),
            observed_at: None,
        })
        .await
        .expect("record unknown");
    let t3 = res_unk.transition.expect("transition updated again");
    assert_eq!(t3.failure_count, 2);
    assert_eq!(t3.unknown_count, 1);
    assert!((t3.recovery_ms_avg - 2000.0).abs() < 1e-6);

    let obs = recording
        .list_observations(Some("com.example.shop"), None, 50)
        .await
        .expect("list observations");
    assert_eq!(obs.len(), 4);

    let matched = match_screen(
        &search_results_snapshot("Anything", vec![]),
        &recording
            .list_screens(Some("com.example.shop"))
            .await
            .expect("list screens"),
    )
    .expect("empty results matches recorded search screen");
    assert!(matched.exact_fingerprint);

    db.close().await;
}

#[allow(clippy::too_many_arguments)]
fn make_edge(
    id: &str,
    from: &str,
    to: &str,
    success: i64,
    failure: i64,
    duration_ms: i64,
    recovery_ms: f64,
    repeatable: bool,
    app_version: Option<&str>,
) -> RecordedTransition {
    let now = Utc::now();
    RecordedTransition {
        id: id.to_owned(),
        user_uuid_id: None,
        package_name: "com.example.app".to_owned(),
        from_screen_id: from.to_owned(),
        to_screen_id: to.to_owned(),
        action_type: "tap".to_owned(),
        selector: json!({ "id": id }),
        is_dangerous: false,
        repeatable,
        is_relaunch: false,
        success_count: success,
        failure_count: failure,
        unknown_count: 0,
        wrong_screen_count: failure,
        avg_duration_ms: duration_ms,
        ewma_duration_ms: duration_ms as f64,
        recovery_ms_avg: recovery_ms,
        last_app_version: app_version.map(ToOwned::to_owned),
        last_android_version: Some("14".to_owned()),
        last_device_id: Some("dev-1".to_owned()),
        last_outcome_kind: Some(ActionOutcomeKind::ConfirmedArrival),
        last_used_at: Some(now),
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn weighted_dijkstra_prefers_reliable_multistep_evaluates_before_truncation_and_relaunch() {
    let now = Utc::now();
    let planner = WeightedDijkstraPlanner::new();
    let fewest = FewestStepsPlanner::new();

    // 1. Reliable 2-step vs unreliable shortcut + candidate truncation after failure cost
    let transitions = vec![
        make_edge(
            "shortcut-fast-flaky-1",
            "home",
            "dest",
            50,
            50,
            450,
            2500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "shortcut-fast-flaky-2",
            "home",
            "dest",
            40,
            60,
            400,
            2500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "shortcut-fast-flaky-3",
            "home",
            "dest",
            30,
            70,
            350,
            2500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "reliable-1",
            "home",
            "mid",
            95,
            5,
            600,
            500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "reliable-2",
            "mid",
            "dest",
            95,
            5,
            600,
            500.0,
            true,
            Some("1.0"),
        ),
    ];

    let req = RoutePlanRequest {
        package_name: "com.example.app".to_owned(),
        current_screen_id: "home".to_owned(),
        destination_screen_id: "dest".to_owned(),
        app_version: Some("1.0".to_owned()),
        android_version: Some("14".to_owned()),
        device_id: Some("dev-1".to_owned()),
        allow_dangerous_actions: false,
        allow_relaunch: false,
        app_entry_screen_id: None,
        relaunch_startup_ms: None,
        max_alternatives: Some(2),
        candidate_limit: Some(3),
        now: Some(now),
    };

    let fewest_res = fewest.plan(&req, &transitions, &[]).expect("fewest steps");
    assert_eq!(fewest_res.selected_steps.len(), 1);
    assert!(
        fewest_res.selected_steps[0]
            .transition_id
            .starts_with("shortcut")
    );

    let weighted_res = planner
        .plan(&req, &transitions, &[])
        .expect("weighted dijkstra");
    assert_eq!(weighted_res.planner_version, "weighted-dijkstra-v1");
    assert_eq!(weighted_res.scorer_version, "expected-retry-v1");
    assert_eq!(weighted_res.selected_steps.len(), 2);
    assert_eq!(weighted_res.selected_steps[0].transition_id, "reliable-1");
    assert_eq!(weighted_res.selected_steps[1].transition_id, "reliable-2");
    assert_eq!(weighted_res.truncated_candidates, 1);
    assert!(weighted_res.estimated_cost_ms < 1600.0);

    // 2. App restart / relaunch candidate edge
    let relaunch_transitions = vec![
        make_edge(
            "entry-to-dest",
            "entry",
            "dest",
            40,
            0,
            500,
            300.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "stuck-flaky",
            "stuck",
            "dest",
            10,
            90,
            800,
            4000.0,
            true,
            Some("1.0"),
        ),
    ];
    let relaunch_req = RoutePlanRequest {
        package_name: "com.example.app".to_owned(),
        current_screen_id: "stuck".to_owned(),
        destination_screen_id: "dest".to_owned(),
        app_version: Some("1.0".to_owned()),
        android_version: None,
        device_id: None,
        allow_dangerous_actions: false,
        allow_relaunch: true,
        app_entry_screen_id: Some("entry".to_owned()),
        relaunch_startup_ms: Some(1800.0),
        max_alternatives: Some(2),
        candidate_limit: None,
        now: Some(now),
    };
    let relaunch_plan = planner
        .plan(&relaunch_req, &relaunch_transitions, &[])
        .expect("relaunch plan");
    assert!(relaunch_plan.selected_steps[0].is_relaunch);
    assert_eq!(relaunch_plan.selected_steps[0].action_type, "launch_app");
    assert_eq!(
        relaunch_plan.selected_steps[1].transition_id,
        "entry-to-dest"
    );

    // 3. Never auto-repeat non-repeatable / submission action using retry formula
    let submit_transitions = vec![make_edge(
        "submit-payment",
        "review",
        "receipt",
        9,
        1,
        500,
        1000.0,
        false,
        Some("1.0"),
    )];
    let submit_req = RoutePlanRequest {
        current_screen_id: "review".to_owned(),
        destination_screen_id: "receipt".to_owned(),
        allow_relaunch: false,
        app_entry_screen_id: None,
        ..req.clone()
    };
    let submit_plan = planner
        .plan(&submit_req, &submit_transitions, &[])
        .expect("single-shot non-repeatable plan");
    let step = &submit_plan.selected_steps[0];
    assert!(!step.repeatable);
    assert!(!step.auto_retry_allowed);
    let expected_single_shot =
        step.expected_attempt_ms + step.failure_probability * step.recovery_ms;
    assert!((step.estimated_cost_ms - expected_single_shot).abs() < 1e-6);

    // Uncertain non-repeatable edge is excluded when unreliable
    let uncertain_submit = vec![make_edge(
        "uncertain-pay",
        "review",
        "receipt",
        1,
        9,
        500,
        1000.0,
        false,
        Some("1.0"),
    )];
    let err = planner
        .plan(&submit_req, &uncertain_submit, &[])
        .expect_err("uncertain non-repeatable edge must not be auto-retried");
    assert!(err.to_string().contains("no route found"));

    // 4. App-version uncertainty decay: stale old-version evidence loses to fresh new-version evidence
    let stale_vs_fresh = vec![
        make_edge(
            "old-ver-shortcut",
            "home",
            "dest",
            50,
            0,
            400,
            500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "new-ver-step1",
            "home",
            "mid",
            50,
            0,
            300,
            300.0,
            true,
            Some("2.0"),
        ),
        make_edge(
            "new-ver-step2",
            "mid",
            "dest",
            50,
            0,
            300,
            300.0,
            true,
            Some("2.0"),
        ),
    ];
    let v2_req = RoutePlanRequest {
        app_version: Some("2.0".to_owned()),
        ..req
    };
    let v2_plan = planner
        .plan(&v2_req, &stale_vs_fresh, &[])
        .expect("v2 plan");
    assert_eq!(v2_plan.selected_steps.len(), 2);
    assert_eq!(v2_plan.selected_steps[0].transition_id, "new-ver-step1");
    assert!(v2_plan.selected_steps[0].version_matched);

    // Also verify observation-level recency weighting
    let obs_edge = make_edge(
        "edge-obs",
        "home",
        "dest",
        10,
        10,
        500,
        1000.0,
        true,
        Some("2.0"),
    );
    let old_obs = ActionObservation {
        id: "o1".to_owned(),
        user_uuid_id: None,
        run_id: None,
        device_id: None,
        package_name: "com.example.app".to_owned(),
        app_version: Some("2.0".to_owned()),
        android_version: None,
        from_screen_id: Some("home".to_owned()),
        to_screen_id: Some("dest".to_owned()),
        expected_screen_id: Some("dest".to_owned()),
        transition_id: Some("edge-obs".to_owned()),
        from_fingerprint: None,
        to_fingerprint: None,
        action_type: "tap".to_owned(),
        selector: json!({}),
        action_payload: json!({}),
        outcome_kind: ActionOutcomeKind::WrongScreen,
        duration_ms: 900,
        recovery_ms: 3000,
        repeatable: true,
        is_dangerous: false,
        context: json!({}),
        observed_at: now - chrono::Duration::days(60),
        created_at: now,
    };
    let fresh_obs = ActionObservation {
        id: "o2".to_owned(),
        outcome_kind: ActionOutcomeKind::ConfirmedArrival,
        duration_ms: 300,
        recovery_ms: 0,
        observed_at: now,
        ..old_obs.clone()
    };
    let obs_plan = planner
        .plan(&v2_req, &[obs_edge], &[old_obs, fresh_obs])
        .expect("recency weighted plan");
    assert!(obs_plan.selected_steps[0].expected_attempt_ms < 500.0);
}

#[test]
fn deterministic_benchmark_weighted_dijkstra_beats_fewest_steps() {
    let now = Utc::now();
    let tasks = vec![BenchmarkTaskSpec {
        name: "shortcut_vs_two_step".to_owned(),
        request: RoutePlanRequest {
            package_name: "com.example.app".to_owned(),
            current_screen_id: "home".to_owned(),
            destination_screen_id: "checkout".to_owned(),
            app_version: Some("1.0".to_owned()),
            android_version: Some("14".to_owned()),
            device_id: Some("bench".to_owned()),
            allow_dangerous_actions: false,
            allow_relaunch: false,
            app_entry_screen_id: None,
            relaunch_startup_ms: None,
            max_alternatives: Some(2),
            candidate_limit: None,
            now: Some(now),
        },
        transitions: vec![
            make_edge(
                "shortcut",
                "home",
                "checkout",
                40,
                60,
                450,
                2500.0,
                true,
                Some("1.0"),
            ),
            make_edge(
                "step1",
                "home",
                "cart",
                95,
                5,
                600,
                500.0,
                true,
                Some("1.0"),
            ),
            make_edge(
                "step2",
                "cart",
                "checkout",
                95,
                5,
                600,
                500.0,
                true,
                Some("1.0"),
            ),
        ],
        observations: vec![],
        trials: 300,
        device_profile: Some("redmi".to_owned()),
    }];

    let bench = run_planner_benchmark(&tasks, 2026).expect("benchmark");
    assert!(bench.weighted_wins_on_median_ms);
    assert!(bench.weighted_wins_on_p95_ms);
    assert!(
        bench.weighted_dijkstra.confirmed_arrival_rate >= bench.fewest_steps.confirmed_arrival_rate
    );
    assert!(bench.weighted_dijkstra.median_time_ms < bench.fewest_steps.median_time_ms);
    assert!(bench.weighted_dijkstra.p95_time_ms < bench.fewest_steps.p95_time_ms);
}

struct SpyDeviceDriver {
    action_calls: AtomicUsize,
    active_app: Mutex<Option<String>>,
    fail_second_app_switch: bool,
    step_fail_on_call: Option<usize>,
}

impl DeviceDriver for SpyDeviceDriver {
    fn execute_action<'a>(
        &'a self,
        _device_id: &'a str,
        package_name: &'a str,
        _action_type: &'a str,
        _selector: &'a Value,
        _params: &'a Value,
    ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>> {
        Box::pin(async move {
            let n = self.action_calls.fetch_add(1, Ordering::SeqCst) + 1;
            *self.active_app.lock().expect("lock") = Some(package_name.to_owned());
            if self.step_fail_on_call == Some(n) {
                return Err(DriverError::CommandFailed(
                    "simulated later step failure".to_owned(),
                ));
            }
            Ok(DriverActionAck {
                duration_ms: 15,
                recovery_ms: 0,
                immediate_screen: None,
            })
        })
    }

    fn capture_screen<'a>(
        &'a self,
        _device_id: &'a str,
        _expected_package: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>> {
        Box::pin(async move { Ok(None) })
    }

    fn current_app_package<'a>(
        &'a self,
        _device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, DriverError>> {
        Box::pin(async move { Ok(self.active_app.lock().expect("lock").clone()) })
    }

    fn launch_app<'a>(
        &'a self,
        _device_id: &'a str,
        package_name: &'a str,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if self.fail_second_app_switch && package_name == "com.example.mail" {
                return Ok(());
            }
            *self.active_app.lock().expect("lock") = Some(package_name.to_owned());
            Ok(())
        })
    }
}

async fn insert_test_device(db: &DbPool, device_id: &str) {
    let sqlite = db.as_sqlite().expect("sqlite");
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO devices (id, serial, display_name, state, is_active, created_at, updated_at) VALUES (?, ?, ?, 'authorized', 1, ?, ?)",
    )
    .bind(device_id)
    .bind(format!("serial-{device_id}"))
    .bind(device_id)
    .bind(&now)
    .bind(&now)
    .execute(sqlite)
    .await
    .expect("insert test device");
}

#[tokio::test]
async fn input_validation_branch_and_false_value_plus_cross_app_composition() {
    let (_tmp, db, _settings) = setup_test_db().await;
    insert_test_device(&db, "dev-1").await;
    let flows = FlowService::new(db.clone());

    let files_flow = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: Some("u-1".to_owned()),
            slug: Some("pick-file".to_owned()),
            name: "Pick File".to_owned(),
            description: None,
            package_name: "com.example.files".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "select_file".to_owned(),
                shared_step_id: None,
                child_flow_id: None,
                action_type: "tap".to_owned(),
                selector: json!({ "text": "{{filename}}" }),
                params: json!({ "include_hidden": "{{include_hidden}}" }),
                expected_screen_id: None,
                timeout_ms: 500,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![
                FlowInputSpec {
                    id: None,
                    flow_id: None,
                    input_key: "filename".to_owned(),
                    input_type: "string".to_owned(),
                    is_required: true,
                    is_secret: false,
                    default_value: None,
                    branch_name: None,
                    description: None,
                    created_at: None,
                    updated_at: None,
                },
                FlowInputSpec {
                    id: None,
                    flow_id: None,
                    input_key: "include_hidden".to_owned(),
                    input_type: "boolean".to_owned(),
                    is_required: true,
                    is_secret: false,
                    default_value: None,
                    branch_name: None,
                    description: None,
                    created_at: None,
                    updated_at: None,
                },
                FlowInputSpec {
                    id: None,
                    flow_id: None,
                    input_key: "otp_code".to_owned(),
                    input_type: "string".to_owned(),
                    is_required: true,
                    is_secret: true,
                    default_value: None,
                    branch_name: Some("otp".to_owned()),
                    description: None,
                    created_at: None,
                    updated_at: None,
                },
            ],
        })
        .await
        .expect("create files flow");

    let mail_flow = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: Some("u-1".to_owned()),
            slug: Some("draft-mail".to_owned()),
            name: "Draft Mail".to_owned(),
            description: None,
            package_name: "com.example.mail".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![
                CreateFlowStepRequest {
                    step_order: Some(1),
                    name: "enter_recipient".to_owned(),
                    shared_step_id: None,
                    child_flow_id: None,
                    action_type: "type_text".to_owned(),
                    selector: json!({ "id": "to_field" }),
                    params: json!({ "text": "{{recipient}}" }),
                    expected_screen_id: None,
                    timeout_ms: 500,
                    max_retries: 0,
                    is_dangerous: false,
                    repeatable: true,
                },
                CreateFlowStepRequest {
                    step_order: Some(2),
                    name: "enter_subject".to_owned(),
                    shared_step_id: None,
                    child_flow_id: None,
                    action_type: "type_text".to_owned(),
                    selector: json!({ "id": "subject_field" }),
                    params: json!({ "text": "{{subject}}" }),
                    expected_screen_id: None,
                    timeout_ms: 500,
                    max_retries: 0,
                    is_dangerous: false,
                    repeatable: true,
                },
            ],
            inputs: vec![
                FlowInputSpec {
                    id: None,
                    flow_id: None,
                    input_key: "recipient".to_owned(),
                    input_type: "string".to_owned(),
                    is_required: true,
                    is_secret: false,
                    default_value: None,
                    branch_name: None,
                    description: None,
                    created_at: None,
                    updated_at: None,
                },
                FlowInputSpec {
                    id: None,
                    flow_id: None,
                    input_key: "subject".to_owned(),
                    input_type: "string".to_owned(),
                    is_required: true,
                    is_secret: false,
                    default_value: None,
                    branch_name: None,
                    description: None,
                    created_at: None,
                    updated_at: None,
                },
            ],
        })
        .await
        .expect("create mail flow");

    // 1. Missing required branch input rejects BEFORE touching device
    let spy = SpyDeviceDriver {
        action_calls: AtomicUsize::new(0),
        active_app: Mutex::new(None),
        fail_second_app_switch: false,
        step_fail_on_call: None,
    };
    let err = flows
        .execute_flow(
            &files_flow.id,
            &ExecuteFlowRequest {
                device_id: "dev-1".to_owned(),
                run_id: None,
                user_uuid_id: None,
                inputs: json!({ "filename": "report.pdf", "include_hidden": false }),
                active_branches: Some(vec!["otp".to_owned()]),
                app_version: None,
                android_version: None,
                step_simulations: vec![],
            },
            &spy,
        )
        .await
        .expect_err("missing branch input must fail");
    assert!(matches!(err, FlowError::MissingRequiredInputs { .. }));
    assert_eq!(spy.action_calls.load(Ordering::SeqCst), 0);

    // 2. Boolean `false` is valid when otp branch is not active
    let ok_res = flows
        .execute_flow(
            &files_flow.id,
            &ExecuteFlowRequest {
                device_id: "dev-1".to_owned(),
                run_id: None,
                user_uuid_id: None,
                inputs: json!({ "filename": "report.pdf", "include_hidden": false }),
                active_branches: Some(vec!["standard".to_owned()]),
                app_version: Some("1.0".to_owned()),
                android_version: Some("14".to_owned()),
                step_simulations: vec![],
            },
            &spy,
        )
        .await
        .expect("false is valid boolean input");
    assert_eq!(ok_res.status, "completed");
    assert_eq!(ok_res.completed_steps.len(), 1);
    let recorded_hb: Option<String> =
        sqlx::query_scalar("SELECT heartbeat_at FROM runs WHERE id = ?")
            .bind(&ok_res.run_id)
            .fetch_one(db.as_sqlite().expect("sqlite pool"))
            .await
            .expect("query heartbeat_at");
    assert!(
        recorded_hb.is_some(),
        "insert_run_record must populate initial heartbeat_at for run {}",
        ok_res.run_id
    );

    // 3. Cross-app composition failing on step 3 preserves completed steps 1 & 2 under one run_id
    let spy_partial = SpyDeviceDriver {
        action_calls: AtomicUsize::new(0),
        active_app: Mutex::new(None),
        fail_second_app_switch: false,
        step_fail_on_call: Some(3),
    };
    let compose_res = flows
        .execute_composed_flows(
            &ComposeRunRequest {
                device_id: "dev-1".to_owned(),
                run_id: Some("composed-run-1".to_owned()),
                user_uuid_id: Some("u-1".to_owned()),
                flows: vec![
                    ComposeFlowItem {
                        flow_id: files_flow.id.clone(),
                        inputs: json!({ "filename": "report.pdf", "include_hidden": false }),
                        active_branches: Some(vec!["standard".to_owned()]),
                    },
                    ComposeFlowItem {
                        flow_id: mail_flow.id.clone(),
                        inputs: json!({ "recipient": "ops@asodya.com", "subject": "Report" }),
                        active_branches: None,
                    },
                ],
                shared_inputs: json!({}),
                stop_on_failure: true,
                app_version: Some("1.0".to_owned()),
                android_version: Some("14".to_owned()),
                step_simulations: vec![],
            },
            &spy_partial,
        )
        .await
        .expect("partial failure returns preserved completed work");
    assert_eq!(compose_res.run_id, "composed-run-1");
    assert_eq!(compose_res.status, "partial_failure");
    assert_eq!(compose_res.completed_steps.len(), 2);
    assert!(compose_res.failed_step.is_some());
    assert_eq!(
        compose_res.current_app_package.as_deref(),
        Some("com.example.mail")
    );
    assert_eq!(
        compose_res.current_child_flow_id.as_deref(),
        Some(mail_flow.id.as_str())
    );
    assert_eq!(compose_res.current_step_order, Some(3));

    // Verify app switch failure before child flow #2 preserves child flow #1 work
    let spy_switch_fail = SpyDeviceDriver {
        action_calls: AtomicUsize::new(0),
        active_app: Mutex::new(None),
        fail_second_app_switch: true,
        step_fail_on_call: None,
    };
    let switch_fail_res = flows
        .execute_composed_flows(
            &ComposeRunRequest {
                device_id: "dev-1".to_owned(),
                run_id: Some("composed-run-2".to_owned()),
                user_uuid_id: None,
                flows: vec![
                    ComposeFlowItem {
                        flow_id: files_flow.id,
                        inputs: json!({ "filename": "report.pdf", "include_hidden": false }),
                        active_branches: Some(vec![]),
                    },
                    ComposeFlowItem {
                        flow_id: mail_flow.id,
                        inputs: json!({ "recipient": "ops@asodya.com", "subject": "Report" }),
                        active_branches: None,
                    },
                ],
                shared_inputs: json!({}),
                stop_on_failure: true,
                app_version: None,
                android_version: None,
                step_simulations: vec![],
            },
            &spy_switch_fail,
        )
        .await
        .expect("app switch verification failure");
    assert_eq!(switch_fail_res.status, "partial_failure");
    assert_eq!(switch_fail_res.completed_steps.len(), 1);
    assert_eq!(
        switch_fail_res
            .failed_step
            .as_ref()
            .and_then(|s| s.error_code.as_deref()),
        Some("app_switch_verification_failed")
    );

    // Verify DB persisted run_steps under one run_id
    let sqlite = db.as_sqlite().expect("sqlite");
    let count: i64 = sqlx::query("SELECT COUNT(*) as cnt FROM run_steps WHERE run_id = ?")
        .bind("composed-run-1")
        .fetch_one(sqlite)
        .await
        .expect("count run steps")
        .try_get("cnt")
        .expect("cnt");
    assert_eq!(count, 3);

    db.close().await;
}

struct DelayedScreenDriver {
    polls: AtomicUsize,
    match_on_poll: usize,
    snapshot: ScreenSnapshot,
}

impl DeviceDriver for DelayedScreenDriver {
    fn execute_action<'a>(
        &'a self,
        _device_id: &'a str,
        _package_name: &'a str,
        _action_type: &'a str,
        _selector: &'a Value,
        _params: &'a Value,
    ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>> {
        Box::pin(async move {
            Ok(DriverActionAck {
                duration_ms: 5,
                recovery_ms: 0,
                immediate_screen: None,
            })
        })
    }

    fn capture_screen<'a>(
        &'a self,
        _device_id: &'a str,
        _expected_package: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>> {
        Box::pin(async move {
            let n = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.match_on_poll {
                Ok(Some(self.snapshot.clone()))
            } else {
                Ok(None)
            }
        })
    }

    fn current_app_package<'a>(
        &'a self,
        _device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, DriverError>> {
        Box::pin(async move { Ok(Some(self.snapshot.package_name.clone())) })
    }

    fn launch_app<'a>(
        &'a self,
        _device_id: &'a str,
        _package_name: &'a str,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move { Ok(()) })
    }
}

#[tokio::test]
async fn bounded_wait_returns_immediately_when_expected_screen_appears() {
    let (_tmp, db, _settings) = setup_test_db().await;
    let recording = RecordingService::new(db.clone());
    let target = search_results_snapshot("Rust", vec!["Result"]);
    let expected = recording
        .upsert_screen(&target, None, Utc::now())
        .await
        .expect("upsert screen");

    let driver = DelayedScreenDriver {
        polls: AtomicUsize::new(0),
        match_on_poll: 2,
        snapshot: target,
    };

    let t0 = Instant::now();
    let outcome =
        wait_for_expected_screen(&driver, "dev-1", "com.example.shop", &expected, 1500, 10).await;
    let elapsed = t0.elapsed();

    assert!(elapsed < Duration::from_millis(500));
    match outcome {
        WaitScreenOutcome::Matched { polls, .. } => assert_eq!(polls, 2),
        other => panic!("expected Matched, got {other:?}"),
    }

    db.close().await;
}

#[derive(Clone, Default)]
struct TestAdbClient {
    xml_queue: Arc<Mutex<Vec<String>>>,
    fg_queue: Arc<Mutex<Vec<ForegroundAppComponent>>>,
    executed: Arc<Mutex<Vec<(String, AdbAction)>>>,
    default_xml: Arc<Mutex<String>>,
    default_fg: Arc<Mutex<Option<ForegroundAppComponent>>>,
}

impl TestAdbClient {
    fn new(default_pkg: &str, default_act: &str, default_xml: &str) -> Self {
        Self {
            xml_queue: Arc::new(Mutex::new(Vec::new())),
            fg_queue: Arc::new(Mutex::new(Vec::new())),
            executed: Arc::new(Mutex::new(Vec::new())),
            default_xml: Arc::new(Mutex::new(default_xml.to_owned())),
            default_fg: Arc::new(Mutex::new(Some((
                default_pkg.to_owned(),
                Some(default_act.to_owned()),
            )))),
        }
    }

    fn push_xml(&self, xml: &str) {
        self.xml_queue.lock().expect("lock").push(xml.to_owned());
    }

    fn push_fg(&self, pkg: &str, act: Option<&str>) {
        self.fg_queue
            .lock()
            .expect("lock")
            .push((pkg.to_owned(), act.map(ToOwned::to_owned)));
    }
}

impl AdbClient for TestAdbClient {
    fn list_devices(&self) -> BoxFuture<'_, Result<Vec<DiscoveredAdbDevice>, AdbError>> {
        Box::pin(async {
            Ok(vec![DiscoveredAdbDevice {
                endpoint: "192.168.1.50:5555".to_owned(),
                transport_type: AdbTransportKind::Wifi,
                auth_state: AdbAuthState::Authorized,
                model: Some("Redmi Note".to_owned()),
                product: Some("redmi".to_owned()),
                device_name: Some("redmi".to_owned()),
                transport_id: Some("1".to_owned()),
            }])
        })
    }

    fn probe_identity<'a>(
        &'a self,
        _endpoint: &'a str,
    ) -> BoxFuture<'a, Result<DeviceIdentityProbe, AdbError>> {
        Box::pin(async {
            Ok(DeviceIdentityProbe {
                hardware_serial: Some("HW-REDMI-77".to_owned()),
                android_id: Some("aid-redmi-77".to_owned()),
                manufacturer: Some("Xiaomi".to_owned()),
                model: Some("Redmi Note".to_owned()),
                android_version: Some("14".to_owned()),
                sdk_int: Some(34),
                is_emulator: false,
                avd_name: None,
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
        self.executed
            .lock()
            .expect("lock")
            .push((endpoint.to_owned(), action.clone()));
        let action_cloned = action.clone();
        Box::pin(async move {
            if let AdbAction::LaunchApp {
                package_name,
                activity,
            } = &action_cloned
            {
                *self.default_fg.lock().expect("lock") =
                    Some((package_name.clone(), activity.clone()));
            }
            if matches!(action_cloned, AdbAction::DumpHierarchy) {
                let mut q = self.xml_queue.lock().expect("lock");
                let xml = if !q.is_empty() {
                    q.remove(0)
                } else {
                    self.default_xml.lock().expect("lock").clone()
                };
                return Ok(AdbActionOutput {
                    action: "dump_hierarchy".to_owned(),
                    success: true,
                    byte_length: Some(xml.len()),
                    hierarchy_xml: Some(xml),
                    ..Default::default()
                });
            }
            Ok(AdbActionOutput {
                action: action_cloned.action_name().to_owned(),
                success: true,
                stdout: Some("ok".to_owned()),
                ..Default::default()
            })
        })
    }

    fn get_foreground_app<'a>(
        &'a self,
        _endpoint: &'a str,
    ) -> BoxFuture<'a, Result<Option<ForegroundAppComponent>, AdbError>> {
        Box::pin(async move {
            let mut q = self.fg_queue.lock().expect("lock");
            if !q.is_empty() {
                return Ok(Some(q.remove(0)));
            }
            Ok(self.default_fg.lock().expect("lock").clone())
        })
    }
}

#[derive(Clone, Default)]
struct NoopEmulatorManager;

impl EmulatorManager for NoopEmulatorManager {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        Box::pin(async {
            Ok(HostCapacity {
                cpu_percent: 5.0,
                cpu_cores: 4,
                total_memory_mb: 16384,
                available_memory_mb: 8192,
                used_memory_mb: 8192,
                running_emulators: 0,
                source: "noop".to_owned(),
            })
        })
    }
    fn start_avd<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        let avd = name.to_owned();
        Box::pin(async move { Err(EmulatorError::NotFound { name: avd }) })
    }
    fn stop_avd<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>> {
        let avd = name.to_owned();
        Box::pin(async move { Err(EmulatorError::NotFound { name: avd }) })
    }
    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>> {
        Box::pin(async { Vec::new() })
    }
}

const SEARCH_RESULTS_XML: &str = r#"<hierarchy rotation="0">
  <node class="android.widget.FrameLayout">
    <node resource-id="com.example.shop:id/search_box" class="android.widget.EditText" text="Rust" clickable="true"/>
    <node resource-id="com.example.shop:id/search_btn" class="android.widget.Button" text="Search" content-desc="Submit search" clickable="true"/>
    <node resource-id="com.example.shop:id/results_list" class="androidx.recyclerview.widget.RecyclerView" scrollable="true">
      <node resource-id="com.example.shop:id/result_item_0" class="android.widget.TextView" text="Rust" clickable="true"/>
    </node>
  </node>
</hierarchy>"#;

const HOME_XML: &str = r#"<hierarchy rotation="0">
  <node class="android.widget.FrameLayout">
    <node resource-id="com.example.shop:id/nav_home" class="android.widget.Button" text="Home" clickable="true"/>
    <node resource-id="com.example.shop:id/nav_cart" class="android.widget.Button" text="Cart" clickable="true"/>
  </node>
</hierarchy>"#;

#[tokio::test]
async fn http_api_crud_preserve_shared_steps_and_history_plus_routes() {
    let (_tmp, db, settings) = setup_test_db().await;
    let fake_adb = Arc::new(TestAdbClient::new(
        "com.example.shop",
        "SearchResultsActivity",
        SEARCH_RESULTS_XML,
    ));
    let devices = DeviceService::with_adapters(
        db.clone(),
        fake_adb.clone(),
        Arc::new(NoopEmulatorManager),
        Arc::new(ExperimentalIosStub::new()),
    );
    let discovered = devices.discover_devices(None).await.expect("discover");
    let dev_id = discovered.devices[0].id.clone();

    let system = SystemService::new(settings, db.clone(), RemoteClients::default());
    let app = build_router(AppState::new(system, LogHub::new()).with_devices(devices));

    // 1. Create shared step
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/steps")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Open Search",
                        "package_name": "com.example.shop",
                        "action_type": "tap",
                        "selector": { "id": "search_btn" }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::CREATED);
    let step_body = read_json(res).await;
    assert_eq!(step_body["message"]["code"], "shared_step_created");
    let shared_step_id = step_body["data"]["id"].as_str().expect("id").to_owned();

    // 2. Record observation & create flow referencing shared step
    let home = home_snapshot();
    let search = search_results_snapshot("Rust", vec!["Rust"]);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/observations/record")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "package_name": "com.example.shop",
                        "app_version": "1.0.0",
                        "android_version": "14",
                        "device_id": dev_id,
                        "from_screen": {
                            "package_name": "com.example.shop",
                            "activity_name": "HomeActivity",
                            "hierarchy_xml": HOME_XML
                        },
                        "to_screen": {
                            "package_name": "com.example.shop",
                            "activity_name": "SearchResultsActivity",
                            "hierarchy_xml": SEARCH_RESULTS_XML
                        },
                        "action_type": "tap",
                        "selector": { "id": "search_btn" },
                        "outcome_kind": "confirmed_arrival",
                        "duration_ms": 320
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::CREATED);
    let obs_body = read_json(res).await;
    let from_id = obs_body["data"]["from_screen"]["id"]
        .as_str()
        .expect("from_id")
        .to_owned();
    let to_id = obs_body["data"]["to_screen"]["id"]
        .as_str()
        .expect("to_id")
        .to_owned();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/flows")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Search Product",
                        "package_name": "com.example.shop",
                        "steps": [{
                            "name": "open_search_step",
                            "shared_step_id": shared_step_id,
                            "action_type": "",
                            "expected_screen_id": to_id
                        }],
                        "inputs": [{
                            "input_key": "query",
                            "input_type": "string",
                            "is_required": true
                        }]
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::CREATED);
    let flow_body = read_json(res).await;
    let flow_id = flow_body["data"]["id"]
        .as_str()
        .expect("flow id")
        .to_owned();
    assert_eq!(flow_body["data"]["steps"][0]["action_type"], "tap");

    // 3. Deterministic lookup GET /flows?app_package=...&q=...
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/flows?app_package=com.example.shop&q=Search")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let list_body = read_json(res).await;
    assert_eq!(list_body["data"].as_array().expect("arr").len(), 1);

    let _ = (home, search);
    // 4. Reject missing input over HTTP with 422 Option 2 envelope
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/flows/{flow_id}/execute"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "device_id": dev_id, "inputs": {} }).to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err_body = read_json(res).await;
    assert_eq!(err_body["message"]["code"], "missing_required_inputs");

    // 5. Execute flow in single HTTP request with valid inputs via real AdbDeviceDriver
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/flows/{flow_id}/execute"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "device_id": dev_id,
                        "inputs": { "query": "Rust" }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let exec_body = read_json(res).await;
    assert_eq!(exec_body["data"]["status"], "completed");
    assert_eq!(
        exec_body["data"]["completed_steps"][0]["outcome_kind"],
        "confirmed_arrival"
    );

    // 6. Delete flow -> shared step & transition history remain intact!
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/flows/{flow_id}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/steps/{shared_step_id}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/transitions?app_package=com.example.shop")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let trans_body = read_json(res).await;
    assert!(!trans_body["data"].as_array().expect("arr").is_empty());

    // 7. POST /routes/plan, POST /routes/navigate, POST /routes/benchmark, POST /devices/{id}/actions
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/routes/plan")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "app_package": "com.example.shop",
                        "current_screen_id": from_id,
                        "destination_screen_id": to_id
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let plan_body = read_json(res).await;
    assert_eq!(plan_body["data"]["planner_version"], "weighted-dijkstra-v1");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/routes/navigate")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "device_id": dev_id,
                        "app_package": "com.example.shop",
                        "current_screen_id": from_id,
                        "destination_screen_id": to_id
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let nav_body = read_json(res).await;
    assert_eq!(nav_body["data"]["status"], "completed");
    assert_eq!(nav_body["data"]["planner_version"], "weighted-dijkstra-v1");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/routes/benchmark")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let bench_body = read_json(res).await;
    assert_eq!(bench_body["data"]["weighted_wins_on_median_ms"], true);
    assert_eq!(bench_body["data"]["weighted_wins_on_p95_ms"], true);
    assert!(bench_body["data"]["by_device_profile"]["redmi"].is_object());
    assert!(bench_body["data"]["by_device_profile"]["emulator"].is_object());

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/devices/{dev_id}/recorded-actions"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "app_package": "com.example.shop",
                        "action_type": "tap",
                        "selector": { "id": "search_btn" }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let act_body = read_json(res).await;
    assert_eq!(
        act_body["data"]["step_outcome"]["outcome_kind"],
        "command_sent"
    );

    // 8. POST /flows/compose/plan and POST /flows/execute
    let compose_flow = serde_json::from_value::<Value>(json!({
        "name": "Compose Target",
        "package_name": "com.example.mail",
        "steps": [{
            "name": "compose_step",
            "action_type": "type_text",
            "params": { "body": "{{body}}" }
        }],
        "inputs": [{
            "input_key": "body",
            "input_type": "string",
            "is_required": true
        }]
    }))
    .expect("json");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/flows")
                .header("content-type", "application/json")
                .body(Body::from(compose_flow.to_string()))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::CREATED);
    let cflow_id = read_json(res).await["data"]["id"]
        .as_str()
        .expect("id")
        .to_owned();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/flows/compose/plan")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "device_id": dev_id,
                        "flows": [{
                            "flow_id": cflow_id,
                            "inputs": { "body": "hello" }
                        }]
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/flows/execute")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "device_id": dev_id,
                        "flows": [{
                            "flow_id": cflow_id,
                            "inputs": { "body": "hello" }
                        }]
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_json(res).await["data"]["status"], "completed");

    db.close().await;
}

#[test]
fn adb_foreground_app_parser_and_path_resolution() {
    let window_dump = r#"
      mCurrentFocus=Window{9a8b7c u0 StatusBar}
      mCurrentFocus=Window{123456 u0 com.example.shop/.SearchResultsActivity}
      mFocusedApp=AppWindowToken{abcdef token=Token{111} ActivityRecord{222 u0 com.example.shop/.HomeActivity t1}}
    "#;
    assert_eq!(
        parse_foreground_app(window_dump),
        Some((
            "com.example.shop".to_owned(),
            Some(".SearchResultsActivity".to_owned())
        ))
    );

    let activity_dump = r#"
      topResumedActivity=ActivityRecord{777 u0 com.example.mail/com.example.mail.ComposeActivity t9}
    "#;
    assert_eq!(
        parse_foreground_app(activity_dump),
        Some((
            "com.example.mail".to_owned(),
            Some("com.example.mail.ComposeActivity".to_owned())
        ))
    );

    let mut env_explicit = HashMap::new();
    env_explicit.insert("AUTODROID_ADB_PATH".to_owned(), "/custom/adb".to_owned());
    env_explicit.insert("ANDROID_HOME".to_owned(), "/sdk/home".to_owned());
    assert_eq!(
        resolve_adb_path_with(|k| env_explicit.get(k).cloned(), |_| true),
        Path::new("/custom/adb")
    );

    let mut env_home = HashMap::new();
    env_home.insert("ANDROID_HOME".to_owned(), "/sdk/home".to_owned());
    env_home.insert("ANDROID_SDK_ROOT".to_owned(), "/sdk/root".to_owned());
    assert_eq!(
        resolve_adb_path_with(
            |k| env_home.get(k).cloned(),
            |p| p == Path::new("/sdk/home/platform-tools/adb")
        ),
        Path::new("/sdk/home/platform-tools/adb")
    );

    let mut env_root = HashMap::new();
    env_root.insert("ANDROID_SDK_ROOT".to_owned(), "/sdk/root".to_owned());
    assert_eq!(
        resolve_adb_path_with(
            |k| env_root.get(k).cloned(),
            |p| p == Path::new("/sdk/root/platform-tools/adb")
        ),
        Path::new("/sdk/root/platform-tools/adb")
    );

    let empty_env: HashMap<String, String> = HashMap::new();
    assert_eq!(
        resolve_adb_path_with(|k| empty_env.get(k).cloned(), |_| false),
        Path::new("adb")
    );
}

#[tokio::test]
async fn adb_device_driver_full_timeout_no_200ms_cap_and_persists_device_id() {
    let (_tmp, db, _settings) = setup_test_db().await;
    let fake_adb = Arc::new(TestAdbClient::new(
        "com.example.shop",
        "HomeActivity",
        HOME_XML,
    ));
    let devices = DeviceService::with_adapters(
        db.clone(),
        fake_adb.clone(),
        Arc::new(NoopEmulatorManager),
        Arc::new(ExperimentalIosStub::new()),
    );
    let dev_id = devices
        .discover_devices(None)
        .await
        .expect("discover")
        .devices[0]
        .id
        .clone();

    let driver = AdbDeviceDriver::new(devices);
    let flows = FlowService::new(db.clone());
    let rec = RecordingService::new(db.clone());

    let expected = rec
        .upsert_screen(
            &ScreenSnapshot {
                package_name: "com.example.shop".to_owned(),
                activity_name: Some("SearchResultsActivity".to_owned()),
                title: None,
                hierarchy_xml: Some(SEARCH_RESULTS_XML.to_owned()),
                elements: vec![],
                app_version: None,
                android_version: Some("14".to_owned()),
                device_id: Some(dev_id.clone()),
                metadata: json!({}),
            },
            None,
            Utc::now(),
        )
        .await
        .expect("expected");

    // 1 initial fg entry for verify_or_switch_app, then 25 Home polls (~250ms) before SearchResults matches
    fake_adb.push_fg("com.example.shop", Some("HomeActivity"));
    for _ in 0..25 {
        fake_adb.push_xml(HOME_XML);
        fake_adb.push_fg("com.example.shop", Some("HomeActivity"));
    }
    fake_adb.push_xml(SEARCH_RESULTS_XML);
    fake_adb.push_fg("com.example.shop", Some("SearchResultsActivity"));

    let flow = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: None,
            name: "Slow Screen Flow".to_owned(),
            description: None,
            package_name: "com.example.shop".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "open_search".to_owned(),
                shared_step_id: None,
                child_flow_id: None,
                action_type: "tap".to_owned(),
                selector: json!({ "x": 100, "y": 200 }),
                params: json!({}),
                expected_screen_id: Some(expected.id.clone()),
                timeout_ms: 1500,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![],
        })
        .await
        .expect("flow");

    let res = flows
        .execute_flow(
            &flow.id,
            &ExecuteFlowRequest {
                device_id: dev_id.clone(),
                run_id: Some("run-full-timeout".to_owned()),
                user_uuid_id: None,
                inputs: json!({}),
                active_branches: None,
                app_version: Some("1.0.0".to_owned()),
                android_version: Some("14".to_owned()),
                step_simulations: vec![],
            },
            &driver,
        )
        .await
        .expect("execute slow screen");

    assert_eq!(res.status, "completed");
    assert_eq!(
        res.completed_steps[0].outcome_kind,
        ActionOutcomeKind::ConfirmedArrival
    );
    assert!(
        res.completed_steps[0].wait_elapsed_ms >= 200,
        "wait_elapsed_ms={} should exceed old 200ms cap",
        res.completed_steps[0].wait_elapsed_ms
    );

    let sqlite = db.as_sqlite().expect("sqlite");
    let persisted_dev_id: Option<String> = sqlx::query("SELECT device_id FROM runs WHERE id = ?")
        .bind("run-full-timeout")
        .fetch_one(sqlite)
        .await
        .expect("row")
        .try_get("device_id")
        .expect("col");
    assert_eq!(persisted_dev_id.as_deref(), Some(dev_id.as_str()));

    db.close().await;
}

#[tokio::test]
async fn auto_screen_capture_on_device_actions_creates_real_transitions_and_command_sent() {
    let (_tmp, db, settings) = setup_test_db().await;
    let fake_adb = Arc::new(TestAdbClient::new(
        "com.example.shop",
        "HomeActivity",
        HOME_XML,
    ));
    // Before action: HomeActivity + HOME_XML; After action: SearchResultsActivity + SEARCH_RESULTS_XML
    fake_adb.push_fg("com.example.shop", Some(".HomeActivity"));
    fake_adb.push_xml(HOME_XML);
    fake_adb.push_fg("com.example.shop", Some(".SearchResultsActivity"));
    fake_adb.push_xml(SEARCH_RESULTS_XML);

    let devices = DeviceService::with_adapters(
        db.clone(),
        fake_adb.clone(),
        Arc::new(NoopEmulatorManager),
        Arc::new(ExperimentalIosStub::new()),
    );
    let dev_id = devices
        .discover_devices(None)
        .await
        .expect("discover")
        .devices[0]
        .id
        .clone();

    let system = SystemService::new(settings, db.clone(), RemoteClients::default());
    let app = build_router(AppState::new(system, LogHub::new()).with_devices(devices));

    // Call POST /devices/{id}/actions with NO from_screen / to_screen
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/devices/{dev_id}/actions"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "action": { "type": "tap", "x": 200, "y": 300 }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json(res).await;
    let obs_id = body["data"]["observation_id"]
        .as_str()
        .expect("obs id")
        .to_owned();

    let rec = RecordingService::new(db.clone());
    let obs = rec
        .list_observations(Some("com.example.shop"), None, 10)
        .await
        .expect("obs");
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].id, obs_id);
    assert_eq!(obs[0].outcome_kind, ActionOutcomeKind::CommandSent);

    let screens = rec
        .list_screens(Some("com.example.shop"))
        .await
        .expect("screens");
    assert_eq!(screens.len(), 2);
    assert!(
        screens
            .iter()
            .any(|s| s.activity_name.as_deref() == Some(".HomeActivity"))
    );
    assert!(
        screens
            .iter()
            .any(|s| s.activity_name.as_deref() == Some(".SearchResultsActivity"))
    );

    let transitions = rec
        .list_transitions(Some("com.example.shop"), None)
        .await
        .expect("transitions");
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].success_count, 0);
    assert_eq!(
        transitions[0].last_outcome_kind,
        Some(ActionOutcomeKind::CommandSent)
    );

    db.close().await;
}

#[tokio::test]
async fn secret_inputs_and_sensitive_patterns_are_redacted_in_observations() {
    let (_tmp, db, _settings) = setup_test_db().await;
    let secret_val = "SuperSecretPin_998877";
    let secret_xml = r#"<hierarchy><node resource-id="com.example.bank:id/pin_box" class="android.widget.EditText" text="password=InlineSecret_123"/></hierarchy>"#;
    let fake_adb = Arc::new(TestAdbClient::new(
        "com.example.bank",
        "LoginActivity",
        secret_xml,
    ));
    let devices = DeviceService::with_adapters(
        db.clone(),
        fake_adb.clone(),
        Arc::new(NoopEmulatorManager),
        Arc::new(ExperimentalIosStub::new()),
    );
    let dev_id = devices
        .discover_devices(None)
        .await
        .expect("discover")
        .devices[0]
        .id
        .clone();

    let driver = AdbDeviceDriver::new(devices);
    let flows = FlowService::new(db.clone());

    let flow = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: None,
            name: "Bank Login".to_owned(),
            description: None,
            package_name: "com.example.bank".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "enter_pin".to_owned(),
                shared_step_id: None,
                child_flow_id: None,
                action_type: "type_text".to_owned(),
                selector: json!({ "id": "pin_box", "token": "Bearer Tok_ABC123" }),
                params: json!({ "text": "{{pin}}", "password": "{{pin}}" }),
                expected_screen_id: None,
                timeout_ms: 500,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![FlowInputSpec {
                id: None,
                flow_id: None,
                input_key: "pin".to_owned(),
                input_type: "string".to_owned(),
                is_required: true,
                is_secret: true,
                default_value: None,
                branch_name: None,
                description: None,
                created_at: None,
                updated_at: None,
            }],
        })
        .await
        .expect("create flow");

    let res = flows
        .execute_flow(
            &flow.id,
            &ExecuteFlowRequest {
                device_id: dev_id,
                run_id: Some("run-secret-check".to_owned()),
                user_uuid_id: None,
                inputs: json!({ "pin": secret_val }),
                active_branches: None,
                app_version: None,
                android_version: None,
                step_simulations: vec![],
            },
            &driver,
        )
        .await
        .expect("execute");
    assert_eq!(res.status, "completed");

    // Verify real secret WAS delivered to the ADB driver
    assert!(
        fake_adb
            .executed
            .lock()
            .expect("lock")
            .iter()
            .any(|(_, a)| matches!(a, AdbAction::TypeText { text } if text == secret_val))
    );

    // Verify persisted observations & run_steps NEVER contain raw secret or sensitive patterns
    let obs = flows
        .recording()
        .list_observations(Some("com.example.bank"), None, 20)
        .await
        .expect("obs");
    assert_eq!(obs.len(), 1);
    let sel_str = obs[0].selector.to_string();
    let payload_str = obs[0].action_payload.to_string();
    assert!(!sel_str.contains("Tok_ABC123"));
    assert!(!payload_str.contains(secret_val));
    assert!(payload_str.contains("[redacted]"));

    // Verify upsert_screen redacts password=... inside hierarchy_xml
    let rec = RecordingService::new(db.clone());
    let scr = rec
        .upsert_screen(
            &ScreenSnapshot {
                package_name: "com.example.bank".to_owned(),
                activity_name: Some("LoginActivity".to_owned()),
                title: None,
                hierarchy_xml: Some(secret_xml.to_owned()),
                elements: vec![],
                app_version: None,
                android_version: None,
                device_id: None,
                metadata: json!({}),
            },
            None,
            Utc::now(),
        )
        .await
        .expect("upsert");
    assert!(
        !scr.hierarchy_xml
            .as_deref()
            .unwrap_or("")
            .contains("InlineSecret_123")
    );

    db.close().await;
}

struct ReplanDriver {
    calls: AtomicUsize,
    wrong_screen: ScreenSnapshot,
    dest_screen: ScreenSnapshot,
}

impl DeviceDriver for ReplanDriver {
    fn execute_action<'a>(
        &'a self,
        _device_id: &'a str,
        _package_name: &'a str,
        action_type: &'a str,
        _selector: &'a Value,
        _params: &'a Value,
    ) -> BoxFuture<'a, Result<DriverActionAck, DriverError>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let wrong = self.wrong_screen.clone();
        let dest = self.dest_screen.clone();
        let action_owned = action_type.to_owned();
        Box::pin(async move {
            // Call 1: transient Unknown failure -> auto_retry_allowed retries!
            if n == 1 {
                return Err(DriverError::CommandFailed("transient glitch".to_owned()));
            }
            // Call 2 (retry of step 1): WrongScreen -> triggers replan from wrong_screen -> dest_screen!
            if n == 2 {
                return Ok(DriverActionAck {
                    duration_ms: 10,
                    recovery_ms: 50,
                    immediate_screen: Some(wrong),
                });
            }
            // Call 3 (replanned edge from wrong_screen -> dest_screen): ConfirmedArrival!
            assert_eq!(action_owned, "recover_to_dest");
            Ok(DriverActionAck {
                duration_ms: 12,
                recovery_ms: 0,
                immediate_screen: Some(dest),
            })
        })
    }

    fn capture_screen<'a>(
        &'a self,
        _device_id: &'a str,
        _expected_package: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ScreenSnapshot>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn current_app_package<'a>(
        &'a self,
        _device_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, DriverError>> {
        Box::pin(async { Ok(Some("com.example.shop".to_owned())) })
    }

    fn launch_app<'a>(
        &'a self,
        _device_id: &'a str,
        _package_name: &'a str,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn navigate_route_retries_and_replans_on_wrong_screen() {
    let (_tmp, db, _settings) = setup_test_db().await;
    insert_test_device(&db, "dev-1").await;
    let flows = FlowService::new(db.clone());
    let rec = RecordingService::new(db.clone());

    let home = home_snapshot();
    let wrong = ScreenSnapshot {
        package_name: "com.example.shop".to_owned(),
        activity_name: Some("PromoPopupActivity".to_owned()),
        title: Some("Promo".to_owned()),
        hierarchy_xml: None,
        elements: vec![ScreenElement {
            resource_id: Some("com.example.shop:id/dismiss_promo".to_owned()),
            class_name: Some("android.widget.Button".to_owned()),
            text: Some("Dismiss".to_owned()),
            clickable: true,
            ..Default::default()
        }],
        app_version: Some("1.0".to_owned()),
        android_version: Some("14".to_owned()),
        device_id: Some("dev-1".to_owned()),
        metadata: json!({}),
    };
    let dest = search_results_snapshot("Rust", vec!["Item"]);

    let home_rec = rec.upsert_screen(&home, None, Utc::now()).await.expect("h");
    let wrong_rec = rec
        .upsert_screen(&wrong, None, Utc::now())
        .await
        .expect("w");
    let dest_rec = rec.upsert_screen(&dest, None, Utc::now()).await.expect("d");

    // Primary route home -> dest
    rec.record_observation(&ScreenObservation {
        id: None,
        user_uuid_id: None,
        run_id: None,
        device_id: Some("dev-1".to_owned()),
        package_name: "com.example.shop".to_owned(),
        app_version: Some("1.0".to_owned()),
        android_version: Some("14".to_owned()),
        from_screen: None,
        from_screen_id: Some(home_rec.id.clone()),
        to_screen: None,
        to_screen_id: Some(dest_rec.id.clone()),
        expected_screen_id: None,
        transition_id: None,
        action_type: "tap".to_owned(),
        selector: json!({ "id": "search_btn" }),
        action_payload: json!({}),
        outcome_kind: ActionOutcomeKind::ConfirmedArrival,
        duration_ms: 100,
        recovery_ms: 0,
        repeatable: true,
        is_dangerous: false,
        is_relaunch: false,
        context: json!({}),
        observed_at: None,
    })
    .await
    .expect("edge 1");

    // Recovery route wrong -> dest
    rec.record_observation(&ScreenObservation {
        id: None,
        user_uuid_id: None,
        run_id: None,
        device_id: Some("dev-1".to_owned()),
        package_name: "com.example.shop".to_owned(),
        app_version: Some("1.0".to_owned()),
        android_version: Some("14".to_owned()),
        from_screen: None,
        from_screen_id: Some(wrong_rec.id.clone()),
        to_screen: None,
        to_screen_id: Some(dest_rec.id.clone()),
        expected_screen_id: None,
        transition_id: None,
        action_type: "recover_to_dest".to_owned(),
        selector: json!({ "id": "dismiss_promo" }),
        action_payload: json!({}),
        outcome_kind: ActionOutcomeKind::ConfirmedArrival,
        duration_ms: 120,
        recovery_ms: 0,
        repeatable: true,
        is_dangerous: false,
        is_relaunch: false,
        context: json!({}),
        observed_at: None,
    })
    .await
    .expect("edge 2");

    let driver = ReplanDriver {
        calls: AtomicUsize::new(0),
        wrong_screen: wrong,
        dest_screen: dest,
    };

    let nav_res = flows
        .navigate_route(
            &autodroid::domain::models::NavigateRouteRequest {
                device_id: "dev-1".to_owned(),
                run_id: Some("run-replan".to_owned()),
                user_uuid_id: None,
                plan_request: RoutePlanRequest {
                    package_name: "com.example.shop".to_owned(),
                    current_screen_id: home_rec.id,
                    destination_screen_id: dest_rec.id,
                    app_version: Some("1.0".to_owned()),
                    android_version: Some("14".to_owned()),
                    device_id: Some("dev-1".to_owned()),
                    allow_dangerous_actions: false,
                    allow_relaunch: false,
                    app_entry_screen_id: None,
                    relaunch_startup_ms: None,
                    max_alternatives: Some(2),
                    candidate_limit: None,
                    now: None,
                },
                timeout_ms_per_step: Some(500),
                step_simulations: vec![],
            },
            &driver,
        )
        .await
        .expect("navigate with retry and replan");

    assert_eq!(nav_res.status, "completed");
    assert_eq!(driver.calls.load(Ordering::SeqCst), 3);
    assert_eq!(nav_res.completed_steps.len(), 1);
    assert_eq!(nav_res.completed_steps[0].action_type, "recover_to_dest");

    db.close().await;
}

#[test]
fn planner_determinism_device_and_android_weights_and_python_v1_benchmark() {
    let now = Utc::now();
    let planner = WeightedDijkstraPlanner::new();

    // Equal-cost routes tie-break 100% deterministically across repeated invocations
    let equal_edges = vec![
        make_edge(
            "edge-b",
            "home",
            "dest",
            20,
            0,
            500,
            500.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "edge-a",
            "home",
            "dest",
            20,
            0,
            500,
            500.0,
            true,
            Some("1.0"),
        ),
    ];
    let req = RoutePlanRequest {
        package_name: "com.example.app".to_owned(),
        current_screen_id: "home".to_owned(),
        destination_screen_id: "dest".to_owned(),
        app_version: Some("1.0".to_owned()),
        android_version: Some("14".to_owned()),
        device_id: Some("dev-1".to_owned()),
        allow_dangerous_actions: false,
        allow_relaunch: false,
        app_entry_screen_id: None,
        relaunch_startup_ms: None,
        max_alternatives: Some(2),
        candidate_limit: None,
        now: Some(now),
    };
    let first_id = planner
        .plan(&req, &equal_edges, &[])
        .expect("plan")
        .selected_steps[0]
        .transition_id
        .clone();
    for _ in 0..20 {
        assert_eq!(
            planner
                .plan(&req, &equal_edges, &[])
                .expect("plan")
                .selected_steps[0]
                .transition_id,
            first_id
        );
    }

    // Device ID and Android version weights favor matching device context
    let mut edge_other_dev = make_edge(
        "other-dev",
        "home",
        "dest",
        15,
        0,
        400,
        500.0,
        true,
        Some("1.0"),
    );
    edge_other_dev.last_device_id = Some("emulator-5554".to_owned());
    edge_other_dev.last_android_version = Some("12".to_owned());

    let mut edge_redmi = make_edge(
        "redmi-dev",
        "home",
        "dest",
        15,
        0,
        420,
        500.0,
        true,
        Some("1.0"),
    );
    edge_redmi.last_device_id = Some("redmi-note-13".to_owned());
    edge_redmi.last_android_version = Some("14".to_owned());

    let redmi_req = RoutePlanRequest {
        device_id: Some("redmi-note-13".to_owned()),
        android_version: Some("14".to_owned()),
        ..req.clone()
    };
    let chosen = planner
        .plan(&redmi_req, &[edge_other_dev, edge_redmi], &[])
        .expect("device weighted plan");
    assert_eq!(chosen.selected_steps[0].transition_id, "redmi-dev");

    // Python v1 vs FewestSteps vs WeightedDijkstra across Redmi and Emulator profiles
    let bench_edges = vec![
        make_edge(
            "shortcut-fast-1",
            "home",
            "checkout",
            35,
            65,
            250,
            2800.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "shortcut-fast-2",
            "home",
            "checkout",
            30,
            70,
            300,
            2800.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "shortcut-fast-3",
            "home",
            "checkout",
            25,
            75,
            350,
            2800.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "reliable-1",
            "home",
            "cart",
            96,
            4,
            600,
            400.0,
            true,
            Some("1.0"),
        ),
        make_edge(
            "reliable-2",
            "cart",
            "checkout",
            96,
            4,
            600,
            400.0,
            true,
            Some("1.0"),
        ),
    ];
    let tasks = vec![
        BenchmarkTaskSpec {
            name: "redmi_task".to_owned(),
            request: RoutePlanRequest {
                current_screen_id: "home".to_owned(),
                destination_screen_id: "checkout".to_owned(),
                device_id: Some("redmi-1".to_owned()),
                ..req.clone()
            },
            transitions: bench_edges.clone(),
            observations: vec![],
            trials: 150,
            device_profile: Some("redmi".to_owned()),
        },
        BenchmarkTaskSpec {
            name: "emulator_task".to_owned(),
            request: RoutePlanRequest {
                current_screen_id: "home".to_owned(),
                destination_screen_id: "checkout".to_owned(),
                device_id: Some("emulator-5554".to_owned()),
                ..req
            },
            transitions: bench_edges,
            observations: vec![],
            trials: 150,
            device_profile: Some("emulator".to_owned()),
        },
    ];
    let res = run_planner_benchmark(&tasks, 99).expect("benchmark");
    assert_eq!(res.python_v1.planner_version, "python-v1-duration-top3");
    assert!(res.weighted_wins_on_confirmed_arrival_rate);
    assert!(res.weighted_wins_on_median_ms);
    assert!(res.weighted_wins_on_p95_ms);
    assert!(res.by_device_profile.contains_key("redmi"));
    assert!(res.by_device_profile.contains_key("emulator"));
}

#[tokio::test]
async fn flow_type_validation_nested_child_cycle_and_x_uuid_header() {
    let (_tmp, db, settings) = setup_test_db().await;
    let flows = FlowService::new(db.clone());

    let child = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: None,
            name: "Child Flow".to_owned(),
            description: None,
            package_name: "com.example.mail".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "child_step".to_owned(),
                shared_step_id: None,
                child_flow_id: None,
                action_type: "tap".to_owned(),
                selector: json!({}),
                params: json!({ "retries": "{{count}}" }),
                expected_screen_id: None,
                timeout_ms: 500,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![FlowInputSpec {
                id: None,
                flow_id: None,
                input_key: "count".to_owned(),
                input_type: "integer".to_owned(),
                is_required: true,
                is_secret: false,
                default_value: None,
                branch_name: None,
                description: None,
                created_at: None,
                updated_at: None,
            }],
        })
        .await
        .expect("child");

    let parent = flows
        .create_flow(&CreateFlowRequest {
            user_uuid_id: None,
            slug: None,
            name: "Parent Flow".to_owned(),
            description: None,
            package_name: "com.example.files".to_owned(),
            allow_dangerous_actions: false,
            config: json!({}),
            steps: vec![CreateFlowStepRequest {
                step_order: Some(1),
                name: "call_child".to_owned(),
                shared_step_id: None,
                child_flow_id: Some(child.id.clone()),
                action_type: "child_flow".to_owned(),
                selector: json!({}),
                params: json!({}),
                expected_screen_id: None,
                timeout_ms: 500,
                max_retries: 0,
                is_dangerous: false,
                repeatable: true,
            }],
            inputs: vec![],
        })
        .await
        .expect("parent");

    // Wrong type for integer input on nested child flow is rejected
    let type_err = flows
        .plan_composed_flows(&ComposeRunRequest {
            device_id: "dev-1".to_owned(),
            run_id: None,
            user_uuid_id: None,
            flows: vec![ComposeFlowItem {
                flow_id: parent.id.clone(),
                inputs: json!({ "count": "not_an_int" }),
                active_branches: None,
            }],
            shared_inputs: json!({}),
            stop_on_failure: true,
            app_version: None,
            android_version: None,
            step_simulations: vec![],
        })
        .await
        .expect_err("type validation must reject string for integer input");
    assert!(matches!(type_err, FlowError::Validation(_)));

    // Missing nested child flow input is rejected before device interaction
    let missing_err = flows
        .plan_composed_flows(&ComposeRunRequest {
            device_id: "dev-1".to_owned(),
            run_id: None,
            user_uuid_id: None,
            flows: vec![ComposeFlowItem {
                flow_id: parent.id.clone(),
                inputs: json!({}),
                active_branches: None,
            }],
            shared_inputs: json!({}),
            stop_on_failure: true,
            app_version: None,
            android_version: None,
            step_simulations: vec![],
        })
        .await
        .expect_err("missing nested child input must fail");
    assert!(matches!(
        missing_err,
        FlowError::MissingRequiredInputs { .. }
    ));

    // Cycle detection on child_flow_id in plan_composed_flows
    flows
        .update_flow(
            &child.id,
            &autodroid::domain::models::UpdateFlowRequest {
                steps: Some(vec![CreateFlowStepRequest {
                    step_order: Some(1),
                    name: "loop_back".to_owned(),
                    shared_step_id: None,
                    child_flow_id: Some(parent.id.clone()),
                    action_type: "child_flow".to_owned(),
                    selector: json!({}),
                    params: json!({}),
                    expected_screen_id: None,
                    timeout_ms: 500,
                    max_retries: 0,
                    is_dangerous: false,
                    repeatable: true,
                }]),
                ..Default::default()
            },
        )
        .await
        .expect("update cycle");
    let cycle_err = flows
        .plan_composed_flows(&ComposeRunRequest {
            device_id: "dev-1".to_owned(),
            run_id: None,
            user_uuid_id: None,
            flows: vec![ComposeFlowItem {
                flow_id: parent.id,
                inputs: json!({ "count": 2 }),
                active_branches: None,
            }],
            shared_inputs: json!({}),
            stop_on_failure: true,
            app_version: None,
            android_version: None,
            step_simulations: vec![],
        })
        .await
        .expect_err("cycle must be rejected");
    assert!(cycle_err.to_string().contains("cycle detected"));

    // Verify x-uuid header overrides untrusted JSON user_uuid_id in flow_routes
    let system = SystemService::new(settings, db.clone(), RemoteClients::default());
    let app = build_router(AppState::new(system, LogHub::new()));
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/flows")
                .header("content-type", "application/json")
                .header("x-uuid", "trusted-header-uuid")
                .body(Body::from(
                    json!({
                        "user_uuid_id": "spoofed-body-uuid",
                        "name": "Header Auth Flow",
                        "package_name": "com.example.shop",
                        "steps": [],
                        "inputs": []
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("res");
    assert_eq!(res.status(), StatusCode::CREATED);
    let created = read_json(res).await;
    assert_eq!(created["data"]["user_uuid_id"], "trusted-header-uuid");

    db.close().await;
}
