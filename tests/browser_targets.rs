use std::time::Instant;

use autodroid::dal::local::browser::{BrowserAdapter, BrowserError};
use axum::{
    Router,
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
    let site = serve(Router::new()
        .route("/form", get(|| async { Html(FORM) }))
        .route("/gate", get(|| async { Html("<title>Verification</title><label>Code <input autocomplete='one-time-code'></label>") }))
        .route("/remember", get(|| async { Html("<title>Visit</title><script>document.title=localStorage.visited?'Returning visitor':'First visit';localStorage.visited='yes'</script>") }))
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
    let fill_start = Instant::now();
    browser
        .execute(id, "fill_text", &field, &json!({"text":exact}))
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
    browser.stop(id).await.unwrap();
    browser
        .execute(id, "navigate", &Value::Null, &visit)
        .await
        .unwrap();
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
