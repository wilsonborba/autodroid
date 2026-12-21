//! Keep direct actions and their telemetry together even when dispatch fails.
use super::*;
use crate::domain::models::flow::ScreenElement;
use crate::domain::models::queue::{ExternalStepIntent, ExternalStepOutcome};
use crate::domain::services::queue::{QueueError, QueueService};

pub(super) struct ActionTrace {
    pub step_id: Option<String>,
    pub outcome: ExternalStepOutcome,
    started: Instant,
    redact: bool,
    protected: Vec<String>,
}

impl ActionTrace {
    pub async fn begin(
        service: &DeviceService,
        run: Option<&str>,
        user: Option<&str>,
        protected: Vec<String>,
        mut intent: ExternalStepIntent<'_>,
    ) -> Result<Self, DeviceServiceError> {
        if intent.metadata.is_some_and(|value| !value.is_object()) {
            return Err(DeviceServiceError::BadRequest(
                "Action metadata must be an object.".into(),
            ));
        }
        let redact = intent.redact_input;
        if redact {
            intent.metadata = None;
            intent.step_name = intent.step_name.filter(|s| !echoes_input(s, &protected));
            intent.package_name = intent.package_name.filter(|s| !echoes_input(s, &protected));
        }
        let step_id = if let Some(run) = run {
            let step = service
                .action_queue()
                .begin_external_step(run, user, intent)
                .await
                .map_err(queue_error)?;
            Some(step.id)
        } else {
            None
        };
        Ok(Self {
            step_id,
            outcome: ExternalStepOutcome::default(),
            started: Instant::now(),
            redact,
            protected,
        })
    }

    pub fn snapshot(&mut self, mode: &str) {
        self.outcome.snapshot_mode = Some(mode.to_owned());
    }

    pub fn fail(&mut self, code: &str, message: &str) {
        self.outcome.error_code = Some(code.to_owned());
        self.outcome.error_message = Some(message.to_owned());
        self.outcome.status = Some("failed".into());
    }

    pub async fn finish<T>(
        mut self,
        service: &DeviceService,
        run: Option<&str>,
        user: Option<&str>,
        result: Result<T, DeviceServiceError>,
    ) -> Result<T, DeviceServiceError> {
        let result = if self.redact {
            result.map_err(safe_error)
        } else {
            result
        };
        if let (Some(run), Some(step_id)) = (run, self.step_id.take()) {
            if let Err(err) = &result {
                let (code, message) = error_description(err);
                self.fail(code, message);
                // Conflict before dispatch means a reserved or unavailable target.
                if matches!(err, DeviceServiceError::Conflict(_)) {
                    self.outcome.status = Some("skipped".into());
                }
                self.outcome
                    .outcome_kind
                    .get_or_insert_with(|| "unknown".into());
            }
            self.outcome.duration_ms = self.started.elapsed().as_millis() as i64;
            service
                .action_queue()
                .finish_external_step(run, user, &step_id, self.outcome)
                .await
                .map_err(queue_error)?;
        }
        result
    }

    pub async fn record(
        &mut self,
        service: &DeviceService,
        mut obs: ScreenObservation,
    ) -> Option<String> {
        if self.redact {
            redact_observation(&mut obs, &self.protected);
        }
        self.outcome.package_name = Some(obs.package_name.clone());
        self.outcome.outcome_kind = Some(obs.outcome_kind.to_string());
        let recording =
            RecordingService::with_redactor(service.db.clone(), service.redactor.clone());
        match recording.record_observation(&obs).await {
            Ok(recorded) => {
                let saved = recorded.observation;
                self.outcome.from_screen_id = saved.from_screen_id;
                self.outcome.to_screen_id = saved.to_screen_id;
                self.outcome.observation_id = Some(saved.id.clone());
                Some(saved.id)
            }
            Err(_) => {
                logs::warning(
                    "devices.recording",
                    "Direct action observation could not be recorded.",
                );
                if self.step_id.is_some() {
                    self.fail(
                        "recording_failed",
                        "Command attempted but recording failed. Check the device before retrying.",
                    );
                }
                None
            }
        }
    }
}

impl DeviceService {
    fn action_queue(&self) -> QueueService {
        QueueService::with_redactor(self.db.clone(), self.redactor.clone())
    }
}

