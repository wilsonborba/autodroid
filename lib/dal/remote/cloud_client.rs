use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

use crate::core::logs::Redactor;
use crate::core::response::ApiEnvelope;
use crate::core::utils::X_UUID_HEADER;
use crate::domain::models::{
    CloudCommandView, CloudEngineView, CloudHeartbeatRequest, CommandResultRequest,
    EngineDisconnectRequest, EnrollEngineRequest, EnrollEngineResponse, HeartbeatResponseData,
};

const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 15;
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CloudClientError {
    #[error("Failed to initialize AutoDroid cloud HTTP client: {reason}")]
    ClientInit { reason: String },

    #[error("Invalid cloud base URL '{url}': {reason}")]
    InvalidBaseUrl { url: String, reason: String },

    #[error("Cloud communication failed: {reason}")]
    Transport { reason: String },

    #[error("Cloud service unavailable (HTTP {status}): {message}")]
    ServerUnavailable {
        status: u16,
        code: Option<String>,
        message: String,
    },

    #[error(
        "Cloud engine credential revoked or disconnected (HTTP {status}, code={code}): {message}"
    )]
    Revoked {
        status: u16,
        code: String,
        message: String,
    },

    #[error("Cloud request rejected (HTTP {status}): {message}")]
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },

    #[error("Invalid cloud response payload: {reason}")]
    InvalidResponse { reason: String },
}

impl CloudClientError {
    pub fn is_temporary_outage(&self) -> bool {
        matches!(
            self,
            Self::Transport { .. } | Self::ServerUnavailable { .. }
        )
    }

    pub fn is_revoked(&self) -> bool {
        matches!(self, Self::Revoked { .. })
    }

    pub fn code_or_default(&self) -> &str {
        match self {
            Self::Revoked { code, .. } => code.as_str(),
            Self::ServerUnavailable {
                code: Some(code), ..
            }
            | Self::Rejected {
                code: Some(code), ..
            } => code.as_str(),
            Self::Transport { .. } | Self::ServerUnavailable { .. } => "communication_failed",
            Self::InvalidBaseUrl { .. } => "invalid_cloud_url",
            Self::ClientInit { .. } => "client_init_failed",
            Self::Rejected { .. } => "request_rejected",
            Self::InvalidResponse { .. } => "invalid_cloud_response",
        }
    }
}

#[derive(Clone)]
pub struct CloudClient {
    client: reqwest::Client,
    redactor: Redactor,
}

