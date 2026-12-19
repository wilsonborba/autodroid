use std::collections::HashSet;
use std::future::Future;

use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use thiserror::Error;
use uuid::Uuid;

use crate::core::logs;
use crate::dal::DbPool;
use crate::dal::remote::CouchDbClient;

pub const OBSERVATION_DOC_TYPE: &str = "observation";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaStatus {
    Draft,
    Published,
    Deprecated,
}

impl SchemaStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Published => "published",
            Self::Deprecated => "deprecated",
        }
    }

    pub fn from_db(raw: &str) -> Result<Self, GuardrailError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "draft" => Ok(Self::Draft),
            "published" => Ok(Self::Published),
            "deprecated" => Ok(Self::Deprecated),
            other => Err(GuardrailError::InvalidSchemaDefinition(format!(
                "unknown schema status '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaVersionRecord {
    pub id: String,
    pub doc_type: String,
    pub schema_version: String,
    pub status: SchemaStatus,
    pub schema_json: Value,
    pub description: Option<String>,
    pub created_at: String,
    pub published_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub field: String,
    pub rule: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredObservationRef {
    pub doc_id: String,
    pub doc_rev: String,
    pub schema_version: String,
    pub relational_updated: bool,
}

#[derive(Debug, Error)]
pub enum GuardrailError {
    #[error("No published schema version found for doc_type '{doc_type}'")]
    NoPublishedSchema { doc_type: String },

    #[error("Schema version '{id}' was not found")]
    SchemaNotFound { id: String },

    #[error("Invalid schema definition: {0}")]
    InvalidSchemaDefinition(String),

    #[error(
        "Document failed validation for doc_type '{doc_type}' schema version '{schema_version}': {} issue(s)",
        issues.len()
    )]
    ValidationFailed {
        doc_type: String,
        schema_version: String,
        issues: Vec<ValidationIssue>,
    },

    #[error("Schema version conflict: {0}")]
    Conflict(String),

    #[error("CouchDB write failed: {0}")]
    CouchDb(String),

    #[error("Database error: {0}")]
    Database(String),
}

impl GuardrailError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::NoPublishedSchema { .. }
            | Self::InvalidSchemaDefinition(_)
            | Self::ValidationFailed { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::SchemaNotFound { .. } => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::CouchDb(_) => StatusCode::BAD_GATEWAY,
            Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::NoPublishedSchema { .. } => "schema_version_missing",
            Self::SchemaNotFound { .. } => "schema_version_not_found",
            Self::InvalidSchemaDefinition(_) => "schema_definition_invalid",
            Self::ValidationFailed { .. } => "document_schema_validation_failed",
            Self::Conflict(_) => "schema_version_conflict",
            Self::CouchDb(_) => "couchdb_write_failed",
            Self::Database(_) => "database_error",
        }
    }

    pub fn details(&self) -> Value {
        match self {
            Self::ValidationFailed {
                doc_type,
                schema_version,
                issues,
            } => json!({
                "doc_type": doc_type,
                "schema_version": schema_version,
                "issues": issues,
            }),
            Self::NoPublishedSchema { doc_type } => json!({ "doc_type": doc_type }),
            Self::SchemaNotFound { id } => json!({ "id": id }),
            _ => json!({ "reason": self.to_string() }),
        }
    }
}

impl From<sqlx::Error> for GuardrailError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.to_string())
    }
}

