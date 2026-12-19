pub mod core;
pub mod dal;
pub mod domain;
pub mod presentation;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::core::logs::{self, LogHub, Redactor};
use crate::core::settings::{ServiceKind, Settings};
use crate::dal::remote::CloudClient;
use crate::dal::{DbPool, RemoteClients};
use crate::domain::SystemService;
use crate::domain::models::LocalCloudDisconnectRequest;
use crate::domain::services::LocalCloudService;
use crate::domain::services::queue::QueueService;
use crate::domain::tasks::{
    CloudSyncTask, DispatcherConfig, DispatcherTask, EngineRemoteCommandHandler,
    EngineSnapshotProvider,
};
use crate::presentation::api::{AppState, build_router};

const DEFAULT_CLOUD_SYNC_INTERVAL_SECS: u64 = 15;
const GRACEFUL_DISCONNECT_TIMEOUT_SECS: u64 = 3;

pub async fn run_service(service: ServiceKind) -> ExitCode {
    let settings = match Settings::from_env(service) {
        Ok(settings) => settings,
        Err(err) => {
            let safe_err = Redactor::default().clean(&err.to_string());
            let hub = LogHub::new();
            let line = hub.emit_structured(
                "ERROR",
                service.service_name(),
                "bootstrap",
                &safe_err,
                &Redactor::default(),
            );
            eprintln!("{line}");
            return ExitCode::FAILURE;
        }
    };

    let hub = LogHub::new();
    logs::init(&settings, hub.clone());
    let redactor = Redactor::from_settings(&settings);

    logs::info(
        "bootstrap",
        &format!(
            "Starting {} on {} (env={}, storage={}, target={})",
            settings.service.service_name(),
            settings.bind_addr(),
            settings.environment,
            settings.storage.backend_name(),
            settings.storage.safe_target()
        ),
    );

    let db = match DbPool::connect(&settings).await {
        Ok(pool) => pool,
        Err(err) => {
            let safe_err = redactor.clean(&err.to_string());
            logs::error("dal.local", &safe_err);
            return ExitCode::FAILURE;
        }
    };

    let remote = match RemoteClients::connect(&settings).await {
        Ok(clients) => clients,
        Err(err) => {
            let safe_err = redactor.clean(&err.to_string());
            logs::error("dal.remote", &safe_err);
            db.close().await;
            return ExitCode::FAILURE;
        }
    };

    let bind_addr = settings.bind_addr();
    let service_name = settings.service.service_name();
    let system = SystemService::new(settings, db.clone(), remote);
    let state = AppState::new(system, hub);
    let devices_for_tasks = state.devices.clone();
    let router = build_router(state);

    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(listener) => listener,
        Err(err) => {
            logs::error(
                "bootstrap",
                &format!("Failed to bind {service_name} on '{bind_addr}': {err}"),
            );
            db.close().await;
            return ExitCode::FAILURE;
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut task_handles: Vec<JoinHandle<()>> = Vec::new();
    let mut engine_cloud_client: Option<CloudClient> = None;

    if service == ServiceKind::Engine {
        let queue = QueueService::with_redactor(db.clone(), redactor.clone());
        let dispatcher = Arc::new(DispatcherTask::new(
            devices_for_tasks.clone(),
            queue.clone(),
            DispatcherConfig::default(),
        ));
        task_handles.push(dispatcher.spawn(shutdown_rx.clone()));

        match CloudClient::new() {
            Ok(client) => {
                let local_cloud = LocalCloudService::new(db.clone());
                let snapshot_provider = Arc::new(EngineSnapshotProvider::new(
                    devices_for_tasks.clone(),
                    queue.clone(),
                    env!("CARGO_PKG_VERSION"),
                ));
                let command_handler =
                    Arc::new(EngineRemoteCommandHandler::new(devices_for_tasks, queue));
                let sync_task = Arc::new(CloudSyncTask::new(
                    local_cloud,
                    client.clone(),
                    snapshot_provider,
                    command_handler,
                ));
                task_handles.push(sync_task.spawn(
                    Duration::from_secs(DEFAULT_CLOUD_SYNC_INTERVAL_SECS),
                    shutdown_rx,
                ));
                engine_cloud_client = Some(client);
            }
            Err(err) => {
                logs::warning(
                    "bootstrap",
                    &format!("Cloud HTTP client disabled; sync task not started: {err}"),
                );
            }
        }
    }

    let local_addr = listener
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or(bind_addr);
    logs::info(
        "bootstrap",
        &format!("{service_name} listening on http://{local_addr}"),
    );

    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(service_name))
        .await;

    let _ = shutdown_tx.send(true);
    for handle in task_handles {
        let _ = handle.await;
    }

    if service == ServiceKind::Engine
        && let Some(client) = engine_cloud_client
    {
        let local_cloud = LocalCloudService::new(db.clone());
        if let Ok(Some(_)) = local_cloud.active_credentials().await {
            let _ = tokio::time::timeout(
                Duration::from_secs(GRACEFUL_DISCONNECT_TIMEOUT_SECS),
                local_cloud.disconnect(
                    &client,
                    LocalCloudDisconnectRequest {
                        reason: Some("engine_shutdown".to_owned()),
                    },
                ),
            )
            .await;
        }
    }

    db.close().await;

    if let Err(err) = result {
        logs::error("bootstrap", &format!("{service_name} server error: {err}"));
        return ExitCode::FAILURE;
    }

    logs::info("bootstrap", &format!("{service_name} stopped cleanly"));
    ExitCode::SUCCESS
}

async fn shutdown_signal(service_name: &str) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    logs::info(
        "bootstrap",
        &format!("Shutdown signal received for {service_name}"),
    );
}
