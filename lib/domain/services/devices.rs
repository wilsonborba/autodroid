mod action_trace;

use crate::domain::models::device::BrowserActionRequest;
use crate::domain::models::queue::ExternalStepIntent;
use action_trace::ActionTrace;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, SqlitePool};
use thiserror::Error;
use uuid::Uuid;

use crate::core::logs::{self, Redactor};
use crate::core::settings::BrowserConfig;
use crate::dal::DbPool;
use crate::dal::local::adb::{
    AdbAction, AdbClient, AdbError, AdbTransportKind, CommandAdbClient, DeviceIdentityProbe,
    DiscoveredAdbDevice, WifiConnectRequest, WifiPairRequest,
};
use crate::dal::local::browser::{BrowserAdapter, BrowserError, BrowserResult};
use crate::dal::local::emulator::{
    EmulatorError, EmulatorManager, EmulatorStartResult, EmulatorStopResult, HostCapacity,
    LocalEmulatorManager, validate_avd_name,
};
use crate::dal::local::ios::{ExperimentalIosStub, IosAdapterStatus, IosDeviceAdapter};
use crate::domain::models::device::{
    AllocationMode, AllocationPolicy, ConfirmIdentityAction, ConfirmIdentityRequest,
    CreateDeviceGroupRequest, Device, DeviceActionRequest, DeviceActionResult, DeviceAssociations,
    DeviceGroup, DeviceGroupDetail, DeviceSelectionResult, DeviceTransport, DiscoverDevicesResult,
    EmulatorListResult, GroupAssociations, GroupSummary, IdentityStatus, PairWifiResponse,
    TaskAssociationSummary, UpdateAllocationPolicyRequest, UpdateDeviceGroupRequest,
    UpdateDeviceRequest,
};
use crate::domain::models::flow::{ActionOutcomeKind, ScreenObservation, ScreenSnapshot};
use crate::domain::services::recording::{RecordingService, match_screen, parse_elements_from_xml};

const DEFAULT_POLICY_NAME: &str = "default";
const GENERIC_ANDROID_IDS: [&str; 2] = ["9774d56d682e549c", "0000000000000000"];

#[derive(Debug, Error)]
pub enum DeviceServiceError {
    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Conflict(String),

    #[error("{0}")]
    BadRequest(String),

    #[error("{0}")]
    External(String),

    #[error("database error: {0}")]
    Database(String),
}

impl From<sqlx::Error> for DeviceServiceError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.to_string())
    }
}

impl From<AdbError> for DeviceServiceError {
    fn from(err: AdbError) -> Self {
        match err {
            AdbError::InvalidInput { reason } => Self::BadRequest(reason),
            other => Self::External(other.to_string()),
        }
    }
}

impl From<EmulatorError> for DeviceServiceError {
    fn from(err: EmulatorError) -> Self {
        match err {
            EmulatorError::InvalidAvdName { .. } => Self::BadRequest(err.to_string()),
            EmulatorError::NotFound { .. } => Self::NotFound(err.to_string()),
            other => Self::External(other.to_string()),
        }
    }
}

pub struct DirectBrowserResult {
    pub result: BrowserResult,
    pub step_id: Option<String>,
    pub observation_id: Option<String>,
}

#[derive(Clone)]
pub struct DeviceService {
    db: DbPool,
    browser: Option<BrowserAdapter>,
    adb: Arc<dyn AdbClient>,
    emulator: Arc<dyn EmulatorManager>,
    ios: Arc<dyn IosDeviceAdapter>,
    redactor: Redactor,
}

pub(crate) fn browser_adapter(cfg: BrowserConfig) -> BrowserAdapter {
    BrowserAdapter::new(cfg.profile_root, cfg.upload_root, cfg.executable)
}

