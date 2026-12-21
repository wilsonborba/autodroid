use std::time::Instant;

use autodroid::dal::local::browser::{BrowserAdapter, BrowserError};
use axum::{
    Router,
    http::{HeaderMap, header},
    response::{Html, Redirect},
    routing::get,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

const FORM: &str = include_str!("fixtures/browser_target.html");

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn browser_profile_runs_a_cross_origin_application() {
    let start = Instant::now();
    let (visits, mut cookies_seen) = tokio::sync::mpsc::unbounded_channel();
    let site = serve(Router::new()
        .route("/form", get(|| async { Html(FORM) }))
        .route("/gate", get(|| async { Html("<title>Verification</title><label>Code <input autocomplete='one-time-code'></label>") }))
        .route("/remember", get(|| async {
            ([(header::CACHE_CONTROL, "no-store"), (header::SET_COOKIE,"test_session=fixture; HttpOnly; Path=/; Max-Age=300; SameSite=Strict")], Html("<title>First visit</title>"))
        }))
        .route("/check-cookie", get(move |headers: HeaderMap| { let visits = visits.clone(); async move {
            let returning = headers.get(header::COOKIE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|cookies| cookies.split(';').any(|cookie| cookie.trim() == "test_session=fixture"));
            visits.send(returning).unwrap();
            let page = if returning { "<title>Returning visitor</title>" } else { "<title>First visit</title>" };
            ([(header::CACHE_CONTROL, "no-store"), (header::VARY, "Cookie")], Html(page))
        }}))
    ).await;
    let destination = format!("{site}/form");
    let entry = serve(Router::new().route(
        "/",
        get(move || async move { Redirect::temporary(&destination) }),
    ))
    .await;
    let root = tempdir().unwrap();
    let uploads = root.path().join("uploads");
    std::fs::create_dir(&uploads).unwrap();
    std::fs::write(uploads.join("resume.txt"), "fixture").unwrap();
    std::fs::write(root.path().join("outside.txt"), "must never be attached").unwrap();
    let browser = BrowserAdapter::new(root.path().join("profiles"), uploads, None);
    let id = "fixture-browser";
    browser
        .execute(id, "navigate", &Value::Null, &json!({"url":entry}))
        .await
        .unwrap();
    let field = json!({"css":"#name"});
    let ready = browser
        .execute(id, "wait_for_selector", &field, &json!({"timeout_ms":5000}))
        .await
        .unwrap();
    assert_eq!(ready.screen.package_name, site);
    assert!(ready.screen.elements.iter().any(|e| e.editable));
    let exact = "  São Paulo ภาษาไทย 𠀋 e\u{301}  ";
    assert!(matches!(
        browser
            .execute(
                id,
                "fill_text",
                &field,
                &json!({"text":"Wrong origin", "expected_origin":entry})
            )
            .await,
        Err(BrowserError::Gate(screen)) if screen.metadata["reason"]=="origin_changed"
    ));
    let fill_start = Instant::now();
    browser
        .execute(
            id,
            "fill_text",
            &field,
            &json!({"text":exact,"expected_origin":site}),
        )
        .await
        .unwrap();
    eprintln!(
        "Exact Unicode fill and post-action observation: {:?}",
        fill_start.elapsed()
    );
    browser
        .execute(
            id,
            "select_option",
            &json!({"css":"#locale"}),
            &json!({"value":"th"}),
        )
        .await
        .unwrap();
    let attachment = json!({"css":"#attachment"});
    assert!(
        browser
            .execute(
                id,
                "upload_file",
                &attachment,
                &json!({"path":"../outside.txt"})
            )
            .await
            .is_err()
    );
    browser
        .execute(
            id,
            "upload_file",
            &attachment,
            &json!({"path":"resume.txt"}),
        )
        .await
        .unwrap();
    browser
        .execute(
            id,
            "click_selector",
            &json!({"css":"#review"}),
            &Value::Null,
        )
        .await
        .unwrap();
    let observed = browser
        .execute(id, "dump_dom", &Value::Null, &Value::Null)
        .await
        .unwrap();
    let expected = json!([exact, "th", "resume.txt", true, true]).to_string();
    assert!(
        observed
            .screen
            .elements
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains(&expected))),
        "Expected literal form data in snapshot: {:?}",
        observed.screen.elements
    );
    let png = browser
        .execute(id, "screen_capture", &Value::Null, &Value::Null)
        .await
        .unwrap()
        .png_base64
        .unwrap();
    assert!(png.starts_with("iVBORw0KGgo"));
    let visit = json!({"url":format!("{site}/remember")});
    browser
        .execute(id, "navigate", &Value::Null, &visit)
        .await
        .unwrap();
    assert_eq!(
        browser.snapshot(id).await.unwrap().title.as_deref(),
        Some("First visit")
    );
    let check_cookie = json!({"url": format!("{site}/check-cookie")});
    browser
        .execute(id, "navigate", &Value::Null, &check_cookie)
        .await
        .unwrap();
    assert_eq!(
        cookies_seen.try_recv(),
        Ok(true),
        "Browser must have accepted fixture cookie before shutdown"
    );
    browser.stop(id).await.unwrap();
    // Strict cookies are only included when the request originates on the same site.
    // Recreate that context in the fresh browser before testing cookie persistence.
    browser
        .execute(
            id,
            "navigate",
            &Value::Null,
            &json!({"url": format!("{site}/form")}),
        )
        .await
        .unwrap();
    browser
        .execute(
            id,
            "wait_for_selector",
            &json!({"css": "#name"}),
            &json!({"timeout_ms":5000}),
        )
        .await
        .unwrap();
    browser
        .execute(id, "navigate", &Value::Null, &check_cookie)
        .await
        .unwrap();
    assert_eq!(
        cookies_seen.try_recv(),
        Ok(true),
        "Persistent cookie missing on same-site request after restart"
    );
    assert_eq!(
        browser.snapshot(id).await.unwrap().title.as_deref(),
        Some("Returning visitor")
    );
    browser
        .execute(
            id,
            "navigate",
            &Value::Null,
            &json!({"url":format!("{site}/form")}),
        )
        .await
        .unwrap();
    browser
        .execute(
            id,
            "click_text",
            &json!({"text":"Open verification"}),
            &Value::Null,
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if browser.snapshot(id).await.unwrap().metadata["gate"] == "waiting_for_sign_in" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "new tab gate was not observed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    assert!(matches!(
        browser
            .execute(
                id,
                "fill_text",
                &json!({"css":"input"}),
                &json!({"text":"123456"})
            )
            .await,
        Err(BrowserError::Gate(_))
    ));
    browser.stop(id).await.unwrap();
    eprintln!("Browser fixture elapsed: {:?}", start.elapsed());
}

