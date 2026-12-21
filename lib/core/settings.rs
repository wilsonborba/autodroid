use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use thiserror::Error;
use url::Url;

pub const APP_ID: &str = "autodroid";
pub const DEFAULT_ENGINE_HOST: &str = "0.0.0.0";
pub const DEFAULT_ENGINE_PORT: u16 = 7777;
pub const DEFAULT_CLOUD_HOST: &str = "127.0.0.1";
pub const DEFAULT_CLOUD_PORT: u16 = 8113;
pub const DEFAULT_ENGINE_SQLITE_PATH: &str = "var/autodroid_engine.db";
pub const DEFAULT_CLOUD_SQLITE_PATH: &str = "var/autodroid_cloud.db";
pub const DEFAULT_CLOUD_API_URL: &str = "https://api.asodya.com/apps/autodroid/v1";

const PG_REQUIRED_SPLIT_VARS: [&str; 5] =
    ["DB_HOST", "DB_PORT", "DB_USER", "DB_PASSWORD", "DB_NAME"];
const PG_ALL_SPLIT_VARS: [&str; 6] = [
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_PASSWORD",
    "DB_NAME",
    "DB_SSLMODE",
];
const COUCHDB_REQUIRED_VARS: [&str; 4] = [
    "COUCHDB_URL",
    "COUCHDB_USER",
    "COUCHDB_PASSWORD",
    "COUCHDB_DATABASE",
];
const VALID_SSL_MODES: [&str; 6] = [
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Engine,
    Cloud,
}

impl ServiceKind {
    pub fn app_id(self) -> &'static str {
        APP_ID
    }

    pub fn service_name(self) -> &'static str {
        match self {
            Self::Engine => "autodroid-engine",
            Self::Cloud => "autodroid-cloud",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Engine => "AutoDroid engine",
            Self::Cloud => "AutoDroid cloud",
        }
    }

    pub fn default_host(self) -> &'static str {
        match self {
            Self::Engine => DEFAULT_ENGINE_HOST,
            Self::Cloud => DEFAULT_CLOUD_HOST,
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Engine => DEFAULT_ENGINE_PORT,
            Self::Cloud => DEFAULT_CLOUD_PORT,
        }
    }

    pub fn default_sqlite_path(self) -> &'static str {
        match self {
            Self::Engine => DEFAULT_ENGINE_SQLITE_PATH,
            Self::Cloud => DEFAULT_CLOUD_SQLITE_PATH,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PostgresConfig {
    connection_url: String,
    safe_target: String,
    secret_values: Vec<String>,
}

impl PostgresConfig {
    pub fn connection_url(&self) -> &str {
        &self.connection_url
    }

    pub fn safe_target(&self) -> &str {
        &self.safe_target
    }

    pub fn secret_values(&self) -> &[String] {
        &self.secret_values
    }
}

impl fmt::Debug for PostgresConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresConfig")
            .field("safe_target", &self.safe_target)
            .field("connection_url", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CouchDbConfig {
    url: String,
    user: String,
    password: String,
    database: String,
    safe_target: String,
}

impl CouchDbConfig {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    pub fn safe_target(&self) -> &str {
        &self.safe_target
    }
}

impl fmt::Debug for CouchDbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CouchDbConfig")
            .field("safe_target", &self.safe_target)
            .field("user", &"[redacted]")
            .field("password", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageConfig {
    Sqlite { path: PathBuf },
    Postgres(PostgresConfig),
}

impl StorageConfig {
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Sqlite { .. } => "sqlite",
            Self::Postgres(_) => "postgresql",
        }
    }

    pub fn safe_target(&self) -> String {
        match self {
            Self::Sqlite { path } => path.display().to_string(),
            Self::Postgres(pg) => pg.safe_target().to_owned(),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SettingsError {
    #[error("AUTODROID_BROWSER_ENABLED must be true or false.")]
    InvalidBrowserEnabled,

    #[error(
        "Invalid port value in environment variable {var}: expected a valid TCP port (1 to 65535)"
    )]
    InvalidPort { var: &'static str },

    #[error(
        "Incomplete PostgreSQL configuration: missing required environment variables: {}. AutoDroid will not fall back to SQLite.",
        missing.join(", ")
    )]
    IncompletePostgres { missing: Vec<&'static str> },

    #[error(
        "Invalid DATABASE_URL configuration: {reason}. AutoDroid will not fall back to SQLite."
    )]
    InvalidPostgresUrl { reason: &'static str },

    #[error(
        "Invalid DB_SSLMODE value '{value}': expected one of disable, allow, prefer, require, verify-ca, or verify-full."
    )]
    InvalidSslMode { value: String },

    #[error(
        "Incomplete CouchDB configuration: missing required environment variables: {}.",
        missing.join(", ")
    )]
    IncompleteCouchDb { missing: Vec<&'static str> },

    #[error("Invalid COUCHDB_URL configuration: {reason}.")]
    InvalidCouchDbUrl { reason: &'static str },
}

#[derive(Debug, Clone)]
pub struct BrowserConfig {
    pub enabled: bool,
    pub profile_root: PathBuf,
    pub upload_root: PathBuf,
    pub executable: Option<PathBuf>,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            profile_root: PathBuf::from("var/browser-profiles"),
            upload_root: PathBuf::from("var/browser-uploads"),
            executable: None,
        }
    }
}