fn queue_error(err: QueueError) -> DeviceServiceError {
    match err {
        QueueError::NotFound { message, .. } => DeviceServiceError::NotFound(message),
        QueueError::Conflict { message, .. } => DeviceServiceError::Conflict(message),
        QueueError::BadRequest { message, .. } | QueueError::Unprocessable { message, .. } => {
            DeviceServiceError::BadRequest(message)
        }
        QueueError::Database(message) => DeviceServiceError::Database(message),
    }
}

// Adapter errors may contain an entire command line or a failing selector.
// Only stable categories and fixed messages are safe to store on steps/events.
fn error_description(err: &DeviceServiceError) -> (&'static str, &'static str) {
    match err {
        DeviceServiceError::BadRequest(_) => {
            ("invalid_request", "Invalid device action or target.")
        }
        DeviceServiceError::NotFound(_) => ("resource_not_found", "Device was not found."),
        DeviceServiceError::Conflict(_) => (
            "resource_conflict",
            "Device is unavailable for this action.",
        ),
        DeviceServiceError::Database(_) => ("database_error", "Device storage operation failed."),
        DeviceServiceError::External(_) => ("adapter_error", "Device adapter command failed."),
    }
}

fn safe_error(err: DeviceServiceError) -> DeviceServiceError {
    let message = error_description(&err).1.to_owned();
    match err {
        DeviceServiceError::BadRequest(_) => DeviceServiceError::BadRequest(message),
        DeviceServiceError::NotFound(_) => DeviceServiceError::NotFound(message),
        DeviceServiceError::Conflict(_) => DeviceServiceError::Conflict(message),
        DeviceServiceError::Database(_) => DeviceServiceError::Database(message),
        DeviceServiceError::External(_) => DeviceServiceError::External(message),
    }
}

// Screens can echo an input after formatting it, splitting it across nodes or
// encoding it in XML. Retain structural booleans only, before fingerprinting.
fn redact_observation(obs: &mut ScreenObservation, protected: &[String]) {
    if echoes_input(&obs.package_name, protected) {
        obs.package_name = "[redacted]".into();
    }
    for id in [
        &mut obs.from_screen_id,
        &mut obs.to_screen_id,
        &mut obs.expected_screen_id,
    ] {
        if id.as_deref().is_some_and(|v| echoes_input(v, protected)) {
            *id = None;
        }
    }
    obs.selector = json!({});
    obs.action_payload = json!({});
    obs.repeatable = false;
    obs.context["redact_input"] = json!(true);
    for snap in [&mut obs.from_screen, &mut obs.to_screen]
        .into_iter()
        .flatten()
    {
        if echoes_input(&snap.package_name, protected) {
            snap.package_name = "[redacted]".into();
        }
        snap.activity_name = Some("[redacted]".into());
        snap.title = None;
        snap.hierarchy_xml = None;
        snap.app_version = None;
        snap.android_version = obs.android_version.clone();
        snap.device_id = obs.device_id.clone();
        snap.metadata = json!({"redact_input":true});
        for e in &mut snap.elements {
            *e = ScreenElement {
                class_name: Some("[redacted]".into()),
                clickable: e.clickable,
                editable: e.editable,
                scrollable: e.scrollable,
                ..Default::default()
            };
        }
    }
}

fn echoes_input(s: &str, protected: &[String]) -> bool {
    protected
        .iter()
        .any(|input| !input.is_empty() && s.contains(input))
}

pub(super) fn protected_android(req: &DeviceActionRequest) -> Vec<String> {
    if !req.redact_input {
        return Vec::new();
    }
    match &req.action {
        AdbAction::TypeText { text } => vec![text.clone()],
        AdbAction::Keyevent { keycode } => vec![keycode.clone()],
        AdbAction::Keycombination { keycodes } => keycodes.clone(),
        AdbAction::PushFile {
            local_path,
            remote_path,
            ..
        } => vec![local_path.clone(), remote_path.clone()],
        AdbAction::LaunchApp {
            activity: Some(activity),
            ..
        } => vec![activity.clone()],
        _ => Vec::new(),
    }
}

pub(super) fn protected_browser(req: &BrowserActionRequest) -> Vec<String> {
    if !req.redact_input {
        return Vec::new();
    }
    [
        &req.params["text"],
        &req.params["value"],
        &req.params["path"],
        &req.params["url"],
        &req.selector["text"],
        &req.selector["css"],
    ]
    .into_iter()
    .filter_map(|v| v.as_str().map(str::to_owned))
    .collect()
}
