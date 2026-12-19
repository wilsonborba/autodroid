use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

const DEFAULT_ADB_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_LONG_PRESS_MS: u32 = 800;
const DEFAULT_DOUBLE_TAP_INTERVAL_MS: u32 = 120;
const DEFAULT_SWIPE_DURATION_MS: u32 = 300;
const DEFAULT_DRAG_DURATION_MS: u32 = 600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdbAuthState {
    Authorized,
    Unauthorized,
    Offline,
    Unknown(String),
}

impl AdbAuthState {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Authorized => "authorized",
            Self::Unauthorized => "unauthorized",
            Self::Offline => "offline",
            Self::Unknown(value) => value.as_str(),
        }
    }

    pub fn from_adb_token(token: &str) -> Self {
        match token.trim().to_ascii_lowercase().as_str() {
            "device" | "authorized" => Self::Authorized,
            "unauthorized" => Self::Unauthorized,
            "offline" => Self::Offline,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn is_authorized(&self) -> bool {
        matches!(self, Self::Authorized)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdbTransportKind {
    Usb,
    Wifi,
    Emulator,
}

impl AdbTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Wifi => "wifi",
            Self::Emulator => "emulator",
        }
    }

    pub fn default_priority(self) -> i64 {
        match self {
            Self::Usb => 50,
            Self::Emulator => 80,
            Self::Wifi => 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredAdbDevice {
    pub endpoint: String,
    pub transport_type: AdbTransportKind,
    pub auth_state: AdbAuthState,
    pub model: Option<String>,
    pub product: Option<String>,
    pub device_name: Option<String>,
    pub transport_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentityProbe {
    pub hardware_serial: Option<String>,
    pub android_id: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub android_version: Option<String>,
    pub sdk_int: Option<i64>,
    pub is_emulator: bool,
    pub avd_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiPairRequest {
    pub host: String,
    pub pairing_port: u16,
    pub pairing_code: String,
    #[serde(default)]
    pub connect_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiConnectRequest {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbPairResult {
    pub success: bool,
    pub endpoint: String,
    pub connected_endpoint: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbConnectResult {
    pub success: bool,
    pub endpoint: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AdbAction {
    Tap {
        x: i32,
        y: i32,
    },
    LongPress {
        x: i32,
        y: i32,
        #[serde(default)]
        duration_ms: Option<u32>,
    },
    DoubleTap {
        x: i32,
        y: i32,
        #[serde(default)]
        interval_ms: Option<u32>,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default)]
        duration_ms: Option<u32>,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default)]
        duration_ms: Option<u32>,
    },
    TypeText {
        text: String,
    },
    Keyevent {
        keycode: String,
    },
    Back,
    Home,
    Recents,
    LaunchApp {
        package_name: String,
        #[serde(default)]
        activity: Option<String>,
    },
    StopApp {
        package_name: String,
    },
    ListApps {
        #[serde(default)]
        include_system: Option<bool>,
    },
    DumpHierarchy,
    ScreenCapture,
}

impl AdbAction {
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::Tap { .. } => "tap",
            Self::LongPress { .. } => "long_press",
            Self::DoubleTap { .. } => "double_tap",
            Self::Swipe { .. } => "swipe",
            Self::Drag { .. } => "drag",
            Self::TypeText { .. } => "type_text",
            Self::Keyevent { .. } => "keyevent",
            Self::Back => "back",
            Self::Home => "home",
            Self::Recents => "recents",
            Self::LaunchApp { .. } => "launch_app",
            Self::StopApp { .. } => "stop_app",
            Self::ListApps { .. } => "list_apps",
            Self::DumpHierarchy => "dump_hierarchy",
            Self::ScreenCapture => "screen_capture",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbActionOutput {
    pub action: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hierarchy_xml: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apps: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot_mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_length: Option<usize>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AdbError {
    #[error("ADB binary is unavailable at '{path}': {reason}")]
    Unavailable { path: String, reason: String },

    #[error("ADB command failed: {reason}")]
    CommandFailed { reason: String },

    #[error("Invalid ADB input: {reason}")]
    InvalidInput { reason: String },

    #[error("ADB command timed out after {seconds}s")]
    Timeout { seconds: u64 },
}

pub type ForegroundAppComponent = (String, Option<String>);

pub trait AdbClient: Send + Sync {
    fn list_devices(&self) -> BoxFuture<'_, Result<Vec<DiscoveredAdbDevice>, AdbError>>;

    fn probe_identity<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<DeviceIdentityProbe, AdbError>>;

    fn pair_wifi<'a>(
        &'a self,
        req: &'a WifiPairRequest,
    ) -> BoxFuture<'a, Result<AdbPairResult, AdbError>>;

    fn connect_wifi<'a>(
        &'a self,
        req: &'a WifiConnectRequest,
    ) -> BoxFuture<'a, Result<AdbConnectResult, AdbError>>;

    fn execute_action<'a>(
        &'a self,
        endpoint: &'a str,
        action: &'a AdbAction,
    ) -> BoxFuture<'a, Result<AdbActionOutput, AdbError>>;

    fn get_foreground_app<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<Option<ForegroundAppComponent>, AdbError>>;
}

pub fn resolve_adb_path_with<F, E>(get_env: F, exists: E) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&std::path::Path) -> bool,
{
    if let Some(explicit) = get_env("AUTODROID_ADB_PATH")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(explicit);
    }

    for sdk_var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk_root) = get_env(sdk_var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            let candidate = PathBuf::from(sdk_root).join("platform-tools").join("adb");
            if exists(&candidate) {
                return candidate;
            }
        }
    }

    PathBuf::from("adb")
}