pub(crate) fn is_browser(device_id: &str) -> bool {
    device_id
        .strip_prefix("browser-")
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

pub(crate) fn browser_origin(package: Option<&str>) -> bool {
    package.is_some_and(|s| {
        s.starts_with("https://") || s.starts_with("http://") || s == "about:blank"
    })
}

// A learned route may reuse only explicitly safe clicks. Form values and files belong to one run.
pub(crate) fn browser_replay_allowed(action: &str, selector: &Value) -> bool {
    action == "launch_app"
        || (matches!(action, "click_selector" | "click_text") && selector["replay_safe"] == true)
}

pub(crate) fn browser_flow_params(mut params: Value, package: &str) -> Value {
    if !params.is_object() {
        params = json!({});
    }
    if params["expected_origin"].as_str().is_none() {
        params["expected_origin"] = Value::String(package.to_owned());
    }
    params
}

impl DeviceService {
    pub(crate) fn browser_enabled(&self) -> bool {
        self.browser.is_some()
    }

    pub async fn shutdown_browsers(&self) {
        if let Some(browser) = &self.browser {
            browser.shutdown().await;
        }
    }

    pub fn with_browser(mut self, browser: BrowserAdapter) -> Self {
        self.browser = Some(browser);
        self
    }

    pub async fn register_browser(
        &self,
        name: &str,
        user: Option<&str>,
    ) -> Result<Device, DeviceServiceError> {
        self.enabled_browser()?;
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 128 {
            return Err(DeviceServiceError::BadRequest(
                "Use a browser profile name of 1 to 128 characters.".into(),
            ));
        }
        let id = format!("browser-{}", Uuid::new_v4());
        let transport = Uuid::new_v4().to_string();
        let now = Utc::now();
        const DEVICE: &str = "INSERT INTO devices
          (id, serial, user_uuid_id, display_name, platform, state, active_transport_id, created_at, updated_at)
          VALUES ($1, $1, $2, $3, 'browser', 'authorized', $4, $5, $5)";
        const TRANSPORT: &str = "INSERT INTO device_transports
          (id, device_id, transport_type, endpoint, state, created_at, updated_at)
          VALUES ($1, $2, 'cdp', $2, 'authorized', $3, $3)";
        match &self.db {
            DbPool::Sqlite(pool) => {
                let mut tx = pool.begin().await?;
                let timestamp = fmt_ts(now);
                sqlx::query(DEVICE)
                    .bind(&id)
                    .bind(user)
                    .bind(name)
                    .bind(&transport)
                    .bind(&timestamp)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(TRANSPORT)
                    .bind(&transport)
                    .bind(&id)
                    .bind(&timestamp)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            DbPool::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query(DEVICE)
                    .bind(&id)
                    .bind(user)
                    .bind(name)
                    .bind(&transport)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(TRANSPORT)
                    .bind(&transport)
                    .bind(&id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
        }
        self.get_device(&id).await
    }

    pub(crate) async fn browser_for(
        &self,
        id: &str,
    ) -> Result<&BrowserAdapter, DeviceServiceError> {
        let device = self.get_device(id).await?;
        if !is_browser(id) || device.platform != "browser" {
            return Err(DeviceServiceError::BadRequest(
                "A registered browser profile is required.".into(),
            ));
        }
        self.enabled_browser()
    }

    fn enabled_browser(&self) -> Result<&BrowserAdapter, DeviceServiceError> {
        self.browser
            .as_ref()
            .ok_or_else(|| DeviceServiceError::Conflict("Browser support is disabled.".into()))
    }

    // A human can clear the visible prompt before explicitly returning control.
    // Keep this check separate from DOM detection and the queue's own resume path.
    pub(crate) async fn check_browser_takeover(
        &self,
        id: &str,
        action: &str,
    ) -> Result<(), DeviceServiceError> {
        if matches!(action, "dump_dom" | "screen_capture") {
            return Ok(());
        }
        const RESERVED: &str = "SELECT EXISTS (SELECT 1 FROM runs WHERE reserved_device_id = $1
            AND status IN ('waiting_for_sign_in','waiting_for_decision','paused_unknown_outcome'))";
        let reserved: bool = match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query_scalar(RESERVED)
                    .bind(id)
                    .fetch_one(pool)
                    .await?
            }
            DbPool::Postgres(pool) => {
                sqlx::query_scalar(RESERVED)
                    .bind(id)
                    .fetch_one(pool)
                    .await?
            }
        };
        if reserved {
            return Err(DeviceServiceError::Conflict(
                "Browser reserved for manual intervention. Resume the run before issuing actions."
                    .into(),
            ));
        }
        Ok(())
    }

    pub async fn browser_action(
        &self,
        id: &str,
        action: &str,
        selector: &Value,
        params: &Value,
    ) -> Result<BrowserResult, DeviceServiceError> {
        let result = self.browser_dispatch(id, action, selector, params).await?;
        if let Some(gate) = result.screen.metadata["gate"].as_str() {
            return Err(DeviceServiceError::Conflict(gate.to_owned()));
        }
        Ok(result)
    }

    pub(crate) async fn browser_dispatch(
        &self,
        id: &str,
        action: &str,
        selector: &Value,
        params: &Value,
    ) -> Result<BrowserResult, DeviceServiceError> {
        let browser = self.browser_for(id).await?;
        let mut result = match browser.execute(id, action, selector, params).await {
            Ok(result) => result,
            Err(BrowserError::Gate(mut screen)) => {
                screen.metadata["browser_action_sent"] = Value::Bool(false);
                return Ok(BrowserResult {
                    screen: *screen,
                    png_base64: None,
                });
            }
            Err(BrowserError::Invalid(message)) => {
                return Err(DeviceServiceError::BadRequest(message.into()));
            }
            Err(err) => return Err(DeviceServiceError::External(err.to_string())),
        };
        result.screen.metadata["browser_action_sent"] = Value::Bool(true);
        Ok(result)
    }

    pub async fn execute_browser_action(
        &self,
        id: &str,
        request: &BrowserActionRequest,
        user: Option<&str>,
    ) -> Result<DirectBrowserResult, DeviceServiceError> {
        let run = request.run_id.as_deref();
        let action_type = match request.action_type.as_str() {
            known @ ("dump_dom" | "screen_capture" | "navigate" | "upload_file"
            | "wait_for_selector" | "click_selector" | "click_text" | "fill_text"
            | "select_option") => known,
            _ => "unknown",
        };
        let mut trace = ActionTrace::begin(
            self,
            run,
            user,
            action_trace::protected_browser(request),
            ExternalStepIntent {
                device_id: id,
                action_type,
                platform: "browser_cdp",
                transport_type: "cdp",
                step_name: request.step_name.as_deref(),
                package_name: None,
                snapshot_mode: "skipped",
                metadata: request.metadata.as_ref(),
                redact_input: request.redact_input,
            },
        )
        .await?;
        let result = self
            .browser_with_trace(id, request, action_type, user, &mut trace)
            .await;
        let response = result.map(|result| DirectBrowserResult {
            result,
            step_id: trace.step_id.clone(),
            observation_id: trace.outcome.observation_id.clone(),
        });
        trace.finish(self, run, user, response).await
    }

    async fn browser_with_trace(
        &self,
        id: &str,
        request: &BrowserActionRequest,
        action_type: &str,
        user: Option<&str>,
        trace: &mut ActionTrace,
    ) -> Result<BrowserResult, DeviceServiceError> {
        let started = Instant::now();
        self.check_browser_takeover(id, &request.action_type)
            .await?;
        let browser = self.browser_for(id).await?;
        let before = browser
            .snapshot(id)
            .await
            .map_err(|e| DeviceServiceError::External(e.to_string()))?;
        trace.snapshot("full");
        let dispatched = self
            .browser_dispatch(id, &request.action_type, &request.selector, &request.params)
            .await;
        let after = dispatched.as_ref().ok().map(|r| &r.screen);
        let sent = after.is_some_and(|s| s.metadata["browser_action_sent"] == true);
        if !sent && request.run_id.is_none() {
            return dispatched;
        }
        if let Some(gate) = after.and_then(|s| s.metadata["gate"].as_str()) {
            trace.outcome.status = Some("paused".into());
            trace.outcome.error_code = Some(gate.into());
            trace.outcome.error_message = Some("Manual browser intervention required.".into());
        }
        let package_name = after.unwrap_or(&before).package_name.clone();
        let observation = ScreenObservation {
            id: None,
            user_uuid_id: user.map(str::to_owned),
            run_id: request.run_id.clone(),
            device_id: Some(id.to_owned()),
            package_name,
            app_version: None,
            android_version: None,
            from_screen: Some(before),
            from_screen_id: None,
            to_screen: after.cloned(),
            to_screen_id: None,
            expected_screen_id: None,
            transition_id: None,
            action_type: action_type.to_owned(),
            selector: request.selector.clone(),
            action_payload: json!({}),
            outcome_kind: if sent {
                ActionOutcomeKind::CommandSent
            } else {
                ActionOutcomeKind::Unknown
            },
            duration_ms: started.elapsed().as_millis() as i64,
            recovery_ms: 0,
            repeatable: sent && browser_replay_allowed(&request.action_type, &request.selector),
            is_dangerous: false,
            is_relaunch: false,
            context: json!({"source":"browser"}),
            observed_at: Some(Utc::now()),
        };
        trace.record(self, observation).await;
        dispatched
    }

    pub fn new(db: DbPool) -> Self {
        Self {
            db,
            browser: None,
            adb: Arc::new(CommandAdbClient::from_env()),
            emulator: Arc::new(LocalEmulatorManager::from_env()),
            ios: Arc::new(ExperimentalIosStub::new()),
            redactor: Redactor::default(),
        }
    }

    pub fn with_adapters(
        db: DbPool,
        adb: Arc<dyn AdbClient>,
        emulator: Arc<dyn EmulatorManager>,
        ios: Arc<dyn IosDeviceAdapter>,
    ) -> Self {
        Self {
            db,
            browser: None,
            adb,
            emulator,
            ios,
            redactor: Redactor::default(),
        }
    }

    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn db(&self) -> &DbPool {
        &self.db
    }

    pub fn adb(&self) -> &Arc<dyn AdbClient> {
        &self.adb
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub async fn list_devices(&self) -> Result<Vec<Device>, DeviceServiceError> {
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_list_devices(pool).await,
            DbPool::Postgres(pool) => pg_list_devices(pool).await,
        }
    }

    pub async fn get_device(&self, device_id: &str) -> Result<Device, DeviceServiceError> {
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_get_device(pool, device_id).await,
            DbPool::Postgres(pool) => pg_get_device(pool, device_id).await,
        }?
        .ok_or_else(|| DeviceServiceError::NotFound(format!("Device '{device_id}' was not found.")))
    }

    pub async fn update_device(
        &self,
        device_id: &str,
        req: &UpdateDeviceRequest,
    ) -> Result<Device, DeviceServiceError> {
        let mut device = self.get_device(device_id).await?;
        if let Some(display_name) = req.display_name.as_deref() {
            let trimmed = display_name.trim();
            if trimmed.is_empty() {
                return Err(DeviceServiceError::BadRequest(
                    "display_name must not be empty.".to_owned(),
                ));
            }
            device.display_name = trimmed.to_owned();
        }
        if let Some(is_active) = req.is_active {
            device.is_active = is_active;
        }
        if let Some(manual_selected) = req.manual_selected {
            device.manual_selected = manual_selected;
        }
        if let Some(automatic_allocation) = req.automatic_allocation {
            device.automatic_allocation = automatic_allocation;
        }

        let now = Utc::now();
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE devices SET display_name = ?, is_active = ?, manual_selected = ?, automatic_allocation = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&device.display_name)
                .bind(bool_to_i64(device.is_active))
                .bind(bool_to_i64(device.manual_selected))
                .bind(bool_to_i64(device.automatic_allocation))
                .bind(fmt_ts(now))
                .bind(device_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE devices SET display_name = $1, is_active = $2, manual_selected = $3, automatic_allocation = $4, updated_at = $5 WHERE id = $6",
                )
                .bind(&device.display_name)
                .bind(device.is_active)
                .bind(device.manual_selected)
                .bind(device.automatic_allocation)
                .bind(now)
                .bind(device_id)
                .execute(pool)
                .await?;
            }
        }

        self.get_device(device_id).await
    }

    pub async fn discover_devices(
        &self,
        user_uuid_id: Option<&str>,
    ) -> Result<DiscoverDevicesResult, DeviceServiceError> {
        let discovered = self.adb.list_devices().await?;
        let discovered_count = discovered.len();
        let seen_endpoints: HashSet<String> =
            discovered.iter().map(|d| d.endpoint.clone()).collect();
        let mut merged_count = 0usize;
        let mut pending_confirmation_count = 0usize;
        let now = Utc::now();

        for item in discovered {
            let probe = if item.auth_state.is_authorized() {
                self.adb.probe_identity(&item.endpoint).await.ok()
            } else {
                None
            };

            let outcome = match &self.db {
                DbPool::Sqlite(pool) => {
                    sqlite_upsert_discovered(pool, &item, probe.as_ref(), user_uuid_id, now).await?
                }
                DbPool::Postgres(pool) => {
                    pg_upsert_discovered(pool, &item, probe.as_ref(), user_uuid_id, now).await?
                }
            };

            match outcome {
                UpsertOutcome::Merged => merged_count += 1,
                UpsertOutcome::PendingConfirmation => pending_confirmation_count += 1,
                UpsertOutcome::Created | UpsertOutcome::Updated => {}
            }
        }

        // Mark vanished transports (and devices with no remaining live transport) offline.
        self.mark_vanished_devices_offline(&seen_endpoints, now)
            .await?;

        let devices = self.list_devices().await?;
        Ok(DiscoverDevicesResult {
            discovered_count,
            merged_count,
            pending_confirmation_count,
            devices,
        })
    }

    async fn mark_vanished_devices_offline(
        &self,
        seen_endpoints: &HashSet<String>,
        now: DateTime<Utc>,
    ) -> Result<(), DeviceServiceError> {
        let existing = self.list_devices().await?;
        for mut dev in existing {
            if dev.platform == "browser" {
                continue;
            }
            let mut changed = false;
            for transport in &mut dev.transports {
                if !seen_endpoints.contains(&transport.endpoint) && transport.state != "offline" {
                    transport.state = "offline".to_owned();
                    changed = true;
                    match &self.db {
                        DbPool::Sqlite(pool) => {
                            sqlx::query(
                                "UPDATE device_transports SET state = 'offline', updated_at = ? WHERE id = ?",
                            )
                            .bind(fmt_ts(now))
                            .bind(&transport.id)
                            .execute(pool)
                            .await?;
                        }
                        DbPool::Postgres(pool) => {
                            sqlx::query(
                                "UPDATE device_transports SET state = 'offline', updated_at = $1 WHERE id = $2",
                            )
                            .bind(now)
                            .bind(&transport.id)
                            .execute(pool)
                            .await?;
                        }
                    }
                }
            }

            let (agg_state, active_tid) = compute_aggregate_state(&dev.transports);
            let active_tid_owned = active_tid.map(ToOwned::to_owned);
            if changed || dev.state != agg_state || dev.active_transport_id != active_tid_owned {
                match &self.db {
                    DbPool::Sqlite(pool) => {
                        sqlx::query(
                            "UPDATE devices SET state = ?, active_transport_id = ?, updated_at = ? WHERE id = ?",
                        )
                        .bind(agg_state)
                        .bind(&active_tid_owned)
                        .bind(fmt_ts(now))
                        .bind(&dev.id)
                        .execute(pool)
                        .await?;
                    }
                    DbPool::Postgres(pool) => {
                        sqlx::query(
                            "UPDATE devices SET state = $1, active_transport_id = $2, updated_at = $3 WHERE id = $4",
                        )
                        .bind(agg_state)
                        .bind(&active_tid_owned)
                        .bind(now)
                        .bind(&dev.id)
                        .execute(pool)
                        .await?;
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn pair_wifi(
        &self,
        req: &WifiPairRequest,
    ) -> Result<PairWifiResponse, DeviceServiceError> {
        if req.host.trim().is_empty() {
            return Err(DeviceServiceError::BadRequest(
                "host must not be empty.".to_owned(),
            ));
        }
        if req.pairing_port == 0 {
            return Err(DeviceServiceError::BadRequest(
                "pairing_port must be between 1 and 65535.".to_owned(),
            ));
        }
        if req.pairing_code.trim().is_empty() {
            return Err(DeviceServiceError::BadRequest(
                "pairing_code must not be empty.".to_owned(),
            ));
        }
        if let Some(connect_port) = req.connect_port
            && connect_port == 0
        {
            return Err(DeviceServiceError::BadRequest(
                "connect_port must be between 1 and 65535.".to_owned(),
            ));
        }

        let mut pair = self.adb.pair_wifi(req).await?;
        let connect = if pair.success
            && let Some(port) = req.connect_port
        {
            let connect_req = WifiConnectRequest {
                host: req.host.trim().to_owned(),
                port,
            };
            let result = self.adb.connect_wifi(&connect_req).await?;
            if result.success {
                pair.connected_endpoint = Some(result.endpoint.clone());
            }
            Some(result)
        } else {
            None
        };

        Ok(PairWifiResponse { pair, connect })
    }

    pub async fn connect_wifi(
        &self,
        req: &WifiConnectRequest,
    ) -> Result<crate::dal::local::adb::AdbConnectResult, DeviceServiceError> {
        if req.host.trim().is_empty() {
            return Err(DeviceServiceError::BadRequest(
                "host must not be empty.".to_owned(),
            ));
        }
        if req.port == 0 {
            return Err(DeviceServiceError::BadRequest(
                "port must be between 1 and 65535.".to_owned(),
            ));
        }
        Ok(self.adb.connect_wifi(req).await?)
    }

    pub async fn confirm_identity(
        &self,
        device_id: &str,
        req: &ConfirmIdentityRequest,
    ) -> Result<Device, DeviceServiceError> {
        let pending = self.get_device(device_id).await?;
        if pending.identity_status != IdentityStatus::WaitingIdentityConfirmation {
            return Err(DeviceServiceError::Conflict(format!(
                "Device '{device_id}' is not waiting for identity confirmation."
            )));
        }

        let now = Utc::now();
        match req.action {
            ConfirmIdentityAction::Separate => {
                match &self.db {
                    DbPool::Sqlite(pool) => {
                        sqlx::query(
                            "UPDATE devices SET identity_status = 'confirmed_separate', pending_identity_of = NULL, updated_at = ? WHERE id = ?",
                        )
                        .bind(fmt_ts(now))
                        .bind(device_id)
                        .execute(pool)
                        .await?;
                    }
                    DbPool::Postgres(pool) => {
                        sqlx::query(
                            "UPDATE devices SET identity_status = 'confirmed_separate', pending_identity_of = NULL, updated_at = $1 WHERE id = $2",
                        )
                        .bind(now)
                        .bind(device_id)
                        .execute(pool)
                        .await?;
                    }
                }
                self.get_device(device_id).await
            }
            ConfirmIdentityAction::Link => {
                let target_id = req
                    .target_device_id
                    .clone()
                    .or(pending.pending_identity_of.clone())
                    .ok_or_else(|| {
                        DeviceServiceError::BadRequest(
                            "target_device_id is required to link an uncertain device.".to_owned(),
                        )
                    })?;

                if target_id == device_id {
                    return Err(DeviceServiceError::BadRequest(
                        "target_device_id must differ from the pending device_id.".to_owned(),
                    ));
                }

                let target = self.get_device(&target_id).await?;
                if target.platform != pending.platform {
                    return Err(DeviceServiceError::BadRequest(
                        "Cannot link different device platforms.".into(),
                    ));
                }
                match &self.db {
                    DbPool::Sqlite(pool) => {
                        sqlite_link_devices(pool, &pending, &target, now).await?;
                    }
                    DbPool::Postgres(pool) => {
                        pg_link_devices(pool, &pending, &target, now).await?;
                    }
                }
                self.get_device(&target_id).await
            }
        }
    }

    pub(crate) async fn execute_raw_adb_action(
        &self,
        device_id: &str,
        action: &AdbAction,
    ) -> Result<
        (
            Device,
            String,
            String,
            crate::dal::local::adb::AdbActionOutput,
        ),
        DeviceServiceError,
    > {
        let (device, endpoint, transport_type) =
            self.resolve_authorized_endpoint(device_id).await?;
        let output = self.adb.execute_action(&endpoint, action).await?;
        Ok((device, endpoint, transport_type, output))
    }

    pub async fn resolve_authorized_endpoint(
        &self,
        device_id: &str,
    ) -> Result<(Device, String, String), DeviceServiceError> {
        let device = self.get_device(device_id).await?;
        if device.platform == "browser" {
            return Err(DeviceServiceError::BadRequest(
                "Use browser actions for browser profiles.".into(),
            ));
        }
        if device.identity_status == IdentityStatus::WaitingIdentityConfirmation {
            return Err(DeviceServiceError::Conflict(format!(
                "Device '{device_id}' requires identity confirmation before executing actions."
            )));
        }

        let transport = select_authorized_transport(&device).ok_or_else(|| {
            DeviceServiceError::Conflict(format!(
                "Device '{device_id}' has no authorized transport available."
            ))
        })?;
        let endpoint = transport.endpoint.clone();
        let transport_type = transport.transport_type.clone();
        Ok((device, endpoint, transport_type))
    }

    pub async fn get_foreground_app(
        &self,
        device_id: &str,
    ) -> Result<Option<(String, Option<String>)>, DeviceServiceError> {
        if is_browser(device_id) {
            let screen = self.capture_screen_snapshot(device_id, None).await?;
            return Ok(screen.map(|s| (s.package_name, s.activity_name)));
        }
        let (_device, endpoint, _) = self.resolve_authorized_endpoint(device_id).await?;
        Ok(self.adb.get_foreground_app(&endpoint).await?)
    }

    pub async fn capture_screen_snapshot(
        &self,
        device_id: &str,
        fallback_package: Option<&str>,
    ) -> Result<Option<ScreenSnapshot>, DeviceServiceError> {
        if is_browser(device_id) {
            return self
                .browser_for(device_id)
                .await?
                .snapshot(device_id)
                .await
                .map(Some)
                .map_err(|e| DeviceServiceError::External(e.to_string()));
        }
        let (device, endpoint, _) = self.resolve_authorized_endpoint(device_id).await?;
        let (fg, snap) = self
            .capture_endpoint_snapshot(&endpoint, &device, fallback_package)
            .await;
        if let Some(s) = snap {
            return Ok(Some(s));
        }
        if let Some((pkg, act)) = fg {
            return Ok(Some(ScreenSnapshot {
                package_name: pkg,
                activity_name: act,
                title: None,
                hierarchy_xml: None,
                elements: Vec::new(),
                app_version: None,
                android_version: device.android_version.clone(),
                device_id: Some(device.id.clone()),
                metadata: json!({ "source": "foreground_only" }),
            }));
        }
        Ok(None)
    }

    async fn capture_endpoint_snapshot(
        &self,
        endpoint: &str,
        device: &Device,
        fallback_package: Option<&str>,
    ) -> (Option<(String, Option<String>)>, Option<ScreenSnapshot>) {
        let fg = self.adb.get_foreground_app(endpoint).await.ok().flatten();
        let xml = match self
            .adb
            .execute_action(endpoint, &AdbAction::DumpHierarchy)
            .await
        {
            Ok(out) if out.success => out.hierarchy_xml,
            _ => None,
        };

        let pkg = fg
            .as_ref()
            .map(|(p, _)| p.as_str())
            .or(fallback_package)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let snap = match (xml, pkg) {
            (Some(xml_str), Some(package_name)) => {
                let elements = parse_elements_from_xml(&xml_str);
                Some(ScreenSnapshot {
                    package_name,
                    activity_name: fg.as_ref().and_then(|(_, a)| a.clone()),
                    title: None,
                    hierarchy_xml: Some(xml_str),
                    elements,
                    app_version: None,
                    android_version: device.android_version.clone(),
                    device_id: Some(device.id.clone()),
                    metadata: json!({ "source": "auto_adb_capture" }),
                })
            }
            _ => None,
        };
        (fg, snap)
    }

    pub async fn execute_device_action(
        &self,
        device_id: &str,
        req: &DeviceActionRequest,
    ) -> Result<DeviceActionResult, DeviceServiceError> {
        self.execute_device_action_with_user(device_id, req, None)
            .await
    }

    pub async fn execute_device_action_with_user(
        &self,
        device_id: &str,
        req: &DeviceActionRequest,
        user_uuid_id: Option<&str>,
    ) -> Result<DeviceActionResult, DeviceServiceError> {
        let endpoint = self.resolve_authorized_endpoint(device_id).await;
        let run = req.run_id.as_deref();
        let transport = endpoint
            .as_ref()
            .map(|(_, _, transport)| transport.as_str())
            .unwrap_or("unavailable");
        let mut trace = ActionTrace::begin(
            self,
            run,
            user_uuid_id,
            action_trace::protected_android(req),
            ExternalStepIntent {
                device_id,
                action_type: req.action.action_name(),
                platform: "android",
                transport_type: transport,
                step_name: req.step_name.as_deref(),
                package_name: action_package_hint(req),
                snapshot_mode: "skipped",
                metadata: req.metadata.as_ref(),
                redact_input: req.redact_input,
            },
        )
        .await?;
        let result = match endpoint {
            Ok(target) => {
                self.android_with_trace(target, req, user_uuid_id, &mut trace)
                    .await
            }
            Err(err) => Err(err),
        };
        trace.finish(self, run, user_uuid_id, result).await
    }

    async fn android_with_trace(
        &self,
        (device, endpoint, transport_type): (Device, String, String),
        req: &DeviceActionRequest,
        user_uuid_id: Option<&str>,
        trace: &mut ActionTrace,
    ) -> Result<DeviceActionResult, DeviceServiceError> {
        let interactive = is_interactive_action(&req.action);
        let fallback_pkg = action_package_hint(req);

        let (fg_before, captured_before) =
            if interactive && req.from_screen.is_none() && req.from_screen_id.is_none() {
                self.capture_endpoint_snapshot(&endpoint, &device, fallback_pkg)
                    .await
            } else {
                (None, None)
            };

        let started = Instant::now();
        let output = self.adb.execute_action(&endpoint, &req.action).await;
        if let Err(err) = &output
            && req.run_id.is_none()
        {
            return Err(err.clone().into());
        }
        let duration_ms = started.elapsed().as_millis() as i64;

        let (fg_after, captured_after) = if output.is_ok() && interactive && req.to_screen.is_none()
        {
            self.capture_endpoint_snapshot(&endpoint, &device, fallback_pkg)
                .await
        } else {
            (None, None)
        };

        let observation_id = self
            .record_on_demand_observation(
                &device,
                req,
                output.as_ref().ok(),
                trace,
                duration_ms,
                user_uuid_id,
                fg_before,
                captured_before,
                fg_after,
                captured_after,
            )
            .await;

        Ok(DeviceActionResult {
            step_id: trace.step_id.clone(),
            run_id: req.run_id.clone(),
            device_id: device.id,
            endpoint,
            transport_type,
            output: output?,
            observation_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_on_demand_observation(
        &self,
        device: &Device,
        req: &DeviceActionRequest,
        output: Option<&crate::dal::local::adb::AdbActionOutput>,
        trace: &mut ActionTrace,
        duration_ms: i64,
        user_uuid_id: Option<&str>,
        fg_before: Option<(String, Option<String>)>,
        captured_before: Option<ScreenSnapshot>,
        fg_after: Option<(String, Option<String>)>,
        captured_after: Option<ScreenSnapshot>,
    ) -> Option<String> {
        let action_package = action_package_hint(req);
        let package_name = action_package
            .or_else(|| fg_after.as_ref().map(|(p, _)| p.as_str()))
            .or_else(|| fg_before.as_ref().map(|(p, _)| p.as_str()))
            .or_else(|| {
                req.to_screen
                    .as_ref()
                    .map(|s| s.package_name.trim())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                req.from_screen
                    .as_ref()
                    .map(|s| s.package_name.trim())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("android.system")
            .to_owned();

        let from_screen = req.from_screen.clone().or(captured_before);

        let to_screen = if let Some(snap) = req.to_screen.clone() {
            Some(snap)
        } else if let Some(snap) = captured_after {
            Some(snap)
        } else {
            output
                .and_then(|o| o.hierarchy_xml.as_ref())
                .map(|xml| ScreenSnapshot {
                    package_name: package_name.clone(),
                    activity_name: fg_after.as_ref().and_then(|(_, a)| a.clone()),
                    title: None,
                    hierarchy_xml: Some(xml.clone()),
                    elements: parse_elements_from_xml(xml),
                    app_version: None,
                    android_version: device.android_version.clone(),
                    device_id: Some(device.id.clone()),
                    metadata: json!({ "source": "on_demand_action" }),
                })
        };

        let recording = RecordingService::with_redactor(self.db.clone(), self.redactor.clone());

        trace.snapshot(
            if req.from_screen.is_some()
                || req.from_screen_id.is_some()
                || req.to_screen.is_some()
                || req.to_screen_id.is_some()
            {
                "caller_supplied"
            } else if from_screen.is_some()
                || to_screen.is_some()
                || output.is_some_and(|o| o.screenshot_base64.is_some())
            {
                "full"
            } else {
                "skipped"
            },
        );
        let success = output.is_some_and(|o| o.success);
        let (outcome_kind, expected_screen_id) = if !success {
            (ActionOutcomeKind::Unknown, req.to_screen_id.clone())
        } else if let Some(exp_id) = req.to_screen_id.as_deref() {
            if let Some(ref obs_snap) = to_screen {
                match recording.get_screen(exp_id).await {
                    Ok(Some(exp_screen)) => {
                        if match_screen(obs_snap, std::slice::from_ref(&exp_screen)).is_some() {
                            (ActionOutcomeKind::ConfirmedArrival, Some(exp_id.to_owned()))
                        } else {
                            (ActionOutcomeKind::WrongScreen, Some(exp_id.to_owned()))
                        }
                    }
                    _ => (ActionOutcomeKind::CommandSent, Some(exp_id.to_owned())),
                }
            } else {
                (ActionOutcomeKind::CommandSent, Some(exp_id.to_owned()))
            }
        } else {
            (ActionOutcomeKind::CommandSent, None)
        };

        if !success {
            trace.fail("adapter_error", "Device adapter command failed.");
        } else if outcome_kind == ActionOutcomeKind::WrongScreen {
            trace.fail("wrong_screen", "The expected screen was not reached.");
        }
        let action_payload = if req.redact_input {
            json!({})
        } else {
            serde_json::to_value(&req.action).unwrap_or_else(|_| json!({}))
        };
        let selector = req
            .selector
            .clone()
            .unwrap_or_else(|| action_payload.clone());

        let obs = ScreenObservation {
            id: None,
            user_uuid_id: user_uuid_id
                .map(ToOwned::to_owned)
                .or_else(|| device.user_uuid_id.clone()),
            run_id: req.run_id.clone(),
            device_id: Some(device.id.clone()),
            package_name,
            app_version: None,
            android_version: device.android_version.clone(),
            from_screen,
            from_screen_id: req.from_screen_id.clone(),
            to_screen,
            to_screen_id: if req.to_screen_id.is_some()
                && outcome_kind == ActionOutcomeKind::WrongScreen
            {
                None
            } else {
                req.to_screen_id.clone()
            },
            expected_screen_id,
            transition_id: None,
            action_type: req.action.action_name().to_owned(),
            selector,
            action_payload,
            outcome_kind,
            duration_ms,
            recovery_ms: 0,
            repeatable: success || req.run_id.is_none(),
            is_dangerous: false,
            is_relaunch: matches!(req.action, AdbAction::LaunchApp { .. }),
            context: json!({
                "source": "on_demand_action",
                "success": success,
            }),
            observed_at: Some(Utc::now()),
        };

        trace.record(self, obs).await
    }

    pub async fn device_associations(
        &self,
        device_id: &str,
    ) -> Result<DeviceAssociations, DeviceServiceError> {
        let _ = self.get_device(device_id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_device_associations(pool, device_id).await,
            DbPool::Postgres(pool) => pg_device_associations(pool, device_id).await,
        }
    }

    pub async fn get_allocation_policy(&self) -> Result<AllocationPolicy, DeviceServiceError> {
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_get_or_create_policy(pool, None).await,
            DbPool::Postgres(pool) => pg_get_or_create_policy(pool, None).await,
        }
    }

    pub async fn update_allocation_policy(
        &self,
        req: &UpdateAllocationPolicyRequest,
        user_uuid_id: Option<&str>,
    ) -> Result<AllocationPolicy, DeviceServiceError> {
        let mut policy = self.get_allocation_policy().await?;

        if let Some(mode) = req.mode {
            policy.mode = mode;
        }
        if let Some(strategy) = req.strategy.as_deref() {
            let trimmed = strategy.trim();
            if trimmed.is_empty() {
                return Err(DeviceServiceError::BadRequest(
                    "strategy must not be empty.".to_owned(),
                ));
            }
            policy.strategy = trimmed.to_owned();
        }
        if let Some(default_group_id) = &req.default_group_id {
            let trimmed = default_group_id.trim();
            if trimmed.is_empty() {
                policy.default_group_id = None;
            } else {
                let _ = self.get_device_group(trimmed).await?;
                policy.default_group_id = Some(trimmed.to_owned());
            }
        }
        if let Some(max_runs) = req.max_concurrent_runs_per_device {
            if max_runs < 1 {
                return Err(DeviceServiceError::BadRequest(
                    "max_concurrent_runs_per_device must be >= 1.".to_owned(),
                ));
            }
            policy.max_concurrent_runs_per_device = max_runs;
        }
        if let Some(require_healthy) = req.require_healthy_transport {
            policy.require_healthy_transport = require_healthy;
        }
        if let Some(max_emulators) = req.max_parallel_emulators {
            if max_emulators < 0 {
                return Err(DeviceServiceError::BadRequest(
                    "max_parallel_emulators must be >= 0.".to_owned(),
                ));
            }
            policy.max_parallel_emulators = max_emulators;
        }
        if let Some(max_cpu) = req.max_cpu_percent {
            if !max_cpu.is_finite() || max_cpu <= 0.0 || max_cpu > 100.0 {
                return Err(DeviceServiceError::BadRequest(
                    "max_cpu_percent must be between 0 (exclusive) and 100 (inclusive).".to_owned(),
                ));
            }
            policy.max_cpu_percent = max_cpu;
        }
        if let Some(min_mem) = req.min_free_memory_mb {
            if min_mem < 0 {
                return Err(DeviceServiceError::BadRequest(
                    "min_free_memory_mb must be >= 0.".to_owned(),
                ));
            }
            policy.min_free_memory_mb = min_mem;
        }
        if let Some(idle_secs) = req.idle_emulator_release_seconds {
            if idle_secs < 0 {
                return Err(DeviceServiceError::BadRequest(
                    "idle_emulator_release_seconds must be >= 0.".to_owned(),
                ));
            }
            policy.idle_emulator_release_seconds = idle_secs;
        }
        if let Some(selected) = &req.selected_device_ids {
            let mut deduped = Vec::new();
            let mut seen = HashSet::new();
            for id in selected {
                let trimmed = id.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                    deduped.push(trimmed.to_owned());
                }
            }
            policy.selected_device_ids = deduped;
        }
        if policy.user_uuid_id.is_none() && user_uuid_id.is_some() {
            policy.user_uuid_id = user_uuid_id.map(ToOwned::to_owned);
        }

        let now = Utc::now();
        let selected_json = Value::Array(
            policy
                .selected_device_ids
                .iter()
                .map(|id| Value::String(id.clone()))
                .collect(),
        );

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE allocation_policy SET user_uuid_id = ?, mode = ?, strategy = ?, default_group_id = ?, max_concurrent_runs_per_device = ?, require_healthy_transport = ?, max_parallel_emulators = ?, max_cpu_percent = ?, min_free_memory_mb = ?, idle_emulator_release_seconds = ?, selected_device_ids_json = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&policy.user_uuid_id)
                .bind(policy.mode.as_str())
                .bind(&policy.strategy)
                .bind(&policy.default_group_id)
                .bind(policy.max_concurrent_runs_per_device)
                .bind(bool_to_i64(policy.require_healthy_transport))
                .bind(policy.max_parallel_emulators)
                .bind(policy.max_cpu_percent)
                .bind(policy.min_free_memory_mb)
                .bind(policy.idle_emulator_release_seconds)
                .bind(selected_json.to_string())
                .bind(fmt_ts(now))
                .bind(&policy.id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "UPDATE allocation_policy SET user_uuid_id = $1, mode = $2, strategy = $3, default_group_id = $4, max_concurrent_runs_per_device = $5, require_healthy_transport = $6, max_parallel_emulators = $7, max_cpu_percent = $8, min_free_memory_mb = $9, idle_emulator_release_seconds = $10, selected_device_ids_json = $11, updated_at = $12 WHERE id = $13",
                )
                .bind(&policy.user_uuid_id)
                .bind(policy.mode.as_str())
                .bind(&policy.strategy)
                .bind(&policy.default_group_id)
                .bind(policy.max_concurrent_runs_per_device as i32)
                .bind(policy.require_healthy_transport)
                .bind(policy.max_parallel_emulators as i32)
                .bind(policy.max_cpu_percent)
                .bind(policy.min_free_memory_mb)
                .bind(policy.idle_emulator_release_seconds as i32)
                .bind(&selected_json)
                .bind(now)
                .bind(&policy.id)
                .execute(pool)
                .await?;
            }
        }

        policy.updated_at = fmt_ts(now);
        Ok(policy)
    }

    pub async fn select_eligible_device(
        &self,
        target_device_ids: &[String],
        target_group_ids: &[String],
    ) -> Result<DeviceSelectionResult, DeviceServiceError> {
        let policy = self.get_allocation_policy().await?;
        let devices = self.list_devices().await?;
        let capacity = self.emulator.host_capacity().await?;

        let mut allowed_ids: Option<HashSet<String>> = None;
        if !target_device_ids.is_empty() || !target_group_ids.is_empty() {
            let mut set: HashSet<String> = target_device_ids.iter().cloned().collect();
            for group_id in target_group_ids {
                if let Ok(group) = self.get_device_group(group_id).await {
                    for member_id in group.member_device_ids {
                        set.insert(member_id);
                    }
                }
            }
            allowed_ids = Some(set);
        }

        let policy_selected: HashSet<&str> = policy
            .selected_device_ids
            .iter()
            .map(String::as_str)
            .collect();

        let running_emulator_count = devices
            .iter()
            .filter(|d| d.is_emulator && d.state == "authorized")
            .count()
            .max(capacity.running_emulators);

        let mut skipped_reasons = Vec::new();
        for device in devices {
            if let Some(ref set) = allowed_ids
                && !set.contains(&device.id)
            {
                continue;
            }
            if device.platform == "browser" && !self.browser_enabled() {
                continue;
            }
            if !device.is_active {
                skipped_reasons.push(format!("{}: inactive", device.id));
                continue;
            }
            if device.identity_status == IdentityStatus::WaitingIdentityConfirmation {
                skipped_reasons.push(format!("{}: waiting_identity_confirmation", device.id));
                continue;
            }
            if policy.require_healthy_transport && device.state != "authorized" {
                skipped_reasons.push(format!("{}: state={}", device.id, device.state));
                continue;
            }

            let explicitly_selected =
                device.manual_selected || policy_selected.contains(device.id.as_str());

            match policy.mode {
                AllocationMode::Manual => {
                    if !explicitly_selected {
                        skipped_reasons.push(format!("{}: unselected_in_manual_mode", device.id));
                        continue;
                    }
                    return Ok(DeviceSelectionResult {
                        device: Some(device),
                        reason: "selected_manual".to_owned(),
                    });
                }
                AllocationMode::Automatic => {
                    if !device.automatic_allocation && !explicitly_selected {
                        skipped_reasons.push(format!("{}: waiting_by_default", device.id));
                        continue;
                    }
                    if device.is_emulator {
                        if (running_emulator_count as i64) > policy.max_parallel_emulators {
                            skipped_reasons.push(format!(
                                "{}: emulator_limit_exceeded ({}/{})",
                                device.id, running_emulator_count, policy.max_parallel_emulators
                            ));
                            continue;
                        }
                        if capacity.cpu_percent > policy.max_cpu_percent {
                            skipped_reasons.push(format!(
                                "{}: host_cpu_limit_exceeded ({:.1}% > {:.1}%)",
                                device.id, capacity.cpu_percent, policy.max_cpu_percent
                            ));
                            continue;
                        }
                        if capacity.available_memory_mb < policy.min_free_memory_mb {
                            skipped_reasons.push(format!(
                                "{}: host_memory_limit_exceeded ({}MB < {}MB)",
                                device.id, capacity.available_memory_mb, policy.min_free_memory_mb
                            ));
                            continue;
                        }
                    }
                    return Ok(DeviceSelectionResult {
                        device: Some(device),
                        reason: "selected_automatic".to_owned(),
                    });
                }
            }
        }

        let reason = if skipped_reasons.is_empty() {
            "no_matching_devices".to_owned()
        } else {
            format!("no_eligible_device: {}", skipped_reasons.join("; "))
        };
        Ok(DeviceSelectionResult {
            device: None,
            reason,
        })
    }

    pub async fn list_device_groups(&self) -> Result<Vec<DeviceGroup>, DeviceServiceError> {
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_list_groups(pool).await,
            DbPool::Postgres(pool) => pg_list_groups(pool).await,
        }
    }

    pub async fn get_device_group(
        &self,
        group_id: &str,
    ) -> Result<DeviceGroup, DeviceServiceError> {
        match &self.db {
            DbPool::Sqlite(pool) => sqlite_get_group(pool, group_id).await,
            DbPool::Postgres(pool) => pg_get_group(pool, group_id).await,
        }?
        .ok_or_else(|| {
            DeviceServiceError::NotFound(format!("Device group '{group_id}' was not found."))
        })
    }

    pub async fn get_device_group_detail(
        &self,
        group_id: &str,
    ) -> Result<DeviceGroupDetail, DeviceServiceError> {
        let group = self.get_device_group(group_id).await?;
        let mut members = Vec::new();
        for device_id in &group.member_device_ids {
            if let Ok(device) = self.get_device(device_id).await {
                members.push(device);
            }
        }
        let tasks = match &self.db {
            DbPool::Sqlite(pool) => sqlite_tasks_for_group(pool, group_id).await?,
            DbPool::Postgres(pool) => pg_tasks_for_group(pool, group_id).await?,
        };
        let task_ids = tasks.iter().map(|t| t.id.clone()).collect();
        let associations = GroupAssociations {
            group_id: group.id.clone(),
            member_device_ids: group.member_device_ids.clone(),
            task_ids,
            tasks,
        };
        Ok(DeviceGroupDetail {
            group,
            members,
            associations,
        })
    }

    pub async fn create_device_group(
        &self,
        req: &CreateDeviceGroupRequest,
        user_uuid_id: Option<&str>,
    ) -> Result<DeviceGroup, DeviceServiceError> {
        let name = req.name.trim();
        if name.is_empty() {
            return Err(DeviceServiceError::BadRequest(
                "Group name must not be empty.".to_owned(),
            ));
        }

        let mut dedup_members = Vec::new();
        let mut seen = HashSet::new();
        for device_id in &req.member_device_ids {
            let trimmed = device_id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                let _ = self.get_device(trimmed).await?;
                dedup_members.push(trimmed.to_owned());
            }
        }

        let id = req
            .group_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("grp_{}", Uuid::new_v4().simple()));
        let is_active = req.is_active.unwrap_or(true);
        let now = Utc::now();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let res = sqlx::query(
                    "INSERT INTO device_groups (id, user_uuid_id, name, description, is_active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(user_uuid_id)
                .bind(name)
                .bind(&req.description)
                .bind(bool_to_i64(is_active))
                .bind(fmt_ts(now))
                .bind(fmt_ts(now))
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_error(
                        err,
                        format!("Device group name '{name}' already exists."),
                    ));
                }
                for (idx, device_id) in dedup_members.iter().enumerate() {
                    sqlx::query(
                        "INSERT OR IGNORE INTO device_group_members (group_id, device_id, sort_order, added_at) VALUES (?, ?, ?, ?)",
                    )
                    .bind(&id)
                    .bind(device_id)
                    .bind(idx as i64)
                    .bind(fmt_ts(now))
                    .execute(pool)
                    .await?;
                }
            }
            DbPool::Postgres(pool) => {
                let res = sqlx::query(
                    "INSERT INTO device_groups (id, user_uuid_id, name, description, is_active, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(&id)
                .bind(user_uuid_id)
                .bind(name)
                .bind(&req.description)
                .bind(is_active)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_error(
                        err,
                        format!("Device group name '{name}' already exists."),
                    ));
                }
                for (idx, device_id) in dedup_members.iter().enumerate() {
                    sqlx::query(
                        "INSERT INTO device_group_members (group_id, device_id, sort_order, added_at) VALUES ($1, $2, $3, $4) ON CONFLICT (group_id, device_id) DO NOTHING",
                    )
                    .bind(&id)
                    .bind(device_id)
                    .bind(idx as i32)
                    .bind(now)
                    .execute(pool)
                    .await?;
                }
            }
        }

        self.get_device_group(&id).await
    }

    pub async fn update_device_group(
        &self,
        group_id: &str,
        req: &UpdateDeviceGroupRequest,
    ) -> Result<DeviceGroup, DeviceServiceError> {
        let mut group = self.get_device_group(group_id).await?;
        if let Some(name) = req.name.as_deref() {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(DeviceServiceError::BadRequest(
                    "Group name must not be empty.".to_owned(),
                ));
            }
            group.name = trimmed.to_owned();
        }
        match &req.description {
            None => {}
            Some(None) => group.description = None,
            Some(Some(description)) => group.description = Some(description.clone()),
        }
        if let Some(is_active) = req.is_active {
            group.is_active = is_active;
        }
        let now = Utc::now();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let res = sqlx::query(
                    "UPDATE device_groups SET name = ?, description = ?, is_active = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&group.name)
                .bind(&group.description)
                .bind(bool_to_i64(group.is_active))
                .bind(fmt_ts(now))
                .bind(group_id)
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_error(
                        err,
                        format!("Device group name '{}' already exists.", group.name),
                    ));
                }
            }
            DbPool::Postgres(pool) => {
                let res = sqlx::query(
                    "UPDATE device_groups SET name = $1, description = $2, is_active = $3, updated_at = $4 WHERE id = $5",
                )
                .bind(&group.name)
                .bind(&group.description)
                .bind(group.is_active)
                .bind(now)
                .bind(group_id)
                .execute(pool)
                .await;
                if let Err(err) = res {
                    return Err(map_unique_error(
                        err,
                        format!("Device group name '{}' already exists.", group.name),
                    ));
                }
            }
        }

        self.get_device_group(group_id).await
    }

    pub async fn delete_device_group(&self, group_id: &str) -> Result<(), DeviceServiceError> {
        let _ = self.get_device_group(group_id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query("DELETE FROM device_groups WHERE id = ?")
                    .bind(group_id)
                    .execute(pool)
                    .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query("DELETE FROM device_groups WHERE id = $1")
                    .bind(group_id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn add_group_member(
        &self,
        group_id: &str,
        device_id: &str,
    ) -> Result<DeviceGroup, DeviceServiceError> {
        let group = self.get_device_group(group_id).await?;
        let _ = self.get_device(device_id).await?;
        let now = Utc::now();
        let next_order = group.member_device_ids.len() as i64;

        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT OR IGNORE INTO device_group_members (group_id, device_id, sort_order, added_at) VALUES (?, ?, ?, ?)",
                )
                .bind(group_id)
                .bind(device_id)
                .bind(next_order)
                .bind(fmt_ts(now))
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO device_group_members (group_id, device_id, sort_order, added_at) VALUES ($1, $2, $3, $4) ON CONFLICT (group_id, device_id) DO NOTHING",
                )
                .bind(group_id)
                .bind(device_id)
                .bind(next_order as i32)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_device_group(group_id).await
    }

    pub async fn remove_group_member(
        &self,
        group_id: &str,
        device_id: &str,
    ) -> Result<DeviceGroup, DeviceServiceError> {
        let _ = self.get_device_group(group_id).await?;
        match &self.db {
            DbPool::Sqlite(pool) => {
                sqlx::query(
                    "DELETE FROM device_group_members WHERE group_id = ? AND device_id = ?",
                )
                .bind(group_id)
                .bind(device_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    "DELETE FROM device_group_members WHERE group_id = $1 AND device_id = $2",
                )
                .bind(group_id)
                .bind(device_id)
                .execute(pool)
                .await?;
            }
        }
        self.get_device_group(group_id).await
    }

    pub async fn list_emulators(&self) -> Result<EmulatorListResult, DeviceServiceError> {
        let policy = self.get_allocation_policy().await?;
        let capacity = self.emulator.host_capacity().await?;
        let avds = self.emulator.list_avds().await?;
        Ok(EmulatorListResult {
            avds,
            capacity,
            policy_max_parallel_emulators: policy.max_parallel_emulators,
            policy_mode: policy.mode,
        })
    }

    pub async fn host_capacity(&self) -> Result<HostCapacity, DeviceServiceError> {
        Ok(self.emulator.host_capacity().await?)
    }

    pub async fn start_emulator(
        &self,
        avd_name: &str,
    ) -> Result<EmulatorStartResult, DeviceServiceError> {
        validate_avd_name(avd_name)?;
        let policy = self.get_allocation_policy().await?;
        if policy.mode == AllocationMode::Manual {
            return Err(DeviceServiceError::Conflict(
                "Allocation policy mode is 'manual'; spare emulator capacity stays unused."
                    .to_owned(),
            ));
        }

        let capacity = self.emulator.host_capacity().await?;
        if (capacity.running_emulators as i64) >= policy.max_parallel_emulators {
            return Err(DeviceServiceError::Conflict(format!(
                "Parallel emulator limit reached ({}/{}).",
                capacity.running_emulators, policy.max_parallel_emulators
            )));
        }
        if capacity.cpu_percent > policy.max_cpu_percent {
            return Err(DeviceServiceError::Conflict(format!(
                "Host CPU limit exceeded ({:.1}% > {:.1}%).",
                capacity.cpu_percent, policy.max_cpu_percent
            )));
        }
        if capacity.available_memory_mb < policy.min_free_memory_mb {
            return Err(DeviceServiceError::Conflict(format!(
                "Host free memory is below policy minimum ({}MB < {}MB).",
                capacity.available_memory_mb, policy.min_free_memory_mb
            )));
        }

        Ok(self.emulator.start_avd(avd_name).await?)
    }

    pub async fn stop_emulator(
        &self,
        avd_name: &str,
    ) -> Result<EmulatorStopResult, DeviceServiceError> {
        validate_avd_name(avd_name)?;
        Ok(self.emulator.stop_avd(avd_name).await?)
    }

    pub async fn shutdown_managed_emulators(&self) -> Vec<EmulatorStopResult> {
        let results = self.emulator.stop_all_running_avds().await;
        for result in &results {
            if result.stopped {
                logs::info(
                    "devices.shutdown",
                    &format!(
                        "Stopped managed emulator '{}': {}",
                        result.avd_name, result.message
                    ),
                );
            } else {
                logs::warning(
                    "devices.shutdown",
                    &format!(
                        "Failed to stop managed emulator '{}': {}",
                        result.avd_name, result.message
                    ),
                );
            }
        }
        results
    }

    pub async fn release_idle_emulators(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<EmulatorStopResult>, DeviceServiceError> {
        let policy = self.get_allocation_policy().await?;
        if policy.idle_emulator_release_seconds <= 0 {
            return Ok(Vec::new());
        }

        let devices = self.list_devices().await?;
        let mut results = Vec::new();
        for device in devices {
            if !device.is_emulator || device.state != "authorized" {
                continue;
            }
            let Some(avd_name) = device.avd_name.as_deref() else {
                continue;
            };
            let has_active_run = match &self.db {
                DbPool::Sqlite(pool) => sqlite_device_has_active_run(pool, &device.id).await?,
                DbPool::Postgres(pool) => pg_device_has_active_run(pool, &device.id).await?,
            };
            if has_active_run {
                continue;
            }
            let db_activity = match &self.db {
                DbPool::Sqlite(pool) => sqlite_device_latest_activity(pool, &device.id).await?,
                DbPool::Postgres(pool) => pg_device_latest_activity(pool, &device.id).await?,
            };
            let transport_activity = device
                .transports
                .iter()
                .filter_map(|t| t.last_connected_at.as_deref().and_then(parse_ts_utc))
                .max();
            let last_activity = [db_activity, transport_activity]
                .into_iter()
                .flatten()
                .max()
                .or_else(|| parse_ts_utc(&device.created_at));
            let Some(last_activity) = last_activity else {
                continue;
            };
            let idle_seconds = now.signed_duration_since(last_activity).num_seconds();
            if idle_seconds < policy.idle_emulator_release_seconds {
                continue;
            }
            if let Ok(stopped) = self.emulator.stop_avd(avd_name).await {
                results.push(stopped);
            }
        }
        Ok(results)
    }

    pub async fn ios_status(&self) -> IosAdapterStatus {
        self.ios.status().await
    }
}

enum UpsertOutcome {
    Created,
    Updated,
    Merged,
    PendingConfirmation,
}

enum IdentityMatch {
    StrongMatch(Box<Device>),
    Uncertain(Option<String>),
    Unique,
}

fn evaluate_identity_match(
    existing_devices: &[Device],
    item: &DiscoveredAdbDevice,
    probe: Option<&DeviceIdentityProbe>,
) -> IdentityMatch {
    if !item.auth_state.is_authorized() {
        return IdentityMatch::Unique;
    }

    let Some(probe) = probe else {
        // Authorized device could not be probed; check if an existing device has matching model on another transport.
        let candidate = find_candidate_by_model(existing_devices, item, None);
        return if candidate.is_some() {
            IdentityMatch::Uncertain(candidate)
        } else {
            IdentityMatch::Uncertain(None)
        };
    };

    let hw_serial = normalize_id(probe.hardware_serial.as_deref());
    let android_id = normalize_android_id(probe.android_id.as_deref());

    if hw_serial.is_none() && android_id.is_none() {
        let candidate = find_candidate_by_model(existing_devices, item, probe.model.as_deref());
        return IdentityMatch::Uncertain(candidate);
    }

    let serial_match = hw_serial.as_deref().and_then(|serial| {
        existing_devices.iter().find(|d| {
            d.identity_status != IdentityStatus::WaitingIdentityConfirmation
                && (d.hardware_serial.as_deref() == Some(serial) || d.serial == serial)
        })
    });

    let android_id_match = android_id.as_deref().and_then(|aid| {
        existing_devices.iter().find(|d| {
            d.identity_status != IdentityStatus::WaitingIdentityConfirmation
                && d.android_id.as_deref() == Some(aid)
        })
    });

    match (serial_match, android_id_match) {
        (Some(by_serial), Some(by_aid)) if by_serial.id == by_aid.id => {
            IdentityMatch::StrongMatch(Box::new(by_serial.clone()))
        }
        (Some(by_serial), Some(_by_aid)) => IdentityMatch::Uncertain(Some(by_serial.id.clone())),
        (Some(by_serial), None) => IdentityMatch::StrongMatch(Box::new(by_serial.clone())),
        (None, Some(by_aid)) => IdentityMatch::StrongMatch(Box::new(by_aid.clone())),
        (None, None) => {
            if item.transport_type == AdbTransportKind::Wifi
                && let Some(candidate) =
                    find_candidate_by_model(existing_devices, item, probe.model.as_deref())
            {
                return IdentityMatch::Uncertain(Some(candidate));
            }
            IdentityMatch::Unique
        }
    }
}

fn find_candidate_by_model(
    existing_devices: &[Device],
    item: &DiscoveredAdbDevice,
    probe_model: Option<&str>,
) -> Option<String> {
    let model = probe_model
        .or(item.model.as_deref())
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty())?;
    let current_transport = item.transport_type.as_str();

    existing_devices
        .iter()
        .find(|d| {
            d.identity_status != IdentityStatus::WaitingIdentityConfirmation
                && d.model
                    .as_deref()
                    .is_some_and(|m| m.trim().to_ascii_lowercase() == model)
                && d.transports
                    .iter()
                    .any(|t| t.transport_type != current_transport)
        })
        .map(|d| d.id.clone())
}

