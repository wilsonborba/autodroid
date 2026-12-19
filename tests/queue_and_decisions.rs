use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tower::ServiceExt;

use autodroid::core::logs::LogHub;
use autodroid::core::settings::{ServiceKind, Settings};
use autodroid::dal::{DbPool, RemoteClients};
use autodroid::domain::SystemService;
use autodroid::domain::models::queue::{
    AccountCheckSpec, AnswerDecisionRequest, CreateDecisionRequest, DecisionOption,
    ListDecisionsQuery, PauseRunRequest, RecordStepIntentRequest, RecordStepOutcomeRequest,
    ResumeRunRequest, ResumeTargetStatus, RunStatus, StepOutcomeKind, SubmitRunRequest,
};
use autodroid::domain::services::queue::{QueueError, QueueService};
use autodroid::domain::tasks::dispatcher::{
    BoxFuture, DispatchTickResult, DispatcherConfig, QueueDispatcher, StepExecutionOutcome,
    StepExecutionRequest, StepExecutor, WorkerDevice,
};
use autodroid::presentation::api::{AppState, build_router};

async fn setup_test_env() -> (TempDir, DbPool, QueueService, axum::Router) {
    let temp = TempDir::new().expect("temp dir");
    let db_path = temp.path().join("queue_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("connect sqlite");
    let remote = RemoteClients::default();
    let hub = LogHub::new();
    let system = SystemService::new(settings, db.clone(), remote);
    let state = AppState::new(system, hub);
    let router = build_router(state);
    let queue = QueueService::new(db.clone());
    (temp, db, queue, router)
}

async fn reopen_sqlite_queue(temp: &TempDir) -> (DbPool, QueueService) {
    let db_path = temp.path().join("queue_test.db");
    let mut env = HashMap::new();
    env.insert(
        "AUTODROID_SQLITE_PATH".to_owned(),
        db_path.to_string_lossy().into_owned(),
    );
    let settings = Settings::from_map(ServiceKind::Engine, &env).expect("settings");
    let db = DbPool::connect(&settings).await.expect("reopen sqlite");
    let queue = QueueService::new(db.clone());
    (db, queue)
}

async fn seed_device(db: &DbPool, id: &str) {
    let pool = db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO devices (id, serial, display_name, state, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, 'online', 1, ?, ?)",
    )
    .bind(id)
    .bind(format!("serial-{id}"))
    .bind(format!("Device {id}"))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .expect("seed device");
}

async fn seed_flow_with_inputs(db: &DbPool, flow_id: &str, slug: &str, config_json: Value) {
    let pool = db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO saved_flows (id, slug, name, package_name, version, is_active, allow_dangerous_actions, config_json, created_at, updated_at) \
         VALUES (?, ?, ?, 'com.example.app', 1, 1, 0, ?, ?, ?)",
    )
    .bind(flow_id)
    .bind(slug)
    .bind(format!("Flow {slug}"))
    .bind(config_json.to_string())
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .expect("seed flow");
}

async fn seed_flow_input(
    db: &DbPool,
    flow_id: &str,
    input_key: &str,
    input_type: &str,
    is_required: bool,
    is_secret: bool,
) {
    let pool = db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO flow_inputs (id, flow_id, input_key, input_type, is_required, is_secret, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(flow_id)
    .bind(input_key)
    .bind(input_type)
    .bind(i64::from(is_required))
    .bind(i64::from(is_secret))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .expect("seed flow input");
}

async fn seed_screen_and_transition(
    db: &DbPool,
    package_name: &str,
    from_id: &str,
    to_id: &str,
    action_type: &str,
) {
    let pool = db.as_sqlite().expect("sqlite pool");
    let now = Utc::now().to_rfc3339();
    for sid in [from_id, to_id] {
        sqlx::query(
            "INSERT OR IGNORE INTO recorded_screens (id, package_name, fingerprint, structural_signature, first_seen_at, last_seen_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(sid)
        .bind(package_name)
        .bind(format!("fp-{sid}"))
        .bind(format!("sig-{sid}"))
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .expect("seed screen");
    }
    sqlx::query(
        "INSERT INTO recorded_transitions (id, package_name, from_screen_id, to_screen_id, action_type, selector_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, '{\"text\":\"Back\"}', ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(package_name)
    .bind(from_id)
    .bind(to_id)
    .bind(action_type)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .expect("seed transition");
}

async fn read_json(response: axum::response::Response) -> Value {
    let mut stream = response.into_body().into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.expect("chunk"));
    }
    serde_json::from_slice(&buf).expect("valid json")
}

async fn http_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    x_uuid: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(uuid) = x_uuid {
        builder = builder.header("x-uuid", uuid);
    }
    let req = if let Some(b) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .expect("build request")
    } else {
        builder.body(Body::empty()).expect("build request")
    };
    let res = app.clone().oneshot(req).await.expect("send request");
    let status = res.status();
    let json = read_json(res).await;
    (status, json)
}

