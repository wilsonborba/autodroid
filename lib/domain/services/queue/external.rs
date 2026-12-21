//! Passive runs correlate caller-driven actions without scheduling a worker.
use super::*;
use crate::domain::models::queue::{
    CompleteExternalRun, CreateExternalRun, ExternalEvent, ExternalStepIntent, ExternalStepOutcome,
};
use sqlx::types::Json;

pub(super) fn step_fields(
    intent: Option<&Value>,
    output: Option<&Value>,
) -> BTreeMap<String, Value> {
    let mut fields = BTreeMap::new();
    if let Some(intent) = intent
        && intent["external"] == true
    {
        for key in [
            "action_type",
            "platform",
            "transport_type",
            "package_name",
            "snapshot_mode",
            "metadata",
            "from_screen_id",
            "to_screen_id",
            "observation_id",
        ] {
            let value = output
                .and_then(|v| v.get(key))
                .filter(|v| !v.is_null())
                .unwrap_or(&intent[key]);
            fields.insert(key.to_owned(), value.clone());
        }
    }
    fields
}

fn not_found() -> QueueError {
    QueueError::not_found("run_not_found", "Run not found.")
}

fn required(value: &str) -> Result<&str, QueueError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.contains(char::is_control) {
        return Err(QueueError::bad_request(
            "invalid_telemetry_field",
            "Expected a non-empty single line of at most 256 bytes.",
        ));
    }
    Ok(trimmed)
}

// Both drivers support numbered parameters, Json and DateTime. Instantiate the same
// transaction for each driver to keep the lock ordering and checks identical.
macro_rules! database {
    ($service:expr, $pool:ident, $body:block) => {
        match &$service.db {
            DbPool::Sqlite($pool) => $body,
            DbPool::Postgres($pool) => $body,
        }
    };
}