fn is_interactive_action(action: &AdbAction) -> bool {
    matches!(
        action,
        AdbAction::Tap { .. }
            | AdbAction::LongPress { .. }
            | AdbAction::DoubleTap { .. }
            | AdbAction::Swipe { .. }
            | AdbAction::Drag { .. }
            | AdbAction::TypeText { .. }
            | AdbAction::ClearText
            | AdbAction::Keyevent { .. }
            | AdbAction::Keycombination { .. }
            | AdbAction::Back
            | AdbAction::Home
            | AdbAction::Recents
            | AdbAction::LaunchApp { .. }
            | AdbAction::StopApp { .. }
    )
}

fn action_package_hint(req: &DeviceActionRequest) -> Option<&str> {
    let explicit = req
        .package_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit.is_some() {
        return explicit;
    }
    match &req.action {
        AdbAction::LaunchApp { package_name, .. } | AdbAction::StopApp { package_name } => {
            let trimmed = package_name.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        _ => None,
    }
}

fn select_authorized_transport(device: &Device) -> Option<&DeviceTransport> {
    let mut authorized: Vec<&DeviceTransport> = device
        .transports
        .iter()
        .filter(|t| t.state == "authorized")
        .collect();
    if authorized.is_empty() {
        return None;
    }
    authorized.sort_by_key(|t| {
        let is_active = device.active_transport_id.as_deref() == Some(t.id.as_str());
        (!t.is_preferred, !is_active, t.priority, t.endpoint.as_str())
    });
    authorized.into_iter().next()
}

fn compute_aggregate_state(transports: &[DeviceTransport]) -> (&'static str, Option<&str>) {
    let best = transports.iter().min_by_key(|t| {
        let rank = match t.state.as_str() {
            "authorized" => 0,
            "unauthorized" => 1,
            "offline" => 2,
            _ => 3,
        };
        (rank, !t.is_preferred, t.priority, t.endpoint.as_str())
    });

    match best {
        Some(t) => {
            let state = match t.state.as_str() {
                "authorized" => "authorized",
                "unauthorized" => "unauthorized",
                "offline" => "offline",
                _ => "disconnected",
            };
            (state, Some(t.id.as_str()))
        }
        None => ("offline", None),
    }
}

fn normalize_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| {
            !s.is_empty() && !s.eq_ignore_ascii_case("unknown") && !s.eq_ignore_ascii_case("null")
        })
        .map(ToOwned::to_owned)
}

