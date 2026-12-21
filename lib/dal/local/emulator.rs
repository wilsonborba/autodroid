use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

const DEFAULT_EMULATOR_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_BOOT_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_ADB_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvdInfo {
    pub name: String,
    pub is_running: bool,
    pub running_serial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostCapacity {
    pub cpu_percent: f64,
    pub cpu_cores: usize,
    pub total_memory_mb: i64,
    pub available_memory_mb: i64,
    pub used_memory_mb: i64,
    pub running_emulators: usize,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmulatorStartResult {
    pub avd_name: String,
    pub serial: Option<String>,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmulatorStopResult {
    pub avd_name: String,
    pub serial: Option<String>,
    pub stopped: bool,
    pub message: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EmulatorError {
    #[error("Emulator binary is unavailable at '{path}': {reason}")]
    Unavailable { path: String, reason: String },

    #[error("Invalid AVD name '{name}': only letters, digits, '.', '_', and '-' are allowed")]
    InvalidAvdName { name: String },

    #[error("AVD '{name}' was not found")]
    NotFound { name: String },

    #[error("Failed to start emulator '{name}': {reason}")]
    StartFailed { name: String, reason: String },

    #[error("Failed to stop emulator '{name}': {reason}")]
    StopFailed { name: String, reason: String },
}

pub trait EmulatorManager: Send + Sync {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>>;

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>>;

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>>;

    fn stop_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>>;

    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>>;
}

#[derive(Debug, Clone)]
pub struct LocalEmulatorManager {
    emulator_path: PathBuf,
    adb_path: PathBuf,
    avd_home: Option<PathBuf>,
    timeout: Duration,
    boot_timeout: Duration,
    spawned_pids: Arc<Mutex<HashMap<String, u32>>>,
}

impl Default for LocalEmulatorManager {
    fn default() -> Self {
        Self::from_env()
    }
}

impl LocalEmulatorManager {
    pub fn new(emulator_path: impl Into<PathBuf>) -> Self {
        Self {
            emulator_path: emulator_path.into(),
            adb_path: resolve_adb_binary(),
            avd_home: resolve_avd_home(),
            timeout: DEFAULT_EMULATOR_TIMEOUT,
            boot_timeout: DEFAULT_BOOT_WAIT_TIMEOUT,
            spawned_pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn from_env() -> Self {
        let path = resolve_emulator_binary();
        Self {
            emulator_path: path,
            adb_path: resolve_adb_binary(),
            avd_home: resolve_avd_home(),
            timeout: DEFAULT_EMULATOR_TIMEOUT,
            boot_timeout: DEFAULT_BOOT_WAIT_TIMEOUT,
            spawned_pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn emulator_path(&self) -> &PathBuf {
        &self.emulator_path
    }

    pub fn adb_path(&self) -> &PathBuf {
        &self.adb_path
    }

    pub fn avd_home(&self) -> Option<&PathBuf> {
        self.avd_home.as_ref()
    }

    fn apply_env(&self, cmd: &mut Command) {
        if let Some(avd_home) = &self.avd_home {
            cmd.env("ANDROID_AVD_HOME", avd_home);
        }
    }

    async fn run_adb_text(&self, args: &[&str]) -> Option<String> {
        let mut cmd = Command::new(&self.adb_path);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(DEFAULT_ADB_PROBE_TIMEOUT, cmd.output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn detect_running_emulators(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        let Some(devices_out) = self.run_adb_text(&["devices"]).await else {
            return map;
        };
        for serial in parse_running_emulator_serials(&devices_out) {
            if let Some(avd_out) = self
                .run_adb_text(&["-s", &serial, "emu", "avd", "name"])
                .await
                && let Some(avd_name) = avd_out
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && *l != "OK")
            {
                map.insert(avd_name.to_owned(), serial);
            }
        }
        map
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn detect_sdk_root() -> Option<PathBuf> {
    for key in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(raw) = non_empty_env(key) {
            let path = PathBuf::from(raw);
            if path.exists() {
                return Some(path);
            }
        }
    }
    if let Some(home) = non_empty_env("HOME") {
        let home_path = PathBuf::from(home);
        for rel in ["Android/Sdk", "Library/Android/sdk"] {
            let candidate = home_path.join(rel);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_emulator_binary() -> PathBuf {
    if let Some(raw) = non_empty_env("AUTODROID_EMULATOR_PATH") {
        return PathBuf::from(raw);
    }
    if let Some(sdk) = detect_sdk_root() {
        let candidate = sdk.join("emulator").join("emulator");
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("emulator")
}

fn resolve_adb_binary() -> PathBuf {
    if let Some(raw) = non_empty_env("AUTODROID_ADB_PATH") {
        return PathBuf::from(raw);
    }
    if let Some(sdk) = detect_sdk_root() {
        let candidate = sdk.join("platform-tools").join("adb");
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("adb")
}

pub fn resolve_avd_home_with<F, E>(get_env: F, exists: E) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
    E: Fn(&Path) -> bool,
{
    let non_empty = |key: &str| {
        get_env(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };

    if let Some(raw) = non_empty("ANDROID_AVD_HOME") {
        return Some(PathBuf::from(raw));
    }

    if let Some(autodroid_home) = non_empty("AUTODROID_HOME") {
        let candidate = PathBuf::from(autodroid_home).join("avd");
        if exists(&candidate) {
            return Some(candidate);
        }
    }

    if let Some(home) = non_empty("HOME") {
        let home_path = PathBuf::from(home);
        let autodroid_avd = home_path
            .join(".local")
            .join("share")
            .join("autodroid")
            .join("avd");
        if exists(&autodroid_avd) {
            return Some(autodroid_avd);
        }

        let android_avd = home_path.join(".android").join("avd");
        if exists(&android_avd) {
            return Some(android_avd);
        }
    }

    None
}

fn resolve_avd_home() -> Option<PathBuf> {
    resolve_avd_home_with(|key| std::env::var(key).ok(), |path| path.exists())
}

fn is_headless_session() -> bool {
    non_empty_env("DISPLAY").is_none() && non_empty_env("WAYLAND_DISPLAY").is_none()
}

impl EmulatorManager for LocalEmulatorManager {
    fn list_avds(&self) -> BoxFuture<'_, Result<Vec<AvdInfo>, EmulatorError>> {
        Box::pin(async move {
            let path_str = self.emulator_path.display().to_string();
            let mut cmd = Command::new(&self.emulator_path);
            cmd.arg("-list-avds")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            self.apply_env(&mut cmd);

            let output = tokio::time::timeout(self.timeout, cmd.output())
                .await
                .map_err(|_| EmulatorError::Unavailable {
                    path: path_str.clone(),
                    reason: format!("timed out after {}s", self.timeout.as_secs()),
                })?
                .map_err(|err| EmulatorError::Unavailable {
                    path: path_str,
                    reason: err.to_string(),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                return Err(EmulatorError::Unavailable {
                    path: self.emulator_path.display().to_string(),
                    reason: stderr,
                });
            }

            let names = parse_avd_list(&String::from_utf8_lossy(&output.stdout));
            let running_adb = self.detect_running_emulators().await;
            let tracked = self
                .spawned_pids
                .lock()
                .map(|map| map.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();

            Ok(names
                .into_iter()
                .map(|name| {
                    let running_serial = running_adb.get(&name).cloned();
                    let is_running = running_serial.is_some() || tracked.contains(&name);
                    AvdInfo {
                        is_running,
                        running_serial,
                        name,
                    }
                })
                .collect())
        })
    }

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        Box::pin(async move {
            let adb_running = self.detect_running_emulators().await.len();
            let spawned = self.spawned_pids.lock().map(|map| map.len()).unwrap_or(0);
            Ok(read_host_capacity(adb_running.max(spawned)))
        })
    }

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        Box::pin(async move {
            validate_avd_name(avd_name)?;
            if let Some(serial) = self.detect_running_emulators().await.get(avd_name).cloned() {
                return Ok(EmulatorStartResult {
                    avd_name: avd_name.to_owned(),
                    serial: Some(serial),
                    status: "running".to_owned(),
                    message: format!("Emulator '{avd_name}' is already running."),
                });
            }

            let mut cmd = Command::new(&self.emulator_path);
            cmd.arg("-avd")
                .arg(avd_name)
                .arg("-no-audio")
                .arg("-no-boot-anim");
            if is_headless_session() {
                cmd.arg("-no-window")
                    .arg("-gpu")
                    .arg("swiftshader_indirect");
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            self.apply_env(&mut cmd);

            let mut child = cmd.spawn().map_err(|err| EmulatorError::StartFailed {
                name: avd_name.to_owned(),
                reason: err.to_string(),
            })?;

            if let Some(pid) = child.id()
                && let Ok(mut map) = self.spawned_pids.lock()
            {
                map.insert(avd_name.to_owned(), pid);
            }

            let deadline = tokio::time::Instant::now() + self.boot_timeout;
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(exit_status)) = child.try_wait() {
                    if let Ok(mut map) = self.spawned_pids.lock() {
                        map.remove(avd_name);
                    }
                    return Err(EmulatorError::StartFailed {
                        name: avd_name.to_owned(),
                        reason: format!("emulator process exited early ({exit_status})"),
                    });
                }

                if let Some(serial) = self.detect_running_emulators().await.get(avd_name).cloned()
                    && let Some(booted) = self
                        .run_adb_text(&["-s", &serial, "shell", "getprop", "sys.boot_completed"])
                        .await
                    && booted.trim() == "1"
                {
                    return Ok(EmulatorStartResult {
                        avd_name: avd_name.to_owned(),
                        serial: Some(serial),
                        status: "running".to_owned(),
                        message: format!("Emulator '{avd_name}' booted and ready."),
                    });
                }

                tokio::time::sleep(Duration::from_millis(250)).await;
            }

            Ok(EmulatorStartResult {
                avd_name: avd_name.to_owned(),
                serial: self.detect_running_emulators().await.get(avd_name).cloned(),
                status: "starting".to_owned(),
                message: format!("Emulator '{avd_name}' launch initiated."),
            })
        })
    }

    fn stop_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStopResult, EmulatorError>> {
        Box::pin(async move {
            validate_avd_name(avd_name)?;
            let pid = self
                .spawned_pids
                .lock()
                .ok()
                .and_then(|mut map| map.remove(avd_name));
            let running_serial = self.detect_running_emulators().await.get(avd_name).cloned();

            if let Some(ref serial) = running_serial {
                let _ = self.run_adb_text(&["-s", serial, "emu", "kill"]).await;
                if pid.is_none() {
                    return Ok(EmulatorStopResult {
                        avd_name: avd_name.to_owned(),
                        serial: Some(serial.clone()),
                        stopped: true,
                        message: format!(
                            "Stop command sent via ADB emu kill to emulator '{avd_name}' ({serial})."
                        ),
                    });
                }
            }

            let Some(pid) = pid else {
                return Ok(EmulatorStopResult {
                    avd_name: avd_name.to_owned(),
                    serial: None,
                    stopped: false,
                    message: format!(
                        "No running process or ADB serial found for emulator '{avd_name}'."
                    ),
                });
            };

            let status = Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .map_err(|err| EmulatorError::StopFailed {
                    name: avd_name.to_owned(),
                    reason: err.to_string(),
                })?;

            Ok(EmulatorStopResult {
                avd_name: avd_name.to_owned(),
                serial: running_serial,
                stopped: status.success(),
                message: if status.success() {
                    format!("Stop signal sent to emulator '{avd_name}'.")
                } else {
                    format!("Stop signal failed for emulator '{avd_name}' ({status}).")
                },
            })
        })
    }

    fn stop_all_running_avds(&self) -> BoxFuture<'_, Vec<EmulatorStopResult>> {
        Box::pin(async move {
            let mut targets = BTreeSet::new();
            for avd_name in self.detect_running_emulators().await.into_keys() {
                targets.insert(avd_name);
            }
            if let Ok(map) = self.spawned_pids.lock() {
                for avd_name in map.keys() {
                    targets.insert(avd_name.clone());
                }
            }

            let mut results = Vec::with_capacity(targets.len());
            for avd_name in &targets {
                match self.stop_avd(avd_name).await {
                    Ok(res) => results.push(res),
                    Err(err) => results.push(EmulatorStopResult {
                        avd_name: avd_name.clone(),
                        serial: None,
                        stopped: false,
                        message: err.to_string(),
                    }),
                }
            }

            if !targets.is_empty() {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                while tokio::time::Instant::now() < deadline {
                    if self.detect_running_emulators().await.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }

            results
        })
    }
}

pub fn parse_running_emulator_serials(adb_devices_output: &str) -> Vec<String> {
    adb_devices_output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("List of devices")
                || trimmed.starts_with('*')
            {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            if serial.starts_with("emulator-") && state == "device" {
                Some(serial.to_owned())
            } else {
                None
            }
        })
        .collect()
}

pub fn validate_avd_name(name: &str) -> Result<(), EmulatorError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(EmulatorError::InvalidAvdName {
            name: name.to_owned(),
        });
    }
    Ok(())
}

pub fn parse_avd_list(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("INFO"))
        .map(ToOwned::to_owned)
        .collect()
}

pub fn parse_proc_meminfo(content: &str) -> Option<(i64, i64)> {
    let mut total_kb = None;
    let mut available_kb = None;
    let mut free_kb = None;

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(raw_val) = parts.next() else {
            continue;
        };
        let Ok(val_kb) = raw_val.parse::<i64>() else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = Some(val_kb),
            "MemAvailable:" => available_kb = Some(val_kb),
            "MemFree:" => free_kb = Some(val_kb),
            _ => {}
        }
    }

    let total_mb = total_kb? / 1024;
    let avail_mb = available_kb.or(free_kb)? / 1024;
    Some((total_mb, avail_mb))
}

pub fn parse_proc_loadavg(content: &str, cpu_cores: usize) -> Option<f64> {
    let load_1m: f64 = content.split_whitespace().next()?.parse().ok()?;
    let cores = cpu_cores.max(1) as f64;
    let pct = (load_1m / cores) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

pub fn parse_vm_stat_free_mb(content: &str) -> Option<i64> {
    let page_size = content
        .lines()
        .find_map(|line| {
            let marker = "page size of ";
            let start = line.find(marker)? + marker.len();
            let rest = &line[start..];
            let num_str = rest.split_whitespace().next()?;
            num_str.parse::<i64>().ok()
        })
        .unwrap_or(4096);

    let mut free_pages = 0i64;
    let mut inactive_pages = 0i64;
    let mut found = false;

    for line in content.lines() {
        if let Some((key, val)) = line.split_once(':') {
            let num = val.trim().trim_end_matches('.').parse::<i64>().ok();
            match (key.trim(), num) {
                ("Pages free", Some(n)) => {
                    free_pages = n;
                    found = true;
                }
                ("Pages inactive", Some(n)) => {
                    inactive_pages = n;
                    found = true;
                }
                _ => {}
            }
        }
    }

    if !found {
        return None;
    }
    Some(((free_pages + inactive_pages) * page_size) / (1024 * 1024))
}

pub fn parse_sysctl_loadavg(content: &str, cpu_cores: usize) -> Option<f64> {
    // Handles both "{ 1.25 1.10 0.95 }" and "1.25 1.10 0.95"
    let load_1m: f64 = content
        .trim()
        .trim_start_matches('{')
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let cores = cpu_cores.max(1) as f64;
    let pct = (load_1m / cores) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn run_sysctl_sync(key: &str) -> Option<String> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub fn read_host_capacity(running_emulators: usize) -> HostCapacity {
    let cpu_cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);

    #[cfg(target_os = "macos")]
    {
        let total_memory_mb = run_sysctl_sync("hw.memsize")
            .and_then(|s| s.parse::<i64>().ok())
            .map(|b| b / (1024 * 1024))
            .unwrap_or(0);
        let available_memory_mb = std::process::Command::new("vm_stat")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_vm_stat_free_mb(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(0);
        let used_memory_mb = (total_memory_mb - available_memory_mb).max(0);
        let cpu_percent = run_sysctl_sync("vm.loadavg")
            .and_then(|s| parse_sysctl_loadavg(&s, cpu_cores))
            .map(|v| (v * 100.0).round() / 100.0)
            .unwrap_or(0.0);
        let source = if total_memory_mb > 0 {
            "macos_sysctl"
        } else {
            "fallback"
        };
        return HostCapacity {
            cpu_percent,
            cpu_cores,
            total_memory_mb,
            available_memory_mb,
            used_memory_mb,
            running_emulators,
            source: source.to_owned(),
        };
    }

    #[cfg(target_os = "freebsd")]
    {
        let total_memory_mb = run_sysctl_sync("hw.physmem")
            .and_then(|s| s.parse::<i64>().ok())
            .map(|b| b / (1024 * 1024))
            .unwrap_or(0);
        let page_size = run_sysctl_sync("hw.pagesize")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(4096);
        let free_pages = run_sysctl_sync("vm.stats.vm.v_free_count")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let available_memory_mb = (free_pages * page_size) / (1024 * 1024);
        let used_memory_mb = (total_memory_mb - available_memory_mb).max(0);
        let cpu_percent = run_sysctl_sync("vm.loadavg")
            .and_then(|s| parse_sysctl_loadavg(&s, cpu_cores))
            .map(|v| (v * 100.0).round() / 100.0)
            .unwrap_or(0.0);
        let source = if total_memory_mb > 0 {
            "freebsd_sysctl"
        } else {
            "fallback"
        };
        return HostCapacity {
            cpu_percent,
            cpu_cores,
            total_memory_mb,
            available_memory_mb,
            used_memory_mb,
            running_emulators,
            source: source.to_owned(),
        };
    }

    #[cfg(not(any(target_os = "macos", target_os = "freebsd")))]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|content| parse_proc_meminfo(&content));
        let loadavg = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|content| parse_proc_loadavg(&content, cpu_cores));

        let source = if meminfo.is_some() || loadavg.is_some() {
            "procfs"
        } else {
            "fallback"
        };

        let (total_memory_mb, available_memory_mb) = meminfo.unwrap_or((0, 0));
        let used_memory_mb = (total_memory_mb - available_memory_mb).max(0);
        let cpu_percent = loadavg
            .map(|value| (value * 100.0).round() / 100.0)
            .unwrap_or(0.0);

        HostCapacity {
            cpu_percent,
            cpu_cores,
            total_memory_mb,
            available_memory_mb,
            used_memory_mb,
            running_emulators,
            source: source.to_owned(),
        }
    }
}