// First statement takes the writer lock (SQLite) or run row lock (PostgreSQL).
// Completion checks for active steps only *after* acquiring this lock.
macro_rules! lock_run {
    ($pool:expr, $id:expr, $owner:expr) => {{
        let mut tx = $pool.begin().await?;
        let row = sqlx::query(
            "UPDATE runs SET updated_at = $1 WHERE id = $2 AND is_external
            AND (user_uuid_id = $3 OR (user_uuid_id IS NULL AND CAST($3 AS TEXT) IS NULL))
            RETURNING status, device_id",
        )
        .bind(now_utc())
        .bind($id)
        .bind($owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
        if row.try_get::<String, _>("status")? != "running" {
            return Err(QueueError::conflict(
                "external_run_closed",
                "External run is no longer running.",
                None,
            ));
        }
        (tx, row.try_get::<Option<String>, _>("device_id")?)
    }};
}

impl QueueService {
    pub async fn authorize_run(
        &self,
        run_id: &str,
        user: Option<&str>,
        mutation: bool,
    ) -> Result<(), QueueError> {
        let run = self.get_run(run_id).await?;
        if run.is_external {
            if run.user_uuid_id.as_deref() != user {
                return Err(not_found());
            }
            if mutation {
                return Err(QueueError::conflict(
                    "external_run_not_queued",
                    "External runs use the external completion operation.",
                    None,
                ));
            }
        }
        Ok(())
    }

    fn safe_external(&self, value: &Value) -> Value {
        let safe =
            crate::domain::services::recording::redact_json_value(value, &self.redactor, None);
        redact_feedback_value(&safe, &self.redactor, &mut Vec::new(), "")
    }

    pub async fn create_external_run(
        &self,
        user: Option<&str>,
        req: CreateExternalRun,
    ) -> Result<Run, QueueError> {
        let id = new_id();
        let source = redact_pii_string(
            required(req.trigger_source.as_deref().unwrap_or("external"))?,
            &self.redactor,
        );
        let input = self.safe_external(&req.input_payload.unwrap_or_else(|| json!({})));
        let metadata = req.metadata.as_ref().map(|v| Json(self.safe_external(v)));
        let now = now_utc();
        let count = database!(self, pool, {
            sqlx::query("INSERT INTO runs (id,user_uuid_id,flow_id,device_id,status,trigger_source,
                    input_payload_json,metadata_json,is_external,started_at,created_at,updated_at)
                SELECT $1,CAST($2 AS TEXT),CAST($3 AS TEXT),CAST($4 AS TEXT),'running',$5,$6,$7,TRUE,$8,$8,$8
                WHERE (CAST($3 AS TEXT) IS NULL OR EXISTS (
                    SELECT 1 FROM saved_flows WHERE id=$3 AND (user_uuid_id IS NULL OR user_uuid_id=$2)))
                AND (CAST($4 AS TEXT) IS NULL OR EXISTS (
                    SELECT 1 FROM devices WHERE id=$4 AND (user_uuid_id IS NULL OR user_uuid_id=$2)))")
                .bind(&id).bind(user).bind(&req.flow_id).bind(&req.device_id).bind(&source)
                .bind(Json(&input)).bind(&metadata).bind(now)
                .execute(pool).await?.rows_affected()
        });
        if count == 0 {
            return Err(QueueError::not_found(
                "target_not_found",
                "Flow or device not found.",
            ));
        }
        self.get_run(&id).await
    }

    pub async fn external_event(
        &self,
        run_id: &str,
        user: Option<&str>,
        req: ExternalEvent,
    ) -> Result<RunEvent, QueueError> {
        let severity = req.severity.as_deref().unwrap_or("info");
        if !matches!(severity, "info" | "warning" | "error" | "debug") {
            return Err(QueueError::bad_request(
                "invalid_severity",
                "Expected info, warning, error or debug.",
            ));
        }
        let event_type = redact_pii_string(required(&req.event_type)?, &self.redactor);
        let message = redact_pii_string(&req.message, &self.redactor);
        let payload = self.safe_external(&req.payload.unwrap_or_else(|| json!({})));
        let id = new_id();
        let now = now_utc();
        database!(self, pool, {
            let (mut tx, _) = lock_run!(pool, run_id, user);
            let inserted = sqlx::query("INSERT INTO run_events (id,run_id,run_step_id,event_type,severity,message,payload_json,created_at)
                SELECT $1,$2,CAST($3 AS TEXT),$4,$5,$6,$7,$8
                WHERE CAST($3 AS TEXT) IS NULL OR EXISTS(SELECT 1 FROM run_steps WHERE id=$3 AND run_id=$2)")
                .bind(&id).bind(run_id).bind(&req.run_step_id).bind(&event_type).bind(severity)
                .bind(&message).bind(Json(&payload)).bind(now).execute(&mut *tx).await?;
            if inserted.rows_affected() == 0 {
                return Err(QueueError::not_found(
                    "run_step_not_found",
                    "Step not found in this run.",
                ));
            }
            tx.commit().await?;
        });
        Ok(RunEvent {
            id,
            run_id: run_id.to_owned(),
            run_step_id: req.run_step_id,
            event_type,
            severity: severity.to_owned(),
            message,
            payload,
            created_at: fmt_ts(now),
        })
    }

    pub async fn complete_external_run(
        &self,
        run_id: &str,
        user: Option<&str>,
        req: CompleteExternalRun,
    ) -> Result<Run, QueueError> {
        let status = req.status.unwrap_or(RunStatus::Completed);
        if !matches!(
            status,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        ) {
            return Err(QueueError::bad_request(
                "invalid_terminal_status",
                "Expected completed, failed or cancelled.",
            ));
        }
        let result = req.result.as_ref().map(|v| Json(self.safe_external(v)));
        let code = req
            .error_code
            .as_deref()
            .map(|v| redact_pii_string(v, &self.redactor));
        let message = req
            .error_message
            .as_deref()
            .map(|v| redact_pii_string(v, &self.redactor));
        database!(self, pool, {
            let (mut tx, _) = lock_run!(pool, run_id, user);
            let finished = now_utc();
            // A dropped HTTP request or engine crash may leave a durable intent without
            // an outcome. Never imply the device effect itself was cancelled or replay it.
            if status != RunStatus::Completed {
                sqlx::query(
                    "UPDATE run_steps SET status='failed', outcome_kind='unknown',
                    error_code='external_action_interrupted',
                    error_message='Run closed before the device outcome was recorded.',
                    updated_at=$1,finished_at=$1 WHERE run_id=$2 AND status='running'",
                )
                .bind(finished)
                .bind(run_id)
                .execute(&mut *tx)
                .await?;
            }
            let closed = sqlx::query(
                "UPDATE runs SET status=$1,result_json=$2,error_code=$3,error_message=$4,
                    finished_at=$5,updated_at=$5 WHERE id=$6 AND NOT EXISTS (
                    SELECT 1 FROM run_steps WHERE run_id=$6 AND status='running')",
            )
            .bind(status.as_str())
            .bind(&result)
            .bind(&code)
            .bind(&message)
            .bind(finished)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
            if closed.rows_affected() == 0 {
                return Err(QueueError::conflict(
                    "external_step_running",
                    "Finish active actions before closing this run.",
                    None,
                ));
            }
            tx.commit().await?;
        });
        self.get_run(run_id).await
    }

    pub async fn begin_external_step(
        &self,
        run_id: &str,
        user: Option<&str>,
        req: ExternalStepIntent<'_>,
    ) -> Result<RunStep, QueueError> {
        let id = new_id();
        let name = redact_pii_string(
            required(req.step_name.unwrap_or(req.action_type))?,
            &self.redactor,
        );
        let metadata = if req.redact_input {
            None
        } else {
            req.metadata.map(|m| self.safe_external(m))
        };
        let package = req
            .package_name
            .map(|p| redact_pii_string(p, &self.redactor));
        let intent = json!({"external":true,"action_type":req.action_type,"platform":req.platform,
            "transport_type":req.transport_type,"package_name":package,"snapshot_mode":req.snapshot_mode,
            "metadata":metadata,"redact_input":req.redact_input});
        database!(self, pool, {
            let (mut tx, target) = lock_run!(pool, run_id, user);
            if target.as_deref().is_some_and(|d| d != req.device_id) {
                return Err(QueueError::conflict(
                    "external_device_mismatch",
                    "Action targets another device.",
                    None,
                ));
            }
            let now = now_utc();
            let inserted = sqlx::query(
                "INSERT INTO run_steps (id,run_id,step_order,step_name,status,device_id,
                    intent_json,started_at,created_at,updated_at)
                SELECT $1,$2,COALESCE(current_step_order,0)+1,$3,'running',$4,$5,$6,$6,$6
                FROM runs WHERE id=$2 AND EXISTS (SELECT 1 FROM devices WHERE id=$4
                    AND (user_uuid_id IS NULL OR user_uuid_id=$7))",
            )
            .bind(&id)
            .bind(run_id)
            .bind(&name)
            .bind(req.device_id)
            .bind(Json(&intent))
            .bind(now)
            .bind(user)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                return Err(QueueError::not_found(
                    "device_not_found",
                    "Device not found.",
                ));
            }
            sqlx::query(
                "UPDATE runs SET current_step_order=COALESCE(current_step_order,0)+1,
                    current_app=COALESCE($1,current_app) WHERE id=$2",
            )
            .bind(&package)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        self.get_run_step(&id).await
    }

    pub async fn finish_external_step(
        &self,
        run_id: &str,
        user: Option<&str>,
        step_id: &str,
        req: ExternalStepOutcome,
    ) -> Result<RunStep, QueueError> {
        let status = req
            .status
            .as_deref()
            .unwrap_or(if req.error_code.is_some() {
                "failed"
            } else {
                "completed"
            });
        if !matches!(status, "completed" | "failed" | "paused" | "skipped") {
            return Err(QueueError::bad_request(
                "invalid_step_status",
                "Expected a terminal action status.",
            ));
        }
        let code = req
            .error_code
            .as_deref()
            .map(|v| redact_pii_string(v, &self.redactor));
        let message = req
            .error_message
            .as_deref()
            .map(|v| redact_pii_string(v, &self.redactor));
        let package = req
            .package_name
            .as_deref()
            .map(|p| redact_pii_string(p, &self.redactor));
        let output = json!({"package_name":package,"from_screen_id":req.from_screen_id,
            "to_screen_id":req.to_screen_id,"observation_id":req.observation_id,
            "snapshot_mode":req.snapshot_mode,"transport_type":req.transport_type});
        database!(self, pool, {
            let (mut tx, _) = lock_run!(pool, run_id, user);
            let updated = sqlx::query("UPDATE run_steps SET status=$1,output_json=$2,duration_ms=$3,
                outcome_kind=$4,error_code=$5,error_message=$6,screen_id=$7,updated_at=$8,finished_at=$8
                WHERE id=$9 AND run_id=$10 AND status='running'")
                .bind(status).bind(Json(&output)).bind(req.duration_ms.max(0)).bind(&req.outcome_kind)
                .bind(&code).bind(&message).bind(&req.to_screen_id).bind(now_utc()).bind(step_id).bind(run_id)
                .execute(&mut *tx).await?;
            if updated.rows_affected() == 0 {
                return Err(QueueError::conflict(
                    "external_step_not_active",
                    "No matching active step.",
                    None,
                ));
            }
            sqlx::query(
                "UPDATE runs SET current_app=COALESCE($1,current_app) WHERE id=$2
                AND current_step_order=(SELECT step_order FROM run_steps WHERE id=$3)",
            )
            .bind(&package)
            .bind(run_id)
            .bind(step_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        self.get_run_step(step_id).await
    }
}