fn normalize_android_id(raw: Option<&str>) -> Option<String> {
    let val = normalize_id(raw)?;
    let lower = val.to_ascii_lowercase();
    if GENERIC_ANDROID_IDS.contains(&lower.as_str()) {
        None
    } else {
        Some(val)
    }
}

fn bool_to_i64(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

fn fmt_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_ts_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn map_unique_error(err: sqlx::Error, msg: String) -> DeviceServiceError {
    let text = err.to_string().to_ascii_lowercase();
    if text.contains("unique") || text.contains("duplicate key") {
        DeviceServiceError::Conflict(msg)
    } else {
        DeviceServiceError::Database(err.to_string())
    }
}

// =========================================================================
// SQLite repository helpers
// =========================================================================

async fn sqlite_list_devices(pool: &SqlitePool) -> Result<Vec<Device>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at FROM devices ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut transports_map = sqlite_load_all_transports(pool).await?;
    let mut groups_map = sqlite_load_all_device_groups(pool).await?;

    let mut devices = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id")?;
        let capabilities_str: String = row.try_get("capabilities_json")?;
        let capabilities: Value =
            serde_json::from_str(&capabilities_str).unwrap_or_else(|_| json!({}));
        let transports = transports_map.remove(&id).unwrap_or_default();
        let group_ids = groups_map.remove(&id).unwrap_or_default();
        devices.push(Device {
            id,
            user_uuid_id: row.try_get("user_uuid_id")?,
            serial: row.try_get("serial")?,
            display_name: row.try_get("display_name")?,
            manufacturer: row.try_get("manufacturer")?,
            model: row.try_get("model")?,
            android_version: row.try_get("android_version")?,
            sdk_int: row.try_get("sdk_int")?,
            hardware_serial: row.try_get("hardware_serial")?,
            android_id: row.try_get("android_id")?,
            platform: row.try_get("platform")?,
            is_emulator: row.try_get::<i64, _>("is_emulator")? != 0,
            avd_name: row.try_get("avd_name")?,
            state: row.try_get("state")?,
            is_active: row.try_get::<i64, _>("is_active")? != 0,
            manual_selected: row.try_get::<i64, _>("manual_selected")? != 0,
            automatic_allocation: row.try_get::<i64, _>("automatic_allocation")? != 0,
            identity_status: IdentityStatus::from_db(&row.try_get::<String, _>("identity_status")?),
            pending_identity_of: row.try_get("pending_identity_of")?,
            capacity: 1,
            active_transport_id: row.try_get("active_transport_id")?,
            capabilities,
            transports,
            group_ids,
            last_seen_at: row.try_get("last_seen_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        });
    }
    Ok(devices)
}

async fn sqlite_get_device(
    pool: &SqlitePool,
    device_id: &str,
) -> Result<Option<Device>, DeviceServiceError> {
    let devices = sqlite_list_devices(pool).await?;
    Ok(devices.into_iter().find(|d| d.id == device_id))
}

async fn sqlite_load_all_transports(
    pool: &SqlitePool,
) -> Result<HashMap<String, Vec<DeviceTransport>>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at FROM device_transports ORDER BY priority ASC, endpoint ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<String, Vec<DeviceTransport>> = HashMap::new();
    for row in rows {
        let device_id: String = row.try_get("device_id")?;
        let transport = DeviceTransport {
            id: row.try_get("id")?,
            device_id: device_id.clone(),
            transport_type: row.try_get("transport_type")?,
            endpoint: row.try_get("endpoint")?,
            priority: row.try_get("priority")?,
            state: row.try_get("state")?,
            is_preferred: row.try_get::<i64, _>("is_preferred")? != 0,
            last_connected_at: row.try_get("last_connected_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        };
        map.entry(device_id).or_default().push(transport);
    }
    Ok(map)
}

async fn sqlite_load_all_device_groups(
    pool: &SqlitePool,
) -> Result<HashMap<String, Vec<String>>, DeviceServiceError> {
    let rows =
        sqlx::query("SELECT group_id, device_id FROM device_group_members ORDER BY group_id ASC")
            .fetch_all(pool)
            .await?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let group_id: String = row.try_get("group_id")?;
        let device_id: String = row.try_get("device_id")?;
        map.entry(device_id).or_default().push(group_id);
    }
    Ok(map)
}

async fn sqlite_recompute_device_state(
    pool: &SqlitePool,
    device_id: &str,
    now: DateTime<Utc>,
) -> Result<(), DeviceServiceError> {
    let transports = sqlite_load_all_transports(pool)
        .await?
        .remove(device_id)
        .unwrap_or_default();
    let (state, active_transport_id) = compute_aggregate_state(&transports);
    sqlx::query(
        "UPDATE devices SET state = ?, active_transport_id = ?, last_seen_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(state)
    .bind(active_transport_id)
    .bind(fmt_ts(now))
    .bind(fmt_ts(now))
    .bind(device_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn sqlite_upsert_discovered(
    pool: &SqlitePool,
    item: &DiscoveredAdbDevice,
    probe: Option<&DeviceIdentityProbe>,
    user_uuid_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<UpsertOutcome, DeviceServiceError> {
    let now_str = fmt_ts(now);
    let existing_transport: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id, device_id, state FROM device_transports WHERE transport_type = ? AND endpoint = ?",
    )
    .bind(item.transport_type.as_str())
    .bind(&item.endpoint)
    .fetch_optional(pool)
    .await?;

    if let Some((transport_id, device_id, prev_state)) = existing_transport {
        if prev_state != item.auth_state.as_str() && item.auth_state.is_authorized() {
            sqlx::query(
                "UPDATE device_transports SET state = ?, last_connected_at = ?, updated_at = ? WHERE id = ?",
            )
            .bind(item.auth_state.as_str())
            .bind(&now_str)
            .bind(&now_str)
            .bind(&transport_id)
            .execute(pool)
            .await?;
        } else {
            sqlx::query("UPDATE device_transports SET state = ?, updated_at = ? WHERE id = ?")
                .bind(item.auth_state.as_str())
                .bind(&now_str)
                .bind(&transport_id)
                .execute(pool)
                .await?;
        }

        if let Some(probe) = probe {
            let hw = normalize_id(probe.hardware_serial.as_deref());
            let aid = normalize_android_id(probe.android_id.as_deref());
            sqlx::query(
                "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, ?), android_id = COALESCE(android_id, ?), manufacturer = COALESCE(manufacturer, ?), model = COALESCE(model, ?), android_version = COALESCE(android_version, ?), sdk_int = COALESCE(sdk_int, ?), avd_name = COALESCE(avd_name, ?), is_emulator = CASE WHEN ? = 1 THEN 1 ELSE is_emulator END, updated_at = ? WHERE id = ?",
            )
            .bind(hw)
            .bind(aid)
            .bind(&probe.manufacturer)
            .bind(&probe.model)
            .bind(&probe.android_version)
            .bind(probe.sdk_int)
            .bind(&probe.avd_name)
            .bind(bool_to_i64(probe.is_emulator))
            .bind(&now_str)
            .bind(&device_id)
            .execute(pool)
            .await?;
        }

        sqlite_recompute_device_state(pool, &device_id, now).await?;
        return Ok(UpsertOutcome::Updated);
    }

    let existing_devices = sqlite_list_devices(pool).await?;
    match evaluate_identity_match(&existing_devices, item, probe) {
        IdentityMatch::StrongMatch(target) => {
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?)",
            )
            .bind(&transport_id)
            .bind(&target.id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority())
            .bind(item.auth_state.as_str())
            .bind(&now_str)
            .bind(&now_str)
            .bind(&now_str)
            .execute(pool)
            .await?;

            if let Some(probe) = probe {
                let hw = normalize_id(probe.hardware_serial.as_deref());
                let aid = normalize_android_id(probe.android_id.as_deref());
                sqlx::query(
                    "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, ?), android_id = COALESCE(android_id, ?), manufacturer = COALESCE(manufacturer, ?), model = COALESCE(model, ?), android_version = COALESCE(android_version, ?), sdk_int = COALESCE(sdk_int, ?), avd_name = COALESCE(avd_name, ?), updated_at = ? WHERE id = ?",
                )
                .bind(hw)
                .bind(aid)
                .bind(&probe.manufacturer)
                .bind(&probe.model)
                .bind(&probe.android_version)
                .bind(probe.sdk_int)
                .bind(&probe.avd_name)
                .bind(&now_str)
                .bind(&target.id)
                .execute(pool)
                .await?;
            }

            sqlite_recompute_device_state(pool, &target.id, now).await?;
            Ok(UpsertOutcome::Merged)
        }
        IdentityMatch::Uncertain(candidate_id) => {
            let device_id = format!("dev_{}", Uuid::new_v4().simple());
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            let display_name = probe
                .and_then(|p| p.model.as_deref())
                .or(item.model.as_deref())
                .unwrap_or(&item.endpoint);
            let is_emulator = item.transport_type == AdbTransportKind::Emulator
                || probe.is_some_and(|p| p.is_emulator);
            let serial = unique_serial_for_insert(&existing_devices, &item.endpoint);

            sqlx::query(
                "INSERT INTO devices (id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'android', ?, ?, ?, 1, 0, 0, 'waiting_identity_confirmation', ?, ?, '{}', ?, ?, ?)",
            )
            .bind(&device_id)
            .bind(user_uuid_id)
            .bind(&serial)
            .bind(display_name)
            .bind(probe.and_then(|p| p.manufacturer.as_deref()))
            .bind(probe.and_then(|p| p.model.as_deref()).or(item.model.as_deref()))
            .bind(probe.and_then(|p| p.android_version.as_deref()))
            .bind(probe.and_then(|p| p.sdk_int))
            .bind(probe.and_then(|p| normalize_id(p.hardware_serial.as_deref())))
            .bind(probe.and_then(|p| normalize_android_id(p.android_id.as_deref())))
            .bind(bool_to_i64(is_emulator))
            .bind(probe.and_then(|p| p.avd_name.as_deref()))
            .bind(item.auth_state.as_str())
            .bind(candidate_id)
            .bind(&transport_id)
            .bind(&now_str)
            .bind(&now_str)
            .bind(&now_str)
            .execute(pool)
            .await?;

            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?)",
            )
            .bind(&transport_id)
            .bind(&device_id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority())
            .bind(item.auth_state.as_str())
            .bind(&now_str)
            .bind(&now_str)
            .bind(&now_str)
            .execute(pool)
            .await?;

            Ok(UpsertOutcome::PendingConfirmation)
        }
        IdentityMatch::Unique => {
            let device_id = format!("dev_{}", Uuid::new_v4().simple());
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            let hw = probe.and_then(|p| normalize_id(p.hardware_serial.as_deref()));
            let aid = probe.and_then(|p| normalize_android_id(p.android_id.as_deref()));
            let preferred_serial = hw.as_deref().unwrap_or(&item.endpoint);
            let serial = unique_serial_for_insert(&existing_devices, preferred_serial);
            let display_name = probe
                .and_then(|p| p.avd_name.as_deref().or(p.model.as_deref()))
                .or(item.model.as_deref())
                .unwrap_or(&item.endpoint);
            let is_emulator = item.transport_type == AdbTransportKind::Emulator
                || probe.is_some_and(|p| p.is_emulator);

            sqlx::query(
                "INSERT INTO devices (id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'android', ?, ?, ?, 1, 0, 0, 'verified', NULL, ?, '{}', ?, ?, ?)",
            )
            .bind(&device_id)
            .bind(user_uuid_id)
            .bind(&serial)
            .bind(display_name)
            .bind(probe.and_then(|p| p.manufacturer.as_deref()))
            .bind(probe.and_then(|p| p.model.as_deref()).or(item.model.as_deref()))
            .bind(probe.and_then(|p| p.android_version.as_deref()))
            .bind(probe.and_then(|p| p.sdk_int))
            .bind(hw)
            .bind(aid)
            .bind(bool_to_i64(is_emulator))
            .bind(probe.and_then(|p| p.avd_name.as_deref()))
            .bind(item.auth_state.as_str())
            .bind(&transport_id)
            .bind(&now_str)
            .bind(&now_str)
            .bind(&now_str)
            .execute(pool)
            .await?;

            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?)",
            )
            .bind(&transport_id)
            .bind(&device_id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority())
            .bind(item.auth_state.as_str())
            .bind(&now_str)
            .bind(&now_str)
            .bind(&now_str)
            .execute(pool)
            .await?;

            Ok(UpsertOutcome::Created)
        }
    }
}

