use std::path::PathBuf;
use std::process::ExitCode;

use autodroid::core::settings::ServiceKind;
use autodroid::dal::local::browser::BrowserAdapter;
use axum::{Router, response::Html, routing::get};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(option) = args.next() else {
        return autodroid::run_service(ServiceKind::Engine).await;
    };
    if option == "--check-browser"
        && let Some(path) = args.next()
        && args.next().is_none()
    {
        return match verify_browser(PathBuf::from(path)).await {
            Ok(()) => {
                println!("AutoDroid browser control verified.");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Browser control check failed: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    eprintln!("Usage: autodroid-engine [--check-browser /absolute/path/to/chrome]");
    ExitCode::FAILURE
}

/// Exercise the production adapter before an installer enables it. This path takes
/// no engine settings, opens no database and uses a disposable browser profile.
async fn verify_browser(executable: PathBuf) -> anyhow::Result<()> {
    anyhow::ensure!(
        executable.is_absolute(),
        "Expected an absolute browser path."
    );
    let scratch = tempfile::tempdir()?;
    let adapter = BrowserAdapter::new(
        scratch.path().join("profiles"),
        scratch.path().join("uploads"),
        Some(executable),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let page = Router::new().route("/", get(|| async {
        Html("<!doctype html><title>AutoDroid browser setup</title><h1>AutoDroid browser setup</h1><button id='check' onclick=\"this.id='verified';this.textContent='Browser control verified'\">Check browser control</button>")
    }));
    let server = tokio::spawn(async move { axum::serve(listener, page).await });
    let profile = "installer";
    let result = async {
        adapter
            .execute(profile, "navigate", &Value::Null, &json!({"url":origin}))
            .await?;
        adapter
            .execute(
                profile,
                "wait_for_selector",
                &json!({"css":"#check"}),
                &json!({"timeout_ms":5000}),
            )
            .await?;
        adapter
            .execute(
                profile,
                "click_selector",
                &json!({"css":"#check"}),
                &json!({"expected_origin":origin}),
            )
            .await?;
        adapter
            .execute(
                profile,
                "wait_for_selector",
                &json!({"css":"#verified"}),
                &json!({"timeout_ms":5000}),
            )
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let stopped = adapter.stop(profile).await;
    server.abort();
    result?;
    stopped?;
    Ok(())
}