#[derive(Debug, Clone)]
pub struct CommandAdbClient {
    adb_path: PathBuf,
    timeout: Duration,
}

impl Default for CommandAdbClient {
    fn default() -> Self {
        Self::from_env()
    }
}

impl CommandAdbClient {
    pub fn new(adb_path: impl Into<PathBuf>) -> Self {
        Self {
            adb_path: adb_path.into(),
            timeout: DEFAULT_ADB_TIMEOUT,
        }
    }

    pub fn from_env() -> Self {
        let path = resolve_adb_path_with(|k| std::env::var(k).ok(), |p| p.exists());
        Self::new(path)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn adb_path(&self) -> &PathBuf {
        &self.adb_path
    }

    async fn run_raw(&self, args: &[String]) -> Result<Vec<u8>, AdbError> {
        let path_str = self.adb_path.display().to_string();
        let mut command = Command::new(&self.adb_path);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .map_err(|_| AdbError::Timeout {
                seconds: self.timeout.as_secs(),
            })?
            .map_err(|err| AdbError::Unavailable {
                path: path_str,
                reason: err.to_string(),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let reason = if !stderr.is_empty() { stderr } else { stdout };
            return Err(AdbError::CommandFailed {
                reason: if reason.is_empty() {
                    format!("exit status {}", output.status)
                } else {
                    reason
                },
            });
        }

        Ok(output.stdout)
    }

    async fn run_text(&self, args: &[String]) -> Result<String, AdbError> {
        let bytes = self.run_raw(args).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn run_shell_prop(&self, endpoint: &str, prop: &str) -> Option<String> {
        let args = vec![
            "-s".to_owned(),
            endpoint.to_owned(),
            "shell".to_owned(),
            "getprop".to_owned(),
            prop.to_owned(),
        ];
        self.run_text(&args).await.ok().and_then(clean_optional)
    }

    async fn run_device_args(&self, endpoint: &str, args: Vec<String>) -> Result<String, AdbError> {
        let mut full = vec!["-s".to_owned(), endpoint.to_owned()];
        full.extend(args);
        self.run_text(&full).await
    }
}

impl AdbClient for CommandAdbClient {
    fn list_devices(&self) -> BoxFuture<'_, Result<Vec<DiscoveredAdbDevice>, AdbError>> {
        Box::pin(async move {
            let args = vec!["devices".to_owned(), "-l".to_owned()];
            let stdout = self.run_text(&args).await?;
            Ok(parse_adb_devices_output(&stdout))
        })
    }

    fn probe_identity<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<DeviceIdentityProbe, AdbError>> {
        Box::pin(async move {
            validate_endpoint(endpoint)?;
            let mut hardware_serial = self
                .run_shell_prop(endpoint, "ro.serialno")
                .await
                .or(self.run_shell_prop(endpoint, "ro.boot.serialno").await);

            let android_id = self
                .run_device_args(
                    endpoint,
                    vec![
                        "shell".to_owned(),
                        "settings".to_owned(),
                        "get".to_owned(),
                        "secure".to_owned(),
                        "android_id".to_owned(),
                    ],
                )
                .await
                .ok()
                .and_then(clean_optional)
                .filter(|val| val != "null");

            let has_usable_android_id = android_id.as_deref().is_some_and(|aid| {
                let lower = aid.to_ascii_lowercase();
                lower != "9774d56d682e549c" && lower != "0000000000000000"
            });

            if hardware_serial.is_none() && !has_usable_android_id {
                let bt_mac = self
                    .run_device_args(
                        endpoint,
                        vec![
                            "shell".to_owned(),
                            "settings".to_owned(),
                            "get".to_owned(),
                            "secure".to_owned(),
                            "bluetooth_address".to_owned(),
                        ],
                    )
                    .await
                    .ok()
                    .and_then(|raw| normalize_mac_address(&raw));
                let wifi_mac = if bt_mac.is_none() {
                    self.run_device_args(
                        endpoint,
                        vec![
                            "shell".to_owned(),
                            "cat".to_owned(),
                            "/sys/class/net/wlan0/address".to_owned(),
                        ],
                    )
                    .await
                    .ok()
                    .and_then(|raw| normalize_mac_address(&raw))
                } else {
                    None
                };
                if let Some(mac) = bt_mac.or(wifi_mac) {
                    hardware_serial = Some(format!("mac:{mac}"));
                }
            }

            let manufacturer = self
                .run_shell_prop(endpoint, "ro.product.manufacturer")
                .await;
            let model = self.run_shell_prop(endpoint, "ro.product.model").await;
            let android_version = self
                .run_shell_prop(endpoint, "ro.build.version.release")
                .await;
            let sdk_int = self
                .run_shell_prop(endpoint, "ro.build.version.sdk")
                .await
                .and_then(|value| value.parse::<i64>().ok());
            let qemu = self.run_shell_prop(endpoint, "ro.kernel.qemu").await;
            let is_emulator = endpoint.starts_with("emulator-")
                || qemu.as_deref() == Some("1")
                || model
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains("sdk_gphone"));

            let avd_name = if is_emulator {
                self.run_device_args(
                    endpoint,
                    vec!["emu".to_owned(), "avd".to_owned(), "name".to_owned()],
                )
                .await
                .ok()
                .and_then(|out| out.lines().next().map(ToOwned::to_owned))
                .and_then(clean_optional)
            } else {
                None
            };

            Ok(DeviceIdentityProbe {
                hardware_serial,
                android_id,
                manufacturer,
                model,
                android_version,
                sdk_int,
                is_emulator,
                avd_name,
            })
        })
    }

    fn pair_wifi<'a>(
        &'a self,
        req: &'a WifiPairRequest,
    ) -> BoxFuture<'a, Result<AdbPairResult, AdbError>> {
        Box::pin(async move {
            validate_host(&req.host)?;
            if req.pairing_port == 0 {
                return Err(AdbError::InvalidInput {
                    reason: "pairing_port must be between 1 and 65535".to_owned(),
                });
            }
            let code = req.pairing_code.trim();
            if code.is_empty() || code.chars().any(|c| c.is_whitespace()) {
                return Err(AdbError::InvalidInput {
                    reason: "pairing_code must be non-empty without whitespace".to_owned(),
                });
            }

            let endpoint = format!("{}:{}", req.host.trim(), req.pairing_port);
            let args = vec!["pair".to_owned(), endpoint.clone(), code.to_owned()];
            let stdout = self
                .run_text(&args)
                .await
                .map_err(|err| redact_pair_error(err, code))?;
            let success = stdout.to_ascii_lowercase().contains("successfully paired")
                || !stdout.to_ascii_lowercase().contains("failed");

            let mut connected_endpoint = None;
            if success && req.connect_port.is_none() {
                let mdns_args = vec!["mdns".to_owned(), "services".to_owned()];
                if let Ok(mdns_out) = self.run_text(&mdns_args).await
                    && let Some(port) = parse_mdns_connect_port(&mdns_out, req.host.trim())
                {
                    let connect_req = WifiConnectRequest {
                        host: req.host.trim().to_owned(),
                        port,
                    };
                    if let Ok(conn_res) = self.connect_wifi(&connect_req).await
                        && conn_res.success
                    {
                        connected_endpoint = Some(conn_res.endpoint);
                    }
                }
            }

            Ok(AdbPairResult {
                success,
                endpoint,
                connected_endpoint,
                message: stdout.replace(code, "[redacted]").trim().to_owned(),
            })
        })
    }

    fn connect_wifi<'a>(
        &'a self,
        req: &'a WifiConnectRequest,
    ) -> BoxFuture<'a, Result<AdbConnectResult, AdbError>> {
        Box::pin(async move {
            validate_host(&req.host)?;
            if req.port == 0 {
                return Err(AdbError::InvalidInput {
                    reason: "port must be between 1 and 65535".to_owned(),
                });
            }
            let endpoint = format!("{}:{}", req.host.trim(), req.port);
            let args = vec!["connect".to_owned(), endpoint.clone()];
            let stdout = self.run_text(&args).await?;
            let lowered = stdout.to_ascii_lowercase();
            let success = lowered.contains("connected to") || lowered.contains("already connected");

            Ok(AdbConnectResult {
                success,
                endpoint,
                message: stdout.trim().to_owned(),
            })
        })
    }

    fn execute_action<'a>(
        &'a self,
        endpoint: &'a str,
        action: &'a AdbAction,
    ) -> BoxFuture<'a, Result<AdbActionOutput, AdbError>> {
        Box::pin(async move {
            validate_endpoint(endpoint)?;
            let action_name = action.action_name().to_owned();

            match action {
                AdbAction::DoubleTap { x, y, interval_ms } => {
                    let wait = interval_ms.unwrap_or(DEFAULT_DOUBLE_TAP_INTERVAL_MS);
                    let first = vec![
                        "shell".to_owned(),
                        "input".to_owned(),
                        "tap".to_owned(),
                        x.to_string(),
                        y.to_string(),
                    ];
                    self.run_device_args(endpoint, first.clone()).await?;
                    tokio::time::sleep(Duration::from_millis(u64::from(wait))).await;
                    let stdout = self.run_device_args(endpoint, first).await?;
                    Ok(AdbActionOutput {
                        action: action_name,
                        success: true,
                        stdout: clean_optional(stdout),
                        ..Default::default()
                    })
                }
                AdbAction::DumpHierarchy => {
                    let args = vec![
                        "exec-out".to_owned(),
                        "uiautomator".to_owned(),
                        "dump".to_owned(),
                        "/dev/tty".to_owned(),
                    ];
                    let stdout = self.run_device_args(endpoint, args).await?;
                    let xml = extract_hierarchy_xml(&stdout);
                    Ok(AdbActionOutput {
                        action: action_name,
                        success: xml.is_some(),
                        byte_length: xml.as_ref().map(String::len),
                        hierarchy_xml: xml,
                        stdout: None,
                        ..Default::default()
                    })
                }
                AdbAction::ScreenCapture => {
                    let args = vec![
                        "-s".to_owned(),
                        endpoint.to_owned(),
                        "exec-out".to_owned(),
                        "screencap".to_owned(),
                        "-p".to_owned(),
                    ];
                    let bytes = self.run_raw(&args).await?;
                    let byte_length = bytes.len();
                    Ok(AdbActionOutput {
                        action: action_name,
                        success: !bytes.is_empty(),
                        screenshot_base64: Some(base64_encode(&bytes)),
                        screenshot_mime: Some("image/png".to_owned()),
                        byte_length: Some(byte_length),
                        ..Default::default()
                    })
                }
                AdbAction::ListApps { .. } => {
                    let args = build_action_args(action)?;
                    let stdout = self.run_device_args(endpoint, args).await?;
                    let apps = parse_package_list(&stdout);
                    Ok(AdbActionOutput {
                        action: action_name,
                        success: true,
                        apps: Some(apps),
                        ..Default::default()
                    })
                }
                other => {
                    let args = build_action_args(other)?;
                    let stdout = self.run_device_args(endpoint, args).await?;
                    Ok(AdbActionOutput {
                        action: action_name,
                        success: true,
                        stdout: clean_optional(stdout),
                        ..Default::default()
                    })
                }
            }
        })
    }

    fn get_foreground_app<'a>(
        &'a self,
        endpoint: &'a str,
    ) -> BoxFuture<'a, Result<Option<ForegroundAppComponent>, AdbError>> {
        Box::pin(async move {
            validate_endpoint(endpoint)?;
            let window_args = vec![
                "shell".to_owned(),
                "dumpsys".to_owned(),
                "window".to_owned(),
            ];
            if let Ok(window_out) = self.run_device_args(endpoint, window_args).await
                && let Some(found) = parse_foreground_app(&window_out)
            {
                return Ok(Some(found));
            }

            let activity_args = vec![
                "shell".to_owned(),
                "dumpsys".to_owned(),
                "activity".to_owned(),
                "activities".to_owned(),
            ];
            let act_out = self.run_device_args(endpoint, activity_args).await?;
            Ok(parse_foreground_app(&act_out))
        })
    }
}