async fn sqlite_link_devices(
    pool: &SqlitePool,
    pending: &Device,
    target: &Device,
    now: DateTime<Utc>,
) -> Result<(), DeviceServiceError> {
    let now_str = fmt_ts(now);
    for transport in &pending.transports {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM device_transports WHERE device_id = ? AND transport_type = ? AND endpoint = ?",
        )
        .bind(&target.id)
        .bind(&transport.transport_type)
        .bind(&transport.endpoint)
        .fetch_optional(pool)
        .await?;

        if let Some(existing_id) = existing {
            sqlx::query("UPDATE device_transports SET state = ?, last_connected_at = ?, updated_at = ? WHERE id = ?")
                .bind(&transport.state)
                .bind(&transport.last_connected_at)
                .bind(&now_str)
                .bind(&existing_id)
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM device_transports WHERE id = ?")
                .bind(&transport.id)
                .execute(pool)
                .await?;
        } else {
            sqlx::query("UPDATE device_transports SET device_id = ?, is_preferred = 0, updated_at = ? WHERE id = ?")
                .bind(&target.id)
                .bind(&now_str)
                .bind(&transport.id)
                .execute(pool)
                .await?;
        }
    }

    sqlx::query(
        "INSERT OR IGNORE INTO device_group_members (group_id, device_id, sort_order, added_at) SELECT group_id, ?, sort_order, added_at FROM device_group_members WHERE device_id = ?",
    )
    .bind(&target.id)
    .bind(&pending.id)
    .execute(pool)
    .await?;

    sqlx::query("UPDATE runs SET device_id = ?, updated_at = ? WHERE device_id = ?")
        .bind(&target.id)
        .bind(&now_str)
        .bind(&pending.id)
        .execute(pool)
        .await?;

    sqlx::query(
        "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, ?), android_id = COALESCE(android_id, ?), manufacturer = COALESCE(manufacturer, ?), model = COALESCE(model, ?), android_version = COALESCE(android_version, ?), sdk_int = COALESCE(sdk_int, ?), updated_at = ? WHERE id = ?",
    )
    .bind(&pending.hardware_serial)
    .bind(&pending.android_id)
    .bind(&pending.manufacturer)
    .bind(&pending.model)
    .bind(&pending.android_version)
    .bind(pending.sdk_int)
    .bind(&now_str)
    .bind(&target.id)
    .execute(pool)
    .await?;

    sqlx::query("DELETE FROM devices WHERE id = ?")
        .bind(&pending.id)
        .execute(pool)
        .await?;

    sqlite_recompute_device_state(pool, &target.id, now).await
}