impl CloudClient {
    pub fn new() -> Result<Self, CloudClientError> {
        Self::with_timeout(Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS))
    }

    pub fn with_timeout(timeout: Duration) -> Result<Self, CloudClientError> {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
            .timeout(timeout)
            .build()
            .map_err(|err| CloudClientError::ClientInit {
                reason: Redactor::default().clean(&err.to_string()),
            })?;

        Ok(Self {
            client,
            redactor: Redactor::default(),
        })
    }

    pub async fn enroll_engine(
        &self,
        base_url: &str,
        user_uuid_id: Option<&str>,
        session_cookie: Option<&str>,
        csrf_token: Option<&str>,
        req: &EnrollEngineRequest,
    ) -> Result<EnrollEngineResponse, CloudClientError> {
        let url = build_url(base_url, "/me/engines/enroll")?;
        let mut builder = self.client.post(&url).json(req);
        if let Some(uuid) = user_uuid_id.map(str::trim).filter(|v| !v.is_empty()) {
            builder = builder.header(X_UUID_HEADER, uuid);
        }
        let clean_cookie = session_cookie.map(str::trim).filter(|v| !v.is_empty());
        if let Some(cookie) = clean_cookie {
            builder = builder.header("cookie", cookie);
        }
        let resolved_csrf = csrf_token
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| clean_cookie.and_then(extract_csrf_from_cookie));
        if let Some(csrf) = resolved_csrf {
            builder = builder.header("X-CSRF-Token", csrf);
        }
        self.execute(builder, false).await
    }

    pub async fn send_heartbeat(
        &self,
        base_url: &str,
        engine_id: &str,
        bearer_token: &str,
        payload: &CloudHeartbeatRequest,
    ) -> Result<HeartbeatResponseData, CloudClientError> {
        let path = format!("/engines/{engine_id}/heartbeat");
        let url = build_url(base_url, &path)?;
        let builder = self
            .client
            .post(&url)
            .bearer_auth(bearer_token)
            .json(payload);
        self.execute(builder, true).await
    }

    pub async fn submit_command_result(
        &self,
        base_url: &str,
        engine_id: &str,
        command_id: &str,
        bearer_token: &str,
        payload: &CommandResultRequest,
    ) -> Result<CloudCommandView, CloudClientError> {
        let path = format!("/engines/{engine_id}/commands/{command_id}/result");
        let url = build_url(base_url, &path)?;
        let builder = self
            .client
            .post(&url)
            .bearer_auth(bearer_token)
            .json(payload);
        self.execute(builder, true).await
    }

    pub async fn notify_disconnect(
        &self,
        base_url: &str,
        engine_id: &str,
        bearer_token: &str,
        payload: &EngineDisconnectRequest,
    ) -> Result<CloudEngineView, CloudClientError> {
        let path = format!("/engines/{engine_id}/disconnect");
        let url = build_url(base_url, &path)?;
        let builder = self
            .client
            .post(&url)
            .bearer_auth(bearer_token)
            .json(payload);
        self.execute(builder, true).await
    }

    async fn execute<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        engine_auth_context: bool,
    ) -> Result<T, CloudClientError> {
        let response = request
            .send()
            .await
            .map_err(|err| CloudClientError::Transport {
                reason: self.redactor.clean(&err.to_string()),
            })?;

        let status = response.status();
        let status_u16 = status.as_u16();
        let body_bytes = response
            .bytes()
            .await
            .map_err(|err| CloudClientError::Transport {
                reason: self.redactor.clean(&err.to_string()),
            })?;

        if status.is_success() {
            let envelope: ApiEnvelope<T> = serde_json::from_slice(&body_bytes).map_err(|err| {
                CloudClientError::InvalidResponse {
                    reason: self.redactor.clean(&err.to_string()),
                }
            })?;
            return Ok(envelope.data);
        }

        let (code, text) = match serde_json::from_slice::<ApiEnvelope<Option<Value>>>(&body_bytes) {
            Ok(env) => (
                Some(env.message.code),
                self.redactor.clean(&env.message.text),
            ),
            Err(_) => {
                let raw = String::from_utf8_lossy(&body_bytes);
                let trimmed = raw.trim();
                let msg = if trimmed.is_empty() {
                    status.canonical_reason().unwrap_or("HTTP error").to_owned()
                } else {
                    self.redactor.clean(trimmed)
                };
                (None, msg)
            }
        };

        if status.is_server_error() {
            return Err(CloudClientError::ServerUnavailable {
                status: status_u16,
                code,
                message: text,
            });
        }

        if engine_auth_context
            && (status_u16 == 401
                || (status_u16 == 404
                    && matches!(
                        code.as_deref(),
                        Some("engine_not_found") | Some("engine_disconnected")
                    )))
        {
            return Err(CloudClientError::Revoked {
                status: status_u16,
                code: code.unwrap_or_else(|| "engine_disconnected".to_owned()),
                message: text,
            });
        }

        Err(CloudClientError::Rejected {
            status: status_u16,
            code,
            message: text,
        })
    }
}

pub fn extract_csrf_from_cookie(cookie_header: &str) -> Option<String> {
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("csrf") {
            let clean_val = val.trim();
            if !clean_val.is_empty() {
                return Some(clean_val.to_owned());
            }
        }
    }
    None
}

pub fn normalize_cloud_base_url(raw: &str) -> Result<String, CloudClientError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|err| CloudClientError::InvalidBaseUrl {
        url: raw.to_owned(),
        reason: err.to_string(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CloudClientError::InvalidBaseUrl {
            url: raw.to_owned(),
            reason: "scheme must be http:// or https://".to_owned(),
        });
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(CloudClientError::InvalidBaseUrl {
            url: raw.to_owned(),
            reason: "host is missing".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn build_url(base_url: &str, path: &str) -> Result<String, CloudClientError> {
    let normalized = normalize_cloud_base_url(base_url)?;
    Ok(format!("{normalized}{path}"))
}

#[allow(dead_code)]
fn _assert_serialize<T: Serialize>(_value: &T) {}