fn extract_component_from_line(line: &str) -> Option<(String, Option<String>)> {
    for raw_token in line.split_whitespace() {
        let token = raw_token.trim_matches(|c: char| matches!(c, '{' | '}' | ',' | ';'));
        let Some((pkg_part, act_part)) = token.split_once('/') else {
            continue;
        };
        let pkg = pkg_part.trim();
        let act = act_part.trim();
        if pkg.is_empty()
            || pkg.eq_ignore_ascii_case("null")
            || !pkg.contains('.')
            || !pkg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
        {
            continue;
        }
        let activity = if act.is_empty() || act.eq_ignore_ascii_case("null") {
            None
        } else {
            Some(act.to_owned())
        };
        return Some((pkg.to_owned(), activity));
    }
    None
}

pub fn parse_foreground_app(output: &str) -> Option<(String, Option<String>)> {
    let priority_markers = [
        "mCurrentFocus",
        "topResumedActivity",
        "mResumedActivity",
        "mFocusedApp",
    ];
    for marker in priority_markers {
        for raw_line in output.lines() {
            let line = raw_line.trim();
            if !line.contains(marker) {
                continue;
            }
            if line.contains("StatusBar")
                || line.contains("NavigationBar")
                || line.contains("NotificationShade")
            {
                continue;
            }
            if let Some(parsed) = extract_component_from_line(line) {
                return Some(parsed);
            }
        }
    }
    None
}