async fn sqlite_get_or_create_policy(
    pool: &SqlitePool,
    user_uuid_id: Option<&str>,
) -> Result<AllocationPolicy, DeviceServiceError> {
    if let Some(row) = sqlx::query(
        "SELECT id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, is_default, created_at, updated_at FROM allocation_policy WHERE is_default = 1 OR name = ? ORDER BY is_default DESC LIMIT 1",
    )
    .bind(DEFAULT_POLICY_NAME)
    .fetch_optional(pool)
    .await?
    {
        return decode_sqlite_policy(&row);
    }

    let id = format!("pol_{}", Uuid::new_v4().simple());
    let now_str = fmt_ts(Utc::now());
    sqlx::query(
        "INSERT OR IGNORE INTO allocation_policy (id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, config_json, is_default, created_at, updated_at) VALUES (?, ?, ?, 'manual', 'round_robin', NULL, 1, 1, 1, 80.0, 2048, 300, '[]', '{}', 1, ?, ?)",
    )
    .bind(&id)
    .bind(user_uuid_id)
    .bind(DEFAULT_POLICY_NAME)
    .bind(&now_str)
    .bind(&now_str)
    .execute(pool)
    .await?;

    let row = sqlx::query(
        "SELECT id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, is_default, created_at, updated_at FROM allocation_policy WHERE name = ? LIMIT 1",
    )
    .bind(DEFAULT_POLICY_NAME)
    .fetch_one(pool)
    .await?;
    decode_sqlite_policy(&row)
}

