pub mod core;
pub mod dal;
pub mod domain;
pub mod presentation;

use std::net::SocketAddr;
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
use crate::domain::services::LocalCloudService;
use crate::domain::services::queue::QueueService;
use crate::domain::tasks::{
    CloudSyncTask, DispatcherConfig, DispatcherTask, EngineRemoteCommandHandler,
    EngineSnapshotProvider,
};
use crate::presentation::api::{AppState, build_router};

const DEFAULT_CLOUD_SYNC_INTERVAL_SECS: u64 = 15;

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
    let settings_for_tasks = settings.clone();
    let system = SystemService::new(settings, db.clone(), remote);
    let state = AppState::new(system, hub);
    let devices_for_tasks = state.devices.clone();
    let devices_for_shutdown = state.devices.clone();
    let queue_events_for_tasks = state.queue_events.clone();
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

    if service == ServiceKind::Engine {
        let queue = QueueService::with_redactor(db.clone(), redactor.clone())
            .with_devices(devices_for_tasks.clone())
            .with_events(queue_events_for_tasks);
        let dispatcher = Arc::new(DispatcherTask::new(
            devices_for_tasks.clone(),
            queue.clone(),
            DispatcherConfig::default(),
        ));
        task_handles.push(dispatcher.spawn(shutdown_rx.clone()));

        match CloudClient::new() {
            Ok(client) => {
                let local_cloud = LocalCloudService::new(db.clone());
                if let Err(err) = local_cloud
                    .try_startup_enroll(&client, &settings_for_tasks)
                    .await
                {
                    let safe_err = redactor.clean(&err.to_string());
                    logs::warning(
                        "bootstrap",
                        &format!("Startup cloud enrollment failed: {safe_err}"),
                    );
                }
                let snapshot_provider = Arc::new(EngineSnapshotProvider::new(
                    devices_for_tasks.clone(),
                    queue.clone(),
                    env!("CARGO_PKG_VERSION"),
                ));
                let command_handler =
                    Arc::new(EngineRemoteCommandHandler::new(devices_for_tasks, queue));
                let sync_task = Arc::new(CloudSyncTask::new(
                    local_cloud,
                    client,
                    snapshot_provider,
                    command_handler,
                ));
                task_handles.push(sync_task.spawn(
                    Duration::from_secs(DEFAULT_CLOUD_SYNC_INTERVAL_SECS),
                    shutdown_rx,
                ));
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

    let result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(service_name))
    .await;

    let _ = shutdown_tx.send(true);
    for handle in task_handles {
        let _ = handle.await;
    }

    if service == ServiceKind::Engine {
        devices_for_shutdown.shutdown_browsers().await;
        devices_for_shutdown.shutdown_managed_emulators().await;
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