pub fn infer_transport_kind(endpoint: &str) -> AdbTransportKind {
    if endpoint.starts_with("emulator-") {
        AdbTransportKind::Emulator
    } else if endpoint.contains(':') {
        AdbTransportKind::Wifi
    } else {
        AdbTransportKind::Usb
    }
}

pub fn normalize_mac_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 17 {
        return None;
    }
    let valid_format = trimmed
        .split(':')
        .collect::<Vec<_>>()
        .into_iter()
        .filter(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
        .count()
        == 6;
    if !valid_format || trimmed == "02:00:00:00:00:00" || trimmed == "00:00:00:00:00:00" {
        return None;
    }
    Some(trimmed)
}

pub fn parse_mdns_connect_port(stdout: &str, target_host: &str) -> Option<u16> {
    let target = target_host.trim();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() || !line.contains("_adb-tls-connect._tcp") {
            continue;
        }
        // Format: "<service_name>\t_adb-tls-connect._tcp\t<host>:<port>" (or whitespace-separated)
        let last_token = line.split_whitespace().last()?;
        let (host_part, port_str) = last_token.rsplit_once(':')?;
        let host_clean = host_part.trim_matches(|c| c == '[' || c == ']');
        if host_clean == target
            && let Ok(port) = port_str.parse::<u16>()
            && port > 0
        {
            return Some(port);
        }
    }
    None
}

