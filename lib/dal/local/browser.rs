//! Local headed Chromium targets. Each managed device owns its process and profile.
mod dom;
mod protocol;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

use self::protocol::Session;
use crate::domain::models::ScreenSnapshot;

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("Chrome or Chromium failed to start. Check installation and the graphical session.")]
    Launch,
    #[error("browser profile is already in use")]
    ProfileBusy,
    #[error("browser connection closed")]
    Disconnected,
    #[error("no browser page available")]
    NoPage,
    #[error("browser operation timed out")]
    Timeout,
    #[error("browser protocol operation failed: {0}")]
    Protocol(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("manual browser intervention required")]
    Gate(Box<ScreenSnapshot>),
    #[error("browser storage unavailable")]
    Io(#[from] std::io::Error),
}

#[derive(Debug)]
pub struct BrowserResult {
    pub screen: ScreenSnapshot,
    pub png_base64: Option<String>,
}

type Profile = Arc<Mutex<Option<Session>>>;

#[derive(Clone)]
pub struct BrowserAdapter {
    profile_root: PathBuf,
    upload_root: PathBuf,
    executable: Option<PathBuf>,
    profiles: Arc<Mutex<HashMap<String, Profile>>>,
}

fn field<'a>(object: &'a Value, key: &str) -> Result<&'a str, BrowserError> {
    object[key]
        .as_str()
        .ok_or(BrowserError::Invalid("missing browser action argument"))
}

impl BrowserAdapter {
    pub fn new(profile_root: PathBuf, upload_root: PathBuf, executable: Option<PathBuf>) -> Self {
        Self {
            profile_root,
            upload_root,
            executable,
            profiles: Default::default(),
        }
    }

    pub async fn stop(&self, device_id: &str) -> Result<(), BrowserError> {
        let profile = self.profiles.lock().await.get(device_id).cloned();
        if let Some(profile) = profile {
            let mut guard = profile.lock().await;
            if let Some(session) = guard.take() {
                session.stop().await?;
            }
        }
        Ok(())
    }

    /// Close each owned process so Chromium can flush its persistent profile.
    pub async fn shutdown(&self) {
        let profiles = std::mem::take(&mut *self.profiles.lock().await);
        futures_util::future::join_all(profiles.into_values().map(|profile| async move {
            if let Some(session) = profile.lock().await.take()
                && let Err(err) = session.stop().await
            {
                crate::core::logs::warning("browser.shutdown", &err.to_string());
            }
        }))
        .await;
    }

    pub async fn snapshot(&self, device_id: &str) -> Result<ScreenSnapshot, BrowserError> {
        Ok(self
            .execute(device_id, "dump_dom", &Value::Null, &Value::Null)
            .await?
            .screen)
    }

    pub async fn execute(
        &self,
        device_id: &str,
        action_type: &str,
        selector: &Value,
        params: &Value,
    ) -> Result<BrowserResult, BrowserError> {
        if device_id.is_empty()
            || device_id.len() > 128
            || !device_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(BrowserError::Invalid("invalid browser device identifier"));
        }
        let profile = self
            .profiles
            .lock()
            .await
            .entry(device_id.to_owned())
            .or_default()
            .clone();
        let mut guard = profile.lock().await;
        if let Some(session) = guard.as_mut()
            && session.exited()?
        {
            *guard = None;
        }
        if guard.is_none() {
            *guard = Some(
                Session::start(
                    &self.profile_root.join(device_id),
                    self.executable.as_deref(),
                )
                .await?,
            );
        }
        let session = guard.as_mut().expect("browser session initialized");
        let mut before = session.observe(device_id).await?;
        if action_type == "dump_dom" || action_type == "screen_capture" {
            let png_base64 = if action_type == "screen_capture" {
                let result = session
                    .command("Page.captureScreenshot", json!({"format":"png"}))
                    .await?;
                Some(field(&result, "data")?.to_owned())
            } else {
                None
            };
            return Ok(BrowserResult {
                screen: before,
                png_base64,
            });
        }
        if !before.metadata["gate"].is_null() {
            return Err(BrowserError::Gate(Box::new(before)));
        }

        if action_type != "navigate"
            && let Some(expected) = params.get("expected_origin")
            && expected.as_str() != Some(&before.package_name)
        {
            before.metadata["gate"] = json!("waiting_for_decision");
            before.metadata["reason"] = json!("origin_changed");
            return Err(BrowserError::Gate(Box::new(before)));
        }
        match action_type {
            "navigate" => {
                let url = url::Url::parse(field(params, "url")?)
                    .map_err(|_| BrowserError::Invalid("invalid website URL"))?;
                if !matches!(url.scheme(), "https" | "http")
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return Err(BrowserError::Invalid(
                        "expected an HTTP(S) URL without credentials",
                    ));
                }
                let result = session
                    .command("Page.navigate", json!({"url":url.as_str()}))
                    .await?;
                if result.get("errorText").is_some() {
                    return Err(BrowserError::Invalid("browser navigation failed"));
                }
            }
            "upload_file" => {
                let path = std::path::Path::new(field(params, "path")?);
                if !path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(BrowserError::Invalid(
                        "expected a relative path under the upload directory",
                    ));
                }
                let root = tokio::fs::canonicalize(&self.upload_root).await?;
                let file = tokio::fs::canonicalize(root.join(path)).await?;
                if !file.starts_with(root) || !tokio::fs::metadata(&file).await?.is_file() {
                    return Err(BrowserError::Invalid("invalid upload file"));
                }
                session.upload(field(selector, "css")?, file).await?;
            }
            "wait_for_selector" => {
                let max_wait = params["timeout_ms"]
                    .as_u64()
                    .unwrap_or(5000)
                    .clamp(1, 60000);
                let css = field(selector, "css")?;
                timeout(Duration::from_millis(max_wait), async {
                    loop {
                        if session.exists(css).await? {
                            return Ok::<(), BrowserError>(());
                        }
                        sleep(Duration::from_millis(100)).await;
                        let current = session.observe(device_id).await?;
                        if !current.metadata["gate"].is_null() {
                            return Err(BrowserError::Gate(Box::new(current)));
                        }
                    }
                })
                .await
                .map_err(|_| BrowserError::Timeout)??;
            }
            "click_selector" | "click_text" | "fill_text" | "select_option" => {
                let key = if action_type == "click_text" {
                    "text"
                } else {
                    "css"
                };
                let argument = match action_type {
                    "fill_text" => field(params, "text")?,
                    "select_option" => field(params, "value")?,
                    _ => "",
                };
                session
                    .interact(action_type, field(selector, key)?, argument, before)
                    .await?;
            }
            _ => return Err(BrowserError::Invalid("unsupported browser action")),
        }
        if matches!(action_type, "navigate" | "click_selector" | "click_text") {
            // Allow the browser to create a target or commit a pending navigation.
            sleep(Duration::from_millis(100)).await;
        }
        Ok(BrowserResult {
            screen: session.observe(device_id).await?,
            png_base64: None,
        })
    }
}
