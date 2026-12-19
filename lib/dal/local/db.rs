use std::path::PathBuf;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{PgPool, SqlitePool};
use thiserror::Error;

use crate::core::logs::Redactor;
use crate::core::settings::{Settings, StorageConfig};

static SQLITE_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/sqlite");
static POSTGRES_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbDialect {
    Sqlite,
    Postgres,
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error("Failed to create SQLite parent directory for '{path}': {reason}")]
    SqliteDirectoryCreation { path: PathBuf, reason: String },

    #[error("Failed to connect to {backend} database at '{target}': {reason}")]
    ConnectionFailed {
        backend: &'static str,
        target: String,
        reason: String,
    },

    #[error("Failed to apply {backend} migrations on '{target}': {reason}")]
    MigrationFailed {
        backend: &'static str,
        target: String,
        reason: String,
    },

    #[error("Database readiness probe failed for {backend} at '{target}': {reason}")]
    ProbeFailed {
        backend: &'static str,
        target: String,
        reason: String,
    },
}

#[derive(Clone)]
pub enum DbPool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl DbPool {
    pub async fn connect(settings: &Settings) -> Result<Self, DbError> {
        let redactor = Redactor::from_settings(settings);
        match &settings.storage {
            StorageConfig::Sqlite { path } => Self::connect_sqlite(path, &redactor).await,
            StorageConfig::Postgres(pg) => {
                Self::connect_postgres(pg.connection_url(), pg.safe_target(), &redactor).await
            }
        }
    }

    async fn connect_sqlite(path: &PathBuf, redactor: &Redactor) -> Result<Self, DbError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| DbError::SqliteDirectoryCreation {
                path: path.clone(),
                reason: redactor.clean(&err.to_string()),
            })?;
        }

        let target = path.display().to_string();
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .map_err(|err| DbError::ConnectionFailed {
                backend: "sqlite",
                target: target.clone(),
                reason: redactor.clean(&err.to_string()),
            })?;

        SQLITE_MIGRATOR
            .run(&pool)
            .await
            .map_err(|err| DbError::MigrationFailed {
                backend: "sqlite",
                target,
                reason: redactor.clean(&err.to_string()),
            })?;

        Ok(Self::Sqlite(pool))
    }

    async fn connect_postgres(
        connection_url: &str,
        safe_target: &str,
        redactor: &Redactor,
    ) -> Result<Self, DbError> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(5))
            .connect(connection_url)
            .await
            .map_err(|err| DbError::ConnectionFailed {
                backend: "postgresql",
                target: safe_target.to_owned(),
                reason: redactor.clean(&err.to_string()),
            })?;

        POSTGRES_MIGRATOR
            .run(&pool)
            .await
            .map_err(|err| DbError::MigrationFailed {
                backend: "postgresql",
                target: safe_target.to_owned(),
                reason: redactor.clean(&err.to_string()),
            })?;

        Ok(Self::Postgres(pool))
    }

    pub async fn probe(&self, safe_target: &str, redactor: &Redactor) -> Result<(), DbError> {
        match self {
            Self::Sqlite(pool) => {
                sqlx::query("SELECT 1").execute(pool).await.map_err(|err| {
                    DbError::ProbeFailed {
                        backend: "sqlite",
                        target: safe_target.to_owned(),
                        reason: redactor.clean(&err.to_string()),
                    }
                })?;
            }
            Self::Postgres(pool) => {
                sqlx::query("SELECT 1").execute(pool).await.map_err(|err| {
                    DbError::ProbeFailed {
                        backend: "postgresql",
                        target: safe_target.to_owned(),
                        reason: redactor.clean(&err.to_string()),
                    }
                })?;
            }
        }
        Ok(())
    }

    pub fn dialect(&self) -> DbDialect {
        match self {
            Self::Sqlite(_) => DbDialect::Sqlite,
            Self::Postgres(_) => DbDialect::Postgres,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "sqlite",
            Self::Postgres(_) => "postgresql",
        }
    }

    pub fn as_sqlite(&self) -> Option<&SqlitePool> {
        match self {
            Self::Sqlite(pool) => Some(pool),
            Self::Postgres(_) => None,
        }
    }

    pub fn as_postgres(&self) -> Option<&PgPool> {
        match self {
            Self::Sqlite(_) => None,
            Self::Postgres(pool) => Some(pool),
        }
    }

    pub async fn close(&self) {
        match self {
            Self::Sqlite(pool) => pool.close().await,
            Self::Postgres(pool) => pool.close().await,
        }
    }
}