fn decode_sqlite_policy(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<AllocationPolicy, DeviceServiceError> {
    let mode_raw: String = row.try_get("mode")?;
    let selected_raw: String = row.try_get("selected_device_ids_json")?;
    let selected_device_ids: Vec<String> = serde_json::from_str(&selected_raw).unwrap_or_default();
    Ok(AllocationPolicy {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        name: row.try_get("name")?,
        mode: AllocationMode::from_db(&mode_raw).unwrap_or(AllocationMode::Manual),
        strategy: row.try_get("strategy")?,
        default_group_id: row.try_get("default_group_id")?,
        max_concurrent_runs_per_device: row.try_get("max_concurrent_runs_per_device")?,
        require_healthy_transport: row.try_get::<i64, _>("require_healthy_transport")? != 0,
        max_parallel_emulators: row.try_get("max_parallel_emulators")?,
        max_cpu_percent: row.try_get("max_cpu_percent")?,
        min_free_memory_mb: row.try_get("min_free_memory_mb")?,
        idle_emulator_release_seconds: row.try_get("idle_emulator_release_seconds")?,
        selected_device_ids,
        is_default: row.try_get::<i64, _>("is_default")? != 0,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

async fn sqlite_list_groups(pool: &SqlitePool) -> Result<Vec<DeviceGroup>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, user_uuid_id, name, description, is_active, created_at, updated_at FROM device_groups ORDER BY name ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    let member_rows = sqlx::query(
        "SELECT group_id, device_id FROM device_group_members ORDER BY sort_order ASC, device_id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut members_map: HashMap<String, Vec<String>> = HashMap::new();
    for row in member_rows {
        let group_id: String = row.try_get("group_id")?;
        let device_id: String = row.try_get("device_id")?;
        members_map.entry(group_id).or_default().push(device_id);
    }

    let mut groups = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id")?;
        let member_device_ids = members_map.remove(&id).unwrap_or_default();
        let member_count = member_device_ids.len();
        groups.push(DeviceGroup {
            id,
            user_uuid_id: row.try_get("user_uuid_id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            is_active: row.try_get::<i64, _>("is_active")? != 0,
            member_device_ids,
            member_count,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        });
    }
    Ok(groups)
}

async fn sqlite_get_group(
    pool: &SqlitePool,
    group_id: &str,
) -> Result<Option<DeviceGroup>, DeviceServiceError> {
    Ok(sqlite_list_groups(pool)
        .await?
        .into_iter()
        .find(|g| g.id == group_id))
}

async fn sqlite_device_associations(
    pool: &SqlitePool,
    device_id: &str,
) -> Result<DeviceAssociations, DeviceServiceError> {
    let group_rows = sqlx::query(
        "SELECT g.id, g.name, g.is_active FROM device_groups g INNER JOIN device_group_members m ON m.group_id = g.id WHERE m.device_id = ? ORDER BY g.name ASC",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;

    let mut groups = Vec::with_capacity(group_rows.len());
    let mut group_ids = Vec::with_capacity(group_rows.len());
    for row in group_rows {
        let id: String = row.try_get("id")?;
        group_ids.push(id.clone());
        groups.push(GroupSummary {
            id,
            name: row.try_get("name")?,
            is_active: row.try_get::<i64, _>("is_active")? != 0,
        });
    }

    let mut tasks_by_id: HashMap<String, TaskAssociationSummary> = HashMap::new();
    let direct_rows = sqlx::query(
        "SELECT id, status, device_id, device_group_id, flow_id, created_at FROM runs WHERE device_id = ? ORDER BY created_at DESC",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;
    for row in direct_rows {
        let id: String = row.try_get("id")?;
        tasks_by_id.insert(
            id.clone(),
            TaskAssociationSummary {
                id,
                status: row.try_get("status")?,
                device_id: row.try_get("device_id")?,
                device_group_id: row.try_get("device_group_id")?,
                flow_id: row.try_get("flow_id")?,
                created_at: row.try_get("created_at")?,
            },
        );
    }

    for gid in &group_ids {
        for task in sqlite_tasks_for_group(pool, gid).await? {
            tasks_by_id.entry(task.id.clone()).or_insert(task);
        }
    }

    let mut tasks: Vec<TaskAssociationSummary> = tasks_by_id.into_values().collect();
    tasks.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let task_ids = tasks.iter().map(|t| t.id.clone()).collect();

    Ok(DeviceAssociations {
        device_id: device_id.to_owned(),
        group_ids,
        groups,
        task_ids,
        tasks,
    })
}

async fn sqlite_tasks_for_group(
    pool: &SqlitePool,
    group_id: &str,
) -> Result<Vec<TaskAssociationSummary>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, status, device_id, device_group_id, flow_id, created_at FROM runs WHERE device_group_id = ? ORDER BY created_at DESC",
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    let mut tasks = Vec::with_capacity(rows.len());
    for row in rows {
        tasks.push(TaskAssociationSummary {
            id: row.try_get("id")?,
            status: row.try_get("status")?,
            device_id: row.try_get("device_id")?,
            device_group_id: row.try_get("device_group_id")?,
            flow_id: row.try_get("flow_id")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(tasks)
}

async fn sqlite_device_has_active_run(
    pool: &SqlitePool,
    device_id: &str,
) -> Result<bool, DeviceServiceError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(1) FROM runs WHERE (device_id = ? OR reserved_device_id = ?) AND status IN ('queued', 'running', 'waiting_for_decision', 'waiting_for_sign_in', 'paused_unknown_outcome')",
    )
    .bind(device_id)
    .bind(device_id)
    .fetch_one(pool)
    .await?;
    Ok(count > 0)
}

async fn sqlite_device_latest_activity(
    pool: &SqlitePool,
    device_id: &str,
) -> Result<Option<DateTime<Utc>>, DeviceServiceError> {
    let run_timestamps: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(finished_at, updated_at, created_at) FROM runs WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;

    let obs_timestamps: Vec<String> =
        sqlx::query_scalar("SELECT observed_at FROM action_observations WHERE device_id = ?")
            .bind(device_id)
            .fetch_all(pool)
            .await?;

    Ok(run_timestamps
        .iter()
        .chain(obs_timestamps.iter())
        .filter_map(|raw| parse_ts_utc(raw))
        .max())
}

// =========================================================================
// PostgreSQL repository helpers
// =========================================================================

async fn pg_list_devices(pool: &PgPool) -> Result<Vec<Device>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at FROM devices ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut transports_map = pg_load_all_transports(pool).await?;
    let mut groups_map = pg_load_all_device_groups(pool).await?;

    let mut devices = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id")?;
        let last_seen: Option<DateTime<Utc>> = row.try_get("last_seen_at")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
        let sdk_int: Option<i32> = row.try_get("sdk_int")?;
        let transports = transports_map.remove(&id).unwrap_or_default();
        let group_ids = groups_map.remove(&id).unwrap_or_default();
        devices.push(Device {
            id,
            user_uuid_id: row.try_get("user_uuid_id")?,
            serial: row.try_get("serial")?,
            display_name: row.try_get("display_name")?,
            manufacturer: row.try_get("manufacturer")?,
            model: row.try_get("model")?,
            android_version: row.try_get("android_version")?,
            sdk_int: sdk_int.map(i64::from),
            hardware_serial: row.try_get("hardware_serial")?,
            android_id: row.try_get("android_id")?,
            platform: row.try_get("platform")?,
            is_emulator: row.try_get("is_emulator")?,
            avd_name: row.try_get("avd_name")?,
            state: row.try_get("state")?,
            is_active: row.try_get("is_active")?,
            manual_selected: row.try_get("manual_selected")?,
            automatic_allocation: row.try_get("automatic_allocation")?,
            identity_status: IdentityStatus::from_db(&row.try_get::<String, _>("identity_status")?),
            pending_identity_of: row.try_get("pending_identity_of")?,
            capacity: 1,
            active_transport_id: row.try_get("active_transport_id")?,
            capabilities: row.try_get("capabilities_json")?,
            transports,
            group_ids,
            last_seen_at: last_seen.map(fmt_ts),
            created_at: fmt_ts(created_at),
            updated_at: fmt_ts(updated_at),
        });
    }
    Ok(devices)
}

async fn pg_get_device(
    pool: &PgPool,
    device_id: &str,
) -> Result<Option<Device>, DeviceServiceError> {
    Ok(pg_list_devices(pool)
        .await?
        .into_iter()
        .find(|d| d.id == device_id))
}

async fn pg_load_all_transports(
    pool: &PgPool,
) -> Result<HashMap<String, Vec<DeviceTransport>>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at FROM device_transports ORDER BY priority ASC, endpoint ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<String, Vec<DeviceTransport>> = HashMap::new();
    for row in rows {
        let device_id: String = row.try_get("device_id")?;
        let priority: i32 = row.try_get("priority")?;
        let last_connected: Option<DateTime<Utc>> = row.try_get("last_connected_at")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
        map.entry(device_id.clone())
            .or_default()
            .push(DeviceTransport {
                id: row.try_get("id")?,
                device_id,
                transport_type: row.try_get("transport_type")?,
                endpoint: row.try_get("endpoint")?,
                priority: i64::from(priority),
                state: row.try_get("state")?,
                is_preferred: row.try_get("is_preferred")?,
                last_connected_at: last_connected.map(fmt_ts),
                created_at: fmt_ts(created_at),
                updated_at: fmt_ts(updated_at),
            });
    }
    Ok(map)
}

async fn pg_load_all_device_groups(
    pool: &PgPool,
) -> Result<HashMap<String, Vec<String>>, DeviceServiceError> {
    let rows =
        sqlx::query("SELECT group_id, device_id FROM device_group_members ORDER BY group_id ASC")
            .fetch_all(pool)
            .await?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let group_id: String = row.try_get("group_id")?;
        let device_id: String = row.try_get("device_id")?;
        map.entry(device_id).or_default().push(group_id);
    }
    Ok(map)
}

async fn pg_recompute_device_state(
    pool: &PgPool,
    device_id: &str,
    now: DateTime<Utc>,
) -> Result<(), DeviceServiceError> {
    let transports = pg_load_all_transports(pool)
        .await?
        .remove(device_id)
        .unwrap_or_default();
    let (state, active_transport_id) = compute_aggregate_state(&transports);
    sqlx::query(
        "UPDATE devices SET state = $1, active_transport_id = $2, last_seen_at = $3, updated_at = $4 WHERE id = $5",
    )
    .bind(state)
    .bind(active_transport_id)
    .bind(now)
    .bind(now)
    .bind(device_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn pg_upsert_discovered(
    pool: &PgPool,
    item: &DiscoveredAdbDevice,
    probe: Option<&DeviceIdentityProbe>,
    user_uuid_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<UpsertOutcome, DeviceServiceError> {
    let existing_transport: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id, device_id, state FROM device_transports WHERE transport_type = $1 AND endpoint = $2",
    )
    .bind(item.transport_type.as_str())
    .bind(&item.endpoint)
    .fetch_optional(pool)
    .await?;

    if let Some((transport_id, device_id, prev_state)) = existing_transport {
        if prev_state != item.auth_state.as_str() && item.auth_state.is_authorized() {
            sqlx::query(
                "UPDATE device_transports SET state = $1, last_connected_at = $2, updated_at = $3 WHERE id = $4",
            )
            .bind(item.auth_state.as_str())
            .bind(now)
            .bind(now)
            .bind(&transport_id)
            .execute(pool)
            .await?;
        } else {
            sqlx::query("UPDATE device_transports SET state = $1, updated_at = $2 WHERE id = $3")
                .bind(item.auth_state.as_str())
                .bind(now)
                .bind(&transport_id)
                .execute(pool)
                .await?;
        }

        if let Some(probe) = probe {
            let hw = normalize_id(probe.hardware_serial.as_deref());
            let aid = normalize_android_id(probe.android_id.as_deref());
            sqlx::query(
                "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, $1), android_id = COALESCE(android_id, $2), manufacturer = COALESCE(manufacturer, $3), model = COALESCE(model, $4), android_version = COALESCE(android_version, $5), sdk_int = COALESCE(sdk_int, $6), avd_name = COALESCE(avd_name, $7), is_emulator = (is_emulator OR $8), updated_at = $9 WHERE id = $10",
            )
            .bind(hw)
            .bind(aid)
            .bind(&probe.manufacturer)
            .bind(&probe.model)
            .bind(&probe.android_version)
            .bind(probe.sdk_int.map(|v| v as i32))
            .bind(&probe.avd_name)
            .bind(probe.is_emulator)
            .bind(now)
            .bind(&device_id)
            .execute(pool)
            .await?;
        }

        pg_recompute_device_state(pool, &device_id, now).await?;
        return Ok(UpsertOutcome::Updated);
    }

    let existing_devices = pg_list_devices(pool).await?;
    match evaluate_identity_match(&existing_devices, item, probe) {
        IdentityMatch::StrongMatch(target) => {
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, FALSE, $7, $8, $9)",
            )
            .bind(&transport_id)
            .bind(&target.id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority() as i32)
            .bind(item.auth_state.as_str())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await?;

            if let Some(probe) = probe {
                let hw = normalize_id(probe.hardware_serial.as_deref());
                let aid = normalize_android_id(probe.android_id.as_deref());
                sqlx::query(
                    "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, $1), android_id = COALESCE(android_id, $2), manufacturer = COALESCE(manufacturer, $3), model = COALESCE(model, $4), android_version = COALESCE(android_version, $5), sdk_int = COALESCE(sdk_int, $6), avd_name = COALESCE(avd_name, $7), updated_at = $8 WHERE id = $9",
                )
                .bind(hw)
                .bind(aid)
                .bind(&probe.manufacturer)
                .bind(&probe.model)
                .bind(&probe.android_version)
                .bind(probe.sdk_int.map(|v| v as i32))
                .bind(&probe.avd_name)
                .bind(now)
                .bind(&target.id)
                .execute(pool)
                .await?;
            }

            pg_recompute_device_state(pool, &target.id, now).await?;
            Ok(UpsertOutcome::Merged)
        }
        IdentityMatch::Uncertain(candidate_id) => {
            let device_id = format!("dev_{}", Uuid::new_v4().simple());
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            let display_name = probe
                .and_then(|p| p.model.as_deref())
                .or(item.model.as_deref())
                .unwrap_or(&item.endpoint);
            let is_emulator = item.transport_type == AdbTransportKind::Emulator
                || probe.is_some_and(|p| p.is_emulator);
            let serial = unique_serial_for_insert(&existing_devices, &item.endpoint);

            sqlx::query(
                "INSERT INTO devices (id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'android', $11, $12, $13, TRUE, FALSE, FALSE, 'waiting_identity_confirmation', $14, $15, '{}'::jsonb, $16, $17, $18)",
            )
            .bind(&device_id)
            .bind(user_uuid_id)
            .bind(&serial)
            .bind(display_name)
            .bind(probe.and_then(|p| p.manufacturer.as_deref()))
            .bind(probe.and_then(|p| p.model.as_deref()).or(item.model.as_deref()))
            .bind(probe.and_then(|p| p.android_version.as_deref()))
            .bind(probe.and_then(|p| p.sdk_int.map(|v| v as i32)))
            .bind(probe.and_then(|p| normalize_id(p.hardware_serial.as_deref())))
            .bind(probe.and_then(|p| normalize_android_id(p.android_id.as_deref())))
            .bind(is_emulator)
            .bind(probe.and_then(|p| p.avd_name.as_deref()))
            .bind(item.auth_state.as_str())
            .bind(candidate_id)
            .bind(&transport_id)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await?;

            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, TRUE, $7, $8, $9)",
            )
            .bind(&transport_id)
            .bind(&device_id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority() as i32)
            .bind(item.auth_state.as_str())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await?;

            Ok(UpsertOutcome::PendingConfirmation)
        }
        IdentityMatch::Unique => {
            let device_id = format!("dev_{}", Uuid::new_v4().simple());
            let transport_id = format!("trn_{}", Uuid::new_v4().simple());
            let hw = probe.and_then(|p| normalize_id(p.hardware_serial.as_deref()));
            let aid = probe.and_then(|p| normalize_android_id(p.android_id.as_deref()));
            let preferred_serial = hw.as_deref().unwrap_or(&item.endpoint);
            let serial = unique_serial_for_insert(&existing_devices, preferred_serial);
            let display_name = probe
                .and_then(|p| p.avd_name.as_deref().or(p.model.as_deref()))
                .or(item.model.as_deref())
                .unwrap_or(&item.endpoint);
            let is_emulator = item.transport_type == AdbTransportKind::Emulator
                || probe.is_some_and(|p| p.is_emulator);

            sqlx::query(
                "INSERT INTO devices (id, user_uuid_id, serial, display_name, manufacturer, model, android_version, sdk_int, hardware_serial, android_id, platform, is_emulator, avd_name, state, is_active, manual_selected, automatic_allocation, identity_status, pending_identity_of, active_transport_id, capabilities_json, last_seen_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'android', $11, $12, $13, TRUE, FALSE, FALSE, 'verified', NULL, $14, '{}'::jsonb, $15, $16, $17)",
            )
            .bind(&device_id)
            .bind(user_uuid_id)
            .bind(&serial)
            .bind(display_name)
            .bind(probe.and_then(|p| p.manufacturer.as_deref()))
            .bind(probe.and_then(|p| p.model.as_deref()).or(item.model.as_deref()))
            .bind(probe.and_then(|p| p.android_version.as_deref()))
            .bind(probe.and_then(|p| p.sdk_int.map(|v| v as i32)))
            .bind(hw)
            .bind(aid)
            .bind(is_emulator)
            .bind(probe.and_then(|p| p.avd_name.as_deref()))
            .bind(item.auth_state.as_str())
            .bind(&transport_id)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await?;

            sqlx::query(
                "INSERT INTO device_transports (id, device_id, transport_type, endpoint, priority, state, is_preferred, last_connected_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, TRUE, $7, $8, $9)",
            )
            .bind(&transport_id)
            .bind(&device_id)
            .bind(item.transport_type.as_str())
            .bind(&item.endpoint)
            .bind(item.transport_type.default_priority() as i32)
            .bind(item.auth_state.as_str())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await?;

            Ok(UpsertOutcome::Created)
        }
    }
}