#[tokio::test]
async fn atomic_claim_prevents_double_claim_across_concurrent_workers() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    for i in 0..8 {
        seed_device(&db, &format!("dev-{i}")).await;
    }

    let run = queue
        .submit_run(SubmitRunRequest::default(), None)
        .await
        .expect("submit single run");

    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let q = queue.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            q.claim_next_run(&format!("dev-{i}"), &format!("worker-{i}"), &[])
                .await
                .expect("claim attempt")
        }));
    }

    let mut winners = Vec::new();
    for handle in handles {
        if let Some(claimed) = handle.await.expect("join worker") {
            winners.push(claimed);
        }
    }

    assert_eq!(winners.len(), 1, "exactly one worker must claim the run");
    assert_eq!(winners[0].id, run.id);
    assert_eq!(winners[0].status, RunStatus::Running);
    db.close().await;
}

struct ParallelBarrierExecutor {
    barrier: Arc<Barrier>,
    entered: AtomicUsize,
}

impl StepExecutor for ParallelBarrierExecutor {
    fn execute_step(&self, request: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome> {
        Box::pin(async move {
            self.entered.fetch_add(1, Ordering::SeqCst);
            // Both devices must enter execute_step concurrently to pass the barrier.
            let arrived = tokio::time::timeout(Duration::from_secs(3), self.barrier.wait()).await;
            assert!(
                arrived.is_ok(),
                "expected separate devices to execute in parallel on {}",
                request.device_id
            );
            StepExecutionOutcome::Completed {
                output: Some(json!({ "device_id": request.device_id })),
                observed_screen: Some(json!({ "screen_id": "done" })),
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

#[tokio::test]
async fn separate_eligible_devices_execute_runs_in_parallel() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-a").await;
    seed_device(&db, "dev-b").await;

    let run_a = queue
        .submit_run(SubmitRunRequest::default(), None)
        .await
        .expect("submit run a");
    let run_b = queue
        .submit_run(SubmitRunRequest::default(), None)
        .await
        .expect("submit run b");

    let executor = Arc::new(ParallelBarrierExecutor {
        barrier: Arc::new(Barrier::new(2)),
        entered: AtomicUsize::new(0),
    });
    let dispatcher =
        QueueDispatcher::new(queue.clone(), executor.clone(), DispatcherConfig::default());

    let devices = vec![
        WorkerDevice::new("dev-a", "w-a", vec![]),
        WorkerDevice::new("dev-b", "w-b", vec![]),
    ];
    let results = dispatcher.run_once_parallel(&devices).await;
    assert_eq!(executor.entered.load(Ordering::SeqCst), 2);
    for (_dev, res) in results {
        assert!(matches!(res, Ok(DispatchTickResult::Completed(_))));
    }

    let a_after = queue.get_run(&run_a.id).await.expect("get a");
    let b_after = queue.get_run(&run_b.id).await.expect("get b");
    assert_eq!(a_after.status, RunStatus::Completed);
    assert_eq!(b_after.status, RunStatus::Completed);
    assert_ne!(a_after.device_id, b_after.device_id);
    db.close().await;
}

#[tokio::test]
async fn priority_fifo_non_preemptive_and_boundary_pause() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-1").await;

    // Submit three runs targeting dev-1: low, med1, med2 (FIFO tie-break on med1 vs med2).
    let low = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-1".to_owned()),
                priority: Some(50),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("low");
    let med1 = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-1".to_owned()),
                priority: Some(100),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("med1");
    tokio::time::sleep(Duration::from_millis(5)).await;
    let med2 = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-1".to_owned()),
                priority: Some(100),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("med2");

    // Claim first -> med1 wins (priority 100, older than med2).
    let claimed = queue
        .claim_next_run("dev-1", "w-1", &[])
        .await
        .expect("claim")
        .expect("should claim");
    assert_eq!(claimed.id, med1.id);

    // Higher-priority arrival MUST NOT preempt active med1.
    let urgent = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-1".to_owned()),
                priority: Some(999),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("urgent");

    let second_claim = queue
        .claim_next_run("dev-1", "w-1", &[])
        .await
        .expect("claim while busy");
    assert!(second_claim.is_none(), "active run must not be preempted");
    assert_eq!(
        queue.get_run(&med1.id).await.unwrap().status,
        RunStatus::Running
    );

    // Explicit pause requests boundary pause and does not kill active action immediately.
    let pause_req = queue
        .request_pause(
            &med1.id,
            PauseRunRequest {
                reason: Some("operator_break".to_owned()),
                observed_screen: None,
            },
        )
        .await
        .expect("request pause");
    assert_eq!(pause_req.status, RunStatus::Running);
    assert!(pause_req.pause_requested);

    // Complete current action boundary -> releases device.
    let paused = queue
        .finalize_boundary_pause(&med1.id, Some(&json!({ "screen_id": "mid_flow" })))
        .await
        .expect("finalize pause");
    assert_eq!(paused.status, RunStatus::Paused);
    assert!(paused.reserved_device_id.is_none());

    // Now urgent (999) is claimed next!
    let next = queue
        .claim_next_run("dev-1", "w-1", &[])
        .await
        .expect("claim after pause")
        .expect("urgent claimed");
    assert_eq!(next.id, urgent.id);
    queue.complete_run(&urgent.id, None).await.unwrap();

    // Next is med2 (100), then low (50).
    let next2 = queue
        .claim_next_run("dev-1", "w-1", &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next2.id, med2.id);
    queue.complete_run(&med2.id, None).await.unwrap();

    let next3 = queue
        .claim_next_run("dev-1", "w-1", &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next3.id, low.id);
    db.close().await;
}

struct PauseBoundaryExecutor {
    queue: QueueService,
    step_count: AtomicUsize,
}

impl StepExecutor for PauseBoundaryExecutor {
    fn execute_step(&self, request: StepExecutionRequest) -> BoxFuture<'_, StepExecutionOutcome> {
        let queue = self.queue.clone();
        Box::pin(async move {
            let n = self.step_count.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Request pause DURING step 1; step 1 must finish cleanly, step 2 must NOT run.
                queue
                    .request_pause(
                        &request.run.id,
                        PauseRunRequest {
                            reason: Some("mid_step_pause".to_owned()),
                            observed_screen: None,
                        },
                    )
                    .await
                    .expect("pause during step 1");
            }
            StepExecutionOutcome::Completed {
                output: Some(json!({ "step": n + 1 })),
                observed_screen: Some(json!({ "screen_id": "after_step_1" })),
                screen_id: None,
                has_more_steps: true,
                next_step_name: Some("step_2".to_owned()),
                next_intent: None,
                next_repeatable: false,
                duration_ms: 10,
            }
        })
    }
}

#[tokio::test]
async fn dispatcher_finishes_current_action_then_pauses_and_releases_device() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-p").await;

    let run = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-p".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let executor = Arc::new(PauseBoundaryExecutor {
        queue: queue.clone(),
        step_count: AtomicUsize::new(0),
    });
    let dispatcher =
        QueueDispatcher::new(queue.clone(), executor.clone(), DispatcherConfig::default());
    let tick = dispatcher
        .tick_device(&WorkerDevice::new("dev-p", "w-p", vec![]))
        .await
        .unwrap();

    assert!(matches!(tick, DispatchTickResult::Paused(_)));
    assert_eq!(executor.step_count.load(Ordering::SeqCst), 1);

    let steps = queue.get_run_steps(&run.id).await.unwrap();
    assert_eq!(steps.len(), 1);
    assert!(steps[0].intent.is_some());
    assert_eq!(steps[0].outcome_kind.as_deref(), Some("success"));

    let after = queue.get_run(&run.id).await.unwrap();
    assert_eq!(after.status, RunStatus::Paused);
    assert!(after.reserved_device_id.is_none());
    db.close().await;
}

