pub mod core;
pub mod dal;
pub mod domain;
pub mod presentation;

use std::process::ExitCode;

use tokio::net::TcpListener;

use crate::core::logs::{self, LogHub, Redactor};
use crate::core::settings::{ServiceKind, Settings};
use crate::dal::{DbPool, RemoteClients};
use crate::domain::SystemService;
use crate::presentation::api::{AppState, build_router};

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
