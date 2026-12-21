pub mod cloud;
pub mod devices;
pub mod flows;
pub mod planner;
pub mod queue;
pub mod telemetry;
pub mod recording;
pub mod schema_guardrail;

pub use cloud::{CloudService, CloudServiceError, LocalCloudService};
pub use flows::{
    AdbDeviceDriver, BoxFuture, DeviceDriver, DriverActionAck, DriverError, FlowError, FlowService,
    MissingInputDetail, validate_flow_inputs, wait_for_expected_screen,
};
pub use planner::{
    EXPECTED_RETRY_SCORER_VERSION, FEWEST_STEPS_PLANNER_VERSION, FewestStepsPlanner,
    PYTHON_V1_PLANNER_VERSION, PYTHON_V1_SCORER_VERSION, PlannerError,
    PythonV1DurationTruncatePlanner, RoutePlanner, UNIT_HOP_SCORER_VERSION,
    WEIGHTED_PLANNER_VERSION, WeightedDijkstraPlanner, run_planner_benchmark,
};
pub use recording::{
    RecordingError, RecordingService, compute_next_ewma, compute_screen_fingerprint, match_screen,
    parse_elements_from_xml, redact_json_value, redact_snapshot, redact_text_preserving_lines,
};
pub use schema_guardrail::{
    GuardrailError, OBSERVATION_DOC_TYPE, SchemaRegistry, SchemaStatus, SchemaVersionRecord,
    StoredObservationRef, ValidationIssue, store_validated_observation_in_couchdb,
    store_validated_observation_with_ref_writer, validate_document,
};
use serde_json::{Value, json};

use crate::core::logs::Redactor;
use crate::core::settings::Settings;
use crate::dal::{DbPool, RemoteClients};
use crate::domain::models::{
    HealthData, ReadyData, StorageComponentStatus, StorageReadiness, VersionData,
};

#[derive(Debug, Clone)]
pub struct ReadinessFailure {
    pub details: Value,
}

#[derive(Clone)]
pub struct SystemService {
    settings: Settings,
    db: DbPool,
    remote: RemoteClients,
    redactor: Redactor,
}

impl SystemService {
    pub fn new(settings: Settings, db: DbPool, remote: RemoteClients) -> Self {
        let redactor = Redactor::from_settings(&settings);
        Self {
            settings,
            db,
            remote,
            redactor,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn db(&self) -> &DbPool {
        &self.db
    }

    pub fn remote(&self) -> &RemoteClients {
        &self.remote
    }

    pub fn health(&self) -> HealthData {
        HealthData {
            app_id: self.settings.service.app_id().to_owned(),
            service: self.settings.service.service_name().to_owned(),
            status: "ok".to_owned(),
            environment: self.settings.environment.clone(),
        }
    }

    pub fn version(&self) -> VersionData {
        VersionData {
            app_id: self.settings.service.app_id().to_owned(),
            service: self.settings.service.service_name().to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            deployed_at: env!("AUTODROID_DEPLOYED_AT").to_owned(),
        }
    }

    pub async fn readiness(&self) -> Result<ReadyData, ReadinessFailure> {
        let primary_target = self.settings.storage.safe_target();
        let primary_backend = self.db.backend_name().to_owned();

        let primary_probe = self.db.probe(&primary_target, &self.redactor).await;
        let couch_probe = match &self.remote.couchdb {
            Some(client) => Some((client.safe_target().to_owned(), client.probe().await)),
            None => None,
        };

        let mut primary_status = StorageComponentStatus {
            backend: primary_backend,
            target: primary_target,
            status: "ready".to_owned(),
        };
        let mut errors = Vec::new();

        if let Err(err) = primary_probe {
            let reason = self.redactor.clean(&err.to_string());
            primary_status.status = "unavailable".to_owned();
            errors.push(json!({
                "component": "primary_storage",
                "reason": reason,
            }));
        }

        let couch_status = match couch_probe {
            Some((target, Ok(()))) => Some(StorageComponentStatus {
                backend: "couchdb".to_owned(),
                target,
                status: "ready".to_owned(),
            }),
            Some((target, Err(err))) => {
                let reason = self.redactor.clean(&err.to_string());
                errors.push(json!({
                    "component": "couchdb",
                    "reason": reason,
                }));
                Some(StorageComponentStatus {
                    backend: "couchdb".to_owned(),
                    target,
                    status: "unavailable".to_owned(),
                })
            }
            None => None,
        };

        let storage = StorageReadiness {
            primary: primary_status,
            couchdb: couch_status,
        };

        if errors.is_empty() {
            Ok(ReadyData {
                app_id: self.settings.service.app_id().to_owned(),
                service: self.settings.service.service_name().to_owned(),
                status: "ready".to_owned(),
                storage,
            })
        } else {
            Err(ReadinessFailure {
                details: json!({
                    "storage": storage,
                    "errors": errors,
                }),
            })
        }
    }
}
