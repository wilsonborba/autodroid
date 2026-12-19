pub mod cloud_client;
pub use cloud_client::{CloudClient, CloudClientError, normalize_cloud_base_url};

use std::time::Duration;

use serde_json::{Value, json};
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

    #[error("CouchDB returned invalid JSON payload from '{target}': {reason}")]
    InvalidPayload { target: String, reason: String },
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

    fn db_endpoint(&self) -> String {
        format!(
            "{}/{}",
            self.config.url().trim_end_matches('/'),
            self.config.database()
        )
    }

    fn doc_endpoint(&self, doc_id: &str) -> String {
        let encoded: String = url::form_urlencoded::byte_serialize(doc_id.as_bytes())
            .map(|chunk| chunk.replace('+', "%20"))
            .collect();
        format!("{}/{encoded}", self.db_endpoint())
    }

    pub async fn probe(&self) -> Result<(), RemoteError> {
        let endpoint = self.db_endpoint();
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

    pub async fn ensure_database(&self) -> Result<(), RemoteError> {
        let endpoint = self.db_endpoint();
        let get_resp = self
            .client
            .get(&endpoint)
            .basic_auth(self.config.user(), Some(self.config.password()))
            .send()
            .await
            .map_err(|err| RemoteError::Unreachable {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })?;

        let get_status = get_resp.status().as_u16();
        if get_status == 401 || get_status == 403 {
            return Err(RemoteError::AuthFailed {
                target: self.config.safe_target().to_owned(),
                status: get_status,
            });
        }
        if get_resp.status().is_success() {
            return Ok(());
        }
        if get_status != 404 {
            return Err(RemoteError::UnexpectedStatus {
                target: self.config.safe_target().to_owned(),
                status: get_status,
            });
        }

        let put_resp = self
            .client
            .put(&endpoint)
            .basic_auth(self.config.user(), Some(self.config.password()))
            .send()
            .await
            .map_err(|err| RemoteError::Unreachable {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })?;

        let put_status = put_resp.status().as_u16();
        if put_status == 401 || put_status == 403 {
            return Err(RemoteError::AuthFailed {
                target: self.config.safe_target().to_owned(),
                status: put_status,
            });
        }
        if put_resp.status().is_success() || put_status == 412 {
            return Ok(());
        }
        Err(RemoteError::UnexpectedStatus {
            target: self.config.safe_target().to_owned(),
            status: put_status,
        })
    }

    pub async fn get_document(&self, doc_id: &str) -> Result<Option<Value>, RemoteError> {
        let endpoint = self.doc_endpoint(doc_id);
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
        if status == 404 {
            return Ok(None);
        }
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

        let doc = response
            .json::<Value>()
            .await
            .map_err(|err| RemoteError::InvalidPayload {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })?;
        Ok(Some(doc))
    }

    pub async fn put_document(&self, doc_id: &str, body: &Value) -> Result<Value, RemoteError> {
        let endpoint = self.doc_endpoint(doc_id);
        let response = self
            .client
            .put(&endpoint)
            .basic_auth(self.config.user(), Some(self.config.password()))
            .json(body)
            .send()
            .await
            .map_err(|err| RemoteError::Unreachable {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })?;

        let status = response.status().as_u16();
        if status == 409
            && body.get("_rev").is_none()
            && let Some(existing) = self.get_document(doc_id).await?
            && let Some(rev) = existing.get("_rev").and_then(Value::as_str)
            && let Some(obj) = body.as_object()
        {
            let mut updated = obj.clone();
            updated.insert("_rev".to_owned(), Value::String(rev.to_owned()));
            let retry = self
                .client
                .put(&endpoint)
                .basic_auth(self.config.user(), Some(self.config.password()))
                .json(&Value::Object(updated))
                .send()
                .await
                .map_err(|err| RemoteError::Unreachable {
                    target: self.config.safe_target().to_owned(),
                    reason: self.redactor.clean(&err.to_string()),
                })?;
            return self.parse_doc_mutation_response(retry).await;
        }

        self.parse_doc_mutation_response(response).await
    }

    pub async fn delete_document(&self, doc_id: &str, rev: &str) -> Result<(), RemoteError> {
        let endpoint = self.doc_endpoint(doc_id);
        let response = self
            .client
            .delete(&endpoint)
            .query(&[("rev", rev)])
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
        if !response.status().is_success() && status != 404 {
            return Err(RemoteError::UnexpectedStatus {
                target: self.config.safe_target().to_owned(),
                status,
            });
        }
        Ok(())
    }

    pub async fn mirror_observation_document(
        &self,
        engine_id: &str,
        observation_id: &str,
        schema_version: &str,
        payload: &Value,
    ) -> Result<(String, String), RemoteError> {
        self.ensure_database().await?;
        let doc_id = format!("observation:{engine_id}:{observation_id}:v{schema_version}");
        let doc = json!({
            "doc_type": "observation",
            "schema_version": schema_version,
            "engine_id": engine_id,
            "observation_id": observation_id,
            "payload": payload,
        });
        let result = self.put_document(&doc_id, &doc).await?;
        let rev = result
            .get("rev")
            .and_then(Value::as_str)
            .ok_or_else(|| RemoteError::InvalidPayload {
                target: self.config.safe_target().to_owned(),
                reason: "CouchDB document write response is missing 'rev'".to_owned(),
            })?
            .to_owned();
        Ok((doc_id, rev))
    }

    async fn parse_doc_mutation_response(
        &self,
        response: reqwest::Response,
    ) -> Result<Value, RemoteError> {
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
        response
            .json::<Value>()
            .await
            .map_err(|err| RemoteError::InvalidPayload {
                target: self.config.safe_target().to_owned(),
                reason: self.redactor.clean(&err.to_string()),
            })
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
