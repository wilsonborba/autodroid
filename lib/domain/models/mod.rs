pub mod cloud;
pub mod device;
pub mod flow;
pub mod queue;

pub use cloud::*;
pub use flow::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthData {
    pub app_id: String,
    pub service: String,
    pub status: String,
    pub environment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageComponentStatus {
    pub backend: String,
    pub target: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageReadiness {
    pub primary: StorageComponentStatus,
    pub couchdb: Option<StorageComponentStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadyData {
    pub app_id: String,
    pub service: String,
    pub status: String,
    pub storage: StorageReadiness,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionData {
    pub app_id: String,
    pub service: String,
    pub version: String,
    pub deployed_at: String,
}

pub(crate) fn deserialize_double_option<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}