#[tokio::test]
async fn disconnect_preserves_progress_and_unknown_outcome_never_auto_retries() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-d").await;

    // 1. Default auto_continue_after_disconnect is OFF.
    let run_off = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-d".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(!run_off.auto_continue_after_disconnect);
    let _ = queue.claim_next_run("dev-d", "w-d", &[]).await.unwrap();
    let step1 = queue
        .record_step_intent(
            &run_off.id,
            RecordStepIntentRequest {
                step_order: 1,
                step_name: "open_app".to_owned(),
                flow_step_id: None,
                attempt: 1,
                intent: json!({ "action": "launch" }),
                repeatable: true,
                device_id: Some("dev-d".to_owned()),
            },
        )
        .await
        .unwrap();
    queue
        .record_step_outcome(
            &run_off.id,
            RecordStepOutcomeRequest {
                step_id: step1.id,
                status: "completed".to_owned(),
                outcome_kind: StepOutcomeKind::Success,
                screen_id: None,
                output: None,
                observed_screen: Some(json!({ "screen_id": "home" })),
                duration_ms: Some(120),
                error_code: None,
                error_message: None,
            },
        )
        .await
        .unwrap();

    let disc = queue
        .handle_disconnect(
            &run_off.id,
            "usb_dropped",
            Some(&json!({ "screen_id": "home" })),
        )
        .await
        .unwrap();
    assert_eq!(disc.id, run_off.id);
    assert_eq!(disc.status, RunStatus::Disconnected);
    assert_eq!(disc.current_step_order, Some(1));

    // 2. auto_continue_after_disconnect ON re-queues normal disconnect.
    let run_on = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-d".to_owned()),
                auto_continue_after_disconnect: Some(true),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let _ = queue.claim_next_run("dev-d", "w-d", &[]).await.unwrap();
    let requeued = queue
        .handle_disconnect(&run_on.id, "transient_drop", None)
        .await
        .unwrap();
    assert_eq!(requeued.status, RunStatus::Queued);

    // 3. Even with auto_continue_after_disconnect ON, unknown external-effect NEVER auto-retries!
    let _ = queue.claim_next_run("dev-d", "w-d", &[]).await.unwrap();
    let payment_step = queue
        .record_step_intent(
            &run_on.id,
            RecordStepIntentRequest {
                step_order: 2,
                step_name: "submit_payment".to_owned(),
                flow_step_id: None,
                attempt: 1,
                intent: json!({ "action": "tap_pay" }),
                repeatable: false,
                device_id: Some("dev-d".to_owned()),
            },
        )
        .await
        .unwrap();
    queue
        .record_step_outcome(
            &run_on.id,
            RecordStepOutcomeRequest {
                step_id: payment_step.id,
                status: "unknown".to_owned(),
                outcome_kind: StepOutcomeKind::Unknown,
                screen_id: None,
                output: None,
                observed_screen: None,
                duration_ms: Some(5000),
                error_code: Some("timeout_after_tap".to_owned()),
                error_message: Some("Timed out after tapping submit.".to_owned()),
            },
        )
        .await
        .unwrap();

    let after_unknown = queue.get_run(&run_on.id).await.unwrap();
    assert_eq!(after_unknown.status, RunStatus::PausedUnknownOutcome);

    // Disconnect handling must ALSO refuse to auto-requeue.
    let still_paused = queue
        .handle_disconnect(&run_on.id, "late_disconnect", None)
        .await
        .unwrap();
    assert_eq!(still_paused.status, RunStatus::PausedUnknownOutcome);

    // Resume without explicit acknowledgement must fail.
    let err = queue
        .resume_run(&run_on.id, ResumeRunRequest::default())
        .await
        .expect_err("must require ack");
    assert_eq!(err.code(), "unknown_outcome_ack_required");

    // Resume WITH acknowledge_unknown_outcome=true succeeds.
    let resumed = queue
        .resume_run(
            &run_on.id,
            ResumeRunRequest {
                acknowledge_unknown_outcome: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.run.status, RunStatus::Queued);
    db.close().await;
}