pub fn validate_document(
    doc_type: &str,
    schema_version: &str,
    schema_json: &Value,
    document: &Value,
) -> Result<(), GuardrailError> {
    let schema_obj = schema_json.as_object().ok_or_else(|| {
        GuardrailError::InvalidSchemaDefinition("schema_json must be a JSON object".to_owned())
    })?;

    if let Some(expected_root) = schema_obj.get("type").and_then(Value::as_str)
        && expected_root != "object"
    {
        return Err(GuardrailError::InvalidSchemaDefinition(format!(
            "root schema type must be 'object', got '{expected_root}'"
        )));
    }

    let doc_obj = match document.as_object() {
        Some(obj) => obj,
        None => {
            return Err(GuardrailError::ValidationFailed {
                doc_type: doc_type.to_owned(),
                schema_version: schema_version.to_owned(),
                issues: vec![ValidationIssue {
                    field: "$".to_owned(),
                    rule: "type".to_owned(),
                    expected: "object".to_owned(),
                    actual: json_type_name(document).to_owned(),
                }],
            });
        }
    };

    let properties = schema_obj
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            GuardrailError::InvalidSchemaDefinition(
                "schema_json must include a 'properties' object".to_owned(),
            )
        })?;

    let additional_properties = schema_obj
        .get("additional_properties")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut issues = Vec::new();
    let mut required_set = HashSet::new();

    if let Some(required_arr) = schema_obj.get("required").and_then(Value::as_array) {
        for req in required_arr {
            let Some(field) = req.as_str() else {
                return Err(GuardrailError::InvalidSchemaDefinition(
                    "all entries in 'required' must be strings".to_owned(),
                ));
            };
            required_set.insert(field);
            match doc_obj.get(field) {
                None => issues.push(ValidationIssue {
                    field: field.to_owned(),
                    rule: "required".to_owned(),
                    expected: "present".to_owned(),
                    actual: "missing".to_owned(),
                }),
                Some(Value::Null) => {
                    let nullable = properties
                        .get(field)
                        .and_then(Value::as_object)
                        .and_then(|spec| spec.get("nullable"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !nullable {
                        issues.push(ValidationIssue {
                            field: field.to_owned(),
                            rule: "required".to_owned(),
                            expected: "non-null value".to_owned(),
                            actual: "null".to_owned(),
                        });
                    }
                }
                Some(_) => {}
            }
        }
    }

    for (field, value) in doc_obj {
        let Some(prop_spec_val) = properties.get(field) else {
            if !additional_properties {
                issues.push(ValidationIssue {
                    field: field.clone(),
                    rule: "additional_properties".to_owned(),
                    expected: "declared property".to_owned(),
                    actual: "unknown field".to_owned(),
                });
            }
            continue;
        };

        let prop_spec = prop_spec_val.as_object().ok_or_else(|| {
            GuardrailError::InvalidSchemaDefinition(format!(
                "property schema for '{field}' must be a JSON object"
            ))
        })?;

        let nullable = prop_spec
            .get("nullable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if value.is_null() {
            // Required non-null check was already reported above.
            if !nullable && !required_set.contains(field.as_str()) {
                issues.push(ValidationIssue {
                    field: field.clone(),
                    rule: "nullable".to_owned(),
                    expected: "non-null value".to_owned(),
                    actual: "null".to_owned(),
                });
            }
            continue;
        }

        if let Some(expected_type) = prop_spec.get("type").and_then(Value::as_str)
            && !matches_json_type(value, expected_type)
        {
            issues.push(ValidationIssue {
                field: field.clone(),
                rule: "type".to_owned(),
                expected: expected_type.to_owned(),
                actual: json_type_name(value).to_owned(),
            });
        }
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(GuardrailError::ValidationFailed {
            doc_type: doc_type.to_owned(),
            schema_version: schema_version.to_owned(),
            issues,
        })
    }
}

fn matches_json_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        _ => false,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn fmt_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Clone)]
pub struct SchemaRegistry {
    db: DbPool,
}

impl SchemaRegistry {
    pub fn new(db: DbPool) -> Self {
        Self { db }
    }