impl BrowserConfig {
    fn from_map(env: &HashMap<String, String>) -> Result<Self, SettingsError> {
        let defaults = Self::default();
        let enabled = get_non_empty(env, "AUTODROID_BROWSER_ENABLED")
            .map(|value| value.parse::<bool>())
            .transpose()
            .map_err(|_| SettingsError::InvalidBrowserEnabled)?
            .unwrap_or(defaults.enabled);
        Ok(Self {
            enabled,
            profile_root: get_non_empty(env, "AUTODROID_BROWSER_PROFILE_ROOT")
                .map(PathBuf::from)
                .unwrap_or(defaults.profile_root),
            upload_root: get_non_empty(env, "AUTODROID_BROWSER_UPLOAD_ROOT")
                .map(PathBuf::from)
                .unwrap_or(defaults.upload_root),
            executable: get_non_empty(env, "AUTODROID_BROWSER_EXECUTABLE").map(PathBuf::from),
        })
    }
}

#[derive(Clone)]
pub struct Settings {
    pub service: ServiceKind,
    pub host: String,
    pub port: u16,
    pub environment: String,
    pub storage: StorageConfig,
    pub couchdb: Option<CouchDbConfig>,
    pub adb_path: Option<String>,
    pub browser: BrowserConfig,
    pub cloud_base_url: String,
    cloud_enrollment_token: Option<String>,
    local_token: Option<String>,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("service", &self.service)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("environment", &self.environment)
            .field("storage", &self.storage)
            .field("couchdb", &self.couchdb)
            .field("adb_path", &self.adb_path)
            .field("cloud_base_url", &self.cloud_base_url)
            .field(
                "cloud_enrollment_token",
                &self.cloud_enrollment_token.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "local_token",
                &self.local_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

impl Settings {
    pub fn from_env(service: ServiceKind) -> Result<Self, SettingsError> {
        let _ = dotenvy::dotenv();
        let map: HashMap<String, String> = std::env::vars().collect();
        let config_path = resolve_engine_conf_path(service, &map);
        Self::from_env_with_config(service, &map, config_path.as_deref())
    }

    pub fn from_env_with_config(
        service: ServiceKind,
        env: &HashMap<String, String>,
        config_path: Option<&Path>,
    ) -> Result<Self, SettingsError> {
        let mut merged = env.clone();
        if service == ServiceKind::Engine
            && let Some(path) = config_path
        {
            load_engine_conf_into_map(path, &mut merged);
        }
        Self::from_map(service, &merged)
    }

    pub fn from_map(
        service: ServiceKind,
        env: &HashMap<String, String>,
    ) -> Result<Self, SettingsError> {
        let host = get_non_empty(env, "HOST").unwrap_or_else(|| service.default_host().to_owned());
        let port = match get_non_empty(env, "PORT") {
            Some(raw) => parse_port(&raw, "PORT")?,
            None => service.default_port(),
        };
        let environment = get_non_empty(env, "AUTODROID_ENV")
            .or_else(|| get_non_empty(env, "APP_ENV"))
            .unwrap_or_else(|| "development".to_owned());

        let storage = resolve_storage(service, env)?;
        let couchdb = resolve_couchdb(env)?;
        let adb_path = get_non_empty(env, "AUTODROID_ADB_PATH");
        let cloud_base_url = get_non_empty(env, "AUTODROID_CLOUD_URL")
            .unwrap_or_else(|| DEFAULT_CLOUD_API_URL.to_owned());
        let cloud_enrollment_token = get_non_empty(env, "AUTODROID_CLOUD_ENROLLMENT_TOKEN");
        let local_token = get_non_empty(env, "AUTODROID_LOCAL_TOKEN");

        Ok(Self {
            service,
            host,
            port,
            environment,
            storage,
            couchdb,
            adb_path,
            browser: if service == ServiceKind::Engine {
                BrowserConfig::from_map(env)?
            } else {
                BrowserConfig::default()
            },
            cloud_base_url,
            cloud_enrollment_token,
            local_token,
        })
    }

    pub fn cloud_enrollment_token(&self) -> Option<&str> {
        self.cloud_enrollment_token.as_deref()
    }

    pub fn local_token(&self) -> Option<&str> {
        self.local_token.as_deref()
    }

    pub fn is_development(&self) -> bool {
        matches!(
            self.environment.to_ascii_lowercase().as_str(),
            "development" | "dev" | "local" | "test"
        )
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn redaction_secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if let StorageConfig::Postgres(pg) = &self.storage {
            secrets.extend(pg.secret_values().iter().cloned());
        }
        if let Some(couch) = &self.couchdb
            && !couch.password().is_empty()
        {
            secrets.push(couch.password().to_owned());
        }
        if let Some(token) = &self.cloud_enrollment_token
            && !token.is_empty()
        {
            secrets.push(token.clone());
        }
        if let Some(token) = &self.local_token
            && !token.is_empty()
        {
            secrets.push(token.clone());
        }
        secrets
    }
}

fn resolve_engine_conf_path(
    service: ServiceKind,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    if service != ServiceKind::Engine {
        return None;
    }
    if let Some(explicit) = get_non_empty(env, "AUTODROID_CONFIG_PATH") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }

    let mut candidates = Vec::new();
    if let Some(xdg) = get_non_empty(env, "XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(xdg).join("autodroid").join("engine.conf"));
    }
    if let Some(home) = get_non_empty(env, "HOME") {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join("autodroid")
                .join("engine.conf"),
        );
    }
    candidates.push(PathBuf::from("/etc/autodroid/engine.conf"));
    candidates.push(PathBuf::from("engine.conf"));

