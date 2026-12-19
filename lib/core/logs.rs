use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{SecondsFormat, Utc};
use regex::Regex;
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;

use crate::core::settings::Settings;

pub const MAX_LOG_LINE_BYTES: usize = 16_384;
pub const DEFAULT_BROADCAST_CAPACITY: usize = 512;
pub const DEFAULT_RING_BUFFER_CAPACITY: usize = 256;

#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Arc<Vec<String>>,
}

impl Redactor {
    pub fn from_settings(settings: &Settings) -> Self {
        Self::from_secrets(settings.redaction_secrets())
    }

    pub fn from_secrets(mut secrets: Vec<String>) -> Self {
        secrets.retain(|value| value.len() >= 3);
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        secrets.dedup();
        Self {
            secrets: Arc::new(secrets),
        }
    }

    pub fn with_additional_secrets(&self, additional: Vec<String>) -> Self {
        let mut combined = (*self.secrets).clone();
        combined.extend(additional);
        Self::from_secrets(combined)
    }

    pub fn clean(&self, raw: &str) -> String {
        let mut value = raw.replace(['\r', '\n'], "\\n");
        for secret in self.secrets.iter() {
            value = value.replace(secret, "[redacted]");
        }
        static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
            vec![
                (
                    Regex::new(r"(?i)(bearer\s+)[^\s,;]+").expect("valid bearer regex"),
                    "${1}[redacted]",
                ),
                (
                    Regex::new(
                        r#"(?i)((?:"|')?(?:password|passwd|secret|token|authorization|cookie|csrf|(?:api|service|app)[_-]?key)(?:"|')?\s*[=:]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)"#,
                    )
                    .expect("valid key-value secret regex"),
                    "${1}[redacted]",
                ),
                (
                    Regex::new(r"(https?://|postgres(?:ql)?://|redis://)[^/@\s]+@")
                        .expect("valid credential url regex"),
                    "${1}[redacted]@",
                ),
                (
                    Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")
                        .expect("valid jwt regex"),
                    "[redacted]",
                ),
            ]
        });

        for (pattern, replacement) in PATTERNS.iter() {
            value = pattern.replace_all(&value, *replacement).into_owned();
        }

        if value.len() > MAX_LOG_LINE_BYTES {
            let mut end = MAX_LOG_LINE_BYTES;
            while !value.is_char_boundary(end) {
                end -= 1;
            }
            value.truncate(end);
        }
        value
    }
}

#[derive(Clone)]
pub struct LogHub {
    sender: broadcast::Sender<String>,
    ring: Arc<Mutex<VecDeque<String>>>,
    ring_capacity: usize,
}

impl Default for LogHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LogHub {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_BROADCAST_CAPACITY, DEFAULT_RING_BUFFER_CAPACITY)
    }

    pub fn with_capacity(broadcast_capacity: usize, ring_capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(broadcast_capacity.max(1));
        Self {
            sender,
            ring: Arc::new(Mutex::new(VecDeque::with_capacity(ring_capacity))),
            ring_capacity,
        }
    }

    pub fn publish(&self, line: String) {
        if self.ring_capacity > 0
            && let Ok(mut ring) = self.ring.lock()
        {
            while ring.len() >= self.ring_capacity {
                ring.pop_front();
            }
            ring.push_back(line.clone());
        }
        let _ = self.sender.send(line);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.sender.subscribe()
    }

    pub fn recent(&self, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        match self.ring.lock() {
            Ok(ring) => {
                let skip = ring.len().saturating_sub(limit);
                ring.iter().skip(skip).cloned().collect()
            }
            Err(_) => Vec::new(),
        }
    }

    pub fn emit_structured(
        &self,
        level: &str,
        app: &str,
        module: &str,
        message: &str,
        redactor: &Redactor,
    ) -> String {
        let normalized_level = match level.to_ascii_uppercase().as_str() {
            "WARN" => "WARNING",
            "DEBUG" => "DEBUG",
            "ERROR" => "ERROR",
            _ => "INFO",
        };
        let safe_module = redactor.clean(module).replace(char::is_whitespace, "_");
        let safe_message = redactor.clean(message);
        let line = format!(
            "{} {} {} {} {}",
            Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            normalized_level,
            app,
            safe_module,
            safe_message
        );
        self.publish(line.clone());
        line
    }
}