    pub async fn list_schema_versions(
        &self,
        doc_type: Option<&str>,
    ) -> Result<Vec<SchemaVersionRecord>, GuardrailError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = if let Some(dt) = doc_type {
                    sqlx::query(
                        "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                         FROM schema_versions WHERE doc_type = ? ORDER BY created_at DESC, id DESC",
                    )
                    .bind(dt)
                    .fetch_all(pool)
                    .await?
                } else {
                    sqlx::query(
                        "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                         FROM schema_versions ORDER BY doc_type ASC, created_at DESC, id DESC",
                    )
                    .fetch_all(pool)
                    .await?
                };
                let mut records = Vec::with_capacity(rows.len());
                for row in rows {
                    records.push(decode_sqlite_schema_row(&row)?);
                }
                Ok(records)
            }
            DbPool::Postgres(pool) => {
                let rows = if let Some(dt) = doc_type {
                    sqlx::query(
                        "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                         FROM schema_versions WHERE doc_type = $1 ORDER BY created_at DESC, id DESC",
                    )
                    .bind(dt)
                    .fetch_all(pool)
                    .await?
                } else {
                    sqlx::query(
                        "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                         FROM schema_versions ORDER BY doc_type ASC, created_at DESC, id DESC",
                    )
                    .fetch_all(pool)
                    .await?
                };
                let mut records = Vec::with_capacity(rows.len());
                for row in rows {
                    records.push(decode_pg_schema_row(&row)?);
                }
                Ok(records)
            }
        }
    }

    pub async fn get_published_schema(
        &self,
        doc_type: &str,
    ) -> Result<SchemaVersionRecord, GuardrailError> {
        let row = match &self.db {
            DbPool::Sqlite(pool) => sqlx::query(
                "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                 FROM schema_versions WHERE doc_type = ? AND status = 'published' \
                 ORDER BY published_at DESC, created_at DESC, schema_version DESC LIMIT 1",
            )
            .bind(doc_type)
            .fetch_optional(pool)
            .await?
            .map(|r| decode_sqlite_schema_row(&r))
            .transpose()?,
            DbPool::Postgres(pool) => sqlx::query(
                "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                 FROM schema_versions WHERE doc_type = $1 AND status = 'published' \
                 ORDER BY published_at DESC, created_at DESC, schema_version DESC LIMIT 1",
            )
            .bind(doc_type)
            .fetch_optional(pool)
            .await?
            .map(|r| decode_pg_schema_row(&r))
            .transpose()?,
        };

        row.ok_or_else(|| GuardrailError::NoPublishedSchema {
            doc_type: doc_type.to_owned(),
        })
    }

    pub async fn create_schema_version(
        &self,
        doc_type: &str,
        schema_version: &str,
        schema_json: Value,
        description: Option<&str>,
    ) -> Result<SchemaVersionRecord, GuardrailError> {
        let dt = doc_type.trim();
        let ver = schema_version.trim();
        if dt.is_empty() || ver.is_empty() {
            return Err(GuardrailError::InvalidSchemaDefinition(
                "doc_type and schema_version must not be empty".to_owned(),
            ));
        }
        if !schema_json.is_object() || !schema_json.get("properties").is_some_and(Value::is_object)
        {
            return Err(GuardrailError::InvalidSchemaDefinition(
                "schema_json must be an object containing a 'properties' object".to_owned(),
            ));
        }

        let id = format!("sch_{}", Uuid::new_v4().simple());
        let now = Utc::now();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                let raw = serde_json::to_string(&schema_json)
                    .map_err(|e| GuardrailError::InvalidSchemaDefinition(e.to_string()))?;
                let res = sqlx::query(
                    "INSERT INTO schema_versions (id, doc_type, schema_version, status, schema_json, description, created_at, published_at) \
                     VALUES (?, ?, ?, 'draft', ?, ?, ?, NULL)",
                )
                .bind(&id)
                .bind(dt)
                .bind(ver)
                .bind(&raw)
                .bind(description)
                .bind(&now_s)
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_schema_error(err, dt, ver));
                }
            }
            DbPool::Postgres(pool) => {
                let res = sqlx::query(
                    "INSERT INTO schema_versions (id, doc_type, schema_version, status, schema_json, description, created_at, published_at) \
                     VALUES ($1, $2, $3, 'draft', $4, $5, $6, NULL)",
                )
                .bind(&id)
                .bind(dt)
                .bind(ver)
                .bind(&schema_json)
                .bind(description)
                .bind(now)
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_schema_error(err, dt, ver));
                }
            }
        }

        Ok(SchemaVersionRecord {
            id,
            doc_type: dt.to_owned(),
            schema_version: ver.to_owned(),
            status: SchemaStatus::Draft,
            schema_json,
            description: description.map(ToOwned::to_owned),
            created_at: now_s,
            published_at: None,
        })
    }

    pub async fn publish_schema_version(
        &self,
        id: &str,
    ) -> Result<SchemaVersionRecord, GuardrailError> {
        let now = Utc::now();
        let now_s = fmt_ts(now);

        match &self.db {
            DbPool::Sqlite(pool) => {
                let mut tx = pool.begin().await?;
                let existing = sqlx::query(
                    "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                     FROM schema_versions WHERE id = ?",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| GuardrailError::SchemaNotFound { id: id.to_owned() })?;
                let record = decode_sqlite_schema_row(&existing)?;
                if record.status != SchemaStatus::Draft {
                    return Err(GuardrailError::Conflict(format!(
                        "schema version '{id}' is already '{}' and cannot be republished",
                        record.status.as_str()
                    )));
                }
                let updated = sqlx::query(
                    "UPDATE schema_versions SET status = 'published', published_at = ? \
                     WHERE id = ? AND status = 'draft'",
                )
                .bind(&now_s)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                if updated.rows_affected() != 1 {
                    return Err(GuardrailError::Conflict(format!(
                        "schema version '{id}' changed concurrently during publish"
                    )));
                }
                tx.commit().await?;
                Ok(SchemaVersionRecord {
                    status: SchemaStatus::Published,
                    published_at: Some(now_s),
                    ..record
                })
            }
            DbPool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                let existing = sqlx::query(
                    "SELECT id, doc_type, schema_version, status, schema_json, description, created_at, published_at \
                     FROM schema_versions WHERE id = $1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| GuardrailError::SchemaNotFound { id: id.to_owned() })?;
                let record = decode_pg_schema_row(&existing)?;
                if record.status != SchemaStatus::Draft {
                    return Err(GuardrailError::Conflict(format!(
                        "schema version '{id}' is already '{}' and cannot be republished",
                        record.status.as_str()
                    )));
                }
                let updated = sqlx::query(
                    "UPDATE schema_versions SET status = 'published', published_at = $1 \
                     WHERE id = $2 AND status = 'draft'",
                )
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                if updated.rows_affected() != 1 {
                    return Err(GuardrailError::Conflict(format!(
                        "schema version '{id}' changed concurrently during publish"
                    )));
                }
                tx.commit().await?;
                Ok(SchemaVersionRecord {
                    status: SchemaStatus::Published,
                    published_at: Some(now_s),
                    ..record
                })
            }
        }
    }
}

