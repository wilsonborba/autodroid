use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

const DEFAULT_EMULATOR_TIMEOUT: Duration = Duration::from_secs(15);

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
}

#[derive(Debug, Clone)]
pub struct LocalEmulatorManager {
    emulator_path: PathBuf,
    timeout: Duration,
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
            timeout: DEFAULT_EMULATOR_TIMEOUT,
            spawned_pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn from_env() -> Self {
        let path = std::env::var("AUTODROID_EMULATOR_PATH")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "emulator".to_owned());
        Self::new(path)
    }

    pub fn emulator_path(&self) -> &PathBuf {
        &self.emulator_path
    }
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
            let tracked = self
                .spawned_pids
                .lock()
                .map(|map| map.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();

            Ok(names
                .into_iter()
                .map(|name| AvdInfo {
                    is_running: tracked.contains(&name),
                    running_serial: None,
                    name,
                })
                .collect())
        })
    }

    fn host_capacity(&self) -> BoxFuture<'_, Result<HostCapacity, EmulatorError>> {
        Box::pin(async move {
            let running_emulators = self.spawned_pids.lock().map(|map| map.len()).unwrap_or(0);
            Ok(read_host_capacity(running_emulators))
        })
    }

    fn start_avd<'a>(
        &'a self,
        avd_name: &'a str,
    ) -> BoxFuture<'a, Result<EmulatorStartResult, EmulatorError>> {
        Box::pin(async move {
            validate_avd_name(avd_name)?;
            let mut cmd = Command::new(&self.emulator_path);
            cmd.arg("-avd")
                .arg(avd_name)
                .arg("-no-audio")
                .arg("-no-boot-anim")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let child = cmd.spawn().map_err(|err| EmulatorError::StartFailed {
                name: avd_name.to_owned(),
                reason: err.to_string(),
            })?;

            if let Some(pid) = child.id()
                && let Ok(mut map) = self.spawned_pids.lock()
            {
                map.insert(avd_name.to_owned(), pid);
            }

            Ok(EmulatorStartResult {
                avd_name: avd_name.to_owned(),
                serial: None,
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

            let Some(pid) = pid else {
                return Ok(EmulatorStopResult {
                    avd_name: avd_name.to_owned(),
                    serial: None,
                    stopped: false,
                    message: format!("No managed running process found for emulator '{avd_name}'."),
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
                serial: None,
                stopped: status.success(),
                message: if status.success() {
                    format!("Stop signal sent to emulator '{avd_name}'.")
                } else {
                    format!("Stop signal failed for emulator '{avd_name}' ({status}).")
                },
            })
        })
    }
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

pub fn read_host_capacity(running_emulators: usize) -> HostCapacity {
    let cpu_cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);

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