pub fn parse_adb_devices_output(output: &str) -> Vec<DiscoveredAdbDevice> {
    let mut devices = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(endpoint) = parts.next() else {
            continue;
        };
        let Some(state_token) = parts.next() else {
            continue;
        };

        let mut model = None;
        let mut product = None;
        let mut device_name = None;
        let mut transport_id = None;

        for token in parts {
            if let Some(value) = token.strip_prefix("model:") {
                model = clean_optional(value.to_owned());
            } else if let Some(value) = token.strip_prefix("product:") {
                product = clean_optional(value.to_owned());
            } else if let Some(value) = token.strip_prefix("device:") {
                device_name = clean_optional(value.to_owned());
            } else if let Some(value) = token.strip_prefix("transport_id:") {
                transport_id = clean_optional(value.to_owned());
            }
        }

        devices.push(DiscoveredAdbDevice {
            endpoint: endpoint.to_owned(),
            transport_type: infer_transport_kind(endpoint),
            auth_state: AdbAuthState::from_adb_token(state_token),
            model,
            product,
            device_name,
            transport_id,
        });
    }
    devices
}

pub fn build_action_args(action: &AdbAction) -> Result<Vec<String>, AdbError> {
    let args = match action {
        AdbAction::Tap { x, y } => vec![
            "shell".to_owned(),
            "input".to_owned(),
            "tap".to_owned(),
            x.to_string(),
            y.to_string(),
        ],
        AdbAction::LongPress { x, y, duration_ms } => {
            let duration = duration_ms.unwrap_or(DEFAULT_LONG_PRESS_MS);
            vec![
                "shell".to_owned(),
                "input".to_owned(),
                "swipe".to_owned(),
                x.to_string(),
                y.to_string(),
                x.to_string(),
                y.to_string(),
                duration.to_string(),
            ]
        }
        AdbAction::DoubleTap { x, y, .. } => vec![
            "shell".to_owned(),
            "input".to_owned(),
            "tap".to_owned(),
            x.to_string(),
            y.to_string(),
        ],
        AdbAction::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            let duration = duration_ms.unwrap_or(DEFAULT_SWIPE_DURATION_MS);
            vec![
                "shell".to_owned(),
                "input".to_owned(),
                "swipe".to_owned(),
                x1.to_string(),
                y1.to_string(),
                x2.to_string(),
                y2.to_string(),
                duration.to_string(),
            ]
        }
        AdbAction::Drag {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            let duration = duration_ms.unwrap_or(DEFAULT_DRAG_DURATION_MS);
            vec![
                "shell".to_owned(),
                "input".to_owned(),
                "draganddrop".to_owned(),
                x1.to_string(),
                y1.to_string(),
                x2.to_string(),
                y2.to_string(),
                duration.to_string(),
            ]
        }
        AdbAction::TypeText { text } => {
            if text.is_empty() {
                return Err(AdbError::InvalidInput {
                    reason: "text must not be empty".to_owned(),
                });
            }
            vec![
                "shell".to_owned(),
                "input".to_owned(),
                "text".to_owned(),
                escape_adb_text(text),
            ]
        }
        AdbAction::Keyevent { keycode } => {
            let code = keycode.trim();
            validate_identifier(code, "keycode")?;
            vec![
                "shell".to_owned(),
                "input".to_owned(),
                "keyevent".to_owned(),
                code.to_owned(),
            ]
        }
        AdbAction::Back => vec![
            "shell".to_owned(),
            "input".to_owned(),
            "keyevent".to_owned(),
            "KEYCODE_BACK".to_owned(),
        ],
        AdbAction::Home => vec![
            "shell".to_owned(),
            "input".to_owned(),
            "keyevent".to_owned(),
            "KEYCODE_HOME".to_owned(),
        ],
        AdbAction::Recents => vec![
            "shell".to_owned(),
            "input".to_owned(),
            "keyevent".to_owned(),
            "KEYCODE_APP_SWITCH".to_owned(),
        ],
        AdbAction::LaunchApp {
            package_name,
            activity,
        } => {
            let pkg = package_name.trim();
            validate_package_name(pkg)?;
            if let Some(act) = activity.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
                validate_identifier(act, "activity")?;
                vec![
                    "shell".to_owned(),
                    "am".to_owned(),
                    "start".to_owned(),
                    "-n".to_owned(),
                    format!("{pkg}/{act}"),
                ]
            } else {
                vec![
                    "shell".to_owned(),
                    "monkey".to_owned(),
                    "-p".to_owned(),
                    pkg.to_owned(),
                    "-c".to_owned(),
                    "android.intent.category.LAUNCHER".to_owned(),
                    "1".to_owned(),
                ]
            }
        }
        AdbAction::StopApp { package_name } => {
            let pkg = package_name.trim();
            validate_package_name(pkg)?;
            vec![
                "shell".to_owned(),
                "am".to_owned(),
                "force-stop".to_owned(),
                pkg.to_owned(),
            ]
        }
        AdbAction::ListApps { include_system } => {
            let mut cmd = vec![
                "shell".to_owned(),
                "pm".to_owned(),
                "list".to_owned(),
                "packages".to_owned(),
            ];
            if !include_system.unwrap_or(false) {
                cmd.push("-3".to_owned());
            }
            cmd
        }
        AdbAction::DumpHierarchy => vec![
            "exec-out".to_owned(),
            "uiautomator".to_owned(),
            "dump".to_owned(),
            "/dev/tty".to_owned(),
        ],
        AdbAction::ScreenCapture => vec![
            "exec-out".to_owned(),
            "screencap".to_owned(),
            "-p".to_owned(),
        ],
    };
    Ok(args)
}