#[derive(Clone)]
pub struct LineFormat {
    pub app: String,
    pub development: bool,
    pub redactor: Redactor,
}

#[derive(Default)]
struct EventFields {
    message: String,
    fields: Vec<String>,
    module: Option<String>,
}

impl Visit for EventFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let key = field.name();
        let value = format!("{value:?}");
        if key == "message" {
            self.message = value;
        } else if key == "module" {
            self.module = Some(value.trim_matches('"').to_owned());
        } else if [
            "password",
            "token",
            "secret",
            "cookie",
            "authorization",
            "api_key",
            "service_key",
        ]
        .iter()
        .any(|word| key.to_ascii_lowercase().contains(word))
        {
            self.fields.push(format!("{key}=[redacted]"));
        } else {
            self.fields.push(format!("{key}={value}"));
        }
    }
}

impl<S, N> FormatEvent<S, N> for LineFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let level = if *event.metadata().level() == Level::WARN {
            "WARNING"
        } else {
            event.metadata().level().as_str()
        };
        let mut fields = EventFields::default();
        event.record(&mut fields);

        let module = fields
            .module
            .as_deref()
            .unwrap_or(event.metadata().module_path().unwrap_or(self.app.as_str()));
        let module = self
            .redactor
            .clean(module)
            .replace(char::is_whitespace, "_");
        let message = if fields.fields.is_empty() {
            fields.message
        } else if fields.message.is_empty() {
            fields.fields.join(" ")
        } else {
            format!("{} {}", fields.message, fields.fields.join(" "))
        };

        writeln!(
            writer,
            "{} {level} {} {module} {}",
            Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            self.app,
            self.redactor.clean(&message)
        )
    }
}

#[derive(Clone)]
pub struct LogWriter(pub LogHub);

pub struct LineWriter {
    hub: LogHub,
    buffer: Vec<u8>,
}

impl Write for LineWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        io::stderr().write_all(bytes)?;
        for &byte in bytes {
            if byte == b'\n' {
                if !self.buffer.is_empty() {
                    let line = String::from_utf8_lossy(&self.buffer).into_owned();
                    self.hub.publish(line);
                }
                self.buffer.clear();
            } else if self.buffer.len() < MAX_LOG_LINE_BYTES + 1024 {
                self.buffer.push(byte);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            hub: self.0.clone(),
            buffer: Vec::new(),
        }
    }
}

pub fn default_log_filter(is_development: bool) -> &'static str {
    if is_development { "debug" } else { "info" }
}

pub fn build_env_filter_from(raw_rust_log: Option<&str>, is_development: bool) -> EnvFilter {
    let fallback = default_log_filter(is_development);
    match raw_rust_log.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new(fallback)),
        None => EnvFilter::new(fallback),
    }
}

pub fn build_env_filter(is_development: bool) -> EnvFilter {
    let raw = std::env::var("RUST_LOG").ok();
    build_env_filter_from(raw.as_deref(), is_development)
}

pub fn init(settings: &Settings, hub: LogHub) {
    let env_filter = build_env_filter(settings.is_development());

    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(env_filter)
        .event_format(LineFormat {
            app: settings.service.service_name().to_owned(),
            development: settings.is_development(),
            redactor: Redactor::from_settings(settings),
        })
        .with_writer(LogWriter(hub))
        .try_init();
}

pub fn debug(module: &str, message: &str) {
    tracing::debug!(module, "{message}");
}

pub fn info(module: &str, message: &str) {
    tracing::info!(module, "{message}");
}

pub fn warning(module: &str, message: &str) {
    tracing::warn!(module, "{message}");
}

pub fn error(module: &str, message: &str) {
    tracing::error!(module, "{message}");
}