    candidates.into_iter().find(|path| path.is_file())
}

fn load_engine_conf_into_map(path: &Path, env: &mut HashMap<String, String>) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key_raw, val_raw)) = line.split_once('=') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        // Only apply non-secret runtime defaults when explicit env vars are unset.
        let target_env_key = match key {
            "host" => "HOST",
            "port" => "PORT",
            "adb_path" => "AUTODROID_ADB_PATH",
            "cloud_base_url" => "AUTODROID_CLOUD_URL",
            "browser_enabled" => "AUTODROID_BROWSER_ENABLED",
            "browser_profile_root" => "AUTODROID_BROWSER_PROFILE_ROOT",
            "browser_upload_root" => "AUTODROID_BROWSER_UPLOAD_ROOT",
            "browser_executable" => "AUTODROID_BROWSER_EXECUTABLE",
            _ => continue,
        };
        if get_non_empty(env, target_env_key).is_none() {
            env.insert(target_env_key.to_owned(), val.to_owned());
        }
    }
}

fn get_non_empty(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_port(raw: &str, var: &'static str) -> Result<u16, SettingsError> {
    let port = raw
        .trim()
        .parse::<u16>()
        .map_err(|_| SettingsError::InvalidPort { var })?;
    if port == 0 {
        return Err(SettingsError::InvalidPort { var });
    }
    Ok(port)
}

fn resolve_storage(
    service: ServiceKind,
    env: &HashMap<String, String>,
) -> Result<StorageConfig, SettingsError> {
    if let Some(raw_url) = get_non_empty(env, "DATABASE_URL") {
        let pg = parse_database_url(&raw_url)?;
        return Ok(StorageConfig::Postgres(pg));
    }

    let any_split_pg = PG_ALL_SPLIT_VARS
        .iter()
        .any(|key| get_non_empty(env, key).is_some());

    if any_split_pg {
        let missing: Vec<&'static str> = PG_REQUIRED_SPLIT_VARS
            .iter()
            .copied()
            .filter(|key| get_non_empty(env, key).is_none())
            .collect();

        if !missing.is_empty() {
            return Err(SettingsError::IncompletePostgres { missing });
        }

        let host = get_non_empty(env, "DB_HOST").expect("validated non-empty");
        let port = parse_port(
            &get_non_empty(env, "DB_PORT").expect("validated non-empty"),
            "DB_PORT",
        )?;
        let user = get_non_empty(env, "DB_USER").expect("validated non-empty");
        let password = get_non_empty(env, "DB_PASSWORD").expect("validated non-empty");
        let db_name = get_non_empty(env, "DB_NAME").expect("validated non-empty");
        let ssl_mode = get_non_empty(env, "DB_SSLMODE");

        if let Some(ref mode) = ssl_mode
            && !VALID_SSL_MODES.contains(&mode.as_str())
        {
            return Err(SettingsError::InvalidSslMode {
                value: mode.clone(),
            });
        }

        let mut url = Url::parse(&format!("postgres://{host}:{port}/{db_name}")).map_err(|_| {
            SettingsError::InvalidPostgresUrl {
                reason: "DB_HOST or DB_NAME produced an invalid PostgreSQL URL",
            }
        })?;
        url.set_username(&user)
            .map_err(|_| SettingsError::InvalidPostgresUrl {
                reason: "DB_USER could not be encoded in PostgreSQL URL",
            })?;
        url.set_password(Some(&password))
            .map_err(|_| SettingsError::InvalidPostgresUrl {
                reason: "DB_PASSWORD could not be encoded in PostgreSQL URL",
            })?;
        if let Some(mode) = ssl_mode {
            url.query_pairs_mut().append_pair("sslmode", &mode);
        }

        let connection_url = url.to_string();
        let safe_target = format!("postgres://{host}:{port}/{db_name}");
        let mut secret_values = vec![password, connection_url.clone()];
        if let Some(encoded_pw) = url.password() {
            secret_values.push(encoded_pw.to_owned());
        }

        return Ok(StorageConfig::Postgres(PostgresConfig {
            connection_url,
            safe_target,
            secret_values,
        }));
    }

    let path = get_non_empty(env, "AUTODROID_SQLITE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(service.default_sqlite_path()));
    Ok(StorageConfig::Sqlite { path })
}

fn parse_database_url(raw_url: &str) -> Result<PostgresConfig, SettingsError> {
    let normalized = raw_url.replace("\\/", "/");
    let parsed = Url::parse(&normalized).map_err(|_| SettingsError::InvalidPostgresUrl {
        reason: "URL could not be parsed; expected postgres://user:password@host:port/database",
    })?;

    if !matches!(parsed.scheme(), "postgres" | "postgresql") {
        return Err(SettingsError::InvalidPostgresUrl {
            reason: "scheme must be postgres:// or postgresql://; leave DATABASE_URL unset to use embedded SQLite",
        });
    }

    let host =
        parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or(SettingsError::InvalidPostgresUrl {
                reason: "host is missing",
            })?;
    if parsed.username().is_empty() {
        return Err(SettingsError::InvalidPostgresUrl {
            reason: "username is missing",
        });
    }
    let password =
        parsed
            .password()
            .filter(|pw| !pw.is_empty())
            .ok_or(SettingsError::InvalidPostgresUrl {
                reason: "password is missing",
            })?;
    let db_name = parsed.path().trim_start_matches('/');
    if db_name.is_empty() {
        return Err(SettingsError::InvalidPostgresUrl {
            reason: "database name is missing in URL path",
        });
    }

    let port = parsed.port().unwrap_or(5432);
    let safe_target = format!("postgres://{host}:{port}/{db_name}");
    let secret_values = vec![password.to_owned(), normalized.clone()];

    Ok(PostgresConfig {
        connection_url: normalized,
        safe_target,
        secret_values,
    })
}

fn resolve_couchdb(env: &HashMap<String, String>) -> Result<Option<CouchDbConfig>, SettingsError> {
    let any_couch = COUCHDB_REQUIRED_VARS
        .iter()
        .any(|key| get_non_empty(env, key).is_some());
    if !any_couch {
        return Ok(None);
    }

    let missing: Vec<&'static str> = COUCHDB_REQUIRED_VARS
        .iter()
        .copied()
        .filter(|key| get_non_empty(env, key).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(SettingsError::IncompleteCouchDb { missing });
    }

    let raw_url = get_non_empty(env, "COUCHDB_URL")
        .expect("validated non-empty")
        .replace("\\/", "/");
    let user = get_non_empty(env, "COUCHDB_USER").expect("validated non-empty");
    let password = get_non_empty(env, "COUCHDB_PASSWORD").expect("validated non-empty");
    let database = get_non_empty(env, "COUCHDB_DATABASE").expect("validated non-empty");

    let mut parsed = Url::parse(&raw_url).map_err(|_| SettingsError::InvalidCouchDbUrl {
        reason: "URL could not be parsed; expected http://host:port or https://host:port",
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(SettingsError::InvalidCouchDbUrl {
            reason: "scheme must be http:// or https://",
        });
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or(SettingsError::InvalidCouchDbUrl {
            reason: "host is missing",
        })?
        .to_owned();
    let port_segment = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let scheme = parsed.scheme().to_owned();

    // Strip embedded credentials from the stored URL; authentication uses explicit basic auth.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let clean_base = parsed.to_string().trim_end_matches('/').to_owned();
    let safe_target = format!("{scheme}://{host}{port_segment}/{database}");

    Ok(Some(CouchDbConfig {
        url: clean_base,
        user,
        password,
        database,
        safe_target,
    }))
}