pub fn escape_adb_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '\\' | '"' | '\'' | '`' | '$' | '&' | '|' | ';' | '<' | '>' | '(' | ')' | '[' | ']'
            | '{' | '}' | '*' | '?' | '!' | '#' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

pub fn parse_package_list(output: &str) -> Vec<String> {
    let mut apps: Vec<String> = output
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            line.strip_prefix("package:")
                .or(if line.is_empty() { None } else { Some(line) })
        })
        .map(str::trim)
        .filter(|pkg| !pkg.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    apps.sort();
    apps.dedup();
    apps
}

pub fn extract_hierarchy_xml(output: &str) -> Option<String> {
    let start = output.find("<?xml").or_else(|| output.find("<hierarchy"))?;
    let slice = &output[start..];
    if let Some(end_idx) = slice.rfind("</hierarchy>") {
        Some(slice[..end_idx + "</hierarchy>".len()].to_owned())
    } else {
        clean_optional(slice.to_owned())
    }
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };

        encoded.push(TABLE[(b0 >> 2) as usize] as char);
        encoded.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            encoded.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            encoded.push('=');
        }
        if i + 2 < bytes.len() {
            encoded.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
        i += 3;
    }
    encoded
}

fn clean_optional(raw: String) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn validate_endpoint(endpoint: &str) -> Result<(), AdbError> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_' | '[' | ']'))
    {
        return Err(AdbError::InvalidInput {
            reason: "invalid ADB device endpoint".to_owned(),
        });
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<(), AdbError> {
    let trimmed = host.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']'))
    {
        return Err(AdbError::InvalidInput {
            reason: "host must be a valid hostname or IP address".to_owned(),
        });
    }
    Ok(())
}

fn validate_package_name(package_name: &str) -> Result<(), AdbError> {
    if package_name.is_empty()
        || !package_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
    {
        return Err(AdbError::InvalidInput {
            reason: "package_name contains invalid characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_identifier(value: &str, field: &str) -> Result<(), AdbError> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '$'))
    {
        return Err(AdbError::InvalidInput {
            reason: format!("{field} contains invalid characters"),
        });
    }
    Ok(())
}

fn redact_pair_error(err: AdbError, pairing_code: &str) -> AdbError {
    match err {
        AdbError::CommandFailed { reason } => AdbError::CommandFailed {
            reason: reason.replace(pairing_code, "[redacted]"),
        },
        other => other,
    }
}
