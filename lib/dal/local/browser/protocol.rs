//! A private CDP connection to the browser process launched by this engine.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use super::BrowserError;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Result<T> = std::result::Result<T, BrowserError>;

pub(super) struct Session {
    child: Child,
    _lock: std::fs::File,
    socket: Socket,
    sequence: u64,
    pub(super) context: Option<u64>,
    target: String,
    session: String,
}

fn chrome_binary() -> Result<PathBuf> {
    let paths = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    paths
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .ok_or(BrowserError::Launch)
}

impl Session {
    pub(super) async fn start(profile: &Path, executable: Option<&Path>) -> Result<Self> {
        let binary = match executable {
            Some(path) => path.to_owned(),
            None => chrome_binary()?,
        };
        tokio::fs::create_dir_all(profile).await?;
        if tokio::fs::symlink_metadata(profile).await?.is_symlink() {
            return Err(BrowserError::Invalid("invalid profile directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(profile, std::fs::Permissions::from_mode(0o700)).await?;
        }
        let lock = std::fs::File::create(profile.join(".engine-lock"))?;
        lock.try_lock().map_err(|_| BrowserError::ProfileBusy)?;
        let port_file = profile.join("DevToolsActivePort");
        // A stale port from an earlier process must never select a different browser.
        match tokio::fs::remove_file(&port_file).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut child = Command::new(binary)
            .arg(format!(
                "--user-data-dir={}",
                profile.canonicalize()?.display()
            ))
            .args([
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-session-crashed-bubble",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| BrowserError::Launch)?;
        let socket = timeout(Duration::from_secs(15), async {
            loop {
                if child.try_wait()?.is_some() {
                    return Err(BrowserError::Launch);
                }
                if let Ok(endpoint) = tokio::fs::read_to_string(&port_file).await {
                    let mut lines = endpoint.lines();
                    if let (Some(port), Some(path)) = (
                        lines.next().and_then(|p| p.parse::<u16>().ok()),
                        lines.next(),
                    ) && path.starts_with("/devtools/browser/")
                        && let Ok((socket, _)) =
                            connect_async(format!("ws://127.0.0.1:{port}{path}")).await
                    {
                        return Ok(socket);
                    }
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| BrowserError::Launch)??;
        Ok(Self {
            child,
            _lock: lock,
            socket,
            sequence: 0,
            context: None,
            target: String::new(),
            session: String::new(),
        })
    }

    pub(super) fn exited(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    pub(super) async fn stop(mut self) -> Result<()> {
        if !self.exited()? {
            // Chromium can close CDP before sending the Browser.close reply.
            // Wait for the owning process to finish flushing its profile.
            let _ = self.command("Browser.close", json!({})).await;
        }
        match timeout(Duration::from_secs(15), self.child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(_)) => Err(BrowserError::Protocol("Browser.close")),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => {
                self.child.kill().await?;
                Err(BrowserError::Timeout)
            }
        }
    }

    pub(super) async fn command(&mut self, method: &'static str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let mut request = json!({"id":self.sequence,"method":method,"params":params});
        if !method.starts_with("Target.") && !method.starts_with("Browser.") {
            request["sessionId"] = json!(self.session);
        }
        timeout(Duration::from_secs(10), async {
            self.socket
                .send(Message::Text(request.to_string().into()))
                .await
                .map_err(|_| BrowserError::Disconnected)?;
            // CDP events and late replies to cancelled requests share this socket.
            while let Some(message) = self.socket.next().await {
                let Message::Text(text) = message.map_err(|_| BrowserError::Disconnected)? else {
                    continue;
                };
                let mut reply: Value =
                    serde_json::from_str(&text).map_err(|_| BrowserError::Protocol(method))?;
                if reply["id"] == self.sequence {
                    if reply.get("error").is_some() {
                        return Err(BrowserError::Protocol(method));
                    }
                    return Ok(reply["result"].take());
                }
            }
            Err(BrowserError::Disconnected)
        })
        .await
        .map_err(|_| BrowserError::Timeout)?
    }

    async fn attach(&mut self, target: &str) -> Result<()> {
        if target == self.target {
            return Ok(());
        }
        let result = self
            .command(
                "Target.attachToTarget",
                json!({
                    "targetId":target, "flatten":true,
                }),
            )
            .await?;
        let session = result["sessionId"].as_str().ok_or(BrowserError::NoPage)?;
        if !self.session.is_empty() {
            let _ = self
                .command("Target.detachFromTarget", json!({"sessionId":self.session}))
                .await;
        }
        self.session = session.to_owned();
        self.target = target.to_owned();
        self.context = None;
        Ok(())
    }

    pub(super) async fn select_page(&mut self) -> Result<()> {
        let response = self.command("Target.getTargets", json!({})).await?;
        let mut pages: Vec<&str> = response["targetInfos"]
            .as_array()
            .ok_or(BrowserError::NoPage)?
            .iter()
            .filter(|t| t["type"] == "page" && t["subtype"].is_null())
            .filter_map(|t| t["targetId"].as_str())
            .collect();
        // Check the current page first. A link, popup or user can switch tabs.
        // A background tab must not silently take over the next action.
        pages.sort_by_key(|id| *id != self.target);
        for &target in &pages {
            self.attach(target).await?;
            if pages.len() == 1 {
                return Ok(());
            }
            let result = self
                .command(
                    "Runtime.evaluate",
                    json!({
                        "expression":"document.visibilityState", "returnByValue":true,
                    }),
                )
                .await?;
            if result["result"]["value"] == "visible" {
                return Ok(());
            }
        }
        Err(BrowserError::NoPage)
    }
}