async fn pg_link_devices(
    pool: &PgPool,
    pending: &Device,
    target: &Device,
    now: DateTime<Utc>,
) -> Result<(), DeviceServiceError> {
    for transport in &pending.transports {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM device_transports WHERE device_id = $1 AND transport_type = $2 AND endpoint = $3",
        )
        .bind(&target.id)
        .bind(&transport.transport_type)
        .bind(&transport.endpoint)
        .fetch_optional(pool)
        .await?;

        if let Some(existing_id) = existing {
            let last_conn = transport
                .last_connected_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc));
            sqlx::query("UPDATE device_transports SET state = $1, last_connected_at = $2, updated_at = $3 WHERE id = $4")
                .bind(&transport.state)
                .bind(last_conn)
                .bind(now)
                .bind(&existing_id)
                .execute(pool)
                .await?;
            sqlx::query("DELETE FROM device_transports WHERE id = $1")
                .bind(&transport.id)
                .execute(pool)
                .await?;
        } else {
            sqlx::query("UPDATE device_transports SET device_id = $1, is_preferred = FALSE, updated_at = $2 WHERE id = $3")
                .bind(&target.id)
                .bind(now)
                .bind(&transport.id)
                .execute(pool)
                .await?;
        }
    }

    sqlx::query(
        "INSERT INTO device_group_members (group_id, device_id, sort_order, added_at) SELECT group_id, $1, sort_order, added_at FROM device_group_members WHERE device_id = $2 ON CONFLICT (group_id, device_id) DO NOTHING",
    )
    .bind(&target.id)
    .bind(&pending.id)
    .execute(pool)
    .await?;

    sqlx::query("UPDATE runs SET device_id = $1, updated_at = $2 WHERE device_id = $3")
        .bind(&target.id)
        .bind(now)
        .bind(&pending.id)
        .execute(pool)
        .await?;

    sqlx::query(
        "UPDATE devices SET hardware_serial = COALESCE(hardware_serial, $1), android_id = COALESCE(android_id, $2), manufacturer = COALESCE(manufacturer, $3), model = COALESCE(model, $4), android_version = COALESCE(android_version, $5), sdk_int = COALESCE(sdk_int, $6), updated_at = $7 WHERE id = $8",
    )
    .bind(&pending.hardware_serial)
    .bind(&pending.android_id)
    .bind(&pending.manufacturer)
    .bind(&pending.model)
    .bind(&pending.android_version)
    .bind(pending.sdk_int.map(|v| v as i32))
    .bind(now)
    .bind(&target.id)
    .execute(pool)
    .await?;

    sqlx::query("DELETE FROM devices WHERE id = $1")
        .bind(&pending.id)
        .execute(pool)
        .await?;

    pg_recompute_device_state(pool, &target.id, now).await
}

async fn pg_get_or_create_policy(
    pool: &PgPool,
    user_uuid_id: Option<&str>,
) -> Result<AllocationPolicy, DeviceServiceError> {
    if let Some(row) = sqlx::query(
        "SELECT id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, is_default, created_at, updated_at FROM allocation_policy WHERE is_default = TRUE OR name = $1 ORDER BY is_default DESC LIMIT 1",
    )
    .bind(DEFAULT_POLICY_NAME)
    .fetch_optional(pool)
    .await?
    {
        return decode_pg_policy(&row);
    }

    let id = format!("pol_{}", Uuid::new_v4().simple());
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO allocation_policy (id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, config_json, is_default, created_at, updated_at) VALUES ($1, $2, $3, 'manual', 'round_robin', NULL, 1, TRUE, 1, 80.0, 2048, 300, '[]'::jsonb, '{}'::jsonb, TRUE, $4, $5) ON CONFLICT (name) DO NOTHING",
    )
    .bind(&id)
    .bind(user_uuid_id)
    .bind(DEFAULT_POLICY_NAME)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    let row = sqlx::query(
        "SELECT id, user_uuid_id, name, mode, strategy, default_group_id, max_concurrent_runs_per_device, require_healthy_transport, max_parallel_emulators, max_cpu_percent, min_free_memory_mb, idle_emulator_release_seconds, selected_device_ids_json, is_default, created_at, updated_at FROM allocation_policy WHERE name = $1 LIMIT 1",
    )
    .bind(DEFAULT_POLICY_NAME)
    .fetch_one(pool)
    .await?;
    decode_pg_policy(&row)
}

fn decode_pg_policy(row: &sqlx::postgres::PgRow) -> Result<AllocationPolicy, DeviceServiceError> {
    let mode_raw: String = row.try_get("mode")?;
    let selected_val: Value = row.try_get("selected_device_ids_json")?;
    let selected_device_ids: Vec<String> = serde_json::from_value(selected_val).unwrap_or_default();
    let max_runs: i32 = row.try_get("max_concurrent_runs_per_device")?;
    let max_emus: i32 = row.try_get("max_parallel_emulators")?;
    let idle_secs: i32 = row.try_get("idle_emulator_release_seconds")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;
    let updated_at: DateTime<Utc> = row.try_get("updated_at")?;

    Ok(AllocationPolicy {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        name: row.try_get("name")?,
        mode: AllocationMode::from_db(&mode_raw).unwrap_or(AllocationMode::Manual),
        strategy: row.try_get("strategy")?,
        default_group_id: row.try_get("default_group_id")?,
        max_concurrent_runs_per_device: i64::from(max_runs),
        require_healthy_transport: row.try_get("require_healthy_transport")?,
        max_parallel_emulators: i64::from(max_emus),
        max_cpu_percent: row.try_get("max_cpu_percent")?,
        min_free_memory_mb: row.try_get("min_free_memory_mb")?,
        idle_emulator_release_seconds: i64::from(idle_secs),
        selected_device_ids,
        is_default: row.try_get("is_default")?,
        created_at: fmt_ts(created_at),
        updated_at: fmt_ts(updated_at),
    })
}

async fn pg_list_groups(pool: &PgPool) -> Result<Vec<DeviceGroup>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, user_uuid_id, name, description, is_active, created_at, updated_at FROM device_groups ORDER BY name ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    let member_rows = sqlx::query(
        "SELECT group_id, device_id FROM device_group_members ORDER BY sort_order ASC, device_id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut members_map: HashMap<String, Vec<String>> = HashMap::new();
    for row in member_rows {
        let group_id: String = row.try_get("group_id")?;
        let device_id: String = row.try_get("device_id")?;
        members_map.entry(group_id).or_default().push(device_id);
    }

    let mut groups = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get("id")?;
        let member_device_ids = members_map.remove(&id).unwrap_or_default();
        let member_count = member_device_ids.len();
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
        groups.push(DeviceGroup {
            id,
            user_uuid_id: row.try_get("user_uuid_id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            is_active: row.try_get("is_active")?,
            member_device_ids,
            member_count,
            created_at: fmt_ts(created_at),
            updated_at: fmt_ts(updated_at),
        });
    }
    Ok(groups)
}

async fn pg_get_group(
    pool: &PgPool,
    group_id: &str,
) -> Result<Option<DeviceGroup>, DeviceServiceError> {
    Ok(pg_list_groups(pool)
        .await?
        .into_iter()
        .find(|g| g.id == group_id))
}

async fn pg_device_associations(
    pool: &PgPool,
    device_id: &str,
) -> Result<DeviceAssociations, DeviceServiceError> {
    let group_rows = sqlx::query(
        "SELECT g.id, g.name, g.is_active FROM device_groups g INNER JOIN device_group_members m ON m.group_id = g.id WHERE m.device_id = $1 ORDER BY g.name ASC",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;

    let mut groups = Vec::with_capacity(group_rows.len());
    let mut group_ids = Vec::with_capacity(group_rows.len());
    for row in group_rows {
        let id: String = row.try_get("id")?;
        group_ids.push(id.clone());
        groups.push(GroupSummary {
            id,
            name: row.try_get("name")?,
            is_active: row.try_get("is_active")?,
        });
    }

    let mut tasks_by_id: HashMap<String, TaskAssociationSummary> = HashMap::new();
    let direct_rows = sqlx::query(
        "SELECT id, status, device_id, device_group_id, flow_id, created_at FROM runs WHERE device_id = $1 ORDER BY created_at DESC",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;
    for row in direct_rows {
        let id: String = row.try_get("id")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        tasks_by_id.insert(
            id.clone(),
            TaskAssociationSummary {
                id,
                status: row.try_get("status")?,
                device_id: row.try_get("device_id")?,
                device_group_id: row.try_get("device_group_id")?,
                flow_id: row.try_get("flow_id")?,
                created_at: fmt_ts(created_at),
            },
        );
    }

    for gid in &group_ids {
        for task in pg_tasks_for_group(pool, gid).await? {
            tasks_by_id.entry(task.id.clone()).or_insert(task);
        }
    }

    let mut tasks: Vec<TaskAssociationSummary> = tasks_by_id.into_values().collect();
    tasks.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let task_ids = tasks.iter().map(|t| t.id.clone()).collect();

    Ok(DeviceAssociations {
        device_id: device_id.to_owned(),
        group_ids,
        groups,
        task_ids,
        tasks,
    })
}

async fn pg_tasks_for_group(
    pool: &PgPool,
    group_id: &str,
) -> Result<Vec<TaskAssociationSummary>, DeviceServiceError> {
    let rows = sqlx::query(
        "SELECT id, status, device_id, device_group_id, flow_id, created_at FROM runs WHERE device_group_id = $1 ORDER BY created_at DESC",
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    let mut tasks = Vec::with_capacity(rows.len());
    for row in rows {
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        tasks.push(TaskAssociationSummary {
            id: row.try_get("id")?,
            status: row.try_get("status")?,
            device_id: row.try_get("device_id")?,
            device_group_id: row.try_get("device_group_id")?,
            flow_id: row.try_get("flow_id")?,
            created_at: fmt_ts(created_at),
        });
    }
    Ok(tasks)
}

async fn pg_device_has_active_run(
    pool: &PgPool,
    device_id: &str,
) -> Result<bool, DeviceServiceError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(1) FROM runs WHERE (device_id = $1 OR reserved_device_id = $1) AND status IN ('queued', 'running', 'waiting_for_decision', 'waiting_for_sign_in', 'paused_unknown_outcome')",
    )
    .bind(device_id)
    .fetch_one(pool)
    .await?;
    Ok(count > 0)
}

async fn pg_device_latest_activity(
    pool: &PgPool,
    device_id: &str,
) -> Result<Option<DateTime<Utc>>, DeviceServiceError> {
    let latest_run: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT MAX(COALESCE(finished_at, updated_at, created_at)) FROM runs WHERE device_id = $1",
    )
    .bind(device_id)
    .fetch_one(pool)
    .await?;

    let latest_obs: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT MAX(observed_at) FROM action_observations WHERE device_id = $1")
            .bind(device_id)
            .fetch_one(pool)
            .await?;

    Ok([latest_run, latest_obs].into_iter().flatten().max())
}

fn unique_serial_for_insert(existing_devices: &[Device], candidate: &str) -> String {
    if !existing_devices.iter().any(|d| d.serial == candidate) {
        return candidate.to_owned();
    }
    format!("{candidate}_{}", Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::is_interactive_action;
    use crate::dal::local::adb::AdbAction;

    #[test]
    fn interactive_classification_for_new_actions() {
        assert!(is_interactive_action(&AdbAction::ClearText));
        assert!(is_interactive_action(&AdbAction::Keycombination {
            keycodes: vec!["113".to_owned(), "29".to_owned()],
        }));
        assert!(!is_interactive_action(&AdbAction::PushFile {
            local_path: "/tmp/a.jpg".to_owned(),
            remote_path: "/sdcard/Download/a.jpg".to_owned(),
            scan_media: None,
        }));
    }
}
