pub mod cloud_client;
pub use cloud_client::{CloudClient, CloudClientError, normalize_cloud_base_url};

use std::time::Duration;

use thiserror::Error;

use crate::core::logs::Redactor;
use crate::core::settings::{CouchDbConfig, Settings};

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("Failed to initialize CouchDB HTTP client for '{target}': {reason}")]
    ClientInit { target: String, reason: String },

    #[error("CouchDB is unreachable at '{target}': {reason}")]
    Unreachable { target: String, reason: String },

    #[error("CouchDB authentication failed at '{target}' (HTTP {status})")]
    AuthFailed { target: String, status: u16 },

    #[error("CouchDB readiness check at '{target}' returned HTTP {status}")]
    UnexpectedStatus { target: String, status: u16 },
}

#[derive(Clone)]
pub struct CouchDbClient {
    config: CouchDbConfig,
    client: reqwest::Client,
    redactor: Redactor,
}

impl CouchDbClient {
    pub fn new(config: CouchDbConfig, redactor: Redactor) -> Result<Self, RemoteError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|err| RemoteError::ClientInit {
                target: config.safe_target().to_owned(),
                reason: redactor.clean(&err.to_string()),
            })?;

        Ok(Self {
            config,
            client,
            redactor,
        })
    }

    pub fn safe_target(&self) -> &str {
        self.config.safe_target()
    }

    pub async fn probe(&self) -> Result<(), RemoteError> {
        let endpoint = format!(
            "{}/{}",
            self.config.url().trim_end_matches('/'),
            self.config.database()
        );
        let response = self
            .client
            .get(&endpoint)
            .basic_auth(self.config.user(), Some(self.config.password()))
            .send()
            .await
            .map_err(|err| RemoteError::Unreachable {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })?;

        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(RemoteError::AuthFailed {
                target: self.config.safe_target().to_owned(),
                status,
            });
        }
        if !response.status().is_success() {
            return Err(RemoteError::UnexpectedStatus {
                target: self.config.safe_target().to_owned(),
                status,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct RemoteClients {
    pub couchdb: Option<CouchDbClient>,
}

impl RemoteClients {
    pub async fn connect(settings: &Settings) -> Result<Self, RemoteError> {
        let redactor = Redactor::from_settings(settings);
        let couchdb = match &settings.couchdb {
            Some(config) => {
                let client = CouchDbClient::new(config.clone(), redactor)?;
                client.probe().await?;
                Some(client)
            }
            None => None,
        };
        Ok(Self { couchdb })
    }
}