fn map_unique_schema_error(err: sqlx::Error, doc_type: &str, version: &str) -> GuardrailError {
    let text = err.to_string().to_ascii_lowercase();
    if text.contains("unique") || text.contains("duplicate key") {
        GuardrailError::Conflict(format!(
            "schema version '{version}' for doc_type '{doc_type}' already exists"
        ))
    } else {
        GuardrailError::Database(err.to_string())
    }
}

fn decode_sqlite_schema_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<SchemaVersionRecord, GuardrailError> {
    let raw_json: String = row.try_get("schema_json")?;
    let schema_json: Value = serde_json::from_str(&raw_json)
        .map_err(|e| GuardrailError::InvalidSchemaDefinition(e.to_string()))?;
    let status_raw: String = row.try_get("status")?;
    Ok(SchemaVersionRecord {
        id: row.try_get("id")?,
        doc_type: row.try_get("doc_type")?,
        schema_version: row.try_get("schema_version")?,
        status: SchemaStatus::from_db(&status_raw)?,
        schema_json,
        description: row.try_get("description")?,
        created_at: row.try_get("created_at")?,
        published_at: row.try_get("published_at")?,
    })
}

fn decode_pg_schema_row(
    row: &sqlx::postgres::PgRow,
) -> Result<SchemaVersionRecord, GuardrailError> {
    let status_raw: String = row.try_get("status")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let published_at: Option<DateTime<Utc>> = row.try_get("published_at")?;
    Ok(SchemaVersionRecord {
        id: row.try_get("id")?,
        doc_type: row.try_get("doc_type")?,
        schema_version: row.try_get("schema_version")?,
        status: SchemaStatus::from_db(&status_raw)?,
        schema_json: row.try_get("schema_json")?,
        description: row.try_get("description")?,
        created_at: fmt_ts(created_at),
        published_at: published_at.map(fmt_ts),
    })
}