#[tokio::test]
#[ignore = "requires headed Chrome/Chromium; run under xvfb-run on Linux"]
async fn required_screening_choice_is_returned_to_the_caller() {
    let question = "Work permit?";
    let html = "<title>Applicant screening</title><form><fieldset><legend>Work permit?</legend>
        <label><input type=radio name=permit required>Yes</label>
        <label><input type=radio name=permit>No</label></fieldset><button>Submit</button></form>";
    let site = serve(Router::new().route("/", get(move || async move { Html(html) }))).await;
    let root = tempdir().unwrap();
    let browser = BrowserAdapter::new(
        root.path().join("profiles"),
        root.path().join("uploads"),
        None,
    );
    let id = "screening-question";
    browser
        .execute(id, "navigate", &Value::Null, &json!({"url":site}))
        .await
        .unwrap();
    let result = browser
        .execute(id, "click_text", &json!({"text":"Submit"}), &Value::Null)
        .await;
    match result {
        Err(BrowserError::Gate(screen)) => {
            assert_eq!(screen.metadata["gate"], "waiting_for_decision");
            assert_eq!(screen.metadata["question"], question);
            assert_eq!(screen.metadata["options"], json!(["Yes", "No"]));
        }
        other => panic!("Expected a human screening decision, got {other:?}"),
    }
    browser.stop(id).await.unwrap();
}