#[tokio::test]
async fn sign_in_takeover_reserves_only_affected_device_and_verifies_account_on_resume() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-auth").await;
    seed_device(&db, "dev-free").await;

    let run_auth = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-auth".to_owned()),
                account_check: Some(AccountCheckSpec {
                    expected_account_id: Some("acct-123".to_owned()),
                    expected_handle: Some("@wilson".to_owned()),
                    expected_email_hash: None,
                    expected_screen_id: Some("feed_home".to_owned()),
                    required: true,
                    description: Some("Verify primary account".to_owned()),
                }),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let run_other_same_dev = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-auth".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let run_free_dev = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-free".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    // Claim auth run on dev-auth and trigger sign-in takeover.
    let claimed = queue
        .claim_next_run("dev-auth", "w-1", &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, run_auth.id);
    let (paused, notice) = queue
        .pause_for_sign_in(
            &run_auth.id,
            "sign_in_required",
            Some(&json!({ "screen_id": "login_wall" })),
        )
        .await
        .unwrap();
    assert_eq!(paused.status, RunStatus::WaitingForSignIn);
    assert_eq!(paused.reserved_device_id.as_deref(), Some("dev-auth"));
    assert_eq!(notice.reserved_device_id.as_deref(), Some("dev-auth"));

    // dev-auth MUST remain reserved (cannot claim queued work for dev-auth).
    let blocked = queue.claim_next_run("dev-auth", "w-1", &[]).await.unwrap();
    assert!(blocked.is_none());

    // dev-free MUST continue working unimpeded!
    let free_claimed = queue
        .claim_next_run("dev-free", "w-2", &[])
        .await
        .unwrap()
        .expect("other device must not be blocked");
    assert_eq!(free_claimed.id, run_free_dev.id);

    // Resume while sign-in still detected -> rejected.
    let err = queue
        .resume_run(
            &run_auth.id,
            ResumeRunRequest {
                sign_in_detected: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect_err("sign-in still active");
    assert_eq!(err.code(), "sign_in_still_required");

    // Resume with wrong account -> rejected.
    let err = queue
        .resume_run(
            &run_auth.id,
            ResumeRunRequest {
                observed_account_id: Some("acct-wrong".to_owned()),
                observed_handle: Some("@other".to_owned()),
                observed_screen: Some(json!({ "screen_id": "feed_home" })),
                ..Default::default()
            },
        )
        .await
        .expect_err("wrong account");
    assert_eq!(err.code(), "account_check_failed");

    // Resume with verified account & screen -> succeeds!
    let resumed = queue
        .resume_run(
            &run_auth.id,
            ResumeRunRequest {
                observed_account_id: Some("acct-123".to_owned()),
                observed_handle: Some("@wilson".to_owned()),
                observed_screen: Some(json!({ "screen_id": "feed_home" })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.run.status, RunStatus::Queued);
    assert_eq!(resumed.resume_context.unwrap().verified_account, Some(true));

    // Test cancel releases device.
    let _ = queue.claim_next_run("dev-auth", "w-1", &[]).await.unwrap();
    let _ = queue
        .pause_for_sign_in(&run_auth.id, "2fa_prompt", None)
        .await
        .unwrap();
    queue
        .cancel_run(&run_auth.id, Some("user_cancelled".to_owned()))
        .await
        .unwrap();
    let unlocked = queue
        .claim_next_run("dev-auth", "w-1", &[])
        .await
        .unwrap()
        .expect("cancel must release device");
    assert_eq!(unlocked.id, run_other_same_dev.id);
    db.close().await;
}

#[tokio::test]
async fn decisions_survive_restart_timeout_respects_stop_all_and_restores_context() {
    let (temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-dec-1").await;
    seed_device(&db, "dev-dec-2").await;
    seed_flow_with_inputs(
        &db,
        "flow-keep",
        "flow-keep",
        json!({ "version_tag": "original" }),
    )
    .await;
    seed_screen_and_transition(
        &db,
        "com.example.app",
        "popup_screen",
        "target_screen",
        "tap",
    )
    .await;

    // Default wait seconds is 900 (15 minutes).
    let ctrl = queue.get_queue_control().await.unwrap();
    assert_eq!(ctrl.default_decision_wait_seconds, 900);

    let run1 = queue
        .submit_run(
            SubmitRunRequest {
                flow_id: Some("flow-keep".to_owned()),
                device_id: Some("dev-dec-1".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let run2 = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-dec-2".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let waiting_on_dev1 = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-dec-1".to_owned()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let _ = queue.claim_next_run("dev-dec-1", "w-1", &[]).await.unwrap();
    let _ = queue.claim_next_run("dev-dec-2", "w-2", &[]).await.unwrap();

    let options = vec![
        DecisionOption {
            id: "opt_a".to_owned(),
            label: "Continue with A".to_owned(),
            description: Some("Safe choice".to_owned()),
            action_hint: None,
            is_dangerous: false,
        },
        DecisionOption {
            id: "opt_b".to_owned(),
            label: "Skip step".to_owned(),
            description: None,
            action_hint: None,
            is_dangerous: false,
        },
    ];

    let (_r1, dec1, notice1) = queue
        .pause_for_decision(
            &run1.id,
            CreateDecisionRequest {
                decision_type: "unexpected_dialog".to_owned(),
                question: "Which option should we pick?".to_owned(),
                options: options.clone(),
                run_step_id: None,
                reason: Some("unexpected_prompt".to_owned()),
                wait_seconds: None, // Uses default 900s!
                target_context: Some(json!({
                    "app": "com.example.app",
                    "screen_id": "target_screen",
                })),
                observed_screen: Some(json!({ "screen_id": "target_screen" })),
            },
            None,
        )
        .await
        .unwrap();

    // A9.1.D: pause notice itself includes question and options!
    assert_eq!(
        notice1.question.as_deref(),
        Some("Which option should we pick?")
    );
    assert_eq!(notice1.options.len(), 2);
    assert_eq!(dec1.wait_seconds, Some(900));

    let (_r2, dec2, _notice2) = queue
        .pause_for_decision(
            &run2.id,
            CreateDecisionRequest {
                decision_type: "choice".to_owned(),
                question: "Second run question?".to_owned(),
                options: options.clone(),
                run_step_id: None,
                reason: None,
                wait_seconds: Some(60),
                target_context: None,
                observed_screen: None,
            },
            None,
        )
        .await
        .unwrap();

    // Simulate engine restart by closing and reopening SQLite DB!
    db.close().await;
    let (db2, queue2) = reopen_sqlite_queue(&temp).await;

    let persisted = queue2.get_decision(&dec1.id).await.unwrap();
    assert_eq!(persisted.status, "pending");
    assert_eq!(persisted.question, "Which option should we pick?");
    assert_eq!(persisted.options.len(), 2);
    let detail = queue2.get_run_detail(&run1.id).await.unwrap();
    assert_eq!(
        detail.pause_notice.unwrap().question.as_deref(),
        Some("Which option should we pick?")
    );

    // Queue-wide STOP blocks even timeout recovery!
    queue2
        .stop_queue(Some("maintenance".to_owned()), Some("user-1".to_owned()))
        .await
        .unwrap();
    let far_future = Utc::now() + ChronoDuration::seconds(3600);
    let released_during_stop = queue2
        .release_expired_reservations(far_future)
        .await
        .unwrap();
    assert!(released_during_stop.is_empty());
    assert_eq!(
        queue2
            .get_run(&run1.id)
            .await
            .unwrap()
            .reserved_device_id
            .as_deref(),
        Some("dev-dec-1")
    );

    // Resume queue -> timeout expiry releases dev-dec-1 while preserving decision & run progress!
    queue2.resume_queue().await.unwrap();
    let released = queue2
        .release_expired_reservations(far_future)
        .await
        .unwrap();
    assert!(released.contains(&run1.id));
    assert!(released.contains(&run2.id));

    let r1_after_exp = queue2.get_run(&run1.id).await.unwrap();
    assert_eq!(r1_after_exp.status, RunStatus::WaitingForDecision);
    assert!(r1_after_exp.reserved_device_id.is_none());
    assert_eq!(
        queue2.get_decision(&dec1.id).await.unwrap().status,
        "pending"
    );

    // Freed device can now claim waiting queued work!
    let reclaimed = queue2
        .claim_next_run("dev-dec-1", "w-1", &[])
        .await
        .unwrap()
        .expect("released device must accept eligible queued work");
    assert_eq!(reclaimed.id, waiting_on_dev1.id);

    // A9.3 context restore tests: graph path, unreachable_target, target_gone.
    let graph_plan = queue2
        .restore_context_on_resume(
            &run1.id,
            dec1.target_context.as_ref(),
            Some(&json!({ "screen_id": "popup_screen", "package_name": "com.example.app" })),
            false,
        )
        .await
        .unwrap();
    assert_eq!(graph_plan.status, ResumeTargetStatus::NeedsRestore);
    assert_eq!(graph_plan.restore_steps.len(), 1);
    assert_eq!(graph_plan.restore_steps[0].source, "graph");

    let unreachable_plan = queue2
        .restore_context_on_resume(
            &run1.id,
            dec1.target_context.as_ref(),
            Some(&json!({ "screen_id": "unknown_screen", "package_name": "com.example.app" })),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        unreachable_plan.status,
        ResumeTargetStatus::UnreachableTarget
    );

    let gone_plan = queue2
        .restore_context_on_resume(
            &run1.id,
            dec1.target_context.as_ref(),
            Some(&json!({ "screen_id": "target_screen", "target_exists": false })),
            false,
        )
        .await
        .unwrap();
    assert_eq!(gone_plan.status, ResumeTargetStatus::TargetGone);

    // Answer dec1 selectively -> advances run1 ONLY, leaves dec2 pending, never edits saved_flows!
    let answered = queue2
        .answer_decision(
            &run1.id,
            &dec1.id,
            AnswerDecisionRequest {
                selected_option: "opt_a".to_owned(),
                resolution_payload: Some(json!({ "note": "one-time" })),
                answer_note: Some("one-run override".to_owned()),
                observed_screen: Some(
                    json!({ "screen_id": "popup_screen", "package_name": "com.example.app" }),
                ),
                target_gone: None,
            },
            Some("user-1".to_owned()),
        )
        .await
        .unwrap();
    assert_eq!(answered.run.status, RunStatus::Queued);
    assert_eq!(answered.decision.status, "applied");
    assert_eq!(
        queue2.get_decision(&dec2.id).await.unwrap().status,
        "pending"
    );
    assert_eq!(
        queue2.get_run(&run2.id).await.unwrap().status,
        RunStatus::WaitingForDecision
    );

    let pending_left = queue2
        .list_decisions(ListDecisionsQuery {
            status: Some("pending".to_owned()),
            run_id: None,
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(pending_left.len(), 1);
    assert_eq!(pending_left[0].id, dec2.id);

    // Saved flow config must be completely unchanged.
    let saved_cfg: String =
        sqlx::query_scalar("SELECT config_json FROM saved_flows WHERE id = 'flow-keep'")
            .fetch_one(db2.as_sqlite().unwrap())
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&saved_cfg).unwrap(),
        json!({ "version_tag": "original" })
    );

    db2.close().await;
}

#[tokio::test]
async fn orphan_recovery_respects_unknown_outcome_and_auto_continue_flag() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-o1").await;
    seed_device(&db, "dev-o2").await;

    let run_disc = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-o1".to_owned()),
                auto_continue_after_disconnect: Some(false),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let run_auto = queue
        .submit_run(
            SubmitRunRequest {
                device_id: Some("dev-o2".to_owned()),
                auto_continue_after_disconnect: Some(true),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

    let _ = queue.claim_next_run("dev-o1", "w-1", &[]).await.unwrap();
    let _ = queue.claim_next_run("dev-o2", "w-2", &[]).await.unwrap();

    // Backdate heartbeats so both look orphaned.
    let old = (Utc::now() - ChronoDuration::seconds(300)).to_rfc3339();
    sqlx::query("UPDATE runs SET heartbeat_at = ?")
        .bind(&old)
        .execute(db.as_sqlite().unwrap())
        .await
        .unwrap();

    let recovered = queue
        .recover_orphans(Utc::now() - ChronoDuration::seconds(60))
        .await
        .unwrap();
    assert_eq!(recovered.len(), 2);
    assert_eq!(
        queue.get_run(&run_disc.id).await.unwrap().status,
        RunStatus::Disconnected
    );
    assert_eq!(
        queue.get_run(&run_auto.id).await.unwrap().status,
        RunStatus::Queued
    );
    db.close().await;
}

#[tokio::test]
async fn recover_orphans_catches_stale_running_row_with_null_heartbeat() {
    let (_temp, db, queue, _app) = setup_test_env().await;
    seed_device(&db, "dev-null-hb").await;

    let stale_ts = (Utc::now() - ChronoDuration::seconds(300)).to_rfc3339();
    let fresh_ts = Utc::now().to_rfc3339();
    let pool = db.as_sqlite().unwrap();

    // Simulate an aborted direct execute_flow / routes/navigate row with heartbeat_at = NULL.
    sqlx::query(
        "INSERT INTO runs (id, device_id, status, trigger_source, input_payload_json, started_at, heartbeat_at, created_at, updated_at) \
         VALUES ('run-stale-null-hb', 'dev-null-hb', 'running', 'api', '{}', ?, NULL, ?, ?)",
    )
    .bind(&stale_ts)
    .bind(&stale_ts)
    .bind(&stale_ts)
    .execute(pool)
    .await
    .unwrap();

    // A fresh running row with heartbeat_at = NULL must NOT be recovered yet.
    sqlx::query(
        "INSERT INTO runs (id, device_id, status, trigger_source, input_payload_json, started_at, heartbeat_at, created_at, updated_at) \
         VALUES ('run-fresh-null-hb', 'dev-null-hb', 'running', 'api', '{}', ?, NULL, ?, ?)",
    )
    .bind(&fresh_ts)
    .bind(&fresh_ts)
    .bind(&fresh_ts)
    .execute(pool)
    .await
    .unwrap();

    let recovered = queue
        .recover_orphans(Utc::now() - ChronoDuration::seconds(60))
        .await
        .unwrap();
    assert_eq!(recovered, vec!["run-stale-null-hb".to_owned()]);
    assert_eq!(
        queue.get_run("run-stale-null-hb").await.unwrap().status,
        RunStatus::Disconnected
    );
    assert_eq!(
        queue.get_run("run-fresh-null-hb").await.unwrap().status,
        RunStatus::Running
    );

    db.close().await;
}

#[tokio::test]
async fn pre_device_input_validation_input_sets_http_routes_and_redacted_feedback() {
    let (_temp, db, queue, app) = setup_test_env().await;
    seed_flow_with_inputs(
        &db,
        "flow-inputs",
        "flow-inputs",
        json!({
            "branches": [
                {
                    "name": "email_branch",
                    "when": { "send_email": true },
                    "required_inputs": ["recipient_email"]
                }
            ]
        }),
    )
    .await;
    seed_flow_input(&db, "flow-inputs", "send_email", "boolean", true, false).await;
    seed_flow_input(&db, "flow-inputs", "recipient_email", "string", false, true).await;

    // 1. Missing required boolean input fails BEFORE touching any device (422).
    let (st, body) = http_json(
        &app,
        "POST",
        "/runs",
        Some(json!({ "flow_id": "flow-inputs" })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["message"]["code"], "invalid_run_inputs");

    // 2. Explicit `false` is VALID and does not trigger send_email=true branch!
    let (st, body) = http_json(
        &app,
        "POST",
        "/runs",
        Some(json!({ "flow_id": "flow-inputs", "input_payload": { "send_email": false } })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body["message"]["code"], "run_submitted");
    assert_eq!(body["data"]["input_payload"]["send_email"], false);

    // 3. Branch input missing when send_email=true fails (422).
    let (st, body) = http_json(
        &app,
        "POST",
        "/runs",
        Some(json!({ "flow_id": "flow-inputs", "input_payload": { "send_email": true } })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["message"]["details"]["missing_inputs"],
        json!(["recipient_email"])
    );

    // 4. Create named input set CRUD via HTTP.
    let (st, created_set) = http_json(
        &app,
        "POST",
        "/input-sets",
        Some(json!({
            "flow_id": "flow-inputs",
            "name": "prod_email",
            "values": { "send_email": true, "recipient_email": "alice@example.com" }
        })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let set_id = created_set["data"]["id"].as_str().unwrap().to_owned();

    // Omitting input_set_id MUST NOT silently reuse prod_email!
    let (st, _) = http_json(
        &app,
        "POST",
        "/runs",
        Some(json!({ "flow_id": "flow-inputs" })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Providing explicit input_set_id succeeds!
    let (st, run_body) = http_json(
        &app,
        "POST",
        "/runs",
        Some(json!({ "flow_id": "flow-inputs", "input_set_id": set_id })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let run_id = run_body["data"]["id"].as_str().unwrap().to_owned();

    // Update & get input set.
    let (st, _) = http_json(
        &app,
        "PATCH",
        &format!("/input-sets/{set_id}"),
        Some(json!({ "name": "prod_email_v2" })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Progress, steps, events, reprioritize, force-stop, queue status endpoints.
    let (st, prog) = http_json(&app, "GET", &format!("/runs/{run_id}/progress"), None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(prog["message"]["code"], "run_progress_retrieved");

    let (st, _) = http_json(
        &app,
        "POST",
        &format!("/runs/{run_id}/reprioritize"),
        Some(json!({ "priority": 250 })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = http_json(&app, "GET", "/queue/status", None, None).await;
    assert_eq!(st, StatusCode::OK);

    // Queue stop & resume via HTTP.
    let (st, _) = http_json(
        &app,
        "POST",
        "/queue/stop",
        Some(json!({ "reason": "test_stop" })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = http_json(&app, "POST", "/queue/resume", None, None).await;
    assert_eq!(st, StatusCode::OK);

    // Settings update validation.
    let (st, _) = http_json(
        &app,
        "PATCH",
        "/queue/settings",
        Some(json!({ "default_decision_wait_seconds": 600 })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        queue
            .get_queue_control()
            .await
            .unwrap()
            .default_decision_wait_seconds,
        600
    );

    // Privacy-redacted feedback submission (strips private user values & secret run input!).
    let (st, fb) = http_json(
        &app,
        "POST",
        "/feedback",
        Some(json!({
            "run_id": run_id,
            "category": "decision_quality",
            "rating": 4,
            "comment": "Sent to alice@example.com with phone +1-555-234-5678",
            "labels": ["good_choice", "fast"],
            "context": {
                "user_input": "SuperPrivateValue99",
                "password": "MyPassword123!",
                "screen_id": "confirm_modal"
            }
        })),
        Some("uuid-caller-1"),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(fb["data"]["untrusted_client_labels"], true);
    let fb_str = fb["data"].to_string();
    assert!(!fb_str.contains("alice@example.com"));
    assert!(!fb_str.contains("SuperPrivateValue99"));
    assert!(!fb_str.contains("MyPassword123!"));
    assert!(!fb_str.contains("555-234-5678"));
    assert_eq!(fb["data"]["context"]["screen_id"], "confirm_modal");

    // Feedback validation rejects out-of-range rating.
    let (st, _) = http_json(
        &app,
        "POST",
        "/feedback",
        Some(json!({
            "category": "bug",
            "rating": 9,
            "comment": "bad rating"
        })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Force-stop & delete run.
    let (st, _) = http_json(
        &app,
        "POST",
        &format!("/runs/{run_id}/force-stop"),
        Some(json!({ "reason": "done_testing" })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = http_json(&app, "DELETE", &format!("/runs/{run_id}"), None, None).await;
    assert_eq!(st, StatusCode::OK);

    // Verify QueueError::NotFound on deleted run.
    let err = queue.get_run(&run_id).await.expect_err("deleted");
    assert!(matches!(err, QueueError::NotFound { .. }));

    db.close().await;
}