pub async fn store_validated_observation_in_couchdb(
    db: &DbPool,
    couch: &CouchDbClient,
    engine_id: &str,
    observation_id: &str,
    payload: &Value,
) -> Result<StoredObservationRef, GuardrailError> {
    let db_clone = db.clone();
    store_validated_observation_with_ref_writer(
        db,
        couch,
        engine_id,
        observation_id,
        payload,
        move |obs_id, doc_id, doc_rev, schema_version| {
            let pool = db_clone.clone();
            let obs_id = obs_id.to_owned();
            let doc_id = doc_id.to_owned();
            let doc_rev = doc_rev.to_owned();
            let schema_version = schema_version.to_owned();
            async move {
                update_observation_couchdb_ref(&pool, &obs_id, &doc_id, &doc_rev, &schema_version)
                    .await
            }
        },
    )
    .await
}

pub async fn store_validated_observation_with_ref_writer<F, Fut>(
    db: &DbPool,
    couch: &CouchDbClient,
    engine_id: &str,
    observation_id: &str,
    payload: &Value,
    ref_writer: F,
) -> Result<StoredObservationRef, GuardrailError>
where
    F: FnOnce(&str, &str, &str, &str) -> Fut,
    Fut: Future<Output = Result<bool, GuardrailError>>,
{
    let registry = SchemaRegistry::new(db.clone());
    let schema = registry.get_published_schema(OBSERVATION_DOC_TYPE).await?;

    // Reject invalid payloads before any CouchDB HTTP call is made.
    validate_document(
        OBSERVATION_DOC_TYPE,
        &schema.schema_version,
        &schema.schema_json,
        payload,
    )?;

    let (doc_id, doc_rev) = couch
        .mirror_observation_document(engine_id, observation_id, &schema.schema_version, payload)
        .await
        .map_err(|err| GuardrailError::CouchDb(err.to_string()))?;

    match ref_writer(observation_id, &doc_id, &doc_rev, &schema.schema_version).await {
        Ok(relational_updated) => Ok(StoredObservationRef {
            doc_id,
            doc_rev,
            schema_version: schema.schema_version,
            relational_updated,
        }),
        Err(db_err) => {
            if let Err(cleanup_err) = couch.delete_document(&doc_id, &doc_rev).await {
                logs::error(
                    "domain.schema_guardrail",
                    &format!(
                        "Failed to clean up orphan CouchDB document '{doc_id}' after relational update failure: {cleanup_err}"
                    ),
                );
            }
            Err(db_err)
        }
    }
}

async fn update_observation_couchdb_ref(
    db: &DbPool,
    observation_id: &str,
    doc_id: &str,
    doc_rev: &str,
    schema_version: &str,
) -> Result<bool, GuardrailError> {
    let rows_affected = match db {
        DbPool::Sqlite(pool) => sqlx::query(
            "UPDATE action_observations SET couchdb_doc_id = ?, couchdb_doc_rev = ?, schema_version = ? WHERE id = ?",
        )
        .bind(doc_id)
        .bind(doc_rev)
        .bind(schema_version)
        .bind(observation_id)
        .execute(pool)
        .await?
        .rows_affected(),
        DbPool::Postgres(pool) => sqlx::query(
            "UPDATE action_observations SET couchdb_doc_id = $1, couchdb_doc_rev = $2, schema_version = $3 WHERE id = $4",
        )
        .bind(doc_id)
        .bind(doc_rev)
        .bind(schema_version)
        .bind(observation_id)
        .execute(pool)
        .await?
        .rows_affected(),
    };
    Ok(rows_affected > 0)
}
